//! 转给服务插件的请求仅含方法、路径和一次性请求标识。宿主保管登录信息及媒体连接。
use crate::{core::*, fntv, net, plugin::Endpoint};
use axum::{
    Json, Router,
    body::{Body, to_bytes},
    extract::{Path, Request, State},
    http::{HeaderMap, Method, StatusCode, header},
    response::{IntoResponse, Response},
    routing::post,
};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    os::unix::fs::PermissionsExt,
    sync::{Mutex, OnceLock, Weak},
    time::Duration,
};
use tokio::{net::UnixListener, sync::Semaphore, task::AbortHandle};
use tv_plugin_proto::PluginKind;

const MAX_JSON: usize = 32 * 1024 * 1024;
pub(crate) const NETWORK_CONCURRENCY: usize = 12;

/// 插件只渲染已签发的菜单链接，宿主在本次请求返回客户端时交付上游地址。
#[derive(Clone)]
pub(crate) struct DirectLink {
    pub menu_link: String,
    pub direct_link: String,
}

impl DirectLink {
    fn deliver(self, bytes: &[u8]) -> Result<Vec<u8>> {
        let invalid = || Error::bad("客户端服务插件返回的播放地址与当前菜单不匹配");
        let mut response: Value = serde_json::from_slice(bytes).map_err(|_| invalid())?;
        if response["code"] != 0 {
            return Err(invalid());
        }
        let data = response.get_mut("data").ok_or_else(invalid)?;
        let menu = data.get("direct_link_qualities").is_some();
        // play/play 和媒体控制响应可以省略 header，直链菜单必须显式声明空请求头。
        match data.get("header") {
            None if !menu => {}
            Some(Value::Object(headers)) if headers.is_empty() => {}
            _ => return Err(invalid()),
        }
        let slot = match (menu, data.get("play_link").is_some()) {
            (false, true) => data.get_mut("play_link"),
            (true, false) => {
                let selected = data["direct_link_quality_index"]
                    .as_u64()
                    .and_then(|index| usize::try_from(index).ok())
                    .ok_or_else(invalid)?;
                data.get_mut("direct_link_qualities")
                    .and_then(|choices| choices.get_mut(selected))
                    .and_then(|choice| choice.get_mut("url"))
            }
            _ => None,
        }
        .filter(|slot| slot.as_str() == Some(self.menu_link.as_str()))
        .ok_or_else(invalid)?;
        *slot = Value::String(self.direct_link);
        serde_json::to_vec(&response).map_err(|_| invalid())
    }
}

struct Pending {
    plugin: String,
    generation: u64,
    request: Option<Request>,
    delivery: Option<(String, Response)>,
    direct_link: Option<DirectLink>,
}

pub(crate) struct Gateway {
    active: Mutex<HashMap<String, Pending>>,
    server: OnceLock<AbortHandle>,
    fetches: Semaphore,
}

impl Default for Gateway {
    fn default() -> Self {
        Self {
            active: Mutex::default(),
            server: OnceLock::new(),
            fetches: Semaphore::new(NETWORK_CONCURRENCY),
        }
    }
}

impl Drop for Gateway {
    fn drop(&mut self) {
        if let Some(server) = self.server.get() {
            server.abort();
        }
    }
}

impl Gateway {
    pub async fn listen(&self, app: &App) -> Result<()> {
        let socket = app.plugins.host_socket();
        let listener = UnixListener::bind(socket)?;
        tokio::fs::set_permissions(socket, std::fs::Permissions::from_mode(0o600)).await?;
        let router = Router::new()
            .route("/v1/host/{*operation}", post(host_call))
            .with_state(std::sync::Arc::downgrade(&app.0));
        let task = tokio::spawn(async move {
            if let Err(error) = axum::serve(listener, router).await {
                tracing::error!(%error, "宿主插件接口退出");
            }
        });
        self.server
            .set(task.abort_handle())
            .expect("每个宿主只启动一次插件接口");
        Ok(())
    }

    fn register(&self, endpoint: &Endpoint, request: Request) -> Result<Active<'_>> {
        let mut active = self.active.lock().unwrap();
        if active.len() >= 512 {
            return Err(Error::unavailable("客户端请求繁忙，请稍后再试"));
        }
        let id = random();
        active.insert(
            id.clone(),
            Pending {
                plugin: endpoint.id.clone(),
                generation: endpoint.generation,
                request: Some(request),
                delivery: None,
                direct_link: None,
            },
        );
        Ok(Active { id, gateway: self })
    }

    fn with_request<T>(
        &self,
        id: &str,
        endpoint: &Endpoint,
        f: impl FnOnce(&mut Pending) -> Result<T>,
    ) -> Result<T> {
        let mut active = self.active.lock().unwrap();
        let pending = active
            .get_mut(id)
            .filter(|p| p.plugin == endpoint.id && p.generation == endpoint.generation)
            .ok_or_else(Error::unauthorized)?;
        f(pending)
    }
}

// 取消、超时及插件异常都会释放未消费的原始请求和响应。
struct Active<'a> {
    id: String,
    gateway: &'a Gateway,
}
impl Drop for Active<'_> {
    fn drop(&mut self) {
        self.gateway.active.lock().unwrap().remove(&self.id);
    }
}

async fn host_call(
    State(state): State<Weak<Inner>>,
    Path(operation): Path<String>,
    headers: HeaderMap,
    Json(input): Json<Value>,
) -> Result<Json<Value>> {
    let app = App(state.upgrade().ok_or_else(Error::unauthorized)?);
    let mut tokens = headers.get_all(header::AUTHORIZATION).iter();
    let token = tokens
        .next()
        .and_then(|h| h.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .filter(|_| tokens.next().is_none())
        .ok_or_else(Error::unauthorized)?;
    let endpoint = app
        .plugins
        .endpoint_for_token(token)
        .await
        .ok_or_else(Error::unauthorized)?;
    let result = match (endpoint.kind, operation.as_str()) {
        (PluginKind::Source, "network/json") => {
            let _slot = app.gateway.fetches.acquire().await.unwrap();
            net::json(&app, &text(&input, "url")).await?
        }
        (PluginKind::Service, "native/execute") => {
            let id = text(&input, "request_id");
            let request = app.gateway.with_request(&id, &endpoint, |pending| {
                pending.request.take().ok_or_else(Error::unauthorized)
            })?;
            let response = fntv::execute(&app, request, input["action"].clone(), &endpoint.id)
                .await
                .unwrap_or_else(IntoResponse::into_response);
            to_plugin(&app, &id, &endpoint, response).await?
        }
        _ => return Err(Error::denied("插件无权调用此能力")),
    };
    Ok(Json(result))
}

async fn to_plugin(
    app: &App,
    id: &str,
    endpoint: &Endpoint,
    mut response: Response,
) -> Result<Value> {
    if response.status() == StatusCode::OK
        && response
            .headers()
            .get(header::CONTENT_TYPE)
            .is_some_and(|h| h == "application/json")
        && response
            .extensions()
            .get::<fntv::PrivateResponse>()
            .is_none()
    {
        if let Some(link) = response.extensions_mut().remove::<DirectLink>() {
            app.gateway.with_request(id, endpoint, |pending| {
                pending.direct_link = Some(link);
                Ok(())
            })?;
        }
        let bytes = to_bytes(response.into_body(), MAX_JSON)
            .await
            .map_err(|_| Error::bad("客户端元数据超过限制"))?;
        let data: Value =
            serde_json::from_slice(&bytes).map_err(|_| Error::bad("客户端元数据无效"))?;
        return Ok(json!({"data":data}));
    }
    // 令牌、媒体、封面和错误均在宿主交付，插件拿到的是一次性引用。
    app.gateway.with_request(id, endpoint, |pending| {
        let ticket = random();
        pending.delivery = Some((ticket.clone(), response));
        Ok(json!({"ticket": ticket}))
    })
}

pub(crate) async fn forward(app: &App, plugin: &str, request: Request) -> Result<Response> {
    let endpoint = app
        .plugins
        .endpoint(plugin)
        .await
        .filter(|e| e.kind == PluginKind::Service)
        .ok_or_else(|| Error::unavailable("客户端服务插件未启用或尚未就绪"))?;
    let method = request.method().clone();
    let path = request.uri().path().to_owned();
    if !matches!(
        method,
        Method::GET | Method::HEAD | Method::POST | Method::DELETE | Method::PATCH | Method::PUT
    ) || path.contains('\\')
        || path.split('/').any(|s| {
            matches!(
                s.to_ascii_lowercase().as_str(),
                "." | ".." | "%2e" | ".%2e" | "%2e." | "%2e%2e"
            )
        })
    {
        return Err(Error::bad("客户端方法或路径无效"));
    }
    let active = app.gateway.register(&endpoint, request)?;
    let transport_method = if method == Method::HEAD {
        Method::GET
    } else {
        method.clone()
    };
    let response = endpoint
        .request(transport_method, &path)
        .header("x-tv-request-id", &active.id)
        .header("x-tv-method", method.as_str())
        .timeout(Duration::from_secs(65))
        .send()
        .await
        .map_err(|_| Error::unavailable("客户端服务插件响应超时或连接中断"))?;
    if response.status() == StatusCode::NO_CONTENT
        && let Some(ticket) = response.headers().get("x-tv-deliver")
    {
        return app.gateway.with_request(&active.id, &endpoint, |pending| {
            let (_, response) = pending
                .delivery
                .take()
                .filter(|(expected, _)| expected.as_bytes() == ticket.as_bytes())
                .ok_or_else(Error::unauthorized)?;
            Ok(response)
        });
    }
    let status = response.status();
    let mut bytes = net::bytes(response, MAX_JSON, false).await?;
    let direct_link = app.gateway.with_request(&active.id, &endpoint, |pending| {
        Ok(pending.direct_link.take())
    })?;
    if let Some(link) = direct_link {
        if status != StatusCode::OK {
            return Err(Error::bad("客户端服务插件直链协商失败"));
        }
        bytes = link.deliver(&bytes)?;
    } else if !bytes.is_empty() && serde_json::from_slice::<serde::de::IgnoredAny>(&bytes).is_err()
    {
        return Err(Error::bad("客户端服务插件返回的协议数据无效"));
    }
    Ok(Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::CACHE_CONTROL, "no-store")
        .body(Body::from(bytes))
        .unwrap())
}
