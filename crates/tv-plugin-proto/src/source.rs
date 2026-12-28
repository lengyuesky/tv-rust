//! Wire models used by source plugins.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// 仅传送原始订阅文本。订阅地址、账号和授权由宿主管理。
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportRequest {
    pub content: String,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportResponse {
    pub interval_seconds: i64,
    pub sources: Vec<ImportedSource>,
}

/// 单个订阅内的来源键保持稳定，实例归属由宿主按调用的插件确定。
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportedSource {
    pub key: String,
    pub name: String,
    #[serde(default)]
    pub note: String,
    #[serde(default)]
    pub disabled: bool,
    pub fields: serde_json::Value,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceSearchRequest {
    pub handle: String,
    pub query: String,
    pub page: u32,
    pub page_size: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchResponse {
    pub items: Vec<Work>,
    pub total: Option<u64>,
    pub has_more: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Work {
    pub external_id: String,
    pub title: String,
    #[serde(default)]
    pub year: String,
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub category: String,
    #[serde(default)]
    pub poster: String,
    #[serde(default)]
    pub overview: String,
    #[serde(default)]
    pub remarks: String,
    #[serde(default)]
    pub actor: String,
    #[serde(default)]
    pub director: String,
    #[serde(default)]
    pub lines: Vec<Line>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Line {
    pub key: String,
    pub name: String,
    #[serde(default)]
    pub episodes: Vec<Episode>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Episode {
    pub external_id: String,
    /// 参与单集主键计算的稳定标题，兼容已有目录及旧宿主。
    pub title: String,
    /// 可选的展示与集号匹配标题。用于区分旧版按位置生成的标题和真实集号。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_title: Option<String>,
    #[serde(default)]
    pub number: i64,
    #[serde(default)]
    pub playback_url: Option<String>,
}

impl Episode {
    pub fn display_title(&self) -> &str {
        self.display_title.as_deref().unwrap_or(&self.title)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DetailRequest {
    pub handle: String,
    pub external_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DetailResponse {
    pub work: Work,
    pub lines: Vec<Line>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlaybackRequest {
    pub handle: String,
    pub work_external_id: String,
    pub episode_external_id: String,
    pub line_key: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlaybackResponse {
    pub media: MediaRef,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaRef {
    pub url: String,
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    #[serde(default)]
    pub expires_at: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LoadInstanceRequest {
    pub handle: String,
    pub settings: serde_json::Value,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LoadInstanceResponse {
    pub name: String,
    #[serde(default)]
    pub capabilities: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnloadRequest {
    pub handle: String,
}
