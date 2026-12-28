//! 飞牛客户端协议。宿主持有已认证的原始请求，服务插件只收到方法、路径和请求标识。

#![recursion_limit = "256"]

mod catalog;
mod languages;
mod media;

use anyhow::{Context, Result, ensure};
use axum::{
    Extension, Json, Router,
    extract::Request,
    http::{HeaderValue, Method, StatusCode},
    response::{IntoResponse, Response},
};
use serde::Deserialize;
use serde_json::{Value, json};
use tv_plugin_sdk::{HostClient, proto::native::NativeAction};

pub fn router() -> Router {
    // 宿主已按清单分发挂载点。根路径和未识别的子路径也通过宿主统一鉴权、返回 JSON 错误。
    Router::new().fallback(handle)
}

async fn handle(Extension(host): Extension<HostClient>, request: Request) -> Response {
    match dispatch(&host, request).await {
        Ok(response) => response,
        Err(_) => reply(502, Value::Null, "飞牛服务暂不可用，请重试"),
    }
}

fn reply(code: i32, data: Value, message: &str) -> Response {
    let mut response = Json(json!({"code": code, "msg": message, "data": data})).into_response();
    if code == 502 {
        *response.status_mut() = StatusCode::BAD_GATEWAY;
    }
    response
        .headers_mut()
        .insert("cache-control", HeaderValue::from_static("no-store"));
    response
}

#[derive(Deserialize)]
#[serde(untagged)]
enum HostReply {
    Delivery { ticket: String },
    Payload { data: Value },
}

async fn dispatch(host: &HostClient, request: Request) -> Result<Response> {
    let path = request.uri().path();
    let method = request.method();
    match path {
        "/trimcon" => return Ok(reply(0, json!({}), "")),
        "/v/api/v1/sys/version" => {
            return Ok(reply(
                0,
                json!({
                    "version": "0.9.7", "mediasrvVersion": "0.8.35", "serverName": "TV Rust"
                }),
                "",
            ));
        }
        "/v/api/v1/sys/config" => return Ok(reply(0, json!({"initialized": true}), "")),
        _ => {}
    }
    let action = route(method, path);
    let request_id = request
        .headers()
        .get("x-tv-request-id")
        .context("缺少宿主请求标识")?
        .to_str()?;
    let result: HostReply = host
        .call(
            "native/execute",
            &json!({"request_id": request_id, "action": action}),
        )
        .await?;
    match result {
        HostReply::Delivery { ticket } => {
            ensure!(!ticket.is_empty(), "宿主交付票据为空");
            let mut response = StatusCode::NO_CONTENT.into_response();
            response
                .headers_mut()
                .insert("x-tv-deliver", HeaderValue::from_str(&ticket)?);
            Ok(response)
        }
        HostReply::Payload { data } => {
            if action == NativeAction::GetPreference && data.is_null() {
                return Ok(reply(-6, Value::Null, ""));
            }
            Ok(reply(0, render(action, path, data)?, ""))
        }
    }
}

fn route(method: &Method, path: &str) -> NativeAction {
    use NativeAction::*;
    if path == "/v/api/v2/user/loginByPassword" && method == Method::POST {
        return Login;
    }
    if matches!(*method, Method::GET | Method::HEAD) {
        if let Some(id) = path
            .strip_prefix("/v/api/v1/sys/img/tv-poster/")
            .or_else(|| path.strip_prefix("/tv-poster/"))
        {
            return Poster { id: id.into() };
        }
        if let Some(id) = path
            .strip_prefix("/v/api/v1/sys/img/fntv-source-poster/")
            .or_else(|| path.strip_prefix("/fntv-source-poster/"))
        {
            return SourcePoster { id: id.into() };
        }
        let Some(endpoint) = path.strip_prefix("/v/api/v1/") else {
            return Missing;
        };
        match endpoint {
            "search/list" => Search,
            "user/info"
            | "task/running"
            | "sys/fn"
            | "server/info"
            | "server/getAppAuthorizedDir" => Identify,
            "mediadb/list" => Libraries,
            "mediadb/sum" => Summary,
            "play/list" => ContinueWatching,
            "sys/img" => PosterByPath,
            _ if endpoint.starts_with("tag/") => Identify,
            _ => match endpoint.rsplit_once('/') {
                Some(("mdb", id)) => Library { id: id.into() },
                Some(("item", id)) => Item { id: id.into() },
                Some(("season/list", id)) => Seasons { id: id.into() },
                Some(("episode/list", id)) => Episodes { id: id.into() },
                Some(("stream/list", id)) => Streams {
                    id: Some(id.into()),
                },
                Some(("media/range", id)) => Media { id: id.into() },
                _ => Missing,
            },
        }
    } else {
        match path {
            "/v/api/v1/user/logout" => Logout,
            "/v/api/v1/item/list" => Items,
            "/v/api/v1/favorite/list" => Favorites,
            "/v/api/v1/user/getData" => GetPreference,
            "/v/api/v1/user/setData" => SetPreference,
            "/v/api/v1/play/quit" => Stop,
            "/v/api/v1/stream/list" => Streams { id: None },
            "/v/api/v1/media/p" => Control,
            "/v/api/v1/play/record" if method == Method::DELETE => RemoveHistory,
            "/v/api/v1/item/favorite" => Favorite,
            "/v/api/v1/item/watched" => Watched,
            "/v/api/v1/play/record" => Record,
            "/v/api/v1/play/info" => Prepare,
            "/v/api/v1/stream" | "/v/api/v1/stream/directLink" => Stream,
            "/v/api/v1/play/play" => Start,
            _ if *method == Method::POST => match path.rsplit_once('/') {
                Some(("/v/api/v1/person/list", id)) if !id.is_empty() => People { id: id.into() },
                _ => Missing,
            },
            _ => Missing,
        }
    }
}

fn render(action: NativeAction, path: &str, data: Value) -> Result<Value> {
    use NativeAction::*;
    Ok(match action {
        Identify => match path {
            "/v/api/v1/user/info" => json!({
                "guid": data["id"], "username": data["username"], "is_admin": u8::from(data["admin"] == true)
            }),
            "/v/api/v1/server/info" => json!({
                "guid": text(&data, "server_id"), "name": "TV Rust", "lan": "zh-CN",
                "supported_languages": ["zh-CN"], "default_language": "zh-CN",
                "file_monitor": 0, "gpu_acc": 0, "cpu_allow_decoding": 0, "direct_link_enable": 1
            }),
            // TV Rust 提供网络视频源，NAS 设备信息和本地媒体目录均为空。
            "/v/api/v1/sys/fn" => json!({}),
            "/v/api/v1/server/getAppAuthorizedDir" => json!([]),
            "/v/api/v1/tag/list" => json!({
                "genres":[], "resolutions":[], "color_range":[], "audio_type":[],
                "locate":[], "decades":[], "recognition_status":[]
            }),
            "/v/api/v1/tag/iso6391" => languages::table(2),
            "/v/api/v1/tag/iso6392" => languages::table(3),
            _ => json!([]),
        },
        Libraries
        | Library { .. }
        | Summary
        | Search
        | ContinueWatching
        | Item { .. }
        | Seasons { .. }
        | Episodes { .. }
        | Items
        | Favorites => catalog::render(action, data)?,
        People { id } => catalog::people(&id, serde_json::from_value(data)?),
        GetPreference => {
            json!({"key": data["key"], "mdb_guid": data["library_id"], "value": data["value"]})
        }
        Streams { .. } => media::stream_list(serde_json::from_value(data)?),
        Prepare => media::playback_info(serde_json::from_value(data)?),
        Stream => media::stream(serde_json::from_value(data)?)?,
        Start => media::playback(serde_json::from_value(data)?),
        Control if data.is_null() => json!([]),
        Control => {
            let mut value = json!({"reqid": data["id"], "result": "succ"});
            if let Some(link) = data["link"].as_str() {
                value["play_link"] = json!(link);
            }
            value
        }
        Logout | SetPreference | Stop | RemoveHistory | Favorite | Watched | Record => data,
        Login | Media { .. } | Poster { .. } | SourcePoster { .. } | PosterByPath | Missing => {
            anyhow::bail!("操作需要由宿主接管响应")
        }
    })
}

fn text(value: &Value, key: &str) -> String {
    match &value[key] {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        _ => String::new(),
    }
}
