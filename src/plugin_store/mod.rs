//! 插件管理只由网页管理员发起。运行中的媒体会话和订阅资料独立于插件安装目录。
mod package;

use super::{core::*, plugin_config};
use axum::{body::Bytes, http::Method};
use package::Preview;
use serde_json::{Value, json};
use std::collections::HashMap;
use tokio::sync::Mutex;
use tv_plugin_proto::PluginKind;

#[derive(Default)]
pub(crate) struct Store {
    changes: Mutex<()>,
    previews: Mutex<HashMap<String, Preview>>,
}

pub(crate) use package::recover_on_startup;
pub(crate) const UPLOAD_LIMIT: usize = 128 * 1024 * 1024;

impl Store {
    pub async fn clear_expired(&self) {
        self.previews
            .lock()
            .await
            .retain(|_, plan| plan.expires > now());
    }
}

pub(crate) async fn request(
    app: &App,
    who: &Identity,
    method: Method,
    path: &str,
    body: Value,
    upload: Option<Bytes>,
) -> Result<Value> {
    who.admin()?;
    let parts = path
        .trim_start_matches("/api/")
        .split('/')
        .collect::<Vec<_>>();
    let store = &app.plugin_store;
    match (method.as_str(), parts.as_slice()) {
        ("GET", ["plugins"]) => return list(app).await,
        ("GET", ["plugins", "index"]) => return package::index(app).await,
        ("GET", ["plugins", "updates"]) => return package::updates(app).await,
        ("POST", ["plugins", "preview"]) => return package::preview(app, who, body, upload).await,
        _ => {}
    }
    let (id, action) = match (method.as_str(), parts.as_slice()) {
        ("POST", ["plugins", "install"]) => {
            let token = text(&body, "token");
            let previews = store.previews.lock().await;
            let plan = previews
                .get(&token)
                .filter(|p| p.owner == who.auth_hash && p.expires > now())
                .ok_or_else(|| Error::bad("预检结果已失效，请重新选择插件包"))?;
            (plan.manifest.id.clone(), "install".to_owned())
        }
        (
            "POST",
            [
                "plugins",
                id,
                action @ ("enable" | "disable" | "restart" | "rollback"),
            ],
        ) => ((*id).to_owned(), (*action).to_owned()),
        ("PATCH", ["plugins", id, "settings"]) => ((*id).to_owned(), "settings".into()),
        ("DELETE", ["plugins", id]) => ((*id).to_owned(), "uninstall".into()),
        _ => return Err(Error::missing()),
    };
    if !tv_plugin_proto::valid_id(&id) {
        return Err(Error::bad("无效的插件标识"));
    }
    let app = app.clone();
    let who = who.clone();
    // 即使浏览器中断也要完成原子切换或恢复旧目录。
    tokio::spawn(async move {
        let _guard = app.plugin_store.changes.lock().await;
        let package_change = matches!(action.as_str(), "install" | "uninstall" | "rollback");
        let _subscriptions = if package_change {
            Some(app.refresh_lock.lock().await)
        } else {
            None
        };
        crate::auth::identity_for_hash(&app, &who.auth_hash)
            .await?
            .admin()?;
        match action.as_str() {
            "install" => {
                let plan = app
                    .plugin_store
                    .previews
                    .lock()
                    .await
                    .remove(&text(&body, "token"))
                    .filter(|p| p.expires > now() && p.owner == who.auth_hash)
                    .ok_or_else(|| Error::bad("请重新预检插件包"))?;
                package::install(&app, plan).await?;
            }
            "uninstall" | "rollback" => package::remove(&app, &id, action == "rollback").await?,
            "settings" => save_settings(&app, &id, &body["settings"]).await?,
            "restart" => app
                .plugins
                .restart(&id)
                .await
                .map_err(|error| Error::bad(error.to_string()))?,
            _ => app
                .plugins
                .set_enabled(&id, action == "enable")
                .await
                .map_err(|error| Error::bad(error.to_string()))?,
        }
        if package_change {
            app.plugin_store
                .previews
                .lock()
                .await
                .retain(|_, p| p.manifest.id != id);
        }
        if package_change || action == "settings" {
            invalidate_media(&app, &id).await?;
        }
        sqlx::query("DELETE FROM cache WHERE key LIKE 'search:%'")
            .execute(&app.db)
            .await?;
        app.access_changes
            .send_modify(|revision| *revision = revision.wrapping_add(1));
        Ok(json!({"ok":true}))
    })
    .await
    .map_err(|_| Error::unavailable("插件管理任务中断"))?
}

async fn invalidate_media(app: &App, id: &str) -> Result<()> {
    if app
        .plugins
        .manifest(id)
        .await
        .is_some_and(|m| m.kind == PluginKind::Service)
    {
        return Ok(());
    }
    let mut tx = app.db.begin_with("BEGIN IMMEDIATE").await?;
    sqlx::query("UPDATE films SET detailed_at=0 WHERE source_id IN (SELECT id FROM sources WHERE plugin_id=?)")
        .bind(id).execute(&mut *tx).await?;
    sqlx::query(
        "UPDATE episodes SET url='',url_expires_at=NULL,probe='{}',probed_at=0 \
         WHERE url_expires_at IS NOT NULL AND film_id IN ( \
            SELECT f.id FROM films f JOIN sources s ON s.id=f.source_id WHERE s.plugin_id=?)",
    )
    .bind(id)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

async fn list(app: &App) -> Result<Value> {
    let _guard = app.plugin_store.changes.lock().await;
    let mut items = vec![];
    for info in app.plugins.statuses().await {
        let id = &info.id;
        let manifest = app.plugins.manifest(id).await.ok_or_else(Error::missing)?;
        let saved: String = sqlx::query_scalar("SELECT settings FROM plugins WHERE id=?")
            .bind(id)
            .fetch_one(&app.db)
            .await?;
        let settings = plugin_config::decode(&app.data_dir, id, &saved, &manifest.settings)
            .unwrap_or_else(|_| json!({}));
        let count: i64 =
            sqlx::query_scalar("SELECT count(*) FROM sources WHERE present=1 AND plugin_id=?")
                .bind(id)
                .fetch_one(&app.db)
                .await?;
        let mut item = json!(info);
        item["settings"] = plugin_config::masked(&manifest.settings, &settings);
        item["fields"] = json!(manifest.settings);
        item["instances"] = json!(count);
        item["rollback"] = json!(info.origin == "local" && package::can_rollback(app, id));
        if let Some(source) = manifest.source {
            item["instance_fields"] = json!(source.fields);
        }
        items.push(item);
    }
    Ok(json!({"plugins":items, "index_url": package::index_url()}))
}

async fn save_settings(app: &App, id: &str, patch: &Value) -> Result<()> {
    let manifest = app.plugins.manifest(id).await.ok_or_else(Error::missing)?;
    let saved: String = sqlx::query_scalar("SELECT settings FROM plugins WHERE id=?")
        .bind(id)
        .fetch_one(&app.db)
        .await?;
    let mut input =
        plugin_config::decode_for_update(&app.data_dir, id, &saved, &manifest.settings, patch)
            .map_err(|e| Error::bad(e.to_string()))?;
    for (key, value) in patch
        .as_object()
        .ok_or_else(|| Error::bad("缺少插件设置"))?
    {
        if !manifest.settings.iter().any(|field| field.key == *key) {
            return Err(Error::bad("配置包含插件未声明的字段"));
        }
        input[key] = value.clone();
    }
    let values =
        plugin_config::fields(&manifest.settings, &input).map_err(|e| Error::bad(e.to_string()))?;
    let encoded = plugin_config::encode(app, id, &manifest.settings, &values)
        .await
        .map_err(|e| Error::bad(e.to_string()))?;
    app.plugins
        .configure(id, encoded)
        .await
        .map_err(|error| Error::bad(format!("新配置未生效，已保留原设置。{error}")))
}
