//! 网页和命令行共用一致性快照。归档中的密钥必须能解开这份快照里的私密配置。
use crate::{core::*, plugin_config};
use flate2::{Compression, write::GzEncoder};
use sqlx::{Connection, SqliteConnection, sqlite::SqliteConnectOptions};
use std::{fs, path::Path};
use tempfile::NamedTempFile;

pub async fn create(app: &App, directory: &Path, bundle: bool) -> Result<NamedTempFile> {
    let snapshot = NamedTempFile::new_in(directory)?;
    sqlx::query("VACUUM INTO ?")
        .bind(
            snapshot
                .path()
                .to_str()
                .ok_or_else(|| Error::bad("备份路径格式无效"))?,
        )
        .execute(&app.db)
        .await?;
    if !bundle {
        return Ok(snapshot);
    }
    let mut db = SqliteConnection::connect_with(
        &SqliteConnectOptions::new()
            .filename(snapshot.path())
            .read_only(true),
    )
    .await?;
    let encrypted: Vec<(String, String)> = sqlx::query_as(plugin_config::ENCRYPTED)
        .fetch_all(&mut db)
        .await?;
    db.close().await?;

    let mut archive = NamedTempFile::new_in(directory)?;
    let dir = app.data_dir.clone();
    tokio::task::spawn_blocking(move || {
        let mut tar = tar::Builder::new(GzEncoder::new(archive.as_file_mut(), Compression::fast()));
        tar.append_path_with_name(snapshot.path(), "tv.sqlite")?;
        if !encrypted.is_empty() {
            let key = fs::read(dir.join("plugin.key"))
                .map_err(|_| Error::bad("请先恢复与数据库配套的 plugin.key"))?;
            for (id, saved) in encrypted {
                plugin_config::decrypt(&key, &id, &saved)
                    .map_err(|_| Error::bad("备份密钥与插件配置不匹配，请检查 plugin.key"))?;
            }
            let mut header = tar::Header::new_gnu();
            header.set_size(key.len() as u64);
            header.set_mode(0o600);
            tar.append_data(&mut header, "plugin.key", key.as_slice())?;
        }
        tar.into_inner()?.finish()?.sync_all()?;
        Ok(archive)
    })
    .await
    .map_err(|_| Error::unavailable("创建备份归档失败"))?
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::read::GzDecoder;
    use serde_json::json;
    use std::os::unix::fs::PermissionsExt;
    use tv_plugin_proto::SettingField;

    #[tokio::test]
    async fn archives_restore_private_settings_and_reject_a_missing_or_unrelated_key()
    -> anyhow::Result<()> {
        let data = tempfile::tempdir()?;
        let app = App::open(data.path().into(), false, String::new()).await?;
        let spec: Vec<SettingField> = serde_json::from_value(json!([
            {"type":"secret","key":"token","label":"授权"}
        ]))?;
        let settings = json!({"token":"private-fixture"});
        let saved = plugin_config::encode(&app, "demo", &spec, &settings).await?;
        sqlx::query("INSERT INTO plugins(id,settings) VALUES('demo',?)")
            .bind(&saved)
            .execute(&app.db)
            .await?;
        let archive = create(&app, data.path(), true).await?;
        let restored = tempfile::tempdir()?;
        tar::Archive::new(GzDecoder::new(archive.reopen()?)).unpack(restored.path())?;
        let key = restored.path().join("plugin.key");
        assert_eq!(fs::metadata(key)?.permissions().mode() & 0o777, 0o600);
        let copy = App::open(restored.path().into(), false, String::new()).await?;
        let original: String = sqlx::query_scalar("SELECT settings FROM plugins WHERE id='demo'")
            .fetch_one(&copy.db)
            .await?;
        assert_eq!(
            plugin_config::decode(restored.path(), "demo", &original, &spec)?,
            settings
        );
        let path = data.path().join("plugin.key");
        fs::remove_file(&path)?;
        assert!(create(&app, data.path(), true).await.is_err());
        assert!(
            plugin_config::encode(&app, "other", &spec, &settings)
                .await
                .is_err()
        );
        assert!(!path.exists());
        fs::write(path, [0; 32])?;
        assert!(create(&app, data.path(), true).await.is_err());
        assert!(create(&app, data.path(), false).await.is_ok());
        Ok(())
    }
}
