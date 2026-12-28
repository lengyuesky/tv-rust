use axum::{
    Json,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};
use sqlx::{
    SqlitePool,
    sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions},
};
use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::sync::{Semaphore, watch};

pub type Result<T> = std::result::Result<T, Error>;

pub(crate) type Preparation<T> = watch::Receiver<Option<Arc<Result<T>>>>;

pub(crate) async fn await_preparation<T: Clone>(mut pending: Preparation<T>) -> Result<T> {
    loop {
        if let Some(result) = pending.borrow().clone() {
            return result
                .as_ref()
                .as_ref()
                .cloned()
                .map_err(|error| Error(error.0, error.1.clone()));
        }
        pending
            .changed()
            .await
            .map_err(|_| Error::bad("后台直链准备已中断，请重试"))?;
    }
}

#[derive(Debug)]
pub struct Error(pub StatusCode, pub String);
impl Error {
    pub fn unavailable(s: impl Into<String>) -> Self {
        Self(StatusCode::SERVICE_UNAVAILABLE, s.into())
    }
    pub fn bad(s: impl Into<String>) -> Self {
        Self(StatusCode::BAD_REQUEST, s.into())
    }
    pub fn denied(s: impl Into<String>) -> Self {
        Self(StatusCode::FORBIDDEN, s.into())
    }
    pub fn missing() -> Self {
        Self(StatusCode::NOT_FOUND, "内容不存在".into())
    }
    pub fn unauthorized() -> Self {
        Self(StatusCode::UNAUTHORIZED, "请重新登录".into())
    }
}
impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.1)
    }
}
impl std::error::Error for Error {}
impl From<sqlx::Error> for Error {
    fn from(e: sqlx::Error) -> Self {
        tracing::error!(error = %e, "数据库操作失败");
        Self(StatusCode::INTERNAL_SERVER_ERROR, "数据库操作失败".into())
    }
}
impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        Self(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("文件操作失败：{}", e.kind()),
        )
    }
}
impl IntoResponse for Error {
    fn into_response(self) -> Response {
        (
            self.0,
            Json(json!({"error":self.1,"code":self.0.as_u16(),"msg":self.1,"data":null})),
        )
            .into_response()
    }
}

pub fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}
pub fn build_revision() -> &'static str {
    option_env!("TV_BUILD_REVISION").unwrap_or("development")
}
pub fn hash(v: impl AsRef<[u8]>) -> String {
    Sha256::digest(v.as_ref())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}
pub fn random() -> String {
    rand::random::<[u8; 32]>()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}
pub fn guid(parts: &[&str]) -> String {
    let h = hash(serde_json::to_vec(parts).unwrap());
    format!(
        "{}-{}-{}-{}-{}",
        &h[..8],
        &h[8..12],
        &h[12..16],
        &h[16..20],
        &h[20..32]
    )
}
pub fn text(v: &serde_json::Value, key: &str) -> String {
    match &v[key] {
        serde_json::Value::String(s) => s.clone(),
        serde_json::Value::Number(n) => n.to_string(),
        _ => String::new(),
    }
}

#[derive(Clone)]
pub struct App(pub Arc<Inner>);
pub struct Inner {
    pub db: SqlitePool,
    pub data_dir: PathBuf,
    pub plugins: crate::plugin::PluginManager,
    pub(crate) gateway: crate::gateway::Gateway,
    pub(crate) instances: crate::sources::Instances,
    pub(crate) plugin_store: crate::plugin_store::Store,
    pub forbid_proxy: watch::Sender<bool>,
    pub access_changes: watch::Sender<u64>,
    pub allow_private: bool,
    pub public_url: String,
    pub probe_slots: Semaphore,
    /// 起播预检的并发上限。预检会在后台跑完整张清单的区间识别，单独计数，
    /// 不占用画质探测名额，否则慢清单会让起播时的探测排队十几秒。
    pub direct_ready_slots: Semaphore,
    pub direct_range_slots: Semaphore,
    pub(crate) direct_range_jobs: Mutex<HashMap<String, crate::hls_direct::RangeJob>>,
    pub(crate) direct_ready_jobs: Mutex<HashMap<String, Preparation<()>>>,
    pub(crate) upstream_clients: crate::net::Clients,
    pub source_quality_slots: Semaphore,
    /// 正在后台识别画质的单集。识别不随发起它的请求结束，同一单集只识别一次。
    pub(crate) probing: Mutex<std::collections::HashSet<String>>,
    pub recommendation_slots: Semaphore,
    pub login_budget: Mutex<HashMap<String, (i64, usize)>>,
    pub refresh_lock: tokio::sync::Mutex<()>,
    pub native_switch_lock: tokio::sync::Mutex<()>,
    /// 片尾重播只接受正在等待的分片请求之后到达的同一 SDK 上报。
    pub(crate) native_replays: tokio::sync::broadcast::Sender<(String, String)>,
}
impl std::ops::Deref for App {
    type Target = Inner;
    fn deref(&self) -> &Inner {
        &self.0
    }
}
impl App {
    pub async fn new(dir: PathBuf, allow_private: bool, public_url: String) -> Result<Self> {
        let app = Self::open(dir, allow_private, public_url).await?;
        crate::plugin_store::recover_on_startup(&app.data_dir)?;
        app.gateway.listen(&app).await?;
        app.plugins.start().await.map_err(|e| {
            tracing::error!(error = %e, "插件管理器启动失败");
            Error::unavailable("无法启动插件管理器")
        })?;
        Ok(app)
    }

    /// 数据库维护命令使用此入口，避免运行插件或占用服务端套接字。
    pub async fn open(dir: PathBuf, allow_private: bool, public_url: String) -> Result<Self> {
        tokio::fs::create_dir_all(&dir).await?;
        let db = SqlitePoolOptions::new()
            .max_connections(6)
            .connect_with(
                SqliteConnectOptions::new()
                    .filename(dir.join("tv.sqlite"))
                    .create_if_missing(true)
                    .foreign_keys(true)
                    .journal_mode(SqliteJournalMode::Wal)
                    .busy_timeout(Duration::from_secs(10)),
            )
            .await?;
        // 服务和维护命令可能同时首次打开数据库。拿到写锁后再读版本，整批迁移原子提交。
        let mut tx = db.begin_with("BEGIN IMMEDIATE").await?;
        sqlx::raw_sql(include_str!("../migrations/0001.sql"))
            .execute(&mut *tx)
            .await?;
        let schema: i64 = sqlx::query_scalar("PRAGMA user_version")
            .fetch_one(&mut *tx)
            .await?;
        if schema < 2 {
            sqlx::raw_sql(include_str!("../migrations/0002.sql"))
                .execute(&mut *tx)
                .await?;
            // 旧版移除会清空 URL、追加后缀，并将所属来源全部标为失效。
            // 同时检查这些条件，避免仅凭名字误判正常的文本订阅。
            let legacy: Vec<(String, String)> = sqlx::query_as(
                "SELECT id,name FROM subscriptions AS sub WHERE url='' AND name LIKE '%（已移除）' \
                 AND EXISTS(SELECT 1 FROM sources WHERE subscription_id=sub.id) \
                 AND NOT EXISTS(SELECT 1 FROM sources WHERE subscription_id=sub.id AND present<>0)",
            )
            .fetch_all(&mut *tx)
            .await?;
            for (id, name) in legacy {
                let original = name.trim_end_matches("（已移除）").trim();
                sqlx::query("UPDATE subscriptions SET name=?,removed_at=?,error='' WHERE id=?")
                    .bind(if original.is_empty() { &name } else { original })
                    .bind(now())
                    .bind(id)
                    .execute(&mut *tx)
                    .await?;
            }
        }
        for (version, migration) in [
            (3, include_str!("../migrations/0003.sql")),
            (4, include_str!("../migrations/0004.sql")),
            (5, include_str!("../migrations/0005.sql")),
            (6, include_str!("../migrations/0006.sql")),
            (7, include_str!("../migrations/0007.sql")),
            (8, include_str!("../migrations/0008.sql")),
            (9, include_str!("../migrations/0009.sql")),
        ] {
            if schema < version {
                sqlx::raw_sql(migration).execute(&mut *tx).await?;
            }
        }
        if schema < 9 {
            sqlx::query("PRAGMA user_version=9")
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        let blocked: String =
            sqlx::query_scalar("SELECT value FROM settings WHERE key='forbid_proxy'")
                .fetch_one(&db)
                .await?;
        let (policy, _) = watch::channel(blocked == "true");
        let plugins = crate::plugin::PluginManager::new(&dir, allow_private, db.clone())
            .map_err(|_| Error::unavailable("无法初始化插件运行目录"))?;
        Ok(Self(Arc::new(Inner {
            db,
            data_dir: dir,
            plugins,
            gateway: Default::default(),
            instances: Default::default(),
            plugin_store: Default::default(),
            forbid_proxy: policy,
            access_changes: watch::channel(0).0,
            allow_private,
            public_url,
            probe_slots: Semaphore::new(2),
            direct_ready_slots: Semaphore::new(4),
            direct_range_slots: Semaphore::new(32),
            direct_range_jobs: Mutex::new(HashMap::new()),
            direct_ready_jobs: Mutex::new(HashMap::new()),
            upstream_clients: crate::net::Clients::default(),
            source_quality_slots: Semaphore::new(1),
            probing: Mutex::new(std::collections::HashSet::new()),
            recommendation_slots: Semaphore::new(4),
            login_budget: Mutex::new(HashMap::new()),
            refresh_lock: tokio::sync::Mutex::new(()),
            native_switch_lock: tokio::sync::Mutex::new(()),
            native_replays: tokio::sync::broadcast::channel(32).0,
        })))
    }
    pub async fn cache_get(&self, key: &str) -> Result<Option<serde_json::Value>> {
        let v: Option<String> =
            sqlx::query_scalar("SELECT value FROM cache WHERE key=? AND expires_at>?")
                .bind(key)
                .bind(now())
                .fetch_optional(&self.db)
                .await?;
        Ok(v.and_then(|s| serde_json::from_str(&s).ok()))
    }
    pub async fn cache_put(&self, key: &str, v: &serde_json::Value, ttl: i64) -> Result<()> {
        sqlx::query("INSERT INTO cache VALUES(?,?,?) ON CONFLICT(key) DO UPDATE SET value=excluded.value,expires_at=excluded.expires_at")
            .bind(key).bind(v.to_string()).bind(now()+ttl).execute(&self.db).await?;
        Ok(())
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, sqlx::FromRow)]
pub struct User {
    pub id: String,
    pub username: String,
    pub admin: bool,
    pub disabled: bool,
}
#[derive(Clone)]
pub struct Identity {
    pub user: User,
    pub auth_hash: String,
    pub client: String,
}
impl Identity {
    pub fn admin(&self) -> Result<()> {
        if self.user.admin {
            Ok(())
        } else {
            Err(Error::denied("仅管理员可执行此操作"))
        }
    }
}
