//! 来源存储在宿主，一个插件进程通过不同句柄承载多个来源。
use crate::{
    catalog::{Episode, Film, Source},
    core::*,
    net,
    plugin::Endpoint,
    plugin_config,
};
use axum::http::Method;
use serde::{Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use std::{collections::HashMap, sync::Arc, time::Duration};
use tokio::sync::Mutex;
use tv_plugin_proto::{ErrorResponse, PluginKind, PluginStatus, source::*};

pub(crate) async fn mark_ready(app: &App, sources: &mut [Source]) {
    let ready: HashMap<_, _> = app
        .plugins
        .statuses()
        .await
        .into_iter()
        .filter(|item| item.kind == PluginKind::Source && item.status == PluginStatus::Ready)
        .map(|item| (item.id, item.generation))
        .collect();
    for source in sources {
        source.plugin_generation = ready.get(&source.plugin_id).copied().unwrap_or_default();
        source.plugin_ready = source.plugin_generation != 0;
    }
}

/// 只有运行中且声明了导入能力的源插件能收到订阅文本。
pub(crate) struct Importer {
    pub endpoint: Endpoint,
    pub spec: tv_plugin_proto::SourceManifest,
}

pub(crate) struct StoredFields {
    pub api: String,
    pub detail: String,
    pub encoded: String,
}

impl Importer {
    pub async fn get(app: &App, id: &str) -> Result<Self> {
        if !tv_plugin_proto::valid_id(id) {
            return Err(Error::bad("请选择提供订阅导入的影视源插件"));
        }
        let endpoint = app
            .plugins
            .endpoint(id)
            .await
            .ok_or_else(|| Error::unavailable(format!("请先安装并启用影视源插件 {id}")))?;
        let spec = app
            .plugins
            .manifest(id)
            .await
            .and_then(|m| m.source)
            .filter(|source| source.subscription_hint.is_some())
            .ok_or_else(|| Error::bad("该插件不支持订阅导入"))?;
        Ok(Self { endpoint, spec })
    }

    pub async fn parse(&self, content: String) -> Result<ImportResponse> {
        if content.len() > 4 * 1024 * 1024 {
            return Err(Error::bad("订阅超过 4 MiB"));
        }
        let parsed: ImportResponse = rpc(
            &self.endpoint,
            "/v1/source/subscriptions/parse",
            &ImportRequest { content },
        )
        .await?;
        if parsed.sources.len() > 1000 {
            return Err(Error::bad("一份订阅最多支持 1000 个源"));
        }
        let mut keys = std::collections::HashSet::new();
        for source in &parsed.sources {
            if source.key.trim().is_empty()
                || source.key.len() > 512
                || source.name.trim().is_empty()
                || !keys.insert(&source.key)
            {
                return Err(Error::bad("插件返回的源 ID 重复或源 ID、名称无效"));
            }
        }
        Ok(parsed)
    }

    pub async fn prepare_fields(&self, app: &App, id: &str, input: &Value) -> Result<StoredFields> {
        let spec = &self.spec.fields;
        let values = input
            .as_object()
            .ok_or_else(|| Error::bad("视频源 fields 必须是对象"))?;
        if values
            .keys()
            .any(|key| !spec.iter().any(|field| &field.key == key))
        {
            return Err(Error::bad("视频源 fields 包含插件未声明的字段"));
        }
        let mut fields =
            plugin_config::fields(spec, input).map_err(|error| Error::bad(error.to_string()))?;
        // 旧数据库的两个公开字符串有独立列。其他类型和私密值都走通用配置存储。
        let mut take_column = |key: &str| {
            if spec
                .iter()
                .any(|field| field.key == key && field.field_type == "string")
                && let Some(Value::String(value)) = fields.as_object_mut()?.remove(key)
            {
                return Some(value);
            }
            None
        };
        let api = take_column("api").unwrap_or_default();
        let detail = take_column("detail").unwrap_or_default();
        let encoded = self.encode_fields(app, id, &fields).await?;
        Ok(StoredFields {
            api,
            detail,
            encoded,
        })
    }

    async fn encode_fields(&self, app: &App, id: &str, fields: &Value) -> Result<String> {
        let spec = &self.spec.fields;
        let saved: Option<String> = sqlx::query_scalar(
            "SELECT plugin_fields FROM sources WHERE id=? AND plugin_id=? AND plugin_fields LIKE 'v1:%'",
        ).bind(id).bind(&self.endpoint.id).fetch_optional(&app.db).await?;
        if let Some(saved) = saved {
            // 配置不变时复用原密文，避免随机 nonce 使播放缓存失效。
            let old = plugin_config::decode(&app.data_dir, id, &saved, spec)
                .map_err(|error| Error::bad(error.to_string()))?;
            if old == *fields {
                return Ok(saved);
            }
        }
        plugin_config::encode(app, id, spec, fields)
            .await
            .map_err(|_| Error::bad("保存影视源实例配置失败，请检查 plugin.key"))
    }
}

impl Source {
    pub(crate) fn fingerprint(&self) -> String {
        hash(
            serde_json::to_vec(&(
                &self.id,
                &self.plugin_id,
                self.plugin_generation,
                &self.api,
                &self.detail,
                &self.plugin_fields,
            ))
            .unwrap(),
        )
    }

    pub(crate) async fn check_current(
        &self,
        app: &App,
        conn: &mut sqlx::SqliteConnection,
    ) -> Result<()> {
        let current: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM sources WHERE id=? AND plugin_id=? AND api=? AND detail=? AND plugin_fields=? AND present=1 AND enabled=1 AND upstream_enabled=1)")
            .bind(&self.id).bind(&self.plugin_id).bind(&self.api).bind(&self.detail).bind(&self.plugin_fields)
            .fetch_one(conn).await?;
        if !current
            || !app
                .plugins
                .endpoint(&self.plugin_id)
                .await
                .is_some_and(|p| p.generation == self.plugin_generation)
        {
            return Err(Error::bad("视频源或插件已变更，请重新加载"));
        }
        Ok(())
    }
}

async fn rpc<Output: DeserializeOwned>(
    endpoint: &Endpoint,
    path: &str,
    request: &impl Serialize,
) -> Result<Output> {
    let response = endpoint
        .request(Method::POST, path)
        .json(request)
        .timeout(Duration::from_secs(35))
        .send()
        .await
        .map_err(|_| Error::unavailable("影视源插件连接中断或响应超时"))?;
    let status = response.status();
    let bytes = net::bytes(response, 32 * 1024 * 1024, false).await?;
    if !status.is_success() {
        let message = serde_json::from_slice::<ErrorResponse>(&bytes)
            .ok()
            .map(|data| data.error.message)
            .filter(|s| !s.is_empty() && s.len() <= 256 && !s.contains("://"))
            .unwrap_or_else(|| format!("影视源插件返回 HTTP {}", status.as_u16()));
        return Err(Error::bad(message));
    }
    serde_json::from_slice(&bytes).map_err(|_| Error::bad("影视源插件响应格式错误"))
}

#[derive(Clone)]
struct Instance {
    handle: String,
    fingerprint: String,
    endpoint: Endpoint,
}
type Slot = Arc<Mutex<Option<Instance>>>;

#[derive(Default)]
pub(crate) struct Instances {
    slots: Mutex<HashMap<String, Slot>>,
}

impl Instances {
    async fn acquire(&self, app: &App, source: &Source) -> Result<Instance> {
        if !source.active() {
            return Err(Error::unavailable("视频源或插件未就绪"));
        }
        let slot = self
            .slots
            .lock()
            .await
            .entry(source.id.clone())
            .or_default()
            .clone();
        let mut loaded = slot.lock().await;
        let endpoint = app
            .plugins
            .endpoint(&source.plugin_id)
            .await
            .filter(|e| e.kind == PluginKind::Source && e.generation == source.plugin_generation)
            .ok_or_else(|| Error::unavailable("影视源插件未启动"))?;
        let fingerprint = source.fingerprint();
        if let Some(current) = loaded.as_ref()
            && current.fingerprint == fingerprint
        {
            return Ok(current.clone());
        }
        source
            .check_current(app, &mut *app.db.acquire().await?)
            .await?;
        let spec = app
            .plugins
            .manifest(&source.plugin_id)
            .await
            .and_then(|m| m.source)
            .ok_or_else(|| Error::unavailable("影视源插件已卸载"))?;
        let mut input = plugin_config::decode(
            &app.data_dir,
            &source.id,
            &source.plugin_fields,
            &spec.fields,
        )
        .map_err(|error| Error::bad(error.to_string()))?;
        if !source.api.is_empty() {
            input["api"] = json!(source.api);
        }
        if !source.detail.is_empty() {
            input["detail"] = json!(source.detail);
        }
        let settings =
            plugin_config::fields(&spec.fields, &input).map_err(|e| Error::bad(e.to_string()))?;
        if let Some(old) = loaded.take()
            && old.endpoint.generation == endpoint.generation
        {
            old.unload().await;
        }
        // 每次装载分配独立句柄，延迟到达的卸载不会误删重新启用的实例。
        let handle = random();
        let response: LoadInstanceResponse = rpc(
            &endpoint,
            "/v1/source/instances/load",
            &LoadInstanceRequest {
                handle: handle.clone(),
                settings,
            },
        )
        .await?;
        let instance = Instance {
            handle,
            endpoint,
            fingerprint,
        };
        if !response
            .capabilities
            .iter()
            .any(|action| action == "search")
        {
            instance.unload().await;
            return Err(Error::bad("影视源插件未声明搜索能力"));
        }
        *loaded = Some(instance.clone());
        Ok(instance)
    }

    pub async fn forget(&self, ids: &[String]) {
        for id in ids {
            let Some(slot) = self.slots.lock().await.get(id).cloned() else {
                continue;
            };
            let mut loaded = slot.lock().await;
            if let Some(instance) = loaded.take() {
                instance.unload().await;
            }
            let mut slots = self.slots.lock().await;
            if Arc::strong_count(&slot) == 2 {
                slots.remove(id);
            }
        }
    }
}

impl Instance {
    async fn unload(self) {
        let _ = self
            .endpoint
            .request(Method::POST, "/v1/source/instances/unload")
            .timeout(Duration::from_secs(2))
            .json(&UnloadRequest {
                handle: self.handle,
            })
            .send()
            .await;
    }
}

pub async fn search(app: &App, source: &Source, query: &str, page: i64) -> Result<SearchResponse> {
    let instance = app.instances.acquire(app, source).await?;
    rpc(
        &instance.endpoint,
        "/v1/source/search",
        &SourceSearchRequest {
            handle: instance.handle,
            query: query.to_owned(),
            page: page as u32,
            page_size: 100,
        },
    )
    .await
}

pub async fn detail(app: &App, source: &Source, id: &str) -> Result<Work> {
    let instance = app.instances.acquire(app, source).await?;
    let mut response: DetailResponse = rpc(
        &instance.endpoint,
        "/v1/source/detail",
        &DetailRequest {
            handle: instance.handle,
            external_id: id.to_owned(),
        },
    )
    .await?;
    if response.work.external_id != id {
        return Err(Error::bad("插件返回的详情与请求的影片不匹配"));
    }
    response.work.lines = response.lines;
    Ok(response.work)
}

/// 静态地址可直接使用。动态来源可在详情中只给出外部标识，首次需要媒体时再取链。
pub async fn resolve(
    app: &App,
    user: &str,
    source: &Source,
    film: &Film,
    episode: &mut Episode,
) -> Result<()> {
    if !episode.url.is_empty() && episode.url_expires_at.is_none_or(|expiry| expiry > now()) {
        return Ok(());
    }
    let instance = app.instances.acquire(app, source).await?;
    let response: PlaybackResponse = rpc(
        &instance.endpoint,
        "/v1/source/playback",
        &PlaybackRequest {
            handle: instance.handle,
            work_external_id: film.vod_id.clone(),
            line_key: episode.line_key.clone(),
            episode_external_id: episode.external_id.clone(),
        },
    )
    .await?;
    let media = response.media;
    net::valid_url(&media.url)?;
    if !media.headers.is_empty() {
        return Err(Error::bad("当前媒体需要额外上游请求头，无法安全交付"));
    }
    let expires_at = media
        .expires_at
        .map_or_else(|| now() + 1800, |ms| ms / 1000);
    if expires_at <= now() {
        return Err(Error::bad("插件返回的播放地址已过期"));
    }
    // 取链完成时，详情可能已被其他请求刷新。只更新仍对应同一媒体的记录。
    let mut tx = app.db.begin_with("BEGIN IMMEDIATE").await?;
    source.check_current(app, &mut tx).await?;
    if !crate::access::source_allowed_on(&mut tx, user, &source.id).await? {
        return Err(Error::denied(crate::access::UNAUTHORIZED_SOURCE));
    }
    sqlx::query(
        "UPDATE episodes SET url=?,url_expires_at=?,probe='{}',probed_at=0 \
        WHERE id=? AND active=1 AND url=? AND url_expires_at IS ? AND external_id=? AND line_key=?",
    )
    .bind(media.url)
    .bind(expires_at)
    .bind(&episode.id)
    .bind(&episode.url)
    .bind(episode.url_expires_at)
    .bind(&episode.external_id)
    .bind(&episode.line_key)
    .execute(&mut *tx)
    .await?;
    let fresh: Episode = sqlx::query_as("SELECT * FROM episodes WHERE id=?")
        .bind(&episode.id)
        .fetch_one(&mut *tx)
        .await?;
    if !fresh.active
        || fresh.external_id != episode.external_id
        || fresh.line_key != episode.line_key
        || fresh.url.is_empty()
        || fresh.url_expires_at.is_some_and(|t| t <= now())
    {
        return Err(Error::bad("播放信息已更新，请重新选择"));
    }
    tx.commit().await?;
    *episode = fresh;
    Ok(())
}
