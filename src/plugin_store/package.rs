use super::UPLOAD_LIMIT;
use crate::{core::*, net, plugin, plugin_config};
use axum::{
    body::Bytes,
    http::{HeaderMap, Method},
};
use flate2::read::GzDecoder;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::HashSet,
    fs::{self, File, Permissions},
    io::{self, Read},
    os::unix::fs::PermissionsExt,
    path::{Component, Path},
    time::Duration,
};
use tempfile::TempDir;
use tv_plugin_proto::{MANIFEST_FILE, PROTOCOL_VERSION, PluginKind, PluginManifest, valid_id};

const INDEX: &str = "https://github.com/lengyuesky/tv-rust/releases/latest/download/index.json";
const EXPANDED_LIMIT: u64 = 256 * 1024 * 1024;

pub(super) struct Preview {
    pub owner: String,
    pub expires: i64,
    pub manifest: PluginManifest,
    installed: Option<PluginManifest>,
    stage: TempDir,
}

pub(super) fn index_url() -> String {
    std::env::var("TV_PLUGIN_INDEX")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| INDEX.to_owned())
}

pub(super) async fn index(app: &App) -> Result<Value> {
    let url = index_url();
    let index = match net::json(app, &url).await {
        Ok(data) => data,
        Err(_) if url == INDEX => {
            // 在首次发布附件前，保留随版本提供的目录及插件介绍。
            serde_json::from_str(include_str!("../../plugins/index.json")).expect("随包索引已校验")
        }
        Err(error) => return Err(error),
    };
    validate_index(&index)?;
    Ok(index)
}

fn validate_index(index: &Value) -> Result<()> {
    let bad = || Error::bad("插件索引格式无效");
    if index["index"] != 1 {
        return Err(bad());
    }
    let mut ids = HashSet::new();
    for entry in index["plugins"].as_array().ok_or_else(bad)? {
        let id = entry["id"].as_str().ok_or_else(bad)?;
        if !valid_id(id)
            || !ids.insert(id)
            || entry["name"].as_str().is_none_or(str::is_empty)
            || !matches!(entry["kind"].as_str(), Some("source" | "service"))
        {
            return Err(bad());
        }
        let mut versions = HashSet::new();
        for candidate in entry["versions"].as_array().ok_or_else(bad)? {
            let version = candidate["version"].as_str().ok_or_else(bad)?;
            let protocol = candidate["protocol"].as_u64().ok_or_else(bad)?;
            if semver::Version::parse(version).is_err()
                || protocol == 0
                || !versions.insert((version, protocol))
            {
                return Err(bad());
            }
            net::valid_url(candidate["url"].as_str().ok_or_else(bad)?)?;
            expected_digest(candidate)?;
        }
    }
    Ok(())
}

fn expected_digest(data: &Value) -> Result<(&str, u64)> {
    let bad = || Error::bad("索引需要插件包的 SHA-256 和文件大小");
    let sha = data["sha256"].as_str().ok_or_else(bad)?;
    let size = data["size"].as_u64().ok_or_else(bad)?;
    if sha.len() != 64
        || !sha.bytes().all(|b| b.is_ascii_hexdigit())
        || !(1..=UPLOAD_LIMIT as u64).contains(&size)
    {
        return Err(bad());
    }
    Ok((sha, size))
}

async fn download(app: &App, data: &Value) -> Result<Bytes> {
    let url = text(data, "url");
    let response = net::request(app, Method::GET, &url, &HeaderMap::new()).await?;
    if !response.status().is_success() {
        return Err(Error::bad("插件包下载失败"));
    }
    Ok(net::bytes(response, UPLOAD_LIMIT, false).await?.into())
}

pub(super) async fn preview(
    app: &App,
    who: &Identity,
    data: Value,
    upload: Option<Bytes>,
) -> Result<Value> {
    let bytes = match upload {
        Some(data) => data,
        None => tokio::time::timeout(Duration::from_secs(90), download(app, &data))
            .await
            .map_err(|_| Error::bad("插件包下载超时"))??,
    };
    let size = bytes.len();
    let root = app.data_dir.join("plugins/.staging");
    let (digest, manifest, stage) = tokio::task::spawn_blocking(move || {
        let digest = hash(&bytes);
        if ["size", "id", "version", "kind"]
            .iter()
            .any(|k| data.get(*k).is_some())
        {
            let (expected, length) = expected_digest(&data)?;
            if size as u64 != length || !digest.eq_ignore_ascii_case(expected) {
                return Err(Error::bad("插件包大小或 SHA-256 与索引不一致"));
            }
        } else if let Some(expected) = data.get("sha256")
            && !expected
                .as_str()
                .is_some_and(|sha| digest.eq_ignore_ascii_case(sha))
        {
            return Err(Error::bad("下载的插件包与填写的 SHA-256 不一致"));
        }
        fs::create_dir_all(&root)?;
        let stage = tempfile::Builder::new()
            .prefix("preview-")
            .tempdir_in(&root)?;
        let manifest = unpack(&bytes, stage.path())?;
        let actual = json!(manifest);
        for field in ["id", "version", "kind"] {
            if data
                .get(field)
                .is_some_and(|expected| *expected != actual[field])
            {
                return Err(Error::bad("插件包与索引的身份不匹配"));
            }
        }
        Ok((digest, manifest, stage))
    })
    .await
    .map_err(|_| Error::bad("解压插件包失败"))??;
    let _changes = app.plugin_store.changes.lock().await;
    let installed = app.plugins.manifest(&manifest.id).await;
    if installed
        .as_ref()
        .is_some_and(|old| old.kind != manifest.kind)
    {
        return Err(Error::bad("已有同名的其他类型插件"));
    }
    let mounts: Vec<_> = manifest
        .service
        .iter()
        .flat_map(|service| service.mounts.iter().map(|m| m.path()))
        .collect();
    for mount in &mounts {
        if app
            .plugins
            .service_mount(mount)
            .await
            .is_some_and(|owner| owner != manifest.id)
        {
            return Err(Error::bad(format!("服务挂载路径 {mount} 已被占用")));
        }
    }
    let token = random();
    let result = json!({"id":manifest.id,"name":manifest.name,"kind":manifest.kind,"version":manifest.version,
        "protocol": PROTOCOL_VERSION,"size":size,"sha256":digest,"mounts":mounts,"token":token,
        "installed_version":installed.as_ref().map(|m|&m.version)});
    let mut plans = app.plugin_store.previews.lock().await;
    plans.retain(|_, plan| plan.expires > now());
    if plans.len() >= 8
        && let Some(oldest) = plans
            .iter()
            .min_by_key(|(_, p)| p.expires)
            .map(|(key, _)| key.clone())
    {
        plans.remove(&oldest);
    }
    plans.insert(
        token,
        Preview {
            owner: who.auth_hash.clone(),
            expires: now() + 600,
            manifest,
            installed,
            stage,
        },
    );
    Ok(result)
}

fn unpack(bytes: &[u8], root: &Path) -> Result<PluginManifest> {
    let invalid = || Error::bad("插件包必须是有效的 tar.gz 文件");
    let mut archive =
        tar::Archive::new(GzDecoder::new(bytes).take(EXPANDED_LIMIT + 8 * 1024 * 1024));
    let mut size = 0u64;
    let mut files = HashSet::new();
    for (index, entry) in archive.entries().map_err(|_| invalid())?.enumerate() {
        let mut entry = entry.map_err(|_| invalid())?;
        size = size.saturating_add(entry.size());
        if size > EXPANDED_LIMIT || index >= 2048 {
            return Err(Error::bad("解压后最多 256 MiB、2048 个条目"));
        }
        let path = entry.path().map_err(|_| invalid())?.into_owned();
        if path.as_os_str().len() > 1024
            || path
                .components()
                .any(|c| !matches!(c, Component::Normal(_) | Component::CurDir))
            || path.to_str().is_none_or(|s| s.contains('\\'))
        {
            return Err(Error::bad("插件包路径无效"));
        }
        let target = root.join(&path);
        let kind = entry.header().entry_type();
        if kind.is_dir() {
            fs::create_dir_all(target)?;
            continue;
        }
        if !kind.is_file() || !files.insert(path) {
            return Err(Error::bad("插件包只接受无重复的普通文件和目录"));
        }
        fs::create_dir_all(target.parent().ok_or_else(invalid)?)?;
        let mut out = File::create_new(target)?;
        if io::copy(&mut entry, &mut out)? != entry.size() {
            return Err(invalid());
        }
    }
    // tar 可在首个结束块处停止。继续读取至 gzip 尾部以检查截断、CRC 和解压上限。
    let mut decoded = archive.into_inner();
    io::copy(&mut decoded, &mut io::sink()).map_err(|_| invalid())?;
    if decoded.limit() == 0 {
        return Err(invalid());
    }
    let manifest_path = root.join(MANIFEST_FILE);
    if !manifest_path.is_file() || fs::metadata(&manifest_path)?.len() > 256 * 1024 {
        return Err(Error::bad("包根目录需要不超过 256 KiB 的 plugin.json"));
    }
    let manifest: PluginManifest = serde_json::from_slice(&fs::read(manifest_path)?)
        .map_err(|_| Error::bad("插件清单格式无效"))?;
    manifest.validate().map_err(|e| Error::bad(e.to_string()))?;
    let entry = manifest
        .entry
        .get(&plugin::target())
        .ok_or_else(|| Error::bad("插件不支持当前系统或架构"))?;
    if !root.join(entry).is_file() {
        return Err(Error::bad("插件包缺少本机入口文件"));
    }
    // 同一数据卷可能在另一种架构上启动，给包中实际提供的所有入口设置执行权限。
    for path in manifest.entry.values() {
        let executable = root.join(path);
        if executable.is_file() {
            fs::set_permissions(executable, Permissions::from_mode(0o700))?;
        }
    }
    Ok(manifest)
}

pub(super) fn can_rollback(app: &App, id: &str) -> bool {
    app.data_dir
        .join("plugins/.backup")
        .join(id)
        .join(MANIFEST_FILE)
        .is_file()
}

pub(super) async fn install(app: &App, plan: Preview) -> Result<()> {
    let manifest = &plan.manifest;
    if app.plugins.manifest(&manifest.id).await != plan.installed {
        return Err(Error::bad("已安装版本发生变化，请重新预检"));
    }
    // 先安装缺少必填配置的新插件，管理员保存设置后再启用。
    if plan.installed.is_none() && plugin_config::fields(&manifest.settings, &json!({})).is_err() {
        sqlx::query("INSERT OR IGNORE INTO plugins(id,enabled) VALUES(?,0)")
            .bind(&manifest.id)
            .execute(&app.db)
            .await?;
    }
    swap(app, manifest, Some(plan.stage.path()), false).await
}

pub(super) async fn remove(app: &App, id: &str, rollback: bool) -> Result<()> {
    let manifest = app.plugins.manifest(id).await.ok_or_else(Error::missing)?;
    if !app
        .plugins
        .statuses()
        .await
        .iter()
        .any(|s| s.id == id && s.origin == "local")
    {
        return Err(Error::bad(
            "出厂插件可停用，只有自行安装的插件可以卸载或回滚",
        ));
    }
    let backup = app.data_dir.join("plugins/.backup").join(id);
    if rollback && !can_rollback(app, id) {
        return Err(Error::bad("没有可回滚版本"));
    }
    swap(
        app,
        &manifest,
        rollback.then_some(backup.as_path()),
        rollback,
    )
    .await
}

#[derive(Serialize, Deserialize)]
struct Change {
    id: String,
    kind: PluginKind,
    previous: bool,
    rollback: bool,
    uninstall: bool,
}

pub(crate) fn recover_on_startup(data: &Path) -> Result<()> {
    recover(data)?;
    let staging = data.join("plugins/.staging");
    if staging.is_dir() {
        for item in fs::read_dir(staging)? {
            let item = item?;
            if item.file_name().as_encoded_bytes().starts_with(b"preview-")
                && item.file_type()?.is_dir()
            {
                fs::remove_dir_all(item.path())?;
            }
        }
    }
    Ok(())
}

/// 重启时根据切换记录恢复旧目录。新进程握手完成后才写入完成标记。
fn recover(data: &Path) -> Result<()> {
    let root = data.join("plugins");
    let change = root.join(".change");
    let record = change.join("plan.json");
    if !record.try_exists()? {
        // 进程可能在删除已完成的记录后、清理目录前退出。
        if change.join("done").try_exists()? {
            fs::remove_file(change.join("done"))?;
        }
        return Ok(());
    }
    let plan: Change = serde_json::from_slice(&fs::read(&record)?)
        .map_err(|_| Error::bad("无法读取插件目录切换记录"))?;
    if !valid_id(&plan.id) {
        return Err(Error::bad("插件目录切换记录无效"));
    }
    let current = root.join(plan.kind.directory()).join(&plan.id);
    let old = change.join("old");
    let backup = root.join(".backup").join(&plan.id);
    if change.join("done").is_file() {
        if old.is_dir() && !plan.uninstall {
            if backup.is_dir() {
                fs::remove_dir_all(&backup)?;
            }
            fs::rename(&old, &backup)?;
        } else if plan.uninstall && backup.is_dir() {
            fs::remove_dir_all(&backup)?;
        }
    } else if old.is_dir() || !plan.previous {
        if current.is_dir() {
            if plan.rollback {
                fs::rename(&current, backup)?;
            } else {
                fs::remove_dir_all(&current)?;
            }
        }
        if old.is_dir() {
            fs::rename(old, current)?;
        }
    }
    fs::remove_file(record)?;
    fs::remove_dir_all(change)?;
    Ok(())
}

async fn swap(
    app: &App,
    manifest: &PluginManifest,
    new: Option<&Path>,
    rollback: bool,
) -> Result<()> {
    let update = app
        .plugins
        .begin_update()
        .await
        .map_err(|e| Error::bad(e.to_string()))?;
    let root = app.data_dir.join("plugins");
    let current = root.join(manifest.kind.directory()).join(&manifest.id);
    let change = root.join(".change");
    fs::create_dir_all(root.join(".backup"))?;
    fs::create_dir_all(current.parent().unwrap())?;
    if change.exists() {
        recover(&app.data_dir)?;
    }
    fs::create_dir_all(&change)?;
    let plan = Change {
        id: manifest.id.clone(),
        kind: manifest.kind,
        previous: current.try_exists()?,
        rollback,
        uninstall: new.is_none(),
    };
    let mut file = tempfile::NamedTempFile::new_in(&root)?;
    serde_json::to_writer(&mut file, &plan).map_err(|_| Error::bad("记录插件切换失败"))?;
    file.as_file().sync_all()?;
    file.persist(change.join("plan.json"))
        .map_err(|e| e.error)?;
    let mut switched = false;
    let result = async {
        if plan.previous {
            fs::rename(&current, change.join("old"))?;
        }
        if let Some(new) = new {
            fs::rename(new, &current)?;
        }
        update
            .reload(&manifest.id)
            .await
            .map_err(|e| Error::bad(format!("插件切换失败，已恢复原版本。{e}")))?;
        switched = true;
        File::create_new(change.join("done"))?;
        Ok(())
    }
    .await;
    recover(&app.data_dir)?;
    if switched && result.is_err() {
        update
            .reload(&manifest.id)
            .await
            .map_err(|_| Error::unavailable("插件目录已恢复，请重启宿主以重新装载"))?;
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interrupted_swap_restores_the_correct_pair_of_versions() -> anyhow::Result<()> {
        for (rollback, done) in [(false, false), (false, true), (true, false), (true, true)] {
            let dir = tempfile::tempdir()?;
            let root = dir.path().join("plugins");
            let current = root.join("sources/example");
            let backup = root.join(".backup/example");
            let change = root.join(".change");
            fs::create_dir_all(&current)?;
            fs::create_dir_all(change.join("old"))?;
            fs::create_dir_all(root.join(".backup"))?;
            fs::create_dir_all(root.join(".staging/preview-unused"))?;
            fs::write(current.join("version"), "new")?;
            fs::write(change.join("old/version"), "old")?;
            if !rollback {
                fs::create_dir_all(&backup)?;
                fs::write(backup.join("version"), "older")?;
            }
            let plan = Change {
                id: "example".into(),
                kind: PluginKind::Source,
                previous: true,
                rollback,
                uninstall: false,
            };
            fs::write(change.join("plan.json"), serde_json::to_vec(&plan)?)?;
            if done {
                File::create(change.join("done"))?;
            }
            recover_on_startup(dir.path())?;
            recover_on_startup(dir.path())?;
            assert!(!change.exists() && !root.join(".staging/preview-unused").exists());
            assert_eq!(
                fs::read_to_string(current.join("version"))?,
                if done { "new" } else { "old" }
            );
            let expected = if done {
                "old"
            } else if rollback {
                "new"
            } else {
                "older"
            };
            assert_eq!(fs::read_to_string(backup.join("version"))?, expected);
        }
        Ok(())
    }
}
