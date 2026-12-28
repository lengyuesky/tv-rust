//! 原生客户端共享的数据契约。插件只提交操作与资源标识，宿主从原始请求读取
//! 认证、查询参数、客户端上报及 Range，避免插件代填用户、播放会话或媒体地址。

use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "operation", rename_all = "snake_case", deny_unknown_fields)]
pub enum NativeAction {
    Login,
    Identify,
    Libraries,
    Library { id: String },
    Summary,
    Search,
    ContinueWatching,
    Item { id: String },
    People { id: String },
    Seasons { id: String },
    Episodes { id: String },
    Streams { id: Option<String> },
    Media { id: String },
    Poster { id: String },
    SourcePoster { id: String },
    PosterByPath,
    Logout,
    Items,
    Favorites,
    GetPreference,
    SetPreference,
    Stop,
    Control,
    RemoveHistory,
    Favorite,
    Watched,
    Record,
    Prepare,
    Stream,
    Start,
    Missing,
}

#[derive(Serialize, Deserialize)]
pub struct Library {
    pub id: String,
    pub kind: String,
}

#[derive(Serialize, Deserialize)]
pub struct CatalogItem {
    pub id: String,
    pub title: String,
    pub kind: String,
    pub work_title: String,
    pub work_kind: String,
    pub work_id: String,
    pub parent_id: String,
    pub library_id: String,
    pub playable_id: String,
    pub media_id: String,
    pub episode_title: Option<String>,
    #[serde(default)]
    pub season_number: Option<u32>,
    pub episode_number: i64,
    pub episode_count: usize,
    pub poster_id: Option<String>,
    pub year: String,
    pub overview: String,
    pub favorite: bool,
    #[serde(default)]
    pub watched: bool,
    pub position: u64,
    pub available: bool,
    pub unavailable_reason: String,
    pub hls: bool,
    pub height: u64,
    pub duration: u64,
    pub updated_at: i64,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub enum CatalogEntry {
    Library(Library),
    Item(Box<CatalogItem>),
}

#[derive(Serialize, Deserialize)]
pub struct CatalogPage {
    pub items: Vec<CatalogItem>,
    pub total: usize,
}

#[derive(Serialize, Deserialize)]
pub struct Person {
    pub id: String,
    pub name: String,
    pub role: String,
}

#[derive(Serialize, Deserialize)]
pub struct PersonPage {
    pub people: Vec<Person>,
    pub total: usize,
    pub offset: usize,
}

#[derive(Serialize, Deserialize)]
pub struct MediaTrack {
    pub id: String,
    pub attributes: Value,
    pub quality: Option<Value>,
}

/// 只包括探测结果和目录身份，原始媒体地址与上游凭据留在宿主。
#[derive(Serialize, Deserialize)]
pub struct Media {
    pub id: String,
    pub title: String,
    pub hls: bool,
    pub size: u64,
    pub duration: u64,
    pub tracks: Vec<MediaTrack>,
    pub quality: Value,
    pub client_only: bool,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct SourceLine {
    pub source_id: String,
    pub source_name: String,
    pub line_name: String,
    pub line_order: i64,
    /// 播放中的来源列表沿用已签发的菜单选择码，过滤失效线路后也不重新编号。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selector: Option<u64>,
}

/// 菜单下标映射到服务端验证的选择码，独立于探测得到的媒体码率。
pub fn selector(index: usize) -> u64 {
    90_000_000 + index as u64 * 10001
}

#[derive(Serialize, Deserialize)]
pub struct SourceFile {
    pub source: SourceLine,
    pub media: Media,
}

#[derive(Serialize, Deserialize)]
pub struct StreamList {
    pub current: SourceFile,
    pub choices: Vec<SourceLine>,
    pub mode: String,
    pub pending: bool,
}

#[derive(Serialize, Deserialize)]
pub struct MenuOption {
    /// 历史菜单可能只存了显示名，没有分开的来源和线路。
    pub source: Option<SourceLine>,
    pub legacy_label: String,
    pub selector: u64,
    pub hls: bool,
    pub link: Option<String>,
}

#[derive(Serialize, Deserialize)]
pub struct PlaybackMenu {
    pub options: Vec<MenuOption>,
    pub selected: usize,
    pub direct_order: Vec<usize>,
}

#[derive(Serialize, Deserialize)]
pub struct PlaybackInfo {
    pub item: CatalogItem,
    pub media: Media,
    pub position: u64,
}

#[derive(Serialize, Deserialize)]
pub struct Stream {
    pub current: SourceFile,
    pub menu: Option<PlaybackMenu>,
    pub direct_url: Option<String>,
    pub notice: Option<String>,
    pub mode: String,
}

#[derive(Serialize, Deserialize)]
pub struct Playback {
    pub link: String,
    pub media: Option<Media>,
}
