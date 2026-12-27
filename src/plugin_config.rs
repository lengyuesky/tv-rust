//! 清单声明的配置由宿主校验。含私密字段的配置加密存储并绑定到插件或实例。
use aes_gcm::{
    Aes256Gcm, KeyInit, Nonce,
    aead::{Aead, Payload},
};
use anyhow::{Context, Result, bail, ensure};
use futures_util::TryStreamExt;
use serde_json::{Value, json};
use sqlx::SqlitePool;
use std::{collections::HashSet, fs, io::Write, path::Path};
use tv_plugin_proto::{PluginManifest, SettingField};

pub fn fields(spec: &[SettingField], input: &Value) -> Result<Value> {
    let input = input.as_object().context("配置需要 JSON 对象")?;
    let mut output = json!({});
    for field in spec {
        let value = input.get(&field.key).unwrap_or(&field.default);
        if value.is_null() || value.as_str().is_some_and(|s| s.trim().is_empty()) {
            ensure!(!field.required, "请填写{}", field.label);
            continue;
        }
        let valid = match field.field_type.as_str() {
            "string" | "secret" => value.as_str().is_some_and(|s| s.len() <= 64 * 1024),
            "boolean" => value.is_boolean(),
            "number" => value.is_number(),
            _ => false,
        };
        ensure!(valid, "{}格式错误或超过长度限制", field.label);
        output[&field.key] = value.clone();
    }
    Ok(output)
}

pub(crate) const ENCRYPTED: &str = "SELECT id,settings FROM plugins WHERE settings LIKE 'v1:%' \
    UNION ALL SELECT id,plugin_fields FROM sources WHERE plugin_fields LIKE 'v1:%'";

// 字段键必须以字母开头。把私密字段名放进密文，和配置值一起认证。
const PRIVATE: &str = "$private";

async fn encryption_key(app: &crate::core::App) -> Result<Vec<u8>> {
    let path = app.data_dir.join("plugin.key");
    // 避免还原时漏放密钥，接着用另一把新密钥写入同一个数据库。
    let existing: Option<(String, String)> =
        sqlx::query_as(ENCRYPTED).fetch_optional(&app.db).await?;
    if existing.is_none() && !path.try_exists()? {
        let mut pending = tempfile::NamedTempFile::new_in(&app.data_dir)?;
        pending.write_all(&rand::random::<[u8; 32]>())?;
        pending.as_file().sync_all()?;
        if let Err(error) = pending.persist_noclobber(&path)
            && error.error.kind() != std::io::ErrorKind::AlreadyExists
        {
            return Err(error.error.into());
        }
    }
    let key = fs::read(path).context("读取 plugin.key 失败，请恢复与数据库配套的密钥")?;
    if let Some((id, saved)) = existing {
        decrypt(&key, &id, &saved)?;
    }
    Ok(key)
}

pub async fn encode(
    app: &crate::core::App,
    id: &str,
    spec: &[SettingField],
    settings: &Value,
) -> Result<String> {
    let private: Vec<_> = spec
        .iter()
        .filter(|f| f.field_type == "secret" && settings.get(&f.key).is_some())
        .map(|f| &f.key)
        .collect();
    if private.is_empty() {
        return Ok(settings.to_string());
    }
    let mut stored = settings.clone();
    stored[PRIVATE] = json!(private);
    let key = encryption_key(app).await?;
    seal(&key, id, &stored)
}

fn seal(key: &[u8], id: &str, settings: &Value) -> Result<String> {
    let nonce = rand::random::<[u8; 12]>();
    let encrypted = Aes256Gcm::new_from_slice(key)
        .map_err(|_| anyhow::anyhow!("plugin.key 长度不正确"))?
        .encrypt(
            &Nonce::from(nonce),
            Payload {
                msg: &serde_json::to_vec(settings)?,
                aad: id.as_bytes(),
            },
        )
        .map_err(|_| anyhow::anyhow!("配置加密失败"))?;
    let mut sealed = nonce.to_vec();
    sealed.extend(encrypted);
    Ok(format!("v1:{}", hex::encode(sealed)))
}

pub fn decode(dir: &Path, id: &str, saved: &str, spec: &[SettingField]) -> Result<Value> {
    decode_for_update(dir, id, saved, spec, &Value::Null)
}

pub fn decode_for_update(
    dir: &Path,
    id: &str,
    saved: &str,
    spec: &[SettingField],
    patch: &Value,
) -> Result<Value> {
    if !saved.starts_with("v1:") {
        return serde_json::from_str(saved).context("插件配置不是有效 JSON");
    }
    let key = fs::read(dir.join("plugin.key"))
        .context("读取 plugin.key 失败，请恢复与数据库配套的密钥")?;
    let mut data = decrypt(&key, id, saved)?;
    let fields = data.as_object_mut().context("加密配置无效")?;
    let private: Option<HashSet<String>> = fields
        .remove(PRIVATE)
        .map(serde_json::from_value)
        .transpose()
        .context("私密字段标记无效")?;
    for field in spec.iter().filter(|field| field.field_type != "secret") {
        let key = &field.key;
        if let Some(private) = &private {
            ensure!(
                !private.contains(key),
                "插件不能将已保存的私密字段 {key} 改为公开字段"
            );
        } else if fields.get(key).is_some_and(Value::is_string) {
            // 早期开发版密文无法区分普通字符串和密钥。公开值须由管理员重新填写。
            let replacement = patch
                .get(key)
                .context("旧版加密配置缺少字段标记，请重新填写公开字符串字段")?;
            fields.insert(key.clone(), replacement.clone());
        }
    }
    Ok(data)
}

/// 同时检查全局设置和现有实例，避免容器重启或回滚后更换字段含义。
pub async fn check_manifest(
    db: &SqlitePool,
    dir: &Path,
    manifest: &PluginManifest,
    saved: &str,
) -> Result<Value> {
    let settings = decode(dir, &manifest.id, saved, &manifest.settings)?;
    if let Some(source) = &manifest.source {
        let mut rows = sqlx::query_as::<_, (String, String)>(
            "SELECT id,plugin_fields FROM sources WHERE plugin_id=? AND present=1 AND plugin_fields LIKE 'v1:%'",
        ).bind(&manifest.id).fetch(db);
        while let Some((id, saved)) = rows.try_next().await? {
            decode(dir, &id, &saved, &source.fields)?;
        }
    }
    Ok(settings)
}

pub(crate) fn decrypt(key: &[u8], id: &str, saved: &str) -> Result<Value> {
    let encoded = saved.strip_prefix("v1:").context("加密配置版本无效")?;
    let bytes = hex::decode(encoded).context("加密配置无效")?;
    let Some((nonce, encrypted)) = bytes.split_at_checked(12) else {
        bail!("加密配置不完整")
    };
    let nonce: [u8; 12] = nonce.try_into()?;
    let data = Aes256Gcm::new_from_slice(key)
        .map_err(|_| anyhow::anyhow!("plugin.key 长度不正确"))?
        .decrypt(
            &Nonce::from(nonce),
            Payload {
                msg: encrypted,
                aad: id.as_bytes(),
            },
        )
        .map_err(|_| anyhow::anyhow!("请恢复与数据库配套的 plugin.key"))?;
    Ok(serde_json::from_slice(&data)?)
}

pub fn masked(spec: &[SettingField], settings: &Value) -> Value {
    let mut output = json!({});
    for field in spec {
        let value = settings.get(&field.key);
        output[&field.key] = if field.field_type == "secret" {
            json!(value.is_some())
        } else {
            value.unwrap_or(&field.default).clone()
        };
    }
    output
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn secret_is_bound_to_owner_and_never_in_admin_response() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let app = crate::core::App::open(dir.path().into(), false, String::new()).await?;
        let spec: Vec<SettingField> = serde_json::from_value(json!([
            {"key":"key","type":"secret","required":true,"label":"密钥"},
            {"key":"on","type":"boolean","label":"开启","default":true}
        ]))?;
        assert!(fields(&spec, &json!({})).is_err());
        let data = fields(&spec, &json!({"key":"example-secret"}))?;
        let raw = encode(&app, "first", &spec, &data).await?;
        assert!(!raw.contains("example-secret"));
        assert!(decode(dir.path(), "second", &raw, &spec).is_err());
        let restored = decode(dir.path(), "first", &raw, &spec)?;
        assert_eq!(restored, data);
        assert_eq!(masked(&spec, &restored), json!({"key":true,"on":true}));
        Ok(())
    }

    #[tokio::test]
    async fn legacy_ciphertext_requires_explicit_public_values() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let app = crate::core::App::open(dir.path().into(), false, String::new()).await?;
        let key = encryption_key(&app).await?;
        let spec: Vec<SettingField> = serde_json::from_value(json!([
            {"key":"key","type":"secret","label":"密钥"},
            {"key":"name","type":"string","label":"名称"}
        ]))?;
        let old = seal(&key, "demo", &json!({"key":"example-secret", "name":"old"}))?;
        assert!(decode(dir.path(), "demo", &old, &spec).is_err());
        let updated = decode_for_update(dir.path(), "demo", &old, &spec, &json!({"name":"new"}))?;
        let saved = encode(&app, "demo", &spec, &updated).await?;
        let data = decode(dir.path(), "demo", &saved, &spec)?;
        assert_eq!(masked(&spec, &data), json!({"key":true,"name":"new"}));
        let public_only = &spec[1..];
        let data = decode(dir.path(), "demo", &saved, public_only)?;
        assert_eq!(fields(public_only, &data)?, json!({"name":"new"}));
        Ok(())
    }
}
