//! 解析 LunaTV 订阅，向宿主返回规范化的实例配置。

use std::collections::BTreeMap;

use axum::{Extension, Json, http::StatusCode};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::Semaphore;
use tv_plugin_proto::source::{ImportRequest, ImportResponse, ImportedSource};
use tv_plugin_sdk::PluginContext;

use super::{Error, Instance, text};

const TEXT_LIMIT: usize = 4 * 1024 * 1024;
// JSON 字符串中一个控制字符最长转义为六个字节，另留请求外层对象的空间。
pub(super) const WIRE_LIMIT: usize = TEXT_LIMIT * 6 + 64;

#[derive(Deserialize)]
struct Config {
    cache_time: Option<i64>,
    api_site: BTreeMap<String, Value>,
}

pub(super) async fn parse(
    Extension(context): Extension<PluginContext>,
    Json(request): Json<ImportRequest>,
) -> Result<Json<ImportResponse>, Error> {
    // 插件使用单线程异步运行时，解析大订阅时仍要响应健康检查和搜索请求。
    tokio::task::spawn_blocking(move || decode(&request.content, context.id()))
        .await
        .map_err(|_| Error::invalid("订阅解析中断"))?
        .map(Json)
}

fn decode(input: &str, plugin: &str) -> Result<ImportResponse, Error> {
    if input.len() > TEXT_LIMIT {
        return Err(Error::invalid("配置超过 4 MiB"));
    }
    let input = input.trim().trim_start_matches('\u{feff}').trim_start();
    let decoded;
    let bytes = if input.starts_with('{') {
        input.as_bytes()
    } else {
        // Base58 转换耗时随长度平方增长，宿主超时重试时避免堆积后台解码任务。
        static DECODER: Semaphore = Semaphore::const_new(1);
        let _guard = DECODER.try_acquire().map_err(|_| {
            Error(
                StatusCode::SERVICE_UNAVAILABLE,
                "busy",
                "正在解析另一份 Base58 订阅，请稍后重试",
            )
        })?;
        decoded = bs58::decode(input)
            .into_vec()
            .map_err(|_| Error::invalid("配置不是有效 JSON 或 Base58"))?;
        &decoded
    };
    let config: Config = serde_json::from_slice(bytes)
        .map_err(|_| Error::invalid("配置需要 api_site 对象，cache_time 应为秒数"))?;
    if config.api_site.len() > 1000 {
        return Err(Error::invalid("一份订阅最多支持 1000 个源"));
    }
    let mut sources = Vec::with_capacity(config.api_site.len());
    for (key, site) in config.api_site {
        sources.push(parse_site(key, site, plugin)?);
    }
    let interval_seconds = config
        .cache_time
        .filter(|n| *n > 0)
        .unwrap_or(7200)
        .clamp(300, 7 * 86400);
    Ok(ImportResponse {
        interval_seconds,
        sources,
    })
}

fn parse_site(key: String, mut site: Value, plugin: &str) -> Result<ImportedSource, Error> {
    let name = text(&site, "name");
    if key.trim().is_empty() || key.len() > 512 || name.trim().is_empty() {
        return Err(Error::invalid("源 ID 或名称无效"));
    }
    if site.get("plugin").is_some_and(|id| id != plugin) {
        return Err(Error::invalid(
            "订阅包含其他插件的来源，请按影视源插件分开导入",
        ));
    }
    let mut fields = site
        .get_mut("fields")
        .map(Value::take)
        .unwrap_or_else(|| json!({}));
    if !fields.is_object() {
        return Err(Error::invalid("视频源 fields 必须是对象"));
    }
    // 兼容旧配置的顶层地址，扩展字段由宿主按本插件清单校验并保存。
    for field in ["api", "detail"] {
        if let Some(value) = site.get_mut(field).filter(|v| !v.is_null()) {
            fields[field] = value.take();
        }
    }
    Instance::parse(&fields)?;
    Ok(ImportedSource {
        key,
        name,
        note: text(&site, "_comment"),
        disabled: site["disabled"].as_bool().unwrap_or(false),
        fields,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_accepts_json_base58_domains_and_comments() {
        let api = "https://example.com/provide/vod/from/foo/at/json";
        let input = json!({
            "cache_time": 3600,
            "api_site": {
                "sample.domain": {
                    "name": "备注不是停用",
                    "api": api,
                    "_comment": "备用"
                },
                "second": {
                    "plugin": "lunatv",
                    "name": "停用源",
                    "fields": {"api": api, "detail": "https://example.com"},
                    "disabled": true
                }
            }
        })
        .to_string();
        let direct = decode(&input, "lunatv").unwrap();
        let encoded = bs58::encode(input.as_bytes()).into_string();
        assert!(decode(&encoded, "lunatv").unwrap() == direct);
        assert_eq!(direct.interval_seconds, 3600);
        assert_eq!(direct.sources.len(), 2);
        let first = &direct.sources[0];
        assert_eq!(first.key, "sample.domain");
        assert_eq!(first.note, "备用");
        assert!(!first.disabled);
        assert_eq!(first.fields, json!({"api": api}));
        assert!(direct.sources[1].disabled);
        assert_eq!(direct.sources[1].fields["detail"], "https://example.com");
    }

    #[test]
    fn invalid_subscriptions_fail_before_returning_sources() {
        assert!(decode("{} ", "lunatv").is_err());
        for site in [
            json!({"name":"x", "api":"file:///etc/passwd"}),
            json!({"name":"x", "api":"https://example.com", "detail":"https://user@example.com"}),
            json!({"name":"x", "api":"https://example.com", "fields":[]}),
            json!({"name":"x", "api":"https://example.com", "plugin":"other"}),
        ] {
            let input = json!({"api_site":{"bad":site}}).to_string();
            assert!(decode(&input, "lunatv").is_err());
        }
        let empty = decode("\u{feff} {\"api_site\":{}}", "lunatv").unwrap();
        assert!(empty.sources.is_empty());
        assert_eq!(empty.interval_seconds, 7200);
    }
}
