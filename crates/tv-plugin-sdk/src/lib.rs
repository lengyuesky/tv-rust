//! 每个插件进程只监听宿主分配的 Unix 套接字，业务路由复用统一控制面和宿主客户端。

mod host;

use std::{env, io::Read, os::unix::fs::PermissionsExt, path::PathBuf, sync::Arc, time::Instant};

use anyhow::{Context, Result, ensure};
use axum::{
    Extension, Json, Router,
    extract::{Request, State},
    http::{StatusCode, header::AUTHORIZATION},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use subtle::ConstantTimeEq;
use tokio::{net::UnixListener, sync::watch};
use tv_plugin_proto::{
    ConfigureRequest, HandshakeResponse, PROTOCOL_VERSION, PluginHealth, PluginKind, PluginStatus,
};

pub use axum;
pub use host::HostClient;
pub use tv_plugin_proto as proto;

fn required(key: &str) -> Result<String> {
    let value = env::var(key).with_context(|| format!("缺少环境变量 {key}"))?;
    ensure!(!value.is_empty(), "环境变量 {key} 不能为空");
    Ok(value)
}

#[derive(Clone)]
pub struct PluginContext {
    id: Arc<str>,
    host: HostClient,
    configuration: watch::Receiver<ConfigureRequest>,
}

impl PluginContext {
    pub fn id(&self) -> &str {
        &self.id
    }

    pub fn host(&self) -> &HostClient {
        &self.host
    }

    pub fn configuration(&self) -> ConfigureRequest {
        self.configuration.borrow().clone()
    }
}

#[derive(Clone)]
struct Control {
    identity: HandshakeResponse,
    configure: watch::Sender<ConfigureRequest>,
    stopping: watch::Sender<bool>,
    started: Instant,
}

/// 注册源插件业务端点，由 SDK 提供握手、配置、健康检查与停止端点。
pub async fn run_source(version: &str, router: Router) -> Result<()> {
    run_plugin(version, PluginKind::Source, router).await
}

/// 注册对外协议适配路由，宿主保留原始请求上的登录信息。
pub async fn run_service(version: &str, router: Router) -> Result<()> {
    run_plugin(version, PluginKind::Service, router).await
}

async fn run_plugin(version: &str, kind: PluginKind, app: Router) -> Result<()> {
    let protocol = required("TV_PLUGIN_PROTOCOL")?.parse::<u32>()?;
    ensure!(protocol == PROTOCOL_VERSION, "不支持协议版本 {protocol}");
    let identity = HandshakeResponse {
        protocol,
        id: required("TV_PLUGIN_ID")?,
        version: version.to_owned(),
        kind,
    };
    let socket: PathBuf = required("TV_PLUGIN_SOCKET")?.into();
    let authorization: Arc<str> = format!("Bearer {}", required("TV_PLUGIN_TOKEN")?).into();
    let host = HostClient::from_env()?;
    let (configure, configuration) = watch::channel(ConfigureRequest::default());
    let context = PluginContext {
        id: Arc::from(identity.id.as_str()),
        host: host.clone(),
        configuration,
    };
    let (stopping, mut stopped) = watch::channel(false);
    let control = Control {
        identity,
        configure,
        stopping,
        started: Instant::now(),
    };
    let router = Router::new()
        .route("/v1/handshake", get(handshake))
        .route("/v1/configure", post(configure_plugin))
        .route("/v1/health", get(health))
        .route("/v1/shutdown", post(shutdown))
        .with_state(control)
        .merge(app.layer(Extension(host)).layer(Extension(context)))
        .layer(middleware::from_fn_with_state(authorization, authenticate));
    monitor_stdin()?;
    let listener = UnixListener::bind(&socket).context("绑定插件 Unix 套接字失败")?;
    tokio::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600)).await?;
    let result = axum::serve(listener, router)
        .with_graceful_shutdown(async move {
            let _ = stopped.wait_for(|value| *value).await;
        })
        .await;
    let _ = tokio::fs::remove_file(socket).await;
    Ok(result?)
}

async fn authenticate(
    State(expected): State<Arc<str>>,
    mut request: Request,
    next: Next,
) -> Response {
    let mut headers = request.headers().get_all(AUTHORIZATION).iter();
    let authorized = headers.next().is_some_and(|value| {
        headers.next().is_none() && bool::from(value.as_bytes().ct_eq(expected.as_bytes()))
    });
    if !authorized {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    request.headers_mut().remove(AUTHORIZATION);
    next.run(request).await
}

async fn handshake(State(state): State<Control>) -> Json<HandshakeResponse> {
    Json(state.identity)
}

async fn configure_plugin(
    State(state): State<Control>,
    Json(value): Json<ConfigureRequest>,
) -> StatusCode {
    if !value.settings.is_object() {
        return StatusCode::BAD_REQUEST;
    }
    state.configure.send_replace(value);
    StatusCode::NO_CONTENT
}

async fn health(State(state): State<Control>) -> Json<PluginHealth> {
    Json(PluginHealth {
        status: PluginStatus::Ready,
        message: String::new(),
        uptime_ms: state.started.elapsed().as_millis() as u64,
    })
}

async fn shutdown(State(state): State<Control>) -> StatusCode {
    state.stopping.send_replace(true);
    StatusCode::NO_CONTENT
}

// 宿主异常退出时，管道 EOF 也能回收插件。单独线程避免异步运行时关闭时等待 stdin。
fn monitor_stdin() -> std::io::Result<()> {
    std::thread::Builder::new()
        .name("tv-plugin-stdin".to_owned())
        .spawn(|| {
            let mut input = std::io::stdin().lock();
            let mut buffer = [0; 256];
            loop {
                match input.read(&mut buffer) {
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Ok(0) | Err(_) => std::process::exit(0),
                    Ok(_) => {}
                }
            }
        })?;
    Ok(())
}
