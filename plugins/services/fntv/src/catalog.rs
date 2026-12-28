//! 将宿主可见目录转换为电影、剧集、季和单集。来源身份只用于选择媒体。

use anyhow::Result;
use serde_json::{Value, from_value, json};
use tv_plugin_sdk::proto::native::{
    CatalogEntry, CatalogItem, CatalogPage, Library, NativeAction, PersonPage,
};

use crate::{media::resolution, text};

pub(super) fn people(item_id: &str, page: PersonPage) -> Value {
    let list = page
        .people
        .into_iter()
        .enumerate()
        .map(|(index, person)| {
            let (job, department) = if person.role == "director" {
                ("Director", "Directing")
            } else {
                ("Actor", "Acting")
            };
            json!({
                "item_guid": item_id, "person_guid": person.id, "name": person.name,
                "original_name": person.name, "job": job, "department": department,
                "known_for_department": department, "order": page.offset + index + 1,
                "trim_id": "", "imdb_id": "", "tmdb_id": 0, "profile_path": "", "biography": "",
                "role": "", "gender": 0, "lan": "zh-CN", "also_know_as": ""
            })
        })
        .collect::<Vec<_>>();
    json!({"total": page.total, "list": list})
}

pub(super) fn render(action: NativeAction, data: Value) -> Result<Value> {
    Ok(match action {
        NativeAction::Libraries => {
            let libraries: Vec<Library> = from_value(data)?;
            Value::Array(libraries.into_iter().map(library).collect())
        }
        NativeAction::Library { .. } => library(from_value(data)?),
        NativeAction::Summary => {
            let movies = data["movies"].as_u64().unwrap_or_default();
            let tv = data["series"].as_u64().unwrap_or_default();
            let mut value = json!({
                "total": movies + tv, "movie": movies, "tv": tv, "live": 0, "other": 0,
                "Movie": movies, "TV": tv, "Video": 0, "Directory": 0
            });
            value[text(&data, "movies_id")] = json!(movies);
            value[text(&data, "series_id")] = json!(tv);
            value
        }
        NativeAction::Item { .. } => match from_value(data)? {
            CatalogEntry::Item(item) => row(*item),
            CatalogEntry::Library(entry) => directory(entry),
        },
        NativeAction::Items | NativeAction::Favorites => {
            let page: CatalogPage = from_value(data)?;
            json!({
                "list": page.items.into_iter().map(row).collect::<Vec<_>>(),
                "total": page.total, "mdb_name": "", "mdb_category": "", "top_dir": "", "dir": "", "jump_list": []
            })
        }
        NativeAction::Search
        | NativeAction::ContinueWatching
        | NativeAction::Seasons { .. }
        | NativeAction::Episodes { .. } => {
            let items: Vec<CatalogItem> = from_value(data)?;
            let mut rows: Vec<_> = items.into_iter().map(row).collect();
            if action == NativeAction::ContinueWatching {
                for row in &mut rows {
                    row["ts"] = row["watched_ts"].clone();
                }
            }
            Value::Array(rows)
        }
        _ => anyhow::bail!("未知目录操作"),
    })
}

fn library_title(kind: &str) -> &'static str {
    if kind == "TV" {
        "我的剧集"
    } else {
        "我的电影"
    }
}

fn library(entry: Library) -> Value {
    json!({
        "guid": entry.id, "title": library_title(&entry.kind), "category": entry.kind,
        "view_type": 0, "posters": []
    })
}

fn directory(entry: Library) -> Value {
    json!({
        "guid": entry.id, "title": library_title(&entry.kind), "type":"Directory",
        "ancestor_guid": entry.id, "ancestor_name":"个人媒体库", "ancestor_category": entry.kind,
        "parent_guid":"", "grand_guid":"", "can_play":0, "play_error":"", "play_item_guid":"",
        "media_guid":"", "single_child_guid":"", "file_name":"", "duration":0, "logic_type":0,
        "is_favorite":0, "is_watched":0, "watched":0, "watched_ts":0, "poster":"", "posters":"",
        "vote_average":"0", "poster_list":[], "tv_title":"", "parent_title":"", "genres":[],
        "overview":"收藏与最近观看；可以直接搜索已启用视频源"
    })
}

pub(super) fn row(item: CatalogItem) -> Value {
    let is_tv = item.work_kind == "TV";
    let poster = item
        .poster_id
        .map(|id| format!("/tv-poster/{id}"))
        .unwrap_or_default();
    let poster_list = (!poster.is_empty()).then_some(&poster);
    let resolution = resolution(item.height);
    let resolutions = (!resolution.is_empty()).then_some(resolution);
    let extension = if item.hls { "m3u8" } else { "mp4" };
    let file_name = item
        .episode_title
        .map(|title| format!("{title}.{extension}"))
        .unwrap_or_default();
    let season_number = item.season_number.unwrap_or(1);
    let parent_title = if item.kind == "Episode" {
        format!("第 {season_number} 季")
    } else {
        item.work_title.clone()
    };
    json!({
        "guid": item.id, "title": item.title, "type": item.kind, "lan": "zh-CN",
        "tv_title": item.work_title,
        "parent_title": parent_title,
        "original_title": item.work_title, "imdb_id": "", "trim_id": "",
        "poster": poster, "posters": poster, "backdrops": "", "vote_average": "0", "genres": [],
        "release_date": item.year, "overview": item.overview, "is_favorite": u8::from(item.favorite),
        "is_watched": u8::from(item.watched), "watched": u8::from(item.watched), "watched_ts": item.position,
        "season_number": season_number, "episode_number": item.episode_number,
        "number_of_seasons": u8::from(is_tv), "number_of_episodes": item.episode_count,
        "local_number_of_episodes": item.episode_count, "local_number_of_seasons": u8::from(is_tv),
        "can_play": u8::from(item.available && item.kind != "Season"), "play_error": item.unavailable_reason,
        "parent_guid": item.parent_id, "grand_guid": if is_tv { &item.work_id } else { "" },
        "ancestor_guid": item.library_id, "ancestor_name": if is_tv { "剧集" } else { "电影" },
        "ancestor_category": item.work_kind,
        // 此处使用统一单集/作品身份，确保与 episode/list 的 guid 对齐。
        "play_item_guid": item.playable_id, "media_guid": item.media_id,
        "duration": item.duration, "logic_type": 0, "single_child_guid": "", "file_name": file_name,
        "create_time": item.updated_at * 1000, "update_time": item.updated_at * 1000,
        "first_air_date": "", "last_air_date": "", "air_date": "", "status": "", "douban_id": 0,
        "poster_list": poster_list.into_iter().collect::<Vec<_>>(),
        "media_stream": {"resolutions": resolutions.into_iter().collect::<Vec<_>>(),
                         "audio_type":null, "color_range_type":[]}
    })
}
