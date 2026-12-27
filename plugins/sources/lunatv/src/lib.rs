//! LunaTV 多实例适配器。所有网络访问交给宿主执行，插件负责构造请求并解析元数据。

mod parse;
mod subscription;

pub use parse::{api_url, parse_work, playlist};

use std::{collections::HashMap, sync::Arc};

use axum::{
    Extension, Json, Router,
    extract::{DefaultBodyLimit, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::post,
};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::RwLock;
use tv_plugin_proto::{Empty, ErrorResponse, PluginError, source::*};
use tv_plugin_sdk::HostClient;

use parse::{text, valid_url};

#[derive(Deserialize)]
struct Instance {
    api: String,
    #[serde(default)]
    detail: String,
}

type Instances = Arc<RwLock<HashMap<String, Arc<Instance>>>>;

#[derive(Debug)]
struct Error(StatusCode, &'static str, &'static str);

impl Error {
    fn invalid(message: &'static str) -> Self {
        Self(StatusCode::BAD_REQUEST, "bad_request", message)
    }

    fn upstream(message: &'static str) -> Self {
        Self(StatusCode::BAD_GATEWAY, "upstream", message)
    }

    fn missing(message: &'static str) -> Self {
        Self(StatusCode::NOT_FOUND, "not_found", message)
    }
}

impl IntoResponse for Error {
    fn into_response(self) -> Response {
        let Self(status, code, message) = self;
        let error = PluginError {
            code: code.into(),
            message: message.into(),
        };
        (status, Json(ErrorResponse { error })).into_response()
    }
}

pub fn router() -> Router {
    Router::new()
        .route(
            "/v1/source/subscriptions/parse",
            post(subscription::parse).layer(DefaultBodyLimit::max(subscription::WIRE_LIMIT)),
        )
        .route("/v1/source/instances/load", post(load))
        .route("/v1/source/instances/unload", post(unload))
        .route("/v1/source/search", post(search))
        .route("/v1/source/detail", post(detail))
        .route("/v1/source/playback", post(playback))
        .with_state(Instances::default())
}

async fn load(
    State(instances): State<Instances>,
    Json(request): Json<LoadInstanceRequest>,
) -> Result<Json<LoadInstanceResponse>, Error> {
    if !(1..=64).contains(&request.handle.len())
        || !request
            .handle
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
    {
        return Err(Error::invalid("实例句柄无效"));
    }
    let source = Instance::parse(&request.settings)?;
    // 校验成功后原子替换，已在途的请求仍持有对应的配置快照。
    instances
        .write()
        .await
        .insert(request.handle, Arc::new(source));
    Ok(Json(LoadInstanceResponse {
        name: "LunaTV".into(),
        capabilities: vec!["search".into(), "detail".into(), "playback".into()],
    }))
}

async fn unload(
    State(instances): State<Instances>,
    Json(request): Json<UnloadRequest>,
) -> Json<Empty> {
    instances.write().await.remove(&request.handle);
    Json(Empty {})
}

async fn instance(instances: &Instances, handle: &str) -> Result<Arc<Instance>, Error> {
    instances
        .read()
        .await
        .get(handle)
        .cloned()
        .ok_or_else(|| Error::missing("视频源实例未装载"))
}

impl Instance {
    fn parse(settings: &Value) -> Result<Self, Error> {
        let source = Self::deserialize(settings)
            .map_err(|_| Error::invalid("影视源需要 api 地址和可选的 detail 地址"))?;
        valid_url(&source.api).map_err(Error::invalid)?;
        if !source.detail.is_empty() {
            valid_url(&source.detail).map_err(Error::invalid)?;
        }
        Ok(source)
    }

    async fn request(&self, host: &HostClient, params: &[(&str, &str)]) -> Result<Value, Error> {
        let url = api_url(&self.api, params).map_err(Error::invalid)?;
        host.call_value("network/json", &json!({"url": url}))
            .await
            .map_err(|_| Error::upstream("影视源请求失败"))
    }

    async fn work(&self, host: &HostClient, id: &str) -> Result<Work, Error> {
        if id.is_empty() || id.len() > 256 {
            return Err(Error::invalid("影片标识无效"));
        }
        let data = match self.request(host, &[("ac", "detail"), ("ids", id)]).await {
            Ok(value) if value["list"].is_array() => value,
            _ => {
                self.request(host, &[("ac", "videolist"), ("ids", id)])
                    .await?
            }
        };
        // 部分采集站忽略 ids 并返回默认列表，须逐项比对。
        data["list"]
            .as_array()
            .and_then(|rows| rows.iter().find(|row| text(row, "vod_id") == id))
            .and_then(|row| parse_work(&self.api, &self.detail, row))
            .ok_or_else(|| Error::missing("视频源没有返回对应影片详情"))
    }
}

async fn search(
    State(instances): State<Instances>,
    Extension(host): Extension<HostClient>,
    Json(request): Json<SourceSearchRequest>,
) -> Result<Json<SearchResponse>, Error> {
    let query = request.query.trim();
    if query.is_empty()
        || query.chars().count() > 100
        || !(1..=500).contains(&request.page)
        || request.page_size == 0
    {
        return Err(Error::invalid("关键词或页码无效"));
    }
    let source = instance(&instances, &request.handle).await?;
    let data = source
        .request(
            &host,
            &[
                ("ac", "videolist"),
                ("wd", query),
                ("pg", &request.page.to_string()),
            ],
        )
        .await?;
    let rows = data["list"]
        .as_array()
        .ok_or_else(|| Error::upstream("搜索响应缺少影片列表"))?;
    let items = rows
        .iter()
        .take(request.page_size.min(100) as usize)
        .filter_map(|row| parse_work(&source.api, &source.detail, row))
        .collect();
    let page_count = text(&data, "pagecount").parse::<u64>().unwrap_or(1);
    Ok(Json(SearchResponse {
        items,
        total: text(&data, "total").parse().ok(),
        has_more: request.page < 500 && u64::from(request.page) < page_count,
    }))
}

async fn detail(
    State(instances): State<Instances>,
    Extension(host): Extension<HostClient>,
    Json(request): Json<DetailRequest>,
) -> Result<Json<DetailResponse>, Error> {
    let source = instance(&instances, &request.handle).await?;
    let mut work = source.work(&host, &request.external_id).await?;
    let lines = std::mem::take(&mut work.lines);
    Ok(Json(DetailResponse { work, lines }))
}

async fn playback(
    State(instances): State<Instances>,
    Extension(host): Extension<HostClient>,
    Json(request): Json<PlaybackRequest>,
) -> Result<Json<PlaybackResponse>, Error> {
    let source = instance(&instances, &request.handle).await?;
    let work = source.work(&host, &request.work_external_id).await?;
    let url = work
        .lines
        .into_iter()
        .find(|line| line.key == request.line_key)
        .and_then(|line| {
            line.episodes
                .into_iter()
                .find(|episode| episode.external_id == request.episode_external_id)
        })
        .and_then(|episode| episode.playback_url)
        .ok_or_else(|| Error::missing("播放线路或单集已失效"))?;
    let path = valid_url(&url)
        .map_err(Error::upstream)?
        .path()
        .to_ascii_lowercase();
    let kind = if path.ends_with(".m3u8") {
        "hls"
    } else if path.ends_with(".mp4") {
        "mp4"
    } else {
        "unknown"
    };
    Ok(Json(PlaybackResponse {
        media: MediaRef {
            url,
            kind: kind.into(),
            ..MediaRef::default()
        },
    }))
}
