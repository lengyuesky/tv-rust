use std::{sync::Weak, time::Duration};

use anyhow::Result;
use futures_util::future::join_all;
use tokio::time::{Instant, sleep};

use super::{Entry, Inner};

const HEARTBEAT: Duration = Duration::from_secs(15);
const CRASH_WINDOW: Duration = Duration::from_secs(600);
const BACKOFF_SECONDS: [u64; 4] = [1, 5, 30, 120];

// 休眠和健康检查期间只持有弱引用，App 释放时立即关闭子进程与套接字。
pub(super) async fn monitor(weak: Weak<Inner>) {
    let mut next_health = Instant::now() + HEARTBEAT;
    loop {
        sleep(Duration::from_secs(1)).await;
        let Some(manager) = weak.upgrade() else {
            return;
        };
        let running = manager.lifecycle.lock().await;
        if !*running {
            return;
        }
        let now = Instant::now();
        let mut exited = vec![];
        let mut ready = vec![];
        let mut retries = vec![];
        let mut registry = manager.plugins.write().await;
        for (id, entry) in registry.iter_mut() {
            if let Some(process) = &mut entry.process {
                if process.exited() {
                    exited.push(id.clone());
                } else if now >= next_health {
                    ready.push(process.endpoint.clone());
                }
            } else if entry.retry_at.is_some_and(|time| time <= now) {
                retries.push((id.clone(), entry.package.clone()));
            }
        }
        drop(registry);
        if now >= next_health {
            next_health = now + HEARTBEAT;
        }
        for id in exited {
            manager.crashed(&id, "插件进程已退出").await;
        }
        for (id, package) in retries {
            match manager.relaunch(&package).await {
                Ok(process) => {
                    if let Some(entry) = manager.plugins.write().await.get_mut(&id) {
                        entry.process = Some(process);
                        entry.fault.clear();
                        entry.retry_at = None;
                        entry.health_failures = 0;
                    }
                }
                Err(error) => manager.crashed(&id, &error.to_string()).await,
            }
        }
        drop(running);
        drop(manager);
        let checks = join_all(ready.into_iter().map(|endpoint| async move {
            let health = endpoint.healthy().await;
            (endpoint, health)
        }))
        .await;
        for (endpoint, result) in checks {
            let Some(manager) = weak.upgrade() else {
                return;
            };
            let _guard = manager.lifecycle.lock().await;
            let mut registry = manager.plugins.write().await;
            let Some(entry) = registry.get_mut(&endpoint.id) else {
                continue;
            };
            // 在途健康检查不影响另一轮手工重启所产生的新进程。
            if entry
                .process
                .as_ref()
                .is_some_and(|p| p.endpoint.generation == endpoint.generation)
                && entry.health_check(result)
            {
                drop(registry);
                manager
                    .crashed(&endpoint.id, "插件连续三次健康检查失败")
                    .await;
            }
        }
    }
}

impl Entry {
    fn health_check(&mut self, result: Result<()>) -> bool {
        if result.is_ok() {
            self.health_failures = 0;
        } else {
            self.health_failures += 1;
        }
        self.health_failures >= 3
    }

    fn schedule_retry(&mut self, reason: &str, now: Instant) {
        self.crashes
            .retain(|instant| now.duration_since(*instant) < CRASH_WINDOW);
        self.retry_at = BACKOFF_SECONDS
            .get(self.crashes.len())
            .map(|&seconds| now + Duration::from_secs(seconds));
        self.crashes.push_back(now);
        self.fault = if self.retry_at.is_some() {
            format!("{reason}，准备重启")
        } else {
            format!("{reason}，10 分钟内已故障 5 次，请手工重启")
        };
    }
}

impl Inner {
    async fn relaunch(&self, package: &super::Package) -> Result<super::Process> {
        let settings: String = sqlx::query_scalar("SELECT settings FROM plugins WHERE id=?")
            .bind(&package.manifest.id)
            .fetch_one(&self.db)
            .await?;
        self.launch(package, &settings).await
    }

    async fn crashed(&self, id: &str, reason: &str) {
        let mut registry = self.plugins.write().await;
        let Some(entry) = registry.get_mut(id) else {
            return;
        };
        entry.schedule_retry(reason, Instant::now());
        let process = entry.process.take();
        let persist = entry.retry_at.is_none();
        let fault = entry.fault.clone();
        drop(registry);
        tracing::warn!(plugin=%id, %fault, "插件进程不可用");
        if persist
            && let Err(error) = sqlx::query("UPDATE plugins SET fault=? WHERE id=?")
                .bind(fault)
                .bind(id)
                .execute(&self.db)
                .await
        {
            tracing::error!(plugin=%id, %error, "保存插件故障状态失败");
        }
        if let Some(process) = process {
            process.stop().await;
        }
    }
}
