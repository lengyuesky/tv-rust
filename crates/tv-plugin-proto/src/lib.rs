//! TV Rust 的宿主与插件共用的协议定义，不依赖 HTTP 框架和异步运行时。

use std::collections::{BTreeMap, HashSet};

use serde::{Deserialize, Serialize};
use serde_json::Value;

pub mod episode;
pub mod native;
pub mod source;

pub const PROTOCOL_VERSION: u32 = 1;
pub const MANIFEST_FILE: &str = "plugin.json";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PluginKind {
    Source,
    Service,
}

impl PluginKind {
    pub const fn directory(self) -> &'static str {
        match self {
            Self::Source => "sources",
            Self::Service => "services",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginManifest {
    pub id: String,
    pub name: String,
    pub version: String,
    pub kind: PluginKind,
    pub protocol: u32,
    #[serde(default)]
    pub entry: BTreeMap<String, String>,
    #[serde(default)]
    pub settings: Vec<SettingField>,
    #[serde(default)]
    pub source: Option<SourceManifest>,
    #[serde(default)]
    pub service: Option<ServiceManifest>,
}

impl PluginManifest {
    pub fn validate(&self) -> Result<(), ValidationError> {
        if !valid_id(&self.id) {
            return Err(ValidationError::new("id", "插件 ID 格式无效"));
        }
        if self.name.trim().is_empty() {
            return Err(ValidationError::new("name", "插件名称不能为空"));
        }
        if self.protocol != PROTOCOL_VERSION {
            return Err(ValidationError::new("protocol", "插件协议版本不匹配"));
        }
        if semver::Version::parse(&self.version).is_err() {
            return Err(ValidationError::new("version", "插件版本必须符合 SemVer"));
        }
        if self.entry.is_empty() || self.entry.values().any(|path| !valid_entry_path(path)) {
            return Err(ValidationError::new("entry", "插件入口必须是包内相对路径"));
        }
        validate_fields(&self.settings)?;
        match (self.kind, &self.source, &self.service) {
            (PluginKind::Source, Some(source), None) => {
                if !matches!(source.instances.as_str(), "single" | "multiple") {
                    return Err(ValidationError::new("instances", "实例模式无效"));
                }
                validate_hint("subscription_hint", source.subscription_hint.as_deref())?;
                validate_fields(&source.fields)
            }
            (PluginKind::Service, None, Some(service)) => {
                validate_hint("connection_hint", service.connection_hint.as_deref())?;
                let mut paths = HashSet::new();
                if service.mounts.is_empty()
                    || service
                        .mounts
                        .iter()
                        .any(|mount| !valid_mount(mount.path()) || !paths.insert(mount.path()))
                {
                    return Err(ValidationError::new(
                        "mounts",
                        "服务挂载路径无效、重复或已保留",
                    ));
                }
                Ok(())
            }
            _ => Err(ValidationError::new("kind", "插件类型与清单配置不一致")),
        }
    }
}

fn validate_hint(field: &'static str, hint: Option<&str>) -> Result<(), ValidationError> {
    if hint.is_some_and(|hint| hint.trim().is_empty() || hint.len() > 512) {
        return Err(ValidationError::new(field, "提示不能为空且最多 512 字节"));
    }
    Ok(())
}

fn validate_fields(fields: &[SettingField]) -> Result<(), ValidationError> {
    let mut keys = HashSet::new();
    for field in fields {
        let default_valid = field.default.is_null()
            || match field.field_type.as_str() {
                "boolean" => field.default.is_boolean(),
                "number" => field.default.is_number(),
                "string" => field.default.is_string(),
                _ => false,
            };
        if !default_valid {
            return Err(ValidationError::new(
                "settings",
                "字段默认值类型错误，私密字段禁止设置默认值",
            ));
        }
        if !(1..=64).contains(&field.key.len())
            || !field.key.as_bytes()[0].is_ascii_alphabetic()
            || !field
                .key
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_')
            || !keys.insert(&field.key)
            || field.label.trim().is_empty()
            || !matches!(
                field.field_type.as_str(),
                "string" | "secret" | "boolean" | "number"
            )
        {
            return Err(ValidationError::new(
                "settings",
                "字段标识、名称、类型无效或重复",
            ));
        }
    }
    Ok(())
}

/// v1 只接受第一级路径段，避免插件之间的前缀截获及宿主保留路由冲突。
fn valid_mount(path: &str) -> bool {
    path.strip_prefix('/').is_some_and(|name| {
        (1..=64).contains(&name.len())
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
            && !matches!(name, "api" | "media" | "web" | "assets" | "v1")
    })
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SettingField {
    pub key: String,
    pub label: String,
    #[serde(rename = "type")]
    pub field_type: String,
    #[serde(default)]
    pub required: bool,
    #[serde(default)]
    pub default: Value,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceManifest {
    #[serde(default = "multiple_instances")]
    pub instances: String,
    /// 声明支持解析订阅，并说明该插件接受的格式。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subscription_hint: Option<String>,
    #[serde(default)]
    pub fields: Vec<SettingField>,
}

fn multiple_instances() -> String {
    "multiple".into()
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServiceManifest {
    #[serde(default)]
    pub mounts: Vec<ServiceMount>,
    /// 面向管理员的客户端连接说明。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub connection_hint: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ServiceMount {
    Path(String),
    Detailed { path: String },
}

impl ServiceMount {
    pub fn path(&self) -> &str {
        match self {
            Self::Path(path) | Self::Detailed { path } => path,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HandshakeResponse {
    pub protocol: u32,
    pub id: String,
    pub version: String,
    pub kind: PluginKind,
}

impl HandshakeResponse {
    pub fn validate_against(&self, manifest: &PluginManifest) -> Result<(), ValidationError> {
        if self.protocol != manifest.protocol || self.protocol != PROTOCOL_VERSION {
            return Err(ValidationError::new("protocol", "握手协议版本不匹配"));
        }
        if self.id != manifest.id || self.version != manifest.version || self.kind != manifest.kind
        {
            return Err(ValidationError::new("identity", "握手身份与插件清单不一致"));
        }
        Ok(())
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfigureRequest {
    #[serde(default = "empty_settings")]
    pub settings: Value,
    #[serde(default)]
    pub network: NetworkConfig,
}

fn empty_settings() -> Value {
    Value::Object(Default::default())
}

impl Default for ConfigureRequest {
    fn default() -> Self {
        Self {
            settings: empty_settings(),
            network: NetworkConfig::default(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NetworkConfig {
    pub allow_private: bool,
    pub max_concurrent: usize,
    pub timeout_ms: u64,
    pub max_body_bytes: usize,
}

impl Default for NetworkConfig {
    fn default() -> Self {
        Self {
            allow_private: false,
            max_concurrent: 8,
            timeout_ms: 60_000,
            max_body_bytes: 16 * 1024 * 1024,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PluginStatus {
    Starting,
    Ready,
    Stopped,
    Faulted,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginHealth {
    pub status: PluginStatus,
    #[serde(default)]
    pub message: String,
    pub uptime_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Empty {}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginError {
    pub code: String,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ErrorResponse {
    pub error: PluginError,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidationError {
    pub field: &'static str,
    pub message: &'static str,
}

impl ValidationError {
    pub const fn new(field: &'static str, message: &'static str) -> Self {
        Self { field, message }
    }
}

impl std::fmt::Display for ValidationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.field, self.message)
    }
}

impl std::error::Error for ValidationError {}

pub fn valid_id(id: &str) -> bool {
    (2..=32).contains(&id.len())
        && id.as_bytes()[0].is_ascii_lowercase()
        && id
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
        && !matches!(id, "host" | "web")
}

fn valid_entry_path(path: &str) -> bool {
    !path.is_empty()
        && !path.starts_with('/')
        && !path.contains('\\')
        && path
            .split('/')
            .all(|part| !part.is_empty() && part != "." && part != "..")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_kind_and_entry_path() {
        let manifest = PluginManifest {
            id: "fntv".into(),
            name: "飞牛".into(),
            version: "0.1.0".into(),
            kind: PluginKind::Service,
            protocol: PROTOCOL_VERSION,
            entry: [("linux-amd64".into(), "bin/plugin".into())].into(),
            settings: vec![],
            source: None,
            service: Some(ServiceManifest {
                mounts: vec![ServiceMount::Path("/v".into())],
                connection_hint: None,
            }),
        };
        assert!(manifest.validate().is_ok());
        let mut bad = manifest;
        bad.entry.insert("linux-amd64".into(), "../plugin".into());
        assert!(bad.validate().is_err());
    }
}
