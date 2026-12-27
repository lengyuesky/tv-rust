//! 进程外插件注册表。替换时先让新进程握手，成功后再切换可见端点。

mod discovery;
mod process;
mod supervisor;

use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

use anyhow::{Context, Result, ensure};
use futures_util::future::join_all;
use serde::Serialize;
use sqlx::SqlitePool;
use tempfile::TempDir;
use tokio::{
    sync::{Mutex, MutexGuard, RwLock, RwLockReadGuard},
    time::Instant,
};
use tv_plugin_proto::{ConfigureRequest, NetworkConfig, PluginKind, PluginManifest, PluginStatus};

use crate::plugin_config;
use discovery::{Directory, Package};
use process::Process;

pub use discovery::target;
pub use process::Endpoint;

#[derive(Clone)]
pub struct PluginManager(Arc<Inner>);

struct Inner {
    data_dir: PathBuf,
    _runtime: TempDir,
    host: PathBuf,
    roots: Vec<Directory>,
    db: SqlitePool,
    allow_private: bool,
    // 生命周期的写操作串行。握手、健康请求和等待退出时均释放注册表锁。
    lifecycle: Mutex<bool>,
    plugins: RwLock<BTreeMap<String, Entry>>,
    generation: AtomicU64,
}

struct Entry {
    package: Package,
    enabled: bool,
    fault: String,
    process: Option<Process>,
    crashes: VecDeque<Instant>,
    retry_at: Option<Instant>,
    health_failures: u8,
}

#[derive(Serialize)]
pub struct PluginInfo {
    pub id: String,
    pub name: String,
    pub kind: PluginKind,
    pub version: String,
    pub enabled: bool,
    pub status: PluginStatus,
    pub message: String,
    pub uptime_ms: u64,
    pub generation: u64,
    pub mounts: Vec<String>,
    pub subscription_hint: Option<String>,
    pub connection_hint: Option<String>,
    pub origin: &'static str,
}

impl Entry {
    fn info(&self) -> PluginInfo {
        let manifest = &self.package.manifest;
        let status = if !self.enabled {
            PluginStatus::Stopped
        } else if self.process.is_some() {
            PluginStatus::Ready
        } else if self.retry_at.is_some() {
            PluginStatus::Starting
        } else {
            PluginStatus::Faulted
        };
        PluginInfo {
            id: manifest.id.clone(),
            name: manifest.name.clone(),
            kind: manifest.kind,
            version: manifest.version.clone(),
            enabled: self.enabled,
            status,
            message: self.fault.clone(),
            uptime_ms: self
                .process
                .as_ref()
                .map_or(0, |p| p.started.elapsed().as_millis() as u64),
            generation: self.process.as_ref().map_or(0, |p| p.endpoint.generation),
            mounts: self.package.mounts().map(str::to_owned).collect(),
            subscription_hint: manifest
                .source
                .as_ref()
                .and_then(|s| s.subscription_hint.clone()),
            connection_hint: manifest
                .service
                .as_ref()
                .and_then(|s| s.connection_hint.clone()),
            origin: self.package.origin,
        }
    }
}

enum Change {
    Startup,
    Reload,
    Enable(bool),
    Restart,
    Configure(String),
}

/// 目录替换和注册表更新期间，监控任务不能从中间目录拉起进程。
pub(crate) struct PackageUpdate<'a> {
    inner: &'a Inner,
    _guard: MutexGuard<'a, bool>,
}

impl PackageUpdate<'_> {
    pub async fn reload(&self, id: &str) -> Result<()> {
        self.inner.apply(id, Change::Reload).await
    }
}

impl PluginManager {
    pub fn new(data_dir: impl AsRef<Path>, allow_private: bool, db: SqlitePool) -> Result<Self> {
        let data_dir = std::path::absolute(data_dir)?;
        let roots = Directory::roots(&data_dir)?;
        // 使用短路径，避免数据卷挂载路径超过 macOS/Linux 的 Unix 套接字限制。
        let runtime = tempfile::Builder::new().prefix("tv-").tempdir_in("/tmp")?;
        std::fs::set_permissions(runtime.path(), std::fs::Permissions::from_mode(0o700))?;
        Ok(Self(Arc::new(Inner {
            data_dir,
            host: runtime.path().join("host.sock"),
            _runtime: runtime,
            roots,
            db,
            allow_private,
            lifecycle: Mutex::new(false),
            plugins: RwLock::new(BTreeMap::new()),
            // 搜索缓存跨宿主重启持久化，新一次启动也要区分插件代次。
            generation: AtomicU64::new(1 + u64::from(rand::random::<u32>())),
        })))
    }

    pub fn host_socket(&self) -> &Path {
        &self.0.host
    }

    pub async fn endpoint(&self, id: &str) -> Option<Endpoint> {
        let registry = self.0.plugins.read().await;
        Some(registry.get(id)?.process.as_ref()?.endpoint.clone())
    }

    /// 只在提交订阅事务时短暂固定进程代次，解析期间仍允许停用或重启插件。
    pub(crate) async fn guard_endpoint(
        &self,
        endpoint: &Endpoint,
    ) -> Option<RwLockReadGuard<'_, Endpoint>> {
        RwLockReadGuard::try_map(self.0.plugins.read().await, |registry| {
            let current = &registry.get(&endpoint.id)?.process.as_ref()?.endpoint;
            (current.generation == endpoint.generation).then_some(current)
        })
        .ok()
    }

    pub async fn endpoint_for_token(&self, token: &str) -> Option<Endpoint> {
        self.0
            .plugins
            .read()
            .await
            .values()
            .filter_map(|entry| entry.process.as_ref())
            .find(|process| process.endpoint.matches(token))
            .map(|process| process.endpoint.clone())
    }

    pub async fn service_mount(&self, path: &str) -> Option<String> {
        let segment = path.strip_prefix('/')?.split('/').next()?;
        self.0
            .plugins
            .read()
            .await
            .iter()
            .find(|(_, entry)| {
                entry
                    .package
                    .mounts()
                    .any(|mount| mount.strip_prefix('/') == Some(segment))
            })
            .map(|(id, _)| id.clone())
    }

    pub async fn statuses(&self) -> Vec<PluginInfo> {
        self.0
            .plugins
            .read()
            .await
            .values()
            .map(Entry::info)
            .collect()
    }

    pub async fn manifest(&self, id: &str) -> Option<PluginManifest> {
        Some(
            self.0
                .plugins
                .read()
                .await
                .get(id)?
                .package
                .manifest
                .clone(),
        )
    }

    pub async fn start(&self) -> Result<()> {
        let mut running = self.0.lifecycle.lock().await;
        if *running {
            return Ok(());
        }
        let mut ids = BTreeSet::new();
        for root in &self.0.roots {
            root.discover(&mut ids)?;
        }
        for id in ids {
            if let Err(error) = self.0.apply(&id, Change::Startup).await {
                tracing::warn!(plugin = %id, %error, "无法装载插件");
            }
        }
        *running = true;
        tokio::spawn(supervisor::monitor(Arc::downgrade(&self.0)));
        Ok(())
    }

    pub async fn shutdown(&self) {
        let mut running = self.0.lifecycle.lock().await;
        *running = false;
        let plugins = std::mem::take(&mut *self.0.plugins.write().await);
        join_all(
            plugins
                .into_values()
                .filter_map(|entry| entry.process.map(Process::stop)),
        )
        .await;
    }

    pub async fn set_enabled(&self, id: &str, enabled: bool) -> Result<()> {
        self.change(id, Change::Enable(enabled)).await
    }

    pub async fn restart(&self, id: &str) -> Result<()> {
        self.change(id, Change::Restart).await
    }

    pub(crate) async fn begin_update(&self) -> Result<PackageUpdate<'_>> {
        let guard = self.0.lifecycle.lock().await;
        ensure!(*guard, "插件管理器未运行");
        Ok(PackageUpdate {
            inner: &self.0,
            _guard: guard,
        })
    }

    pub(crate) async fn configure(&self, id: &str, encoded: String) -> Result<()> {
        self.change(id, Change::Configure(encoded)).await
    }

    async fn change(&self, id: &str, change: Change) -> Result<()> {
        let manager = self.0.clone();
        let id = id.to_owned();
        // 请求中断时仍完成数据库写入与进程切换。
        tokio::spawn(async move {
            let running = manager.lifecycle.lock().await;
            ensure!(*running, "插件管理器未运行");
            manager.apply(&id, change).await
        })
        .await?
    }
}

impl Inner {
    fn resolve(&self, id: &str) -> Result<Option<Package>> {
        for root in &self.roots {
            if let Some(package) = root.resolve(id)? {
                return Ok(Some(package));
            }
        }
        Ok(None)
    }

    async fn launch(&self, package: &Package, saved: &str) -> Result<Process> {
        let manifest = &package.manifest;
        let input =
            plugin_config::check_manifest(&self.db, &self.data_dir, manifest, saved).await?;
        let configuration = ConfigureRequest {
            settings: plugin_config::fields(&manifest.settings, &input)?,
            network: NetworkConfig {
                allow_private: self.allow_private,
                max_concurrent: crate::gateway::NETWORK_CONCURRENCY,
                timeout_ms: crate::net::JSON_TIMEOUT.as_millis() as u64,
                max_body_bytes: crate::net::JSON_LIMIT,
            },
        };
        let generation = self.generation.fetch_add(1, Ordering::Relaxed);
        Process::start(package, &self.host, generation, &configuration).await
    }

    async fn apply(&self, id: &str, change: Change) -> Result<()> {
        let existing = self
            .plugins
            .read()
            .await
            .get(id)
            .map(|entry| entry.package.clone());
        let package = if matches!(change, Change::Startup | Change::Reload) {
            let Some(package) = self.resolve(id)? else {
                return self.replace(id, None).await;
            };
            if let Some(previous) = existing {
                ensure!(
                    previous.manifest.kind == package.manifest.kind,
                    "不能修改插件类型"
                );
            }
            let registry = self.plugins.read().await;
            for mount in package.mounts() {
                ensure!(
                    !registry.iter().any(|(other, entry)| {
                        other != id && entry.package.mounts().any(|m| m == mount)
                    }),
                    "服务挂载路径 {mount} 已被其他插件使用"
                );
            }
            package
        } else {
            existing.context("插件不存在")?
        };
        if matches!(change, Change::Reload) {
            package.executable()?;
        }
        if package
            .manifest
            .source
            .as_ref()
            .is_some_and(|s| s.instances == "single")
        {
            let count: i64 =
                sqlx::query_scalar("SELECT count(*) FROM sources WHERE plugin_id=? AND present=1")
                    .bind(id)
                    .fetch_one(&self.db)
                    .await?;
            ensure!(count <= 1, "现有来源数量超过插件的单实例限制");
        }
        sqlx::query("INSERT OR IGNORE INTO plugins(id) VALUES(?)")
            .bind(id)
            .execute(&self.db)
            .await?;
        let (mut enabled, mut fault, saved): (bool, String, String) =
            sqlx::query_as("SELECT enabled,fault,settings FROM plugins WHERE id=?")
                .bind(id)
                .fetch_one(&self.db)
                .await?;
        if let Change::Enable(value) = change {
            enabled = value;
        }
        if matches!(change, Change::Restart) {
            ensure!(enabled, "请先启用插件");
        }
        if !matches!(change, Change::Startup) {
            fault.clear();
        }
        let settings = match &change {
            Change::Configure(values) => values,
            _ => &saved,
        };
        let mut process = None;
        if enabled && fault.is_empty() {
            match self.launch(&package, settings).await {
                Ok(child) => process = Some(child),
                Err(error) if matches!(change, Change::Startup) => {
                    tracing::warn!(plugin=%id, %error, "插件启动失败");
                    fault = error.to_string();
                }
                Err(error) => return Err(error),
            }
        } else if matches!(change, Change::Reload) {
            // 停用中的插件可升级和回滚，也要在切换目录前检查配置兼容性。
            plugin_config::check_manifest(&self.db, &self.data_dir, &package.manifest, settings)
                .await?;
        }
        if !matches!(change, Change::Startup) {
            sqlx::query("UPDATE plugins SET enabled=?,fault='',settings=? WHERE id=?")
                .bind(enabled)
                .bind(settings)
                .bind(id)
                .execute(&self.db)
                .await?;
        }
        let entry = Entry {
            package,
            enabled,
            fault,
            process,
            retry_at: None,
            crashes: VecDeque::new(),
            health_failures: 0,
        };
        self.replace(id, Some(entry)).await
    }

    async fn replace(&self, id: &str, entry: Option<Entry>) -> Result<()> {
        let old = match entry {
            Some(entry) => self.plugins.write().await.insert(id.to_owned(), entry),
            None => self.plugins.write().await.remove(id),
        };
        if let Some(process) = old.and_then(|entry| entry.process) {
            process.stop().await;
        }
        Ok(())
    }
}
