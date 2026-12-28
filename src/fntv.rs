//! 宿主提供的原生客户端能力。统一管理作品身份、来源授权、播放会话与媒体交付。
//! 路由和客户端响应由独立服务插件提供。
use crate::{
    access, auth,
    catalog::{self, Episode, Film},
    core::*,
    fntv_identity as identity, fntv_playback as native_playback, net, playback, probe,
};
use axum::{
    Json,
    body::to_bytes,
    extract::Request,
    http::Method,
    response::{IntoResponse, Response},
};
use futures_util::{StreamExt, stream};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    time::Duration,
};
use tokio::time::{Instant, timeout_at};

use tv_plugin_proto::native::{self, NativeAction as Action};

/// 交付票据标记，确保登录凭据与媒体字节始终由宿主发送。
#[derive(Clone, Copy)]
pub struct PrivateResponse;

fn private(mut response: Response) -> Response {
    response.extensions_mut().insert(PrivateResponse);
    response
}

fn data(value: impl serde::Serialize) -> Response {
    Json(value).into_response()
}

pub fn library(kind: &str) -> String {
    guid(&["library", kind])
}
pub fn season(film: &str) -> String {
    guid(&["season", film, "1"])
}
async fn source_season_info(app: &App, id: &str) -> Result<Option<Value>> {
    let view: Option<(String, String, String)> =
        sqlx::query_as("SELECT film_id,line_name,episode_id FROM fntv_source_versions WHERE id=?")
            .bind(id)
            .fetch_optional(&app.db)
            .await?;
    Ok(view.map(|(film_id,line_name,episode_id)|json!({"film_id":film_id,"line_name":line_name,"episode_id":episode_id})))
}
async fn resolve_film(app: &App, id: &str) -> Result<Film> {
    if let Ok(f) = catalog::film(app, id).await {
        return Ok(f);
    }
    if let Ok(e) = catalog::episode(app, id).await {
        return catalog::film(app, &e.film_id).await;
    }
    let work = if let Some((work, _)) = identity::episode_work(app, id).await? {
        Some(work)
    } else {
        identity::find(app, id).await?
    };
    if let Some(work) = work {
        return identity::members(app, &work.group_key)
            .await?
            .into_iter()
            .next()
            .ok_or_else(Error::missing);
    }
    if let Some(view) = source_season_info(app, id).await? {
        return catalog::film(app, &text(&view, "film_id")).await;
    }
    let films: Vec<Film> = sqlx::query_as("SELECT * FROM films")
        .fetch_all(&app.db)
        .await?;
    films
        .into_iter()
        .find(|f| season(&f.id) == id)
        .ok_or_else(Error::missing)
}
async fn authorized_film(app: &App, who: &Identity, id: &str) -> Result<Film> {
    let work = if let Some((work, _)) = identity::episode_work(app, id).await? {
        Some(work)
    } else {
        identity::find(app, id).await?
    };
    if let Some(work) = work {
        return identity::preferred(app, who, &work).await;
    }
    let f = resolve_film(app, id).await?;
    access::require_source(app, &who.user.id, &f.source_id).await?;
    Ok(f)
}
async fn latest_work_episode<'a>(
    app: &App,
    who: &Identity,
    work: &identity::Work,
    f: &Film,
    eps: &'a [Episode],
) -> Result<Option<&'a Episode>> {
    let prior: Option<String> =
        sqlx::query_scalar("SELECT episode_id FROM progress WHERE user_id=? AND film_id=?")
            .bind(&who.user.id)
            .bind(&f.id)
            .fetch_optional(&app.db)
            .await?;
    if let Some(found) = prior
        .as_deref()
        .and_then(|id| eps.iter().find(|e| e.id == id))
    {
        return Ok(Some(found));
    }
    if f.kind == "TV" {
        let mut allowed_films = Vec::new();
        for member in identity::members(app, &work.group_key).await? {
            if access::source_allowed(app, &who.user.id, &member.source_id).await?
                && catalog::source(app, &member.source_id).await?.active()
            {
                allowed_films.push(member.id);
            }
        }
        if !allowed_films.is_empty() {
            let mut query = sqlx::QueryBuilder::<sqlx::Sqlite>::new(
                "SELECT episode_id FROM progress WHERE user_id=",
            );
            query.push_bind(&who.user.id).push(" AND film_id IN (");
            let mut ids = query.separated(",");
            for id in &allowed_films {
                ids.push_bind(id);
            }
            query.push(") ORDER BY updated_at DESC,authority DESC,film_id LIMIT 1");
            let latest_id: Option<String> =
                query.build_query_scalar().fetch_optional(&app.db).await?;
            if let Some(latest_id) = latest_id {
                if let Some(found) = eps.iter().find(|e| e.id == latest_id) {
                    return Ok(Some(found));
                }
                if let Ok(latest_ep) = catalog::episode(app, &latest_id).await
                    && let Some(number) = catalog::episode_number(&latest_ep.title)
                {
                    let matched: Vec<_> = eps
                        .iter()
                        .filter(|e| catalog::episode_number(&e.title) == Some(number))
                        .collect();
                    if matched.len() == 1 {
                        return Ok(Some(matched[0]));
                    }
                }
            }
        }
    }
    Ok(eps.first())
}

async fn resolve_episode(app: &App, who: &Identity, id: &str) -> Result<Episode> {
    if let Ok(e) = catalog::episode(app, id).await {
        return Ok(catalog::available(app, &who.user.id, &e.id).await?.0);
    }
    if let Some((work, number)) = identity::episode_work(app, id).await? {
        let f = identity::preferred(app, who, &work).await?;
        catalog::detail(app, &who.user.id, &f.id, false).await?;
        let eps = work_episodes(app, who, &f).await?;
        let matched: Vec<_> = eps
            .into_iter()
            .filter(|e| catalog::episode_number(&e.title) == Some(number))
            .collect();
        if matched.len() != 1 {
            return Err(Error::bad("当前来源无法确认该单集，请重新选择播放源"));
        }
        return Ok(catalog::available(app, &who.user.id, &matched[0].id)
            .await?
            .0);
    }
    let f = authorized_film(app, who, id).await?;
    let f = catalog::detail(app, &who.user.id, &f.id, false).await?;
    let reference = source_season_info(app, id)
        .await?
        .map(|v| text(&v, "episode_id"));
    if let Some(reference) = reference {
        let eps = selected_line_episodes(app, who, id, &f.id).await?;
        let e = catalog::available(app, &who.user.id, &reference).await?.0;
        if e.film_id != f.id || !eps.iter().any(|candidate| candidate.id == e.id) {
            return Err(Error::bad("该播放版本已更新，请重新选择来源"));
        }
        return Ok(e);
    }
    let work = identity::find(app, id).await?;
    let eps = if work.is_some() && f.kind == "TV" {
        work_episodes(app, who, &f).await?
    } else {
        selected_line_episodes(app, who, id, &f.id).await?
    };
    let e = if let Some(work) = work {
        latest_work_episode(app, who, &work, &f, &eps)
            .await?
            .cloned()
    } else {
        let prior: Option<String> =
            sqlx::query_scalar("SELECT episode_id FROM progress WHERE user_id=? AND film_id=?")
                .bind(&who.user.id)
                .bind(&f.id)
                .fetch_optional(&app.db)
                .await?;
        eps.iter()
            .find(|e| prior.as_deref() == Some(&e.id))
            .or_else(|| eps.first())
            .cloned()
    }
    .ok_or_else(|| Error::bad("该影片没有可识别的播放地址"))?;
    Ok(catalog::available(app, &who.user.id, &e.id).await?.0)
}
async fn selected_line_episodes(
    app: &App,
    who: &Identity,
    id: &str,
    film: &str,
) -> Result<Vec<Episode>> {
    let eps = catalog::episodes(app, film).await?;
    let line = if let Some(version) = source_season_info(app, id).await? {
        let line = text(&version, "line_name");
        if !eps.iter().any(|e| e.line_name == line) {
            return Err(Error::bad("该播放线路已更新，请重新选择来源"));
        }
        Some(line)
    } else {
        preferred_line(app, who, film, &eps).await?
    };
    Ok(eps
        .into_iter()
        .filter(|e| Some(&e.line_name) == line.as_ref())
        .collect())
}

async fn preferred_line(
    app: &App,
    who: &Identity,
    film: &str,
    eps: &[Episode],
) -> Result<Option<String>> {
    let active: Option<String> = sqlx::query_scalar("SELECT e.line_name FROM plays p JOIN episodes e ON e.id=p.episode_id WHERE p.auth_hash=? AND p.film_id=? AND p.ended=0 AND p.expires_at>? ORDER BY p.seq DESC LIMIT 1")
        .bind(&who.auth_hash).bind(film).bind(now()).fetch_optional(&app.db).await?;
    let previous: Option<String> = sqlx::query_scalar("SELECT e.line_name FROM progress p JOIN episodes e ON e.id=p.episode_id WHERE p.user_id=? AND p.film_id=?")
        .bind(&who.user.id).bind(film).fetch_optional(&app.db).await?;
    Ok([active, previous]
        .into_iter()
        .flatten()
        .find(|line| eps.iter().any(|e| &e.line_name == line))
        .or_else(|| default_line(eps)))
}

/// 地址或线路名看起来是可直接交付的媒体，而不是需要网页解析的播放页。
pub(crate) fn media_like(e: &Episode) -> bool {
    e.line_name.to_ascii_lowercase().contains("m3u8")
        || net::valid_url(&e.url).is_ok_and(|url| {
            let path = url.path().to_ascii_lowercase();
            [
                ".m3u8", ".mp4", ".mkv", ".flv", ".ts", ".mov", ".webm", ".avi",
            ]
            .iter()
            .any(|extension| path.ends_with(extension))
        })
}

/// 没有观看记录时，优先选择已知媒体，其次是由插件按需取链的线路。
/// 展示目录时不批量请求临时地址，选定单集后统一由 available 取链。
fn default_line(eps: &[Episode]) -> Option<String> {
    let now = now();
    let pending = |e: &Episode| e.url.is_empty() || e.url_expires_at.is_some_and(|t| t <= now);
    let playable = |e: &Episode| match probe::last_known(e) {
        Some(info) => {
            probe::require_available(&info).is_ok()
                && (info.kind == "hls" || probe::verified(&info))
        }
        None => media_like(e),
    };
    eps.iter()
        .find(|e| !pending(e) && playable(e))
        .or_else(|| eps.iter().find(|e| pending(e)))
        .or_else(|| eps.first())
        .map(|e| e.line_name.clone())
}

/// 原生直链只能交付真实媒体。既没有识别出视频、地址也不是媒体文件形态的非 HLS 线路
/// 是需要网页解析的播放页或分享页，不作为备选来源；禁止转发模式下服务端被地区拒绝或
/// 连接失败的 `.m3u8` 仍保留在菜单末尾，供播放器所在网络直连上游尝试。
fn deliverable(e: &Episode, info: &probe::MediaInfo, forbid_proxy: bool) -> bool {
    if forbid_proxy && probe::client_direct_eligible(info, &e.url) {
        return true;
    }
    probe::require_available(info).is_ok()
        && (info.kind == "hls" || probe::verified(info) || media_like(e))
}

fn merge_numbered_episodes(
    episodes: Vec<Episode>,
    numbered: &mut BTreeMap<u32, Episode>,
    mut ambiguous: Option<&mut Vec<Episode>>,
) {
    let mut counts = HashMap::new();
    let episodes: Vec<_> = episodes
        .into_iter()
        .map(|e| {
            let number = catalog::episode_number(&e.title);
            if let Some(number) = number {
                *counts.entry(number).or_insert(0) += 1;
            }
            (number, e)
        })
        .collect();
    for (number, e) in episodes {
        if let Some(number) = number.filter(|number| counts[number] == 1) {
            numbered.entry(number).or_insert(e);
        } else if let Some(ambiguous) = &mut ambiguous {
            ambiguous.push(e);
        }
    }
}

async fn work_episodes(app: &App, who: &Identity, film: &Film) -> Result<Vec<Episode>> {
    let work = identity::work(app, film).await?;
    let mut members = identity::members(app, &work.group_key).await?;
    let preferred = identity::preferred(app, who, &work).await?;
    members.sort_by_key(|film| film.id != preferred.id);
    let mut numbered = BTreeMap::new();
    let mut ambiguous = Vec::new();
    let mut backups = Vec::new();
    for member in members {
        if !access::source_allowed(app, &who.user.id, &member.source_id).await?
            || !catalog::source(app, &member.source_id).await?.active()
        {
            continue;
        }
        let episodes = catalog::episodes(app, &member.id).await?;
        let selected = preferred_line(app, who, &member.id, &episodes).await?;
        let mut lines = BTreeMap::<String, Vec<Episode>>::new();
        for episode in episodes {
            lines
                .entry(episode.line_name.clone())
                .or_default()
                .push(episode);
        }
        if let Some(line) = selected.and_then(|line| lines.remove(&line)) {
            merge_numbered_episodes(
                line,
                &mut numbered,
                (member.id == preferred.id).then_some(&mut ambiguous),
            );
        }
        let mut lines: Vec<_> = lines.into_values().collect();
        lines.sort_by_key(|episodes| episodes[0].line_order);
        backups.extend(lines);
    }
    // 已选线路保留优先权，备用线路只补明确且在该线路内唯一的集号。
    for line in backups {
        merge_numbered_episodes(line, &mut numbered, None);
    }
    for e in &ambiguous {
        if let Some(number) = catalog::episode_number(&e.title) {
            numbered.remove(&number);
        }
    }
    let mut episodes: Vec<_> = numbered.into_values().collect();
    episodes.extend(ambiguous);
    Ok(episodes)
}
async fn row(
    app: &App,
    who: &Identity,
    f: &Film,
    episode: Option<&Episode>,
    is_season: bool,
) -> Result<native::CatalogItem> {
    row_with_count(app, who, f, episode, is_season, None).await
}

async fn episode_rows(
    app: &App,
    who: &Identity,
    f: &Film,
    parent: &str,
) -> Result<Vec<native::CatalogItem>> {
    let unified = identity::find(app, parent).await?.is_some();
    let eps = if unified {
        work_episodes(app, who, f).await?
    } else {
        selected_line_episodes(app, who, parent, &f.id).await?
    };
    let count = (unified && f.kind == "TV").then_some(eps.len());
    let mut rows = Vec::with_capacity(eps.len());
    for e in &eps {
        let mut item = row_with_count(app, who, f, Some(e), false, count).await?;
        item.parent_id = parent.to_owned();
        rows.push(item);
    }
    Ok(rows)
}

async fn row_with_count(
    app: &App,
    who: &Identity,
    f: &Film,
    episode: Option<&Episode>,
    is_season: bool,
    directory_count: Option<usize>,
) -> Result<native::CatalogItem> {
    let work = identity::work(app, f).await?;
    let view = catalog::view(app, &who.user.id, &f.id, false).await?;
    let authorized = view["authorized"] == true;
    let eps = if authorized && directory_count.is_none() {
        if f.kind == "TV" {
            work_episodes(app, who, f).await?
        } else {
            selected_line_episodes(app, who, &work.season_id, &f.id).await?
        }
    } else {
        Vec::new()
    };
    let first = if authorized && episode.is_none() {
        latest_work_episode(app, who, &work, f, &eps).await?
    } else {
        None
    };
    let count = directory_count.filter(|_| authorized).unwrap_or(eps.len());
    let ep = if authorized { episode.or(first) } else { None };
    let info = ep
        .and_then(|e| serde_json::from_str::<probe::MediaInfo>(&e.probe).ok())
        .unwrap_or_default();
    let kind = if is_season {
        "Season"
    } else if episode.is_some() && f.kind == "TV" {
        "Episode"
    } else {
        f.kind.as_str()
    };
    let id = if is_season {
        work.season_id.clone()
    } else if kind == "Episode" {
        let episode = episode.unwrap();
        identity::episode_guid(app, &catalog::film(app, &episode.film_id).await?, episode).await?
    } else {
        work.id.clone()
    };
    // 飞牛播放器使用 item.play_item_guid 标识当前播放项并与 episode/list 的 guid 对齐，
    // 这里必须输出统一单集/作品身份，而不是具体来源的 media_guid，否则选集定位会失配。
    let play_item_guid = if kind == "Episode" {
        id.clone()
    } else if let Some(ep) = ep {
        if f.kind == "TV" {
            identity::episode_guid(app, &catalog::film(app, &ep.film_id).await?, ep).await?
        } else {
            work.id.clone()
        }
    } else {
        String::new()
    };
    let parent = match kind {
        "Episode" => work.season_id.clone(),
        "Season" => work.id.clone(),
        _ => library(&f.kind),
    };
    let season_number = if f.kind == "TV" {
        tv_plugin_proto::episode::season_number(&f.title)
    } else {
        None
    };
    let title = if is_season {
        format!("第 {} 季", season_number.unwrap_or(1))
    } else if kind == "Episode" {
        episode.unwrap().title.clone()
    } else {
        f.title.clone()
    };
    let position =
        if !authorized || view["progress"]["episode_id"].as_str() == ep.map(|e| e.id.as_str()) {
            view["progress"]["position"].as_f64().unwrap_or(0.0)
        } else {
            0.0
        };
    let favored: Vec<String> = sqlx::query_scalar("SELECT film_id FROM favorites WHERE user_id=?")
        .bind(&who.user.id)
        .fetch_all(&app.db)
        .await?;
    let favorite = identity::members(app, &work.group_key)
        .await?
        .iter()
        .any(|film| favored.contains(&film.id));
    let watched = authorized && is_watched(app, &who.user.id, &id).await?;
    let episode_number = episode
        .or(if is_season { ep } else { None })
        .map(|episode| {
            catalog::episode_number(&episode.title)
                .map(i64::from)
                .unwrap_or(episode.number)
        })
        .unwrap_or(0);
    Ok(native::CatalogItem {
        id,
        title,
        kind: kind.to_owned(),
        work_title: f.title.clone(),
        work_kind: f.kind.clone(),
        work_id: work.id,
        parent_id: parent,
        library_id: library(&f.kind),
        playable_id: play_item_guid,
        media_id: ep.map(|e| e.id.clone()).unwrap_or_default(),
        episode_title: ep.map(|e| e.title.clone()),
        season_number,
        episode_number,
        episode_count: count,
        poster_id: if authorized && !f.poster.is_empty() {
            Some(poster_id(app, who, &f.id).await?)
        } else {
            None
        },
        year: f.year.clone(),
        overview: text(&view, "overview"),
        favorite,
        watched,
        position: position as u64,
        available: view["available"] == true,
        unavailable_reason: text(&view, "unavailable_reason"),
        hls: info.kind == "hls",
        height: quality_rank(&info).0,
        duration: info.duration as u64,
        updated_at: f.updated_at,
    })
}

fn quality_rank(info: &probe::MediaInfo) -> (u64, u64) {
    let quality = probe::quality(info);
    let width = quality["width"].as_f64().unwrap_or(0.0) as u64;
    let height = quality["height"].as_f64().unwrap_or(0.0) as u64;
    if width == 0 || height == 0 {
        (0, 0)
    } else {
        (height, width)
    }
}

fn media(e: &Episode, info: &probe::MediaInfo) -> native::Media {
    let mut streams = info.streams.clone();
    if !streams.iter().any(probe::is_video_stream) {
        streams.push(probe::video(info));
    }
    let tracks = streams
        .into_iter()
        .filter_map(|attributes| {
            let kind = text(&attributes, "codec_type");
            let quality = match kind.as_str() {
                "video" if probe::is_video_stream(&attributes) => {
                    Some(probe::quality(&probe::MediaInfo {
                        streams: vec![attributes.clone()],
                        ..Default::default()
                    }))
                }
                "audio" | "subtitle" => None,
                _ => return None,
            };
            let index = attributes["index"].as_i64().unwrap_or(0);
            Some(native::MediaTrack {
                id: guid(&["track", &e.id, &index.to_string()]),
                attributes,
                quality,
            })
        })
        .collect();
    native::Media {
        id: e.id.clone(),
        title: e.title.clone(),
        hls: info.kind == "hls",
        size: info.size,
        duration: info.duration as u64,
        tracks,
        quality: probe::quality(info),
        client_only: probe::client_only(info).is_some(),
    }
}

fn runner_direct(app: &App, headers: &axum::http::HeaderMap) -> bool {
    *app.forbid_proxy.borrow()
        && headers
            .get(axum::http::header::USER_AGENT)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| {
                value.starts_with("Runner/1.13.1 ") && value.contains("com.trim.media.ios")
            })
}

async fn playback_delivery(
    app: &App,
    who: &native_playback::Session<'_>,
    runner: bool,
    menu_link: Option<&str>,
) -> Result<Option<axum::Extension<crate::gateway::DirectLink>>> {
    // Runner 1.13.1 用跳转前的地址解析相对子清单。只有实际选中的、服务端
    // 无法探测的 HLS 需要把上游基址交给播放器，插件仍只收到本站菜单地址。
    if runner && let Some(link) = menu_link {
        return Ok(native_playback::direct_link(app, who, link)
            .await?
            .map(axum::Extension));
    }
    Ok(None)
}

pub(crate) fn playback_link(url: &str, play_id: &str) -> Result<String> {
    let mut parsed = net::valid_url(url)?;
    let fragment = parsed.fragment().unwrap_or("");
    let fragment = format!(
        "{fragment}{}tv-rust-play={play_id}",
        if fragment.is_empty() { "" } else { "&" }
    );
    parsed.set_fragment(Some(&fragment));
    Ok(parsed.to_string())
}

async fn source_file(
    app: &App,
    user: &str,
    e: &Episode,
    info: &probe::MediaInfo,
) -> Result<native::SourceFile> {
    let (fresh, _, source) = catalog::available(app, user, &e.id).await?;
    if fresh.url != e.url {
        return Err(Error::bad("播放地址已更新，请重新加载来源"));
    }
    Ok(native::SourceFile {
        source: native::SourceLine {
            source_id: source.id,
            source_name: source.name,
            line_name: e.line_name.clone(),
            line_order: e.line_order,
            selector: None,
        },
        media: media(e, info),
    })
}

async fn stream_list(
    app: &App,
    who: &native_playback::Session<'_>,
    reference: &str,
    refresh: bool,
) -> Result<native::StreamList> {
    let e = resolve_episode(app, who, reference).await?;
    let budget = Duration::from_secs(8);
    let wait = if refresh {
        budget
    } else {
        Duration::from_secs(3)
    };
    let files = source_choices_within(app, who, &e.id, refresh, budget, wait).await?;
    let choices = native_playback::list_sources(app, who, &e.id, &files).await?;
    let current = files
        .into_iter()
        .find(|file| file.media.id == e.id)
        .ok_or_else(Error::missing)?;
    let play = playback::latest(app, who, &e.id).await.ok();
    let hls = current.media.hls;
    if hls && *app.forbid_proxy.borrow() {
        let fresh = catalog::available(app, &who.user.id, &e.id).await?.0;
        native_playback::warm_direct_hls(app, who, &fresh);
    }
    let mode = play.as_ref().map(|play| play.mode.as_str()).unwrap_or(
        if hls && !*app.forbid_proxy.borrow() {
            "proxy"
        } else {
            "direct"
        },
    );
    Ok(native::StreamList {
        current,
        choices,
        mode: mode.to_owned(),
        pending: play.is_none(),
    })
}

/// 后台识别结束时把单集移出进行中集合，任务被取消或出错时同样生效。
struct Probing(App, String);
impl Drop for Probing {
    fn drop(&mut self) {
        self.0.probing.lock().unwrap().remove(&self.1);
    }
}

/// `budget` 限制来源发现与识别的总时间；`probe_wait` 是其中等待画质识别的最长时间。
/// 起播时只短暂等待，识别在后台继续并保存，下一次读取菜单时直接可用。
pub(crate) async fn source_choices_within(
    app: &App,
    who: &Identity,
    reference: &str,
    refresh: bool,
    budget: Duration,
    probe_wait: Duration,
) -> Result<Vec<native::SourceFile>> {
    let e = resolve_episode(app, who, reference).await?;
    let (_, current, _) = catalog::available(app, &who.user.id, &e.id).await?;
    // 原生列表一次返回。限制整个发现与识别的时间，慢源不能无限拖住播放界面。
    let deadline = Instant::now() + budget;
    let mut choices = BTreeMap::from([(e.id.clone(), e.clone())]);
    let discovery_limit = if budget >= Duration::from_secs(6) {
        Duration::from_secs(4)
    } else {
        Duration::from_secs(2)
    };
    let discovered = timeout_at(
        (Instant::now() + discovery_limit).min(deadline),
        catalog::playback_sources(app, &who.user.id, &current.id, true, refresh),
    )
    .await;
    let candidates = match discovered {
        Ok(Ok(value)) => value,
        _ => catalog::playback_sources(app, &who.user.id, &current.id, false, false).await?,
    };
    let mut ids = vec![current.id.clone()];
    ids.extend(
        candidates["items"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|item| text(item, "id"))
            .filter(|id| id != &current.id),
    );
    {
        let matched = stream::iter(ids.into_iter().map(|id| {
            let e = &e;
            let current = &current;
            async move {
                let target = catalog::detail(app, &who.user.id, &id, refresh).await?;
                let lines: BTreeMap<_, _> = catalog::episodes(app, &id)
                    .await?
                    .into_iter()
                    .map(|item| (item.line_order, item.line_name))
                    .collect();
                let mut episodes = Vec::new();
                for line in lines.into_values() {
                    let hint = catalog::switch_episode_hint(
                        app,
                        &who.user.id,
                        &target.id,
                        &current.id,
                        &e.id,
                        Some(&line),
                        0.0,
                    )
                    .await?;
                    if hint["matched"] == true {
                        episodes.push(text(&hint, "episode_id"));
                    }
                }
                Ok::<_, Error>(episodes)
            }
        }))
        .buffer_unordered(4)
        .flat_map(|result| stream::iter(result.unwrap_or_default()));
        // 按线路独立取链，单个插件地址失效或超时不会丢弃本片已就绪的其他线路。
        let prepare = matched
            .map(|id| async move { catalog::available(app, &who.user.id, &id).await })
            .buffer_unordered(4);
        tokio::pin!(prepare);
        while let Ok(Some(result)) = timeout_at(deadline, prepare.next()).await {
            if let Ok((episode, _, _)) = result
                && (choices.contains_key(&episode.id) || choices.len() < 100)
            {
                choices.insert(episode.id.clone(), episode);
            }
        }
    }
    // 识别结果过期后先沿用同一地址上一次的结论，重新识别完成再覆盖；
    // 菜单不会因为缓存到期而整体退回“画质待识别”。
    let mut info: HashMap<_, _> = choices
        .iter()
        .map(|(id, episode)| (id.clone(), probe::last_known(episode).unwrap_or_default()))
        .collect();
    // 缓存命中立即显示；剩余来源共享后台探测上限，给实际播放保留容量。
    // 识别任务独立于本次请求：慢源超过等待时间后继续识别并保存结果，
    // 不会每次打开菜单都从头再等一遍。
    {
        let (results, mut finished) = tokio::sync::mpsc::unbounded_channel();
        for episode in choices.values() {
            if !refresh && probe::cached(episode).is_some() {
                continue;
            }
            if !app.probing.lock().unwrap().insert(episode.id.clone()) {
                continue;
            }
            let guard = Probing(app.clone(), episode.id.clone());
            let (app, user, episode, results) = (
                app.clone(),
                who.user.id.clone(),
                episode.clone(),
                results.clone(),
            );
            tokio::spawn(async move {
                let measured = probe::source_quality(&app, &user, &episode, refresh, false).await;
                drop(guard);
                let _ = results.send((episode, measured));
            });
        }
        drop(results);
        let wait = deadline.min(Instant::now() + probe_wait);
        while let Ok(Some((episode, measured))) = timeout_at(wait, finished.recv()).await {
            match measured {
                Ok(measured) => {
                    info.insert(episode.id.clone(), measured);
                }
                // 确认是网页或图片的地址记下原因，后面据此从菜单中排除。
                Err(error) if error.1 == probe::WEB_PAGE || error.1 == probe::IMAGE => {
                    info.insert(
                        episode.id.clone(),
                        probe::MediaInfo {
                            kind: "video".into(),
                            warning: error.1,
                            ..Default::default()
                        },
                    );
                }
                Err(_) => {}
            }
        }
    }
    catalog::available(app, &who.user.id, &e.id).await?;
    let mut files = Vec::new();
    let mut choices: Vec<_> = choices.into_values().collect();
    // 禁止转发时已知加密的 HLS 无法直链播放，排到可播放来源之后。
    let forbidden = *app.forbid_proxy.borrow();
    // 飞牛把原生 HLS 的第一项当作原画，并用该项的选择码回传进度。
    // 详情页和起播菜单使用相同的顺序，其他来源仍按画质和可用性排序。
    let original_first = !forbidden && info[&e.id].kind == "hls";
    let source_health = catalog::source_health_ranks(app, &choices).await?;
    let health_rank = |episode: &Episode| source_health.get(&episode.film_id).copied().unwrap_or(1);
    choices.sort_by(|a, b| {
        if original_first && (a.id == e.id || b.id == e.id) {
            return (b.id == e.id).cmp(&(a.id == e.id));
        }
        (forbidden && info[&a.id].encrypted)
            .cmp(&(forbidden && info[&b.id].encrypted))
            .then(
                (forbidden && probe::client_direct_eligible(&info[&a.id], &a.url))
                    .cmp(&(forbidden && probe::client_direct_eligible(&info[&b.id], &b.url))),
            )
            .then(quality_rank(&info[&b.id]).cmp(&quality_rank(&info[&a.id])))
            .then_with(|| health_rank(a).cmp(&health_rank(b)))
            .then(a.id.cmp(&b.id))
    });
    for episode in choices {
        let measured = &info[&episode.id];
        if episode.id != e.id && !deliverable(&episode, measured, forbidden) {
            continue;
        }
        match source_file(app, &who.user.id, &episode, measured).await {
            Ok(value) => files.push(value),
            Err(error) if episode.id == e.id => return Err(error),
            Err(_) => continue,
        }
    }
    catalog::available(app, &who.user.id, &e.id).await?;
    let allowed: HashSet<_> = access::sources(app, &who.user.id)
        .await?
        .into_iter()
        .filter(|source| source.active())
        .map(|source| source.id)
        .collect();
    files.retain(|file| allowed.contains(&file.source.source_id));
    Ok(files)
}

// Runner 的图片加载器有时只发 mode Cookie。给同一登录和影片复用短期图片地址，
// 不把登录令牌交给服务插件或写入图片路径。带认证的旧地址仍按当前账号读取。
async fn poster_id(app: &App, who: &Identity, film: &str) -> Result<String> {
    if who.client == "web" {
        return Ok(film.to_owned());
    }
    let bucket = now() / 1800;
    let ticket = hash(format!("poster:{bucket}:{film}:{}", who.auth_hash));
    let id = format!("{film}~{ticket}");
    let key = format!("native-poster:{}", hash(&id));
    if app.cache_get(&key).await?.is_none() {
        app.cache_put(&key, &json!(who.auth_hash), 3600).await?;
    }
    Ok(id)
}

fn poster_film(id: &str) -> &str {
    id.split_once('~').map_or(id, |(film, _)| film)
}

async fn poster_with_ticket(app: &App, plugin: &str, id: &str) -> Result<Response> {
    let (film, _) = id.split_once('~').ok_or_else(Error::unauthorized)?;
    let key = format!("native-poster:{}", hash(id));
    let ticket = app.cache_get(&key).await?.ok_or_else(Error::unauthorized)?;
    let who =
        auth::identity_for_hash(app, ticket.as_str().ok_or_else(Error::unauthorized)?).await?;
    if who.client != plugin {
        return Err(Error::unauthorized());
    }
    crate::api::poster(app, &who.user.id, film)
        .await
        .map(private)
}

async fn source_poster(app: &App, who: &Identity, path: &str) -> Result<Response> {
    let id = path.split('/').next().ok_or_else(Error::missing)?;
    let view = source_season_info(app, id)
        .await?
        .ok_or_else(Error::missing)?;
    let (e, f, _) = catalog::available(app, &who.user.id, &text(&view, "episode_id")).await?;
    if e.film_id != text(&view, "film_id") || e.line_name != text(&view, "line_name") {
        return Err(Error::missing());
    }
    crate::api::poster(app, &who.user.id, &f.id).await
}
pub(crate) async fn validate_item_media(
    app: &App,
    who: &Identity,
    item: &str,
    e: &Episode,
) -> Result<()> {
    if item.is_empty() || item == e.id || item == e.film_id || item == season(&e.film_id) {
        return Ok(());
    }
    if let Some(matched) = identity::matches_episode(app, item, e).await? {
        return if matched {
            Ok(())
        } else {
            Err(Error::bad("播放来源与原单集不匹配，请重新选集"))
        };
    }
    if let Some(view) = source_season_info(app, item).await?
        && text(&view, "film_id") == e.film_id
        && text(&view, "line_name") == e.line_name
    {
        return Ok(());
    }
    let original = resolve_episode(app, who, item).await?;
    let hint = catalog::switch_episode_hint(
        app,
        &who.user.id,
        &e.film_id,
        &original.film_id,
        &original.id,
        Some(&e.line_name),
        0.0,
    )
    .await?;
    if hint["matched"] != true || text(&hint, "episode_id") != e.id {
        return Err(Error::bad("播放来源与原单集不匹配，请重新选集"));
    }
    Ok(())
}
pub(crate) async fn finish_source_switch(
    app: &App,
    who: &Identity,
    f: &Film,
    play_id: &str,
) -> Result<()> {
    let current = playback::owned(app, who, play_id).await?;
    let ids = catalog::history_film_ids(app, &who.user.id, &f.id).await?;
    let mut query = sqlx::QueryBuilder::<sqlx::Sqlite>::new("SELECT * FROM plays WHERE auth_hash=");
    query
        .push_bind(&who.auth_hash)
        .push(" AND user_id=")
        .push_bind(&who.user.id)
        .push(" AND ended=0 AND id<>")
        .push_bind(play_id)
        .push(" AND seq<")
        .push_bind(current.seq)
        .push(" AND film_id IN (");
    let mut films = query.separated(",");
    for id in &ids {
        films.push_bind(id);
    }
    query.push(")");
    let previous = query
        .build_query_as::<playback::Play>()
        .fetch_all(&app.db)
        .await?;
    for p in previous {
        playback::supersede(app, &p).await?;
    }
    Ok(())
}

async fn search_rows(
    app: &App,
    who: &Identity,
    query: &str,
    page: i64,
    size: Option<usize>,
    filters: &Value,
) -> Result<native::CatalogPage> {
    // 按每轮十部估算补查量，预算只随页长增加，命中缓存的前页不占额度。
    let budget = size.unwrap_or(1).div_ceil(10).max(4);
    let mut remaining = budget;
    let user = &who.user.id;
    let (kinds, watched) = list_filters(filters);
    let page_range = |len: usize| (page as usize - 1) * len..page as usize * len;
    let mut range = size.map(page_range);
    let mut seen = HashSet::new();
    let mut selected = Vec::new();
    let mut total = 0;
    let mut more = false;
    for upstream in 1..=500 {
        let mode = catalog::SearchMode::Paged {
            remaining: &mut remaining,
        };
        let mut result = catalog::search_inner(app, user, query, upstream, None, mode).await?;
        if result["sources"].as_array().is_some_and(|sources| {
            !sources.is_empty() && sources.iter().all(|source| source["ok"] != true)
        }) {
            return Err(Error::unavailable("可用视频源暂时无法搜索，请稍后重试"));
        }
        more = result["has_more"] == true;
        let before = total;
        for value in result["items"].as_array_mut().into_iter().flatten() {
            let film: Film =
                serde_json::from_value(value.take()).map_err(|_| Error::bad("搜索结果格式无效"))?;
            if !seen.insert(identity::key(&film))
                || (!kinds.is_empty() && !kinds.contains(film.kind.as_str()))
            {
                continue;
            }
            if let Some(watched) = watched
                && is_watched(app, user, &identity::work(app, &film).await?.id).await? != watched
            {
                continue;
            }
            // 没有 page_size 的老客户端按原上游页读取；指定页长时在去重后取连续区间。
            if range
                .as_ref()
                .map_or(upstream == page, |range| range.contains(&total))
            {
                selected.push(film.id);
            }
            total += 1;
        }
        // 小页来源在首轮预算内凑不满一页时，以实际可见作品数为页长。
        // 每次翻页都在相同的上游页重算这个边界，避免跳过短页之后的作品。
        if upstream as usize == budget && size.is_some_and(|size| total < size) {
            range = Some(page_range(total));
        }
        if !more
            || range
                .as_ref()
                .map_or(upstream == page, |range| total >= range.end)
        {
            break;
        }
        // 部分来源忽略 pg 并反复返回首页，避免在已取得结果时因这些来源拖垮搜索。
        if remaining == 0 && total == before && !selected.is_empty() {
            break;
        }
    }
    let mut items = Vec::with_capacity(selected.len());
    for id in selected {
        let film = catalog::film(app, &id).await?;
        items.push(row(app, who, &film, None, false).await?);
    }
    // 飞牛按请求页长判断是否还能翻页。短页也要给出下一页入口，结束时返回精确总数。
    if more && !items.is_empty() {
        total = total.max(page as usize * size.unwrap_or_default()) + 1;
    }
    Ok(native::CatalogPage { items, total })
}

async fn library_films(app: &App, user: &str, favorites: bool) -> Result<Vec<Film>> {
    let query = if favorites {
        "SELECT f.* FROM films f JOIN favorites fav ON fav.film_id=f.id WHERE fav.user_id=? ORDER BY f.id"
    } else {
        "SELECT f.* FROM films f WHERE f.id IN (SELECT film_id FROM favorites WHERE user_id=?1 \
         UNION SELECT film_id FROM progress WHERE user_id=?1) ORDER BY f.id"
    };
    let mut films: Vec<Film> = sqlx::query_as(query).bind(user).fetch_all(&app.db).await?;
    let mut works = HashSet::new();
    films.retain(|film| works.insert(identity::key(film)));
    Ok(films)
}

fn watched_flag(value: &Value) -> Option<bool> {
    match value {
        Value::Bool(value) => Some(*value),
        Value::Number(value) if value.as_i64() == Some(0) => Some(false),
        Value::Number(value) if value.as_i64() == Some(1) => Some(true),
        Value::String(value) if value.trim() == "0" => Some(false),
        Value::String(value) if value.trim() == "1" => Some(true),
        _ => None,
    }
}

fn list_filters(v: &Value) -> (HashSet<&str>, Option<bool>) {
    let kinds = v["tags"]["type"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .flat_map(|kind| kind.split(','))
        .map(str::trim)
        .collect();
    let watched = [
        &v["is_watched"],
        &v["watched"],
        &v["tags"]["is_watched"],
        &v["tags"]["watched"],
    ]
    .into_iter()
    .find_map(|value| match value.as_array().map(Vec::as_slice) {
        Some([flag]) => watched_flag(flag),
        _ => watched_flag(value),
    });
    (kinds, watched)
}

async fn list(
    app: &App,
    who: &Identity,
    v: &Value,
    favorites: bool,
) -> Result<native::CatalogPage> {
    let query = text(v, "q");
    let ancestor = text(v, "ancestor_guid");
    let page = v["page"].as_i64().unwrap_or(1).clamp(1, 500);
    let size = v["page_size"].as_i64().unwrap_or(50).clamp(1, 128);
    let mut rows = Vec::new();
    let mut search_total = None;
    if !query.trim().is_empty() && !favorites {
        let search = search_rows(app, who, &query, page, Some(size as usize), v).await?;
        search_total = Some(search.total);
        rows = search.items;
    } else if !ancestor.is_empty() && ancestor != library("Movie") && ancestor != library("TV") {
        let f = authorized_film(app, who, &ancestor).await?;
        let f = catalog::detail(app, &who.user.id, &f.id, false).await?;
        if ancestor == f.id
            || identity::find(app, &ancestor)
                .await?
                .is_some_and(|work| work.id == ancestor)
        {
            rows.push(row(app, who, &f, None, true).await?);
        } else {
            rows = episode_rows(app, who, &f, &ancestor).await?;
        }
    } else {
        for f in library_films(app, &who.user.id, favorites).await? {
            if ancestor.is_empty() || ancestor == library(&f.kind) {
                let work = identity::work(app, &f).await?;
                let selected = identity::preferred(app, who, &work).await.unwrap_or(f);
                rows.push(row(app, who, &selected, None, false).await?);
            }
        }
    }
    if search_total.is_none() {
        let (kinds, watched) = list_filters(v);
        rows.retain(|row| {
            (kinds.is_empty() || kinds.contains(row.kind.as_str()))
                && watched.is_none_or(|value| row.watched == value)
        });
    }
    if favorites && !query.is_empty() {
        let query = query.to_lowercase();
        rows.retain(|r| r.title.to_lowercase().contains(&query));
    }
    let sort_field = |key: &str| {
        v[key]
            .as_str()
            .or_else(|| v["tags"][key].as_str())
            .unwrap_or_default()
            .trim()
    };
    let column = sort_field("sort_column");
    if matches!(
        column,
        "sort_title" | "release_date" | "air_date" | "year" | "create_time"
    ) {
        let descending = !sort_field("sort_type").eq_ignore_ascii_case("ASC");
        rows.sort_by(|left, right| {
            let order = match column {
                "release_date" | "air_date" | "year" => left.year.cmp(&right.year),
                "create_time" => left.updated_at.cmp(&right.updated_at),
                _ => left.title.cmp(&right.title),
            };
            let order = if descending { order.reverse() } else { order };
            order
                .then_with(|| left.episode_number.cmp(&right.episode_number))
                .then_with(|| left.title.cmp(&right.title))
                .then_with(|| left.id.cmp(&right.id))
        });
    } else if search_total.is_none() {
        if rows.iter().all(|row| row.kind == "Episode") {
            rows.sort_by_key(|row| row.episode_number);
        } else {
            rows.sort_by(|left, right| left.title.cmp(&right.title));
        }
    }
    if let Some(total) = search_total {
        return Ok(native::CatalogPage { items: rows, total });
    }
    let total = rows.len();
    let start = ((page - 1) * size) as usize;
    Ok(native::CatalogPage {
        items: rows.into_iter().skip(start).take(size as usize).collect(),
        total,
    })
}

/// 旧版调用方仍通过同一插件网关进入飞牛服务。
pub async fn handle(
    axum::extract::State(app): axum::extract::State<App>,
    request: Request,
) -> Response {
    crate::gateway::forward(&app, "fntv", request)
        .await
        .unwrap_or_else(IntoResponse::into_response)
}

fn libraries() -> [native::Library; 2] {
    ["Movie", "TV"].map(|kind| native::Library {
        id: library(kind),
        kind: kind.to_owned(),
    })
}

/// 只消费网关为当前请求保存的正文和鉴权头，插件无法直接指定用户或会话。
pub(crate) async fn execute(
    app: &App,
    request: Request,
    action: Value,
    plugin: &str,
) -> Result<Response> {
    let action: Action =
        serde_json::from_value(action).map_err(|_| Error::bad("原生客户端操作无效"))?;
    let method = request.method().clone();
    let headers = request.headers().clone();
    if action == Action::Login && method == Method::POST {
        let bytes = to_bytes(request.into_body(), 16 * 1024)
            .await
            .map_err(|_| Error::bad("请求过大"))?;
        let v: Value = serde_json::from_slice(&bytes).map_err(|_| Error::bad("登录请求无效"))?;
        let (token, _) = auth::login_for(
            app,
            &text(&v, "username"),
            &text(&v, "password"),
            Some(plugin),
        )
        .await?;
        let mut response = data(json!({"code":0, "msg":"", "data":{"token":token}}));
        response
            .headers_mut()
            .insert("cache-control", "no-store".parse().unwrap());
        return Ok(private(response));
    }
    if matches!(method, Method::GET | Method::HEAD)
        && !headers.contains_key("authorization")
        && auth::token(&headers).is_none()
    {
        match &action {
            Action::Poster { id } => return poster_with_ticket(app, plugin, id).await,
            Action::PosterByPath => {
                let path = url::form_urlencoded::parse(
                    request.uri().query().unwrap_or_default().as_bytes(),
                )
                .find(|(key, _)| key == "path")
                .ok_or_else(Error::unauthorized)?;
                let id = path
                    .1
                    .strip_prefix("/tv-poster/")
                    .ok_or_else(Error::unauthorized)?;
                return poster_with_ticket(app, plugin, id).await;
            }
            _ => {}
        }
    }
    let who = native_playback::Session {
        plugin,
        identity: auth::identity(app, &headers).await?,
    };
    if matches!(method, Method::GET | Method::HEAD) {
        return read(app, &who, request, action).await;
    }
    let bytes = to_bytes(request.into_body(), 32 * 1024)
        .await
        .map_err(|_| Error::bad("请求过大"))?;
    let v: Value = if bytes.is_empty() {
        json!({})
    } else {
        serde_json::from_slice(&bytes).map_err(|_| Error::bad("协议请求无效"))?
    };
    match action {
        Action::Logout => {
            sqlx::query("DELETE FROM auth_sessions WHERE token_hash=?")
                .bind(&who.auth_hash)
                .execute(&app.db)
                .await?;
            Ok(data(true))
        }
        Action::Items | Action::Favorites => Ok(data(
            list(app, &who, &v, action == Action::Favorites).await?,
        )),
        Action::People { id } if method == Method::POST => {
            let film = authorized_film(app, &who, &id).await?;
            let mut people = Vec::new();
            for (role, names) in [("director", &film.director), ("actor", &film.actor)] {
                let mut seen = HashSet::new();
                for name in names
                    .split([',', '，', '、', '/', ';', '；', '\n'])
                    .map(str::trim)
                {
                    if !matches!(name, "" | "未知" | "暂无" | "不详") && seen.insert(name) {
                        people.push(native::Person {
                            id: guid(&["fntv-person", &film.id, role, name]),
                            name: name.to_owned(),
                            role: role.to_owned(),
                        });
                    }
                }
            }
            let page = v["page"].as_u64().unwrap_or(1).clamp(1, 500) as usize;
            let size = v["page_size"].as_u64().unwrap_or(200).clamp(1, 200) as usize;
            let offset = (page - 1) * size;
            Ok(data(native::PersonPage {
                total: people.len(),
                people: people.into_iter().skip(offset).take(size).collect(),
                offset,
            }))
        }
        Action::GetPreference | Action::SetPreference => {
            let key = format!("{}:{}", text(&v, "mdb_guid"), text(&v, "key"));
            if key.len() > 512 {
                return Err(Error::bad("偏好键过长"));
            }
            if action == Action::GetPreference {
                let saved: Option<String> =
                    sqlx::query_scalar("SELECT value FROM preferences WHERE user_id=? AND key=?")
                        .bind(&who.user.id)
                        .bind(&key)
                        .fetch_optional(&app.db)
                        .await?;
                return Ok(data(saved.map(
                    |value| json!({"key":v["key"], "library_id":v["mdb_guid"], "value":value}),
                )));
            }
            sqlx::query("INSERT INTO preferences VALUES(?,?,?) ON CONFLICT(user_id,key) DO UPDATE SET value=excluded.value").bind(&who.user.id).bind(key).bind(text(&v,"value")).execute(&app.db).await?;
            Ok(data(true))
        }
        Action::Stop => {
            let link = text(&v, "play_link");
            if native_playback::quit(app, &who, &link).await? {
                return Ok(data(true));
            }
            let p:Option<playback::Play>=sqlx::query_as("SELECT * FROM plays WHERE auth_hash=? AND native_link_hash=? ORDER BY seq DESC LIMIT 1").bind(&who.auth_hash).bind(hash(link)).fetch_optional(&app.db).await?;
            if let Some(p) = p {
                playback::end(app, &p).await?;
            }
            Ok(data(true))
        }
        Action::Streams { id: None } => {
            let reference = ["guid", "item_guid", "media_guid"]
                .into_iter()
                .map(|key| text(&v, key))
                .find(|id| !id.is_empty())
                .ok_or_else(|| Error::bad("请选择要读取的单集"))?;
            Ok(data(
                stream_list(app, &who, &reference, v["refresh"] == true).await?,
            ))
        }
        Action::Control => {
            let reply = native_playback::rpc(app, &who, &v).await?;
            let link = reply.as_ref().and_then(|value| value["link"].as_str());
            let delivery = playback_delivery(app, &who, runner_direct(app, &headers), link).await?;
            Ok((delivery, Json(reply)).into_response())
        }
        Action::RemoveHistory if method == Method::DELETE => {
            change_item(app, &who, &v, action, method).await
        }
        Action::Favorite | Action::Watched => change_item(app, &who, &v, action, method).await,
        Action::Record | Action::Prepare | Action::Stream | Action::Start
            if method != Method::DELETE =>
        {
            play(app, &who, &headers, action, v).await
        }
        _ => Err(Error::missing()),
    }
}

async fn read(
    app: &App,
    who: &native_playback::Session<'_>,
    request: Request,
    action: Action,
) -> Result<Response> {
    let method = request.method().clone();
    let headers = request.headers().clone();
    let query = url::form_urlencoded::parse(request.uri().query().unwrap_or("").as_bytes())
        .into_owned()
        .collect::<std::collections::HashMap<_, _>>();
    match &action {
        Action::Search => {
            let q = query.get("q").map(String::as_str).unwrap_or("");
            if q.trim().is_empty() {
                return Ok(data(json!([])));
            }
            let page = query
                .get("page")
                .and_then(|value| value.parse::<i64>().ok())
                .unwrap_or(1)
                .clamp(1, 500);
            let size = query
                .get("page_size")
                .and_then(|value| value.parse::<i64>().ok())
                .map(|size| size.clamp(1, 128) as usize);
            Ok(data(
                search_rows(app, who, q, page, size, &Value::Null)
                    .await?
                    .items,
            ))
        }
        Action::Identify => {
            let server_id = native_playback::origin(app, &headers)
                .ok()
                .map(|origin| guid(&["server", &origin]).replace('-', ""));
            Ok(data(json!({
                "id": who.user.id, "username": who.user.username, "admin": who.user.admin,
                "server_id": server_id
            })))
        }
        Action::Libraries => Ok(data(libraries())),
        Action::Summary => {
            let films = library_films(app, &who.user.id, false).await?;
            let movies = films.iter().filter(|film| film.kind == "Movie").count();
            let series = films.iter().filter(|film| film.kind == "TV").count();
            Ok(data(
                json!({"movies": movies, "series": series, "movies_id": library("Movie"), "series_id": library("TV")}),
            ))
        }
        Action::ContinueWatching => {
            let items = catalog::continue_watching_with_limit(app, &who.user.id, 100).await?;
            let mut rows = Vec::with_capacity(items.len());
            for item in items {
                let episode = catalog::episode(app, &text(&item["progress"], "episode_id")).await?;
                let film = catalog::film(app, &episode.film_id).await?;
                rows.push(row(app, who, &film, Some(&episode), false).await?);
            }
            Ok(data(rows))
        }
        Action::Library { id } => libraries()
            .into_iter()
            .find(|lib| &lib.id == id)
            .map(data)
            .ok_or_else(Error::missing),
        Action::Item { id } => {
            if let Some(lib) = libraries().into_iter().find(|lib| &lib.id == id) {
                return Ok(data(native::CatalogEntry::Library(lib)));
            }
            let f = authorized_film(app, who, id).await?;
            let f = catalog::detail(app, &who.user.id, &f.id, false)
                .await
                .unwrap_or(f);
            access::require_source(app, &who.user.id, &f.source_id).await?;
            if let Some(view) = source_season_info(app, id).await? {
                let e = resolve_episode(app, who, id).await?;
                if e.line_name != text(&view, "line_name") {
                    return Err(Error::bad("该播放线路已更新，请重新选择来源"));
                }
                return Ok(data(native::CatalogEntry::Item(Box::new(
                    row(app, who, &f, None, true).await?,
                ))));
            }
            let e = if identity::episode_work(app, id).await?.is_some() {
                Some(resolve_episode(app, who, id).await?)
            } else {
                catalog::episode(app, id).await.ok()
            };
            let is_season = *id == season(&f.id)
                || identity::find(app, id)
                    .await?
                    .is_some_and(|work| work.season_id == *id);
            Ok(data(native::CatalogEntry::Item(Box::new(
                row(app, who, &f, e.as_ref(), is_season).await?,
            ))))
        }
        Action::Seasons { id } | Action::Episodes { id } => {
            let film = authorized_film(app, who, id).await?;
            let f = catalog::detail(app, &who.user.id, &film.id, false).await?;
            if matches!(action, Action::Seasons { .. }) {
                return Ok(data([row(app, who, &f, None, true).await?]));
            }
            Ok(data(episode_rows(app, who, &f, id).await?))
        }
        Action::Streams { id: Some(id) } => Ok(data(
            stream_list(app, who, id, query.get("refresh").is_some_and(|v| v == "1")).await?,
        )),
        Action::Media { id } => {
            let e = resolve_episode(app, who, id).await?;
            if let Some(response) =
                native_playback::range(app, who, &e, &query, method.clone(), headers.clone())
                    .await?
            {
                return Ok(private(response));
            }
            catalog::available(app, &who.user.id, &e.id).await?;
            let mut p = playback::latest(app, who, &e.id).await?;
            if p.mode == "direct" {
                // 原生文件入口也是客户端“NAS 代理播放”的重试通道。
                // 只为该会话建立安全转发，仍遵守全局禁止转发设置。
                playback::fallback(app, who, &p.id, "manual").await?;
                p = playback::get(app, &p.id).await?;
            }
            native_playback::proxy_menu(
                app,
                who,
                &e,
                &native_playback::origin(app, &headers)?,
                &p.id,
            )
            .await?;
            let id = playback::asset(app, &p, &e.url).await?;
            playback::proxy_play(app, &p, None, &id, method, headers)
                .await
                .map(private)
        }
        Action::Poster { id } => crate::api::poster(app, &who.user.id, poster_film(id))
            .await
            .map(private),
        Action::SourcePoster { id } => source_poster(app, who, id).await.map(private),
        Action::PosterByPath => {
            let image = query.get("path").ok_or_else(Error::missing)?;
            if let Some(id) = image.strip_prefix("/fntv-source-poster/") {
                source_poster(app, who, id).await.map(private)
            } else if let Some(id) = image.strip_prefix("/tv-poster/") {
                crate::api::poster(app, &who.user.id, poster_film(id))
                    .await
                    .map(private)
            } else {
                Err(Error::missing())
            }
        }
        _ => Err(Error::missing()),
    }
}

fn reference(v: &Value) -> (String, String) {
    let media = text(v, "media_guid");
    let item = text(v, "item_guid");
    let reference = if media.is_empty() {
        item.clone()
    } else {
        media
    };
    (item, reference)
}

async fn is_watched(app: &App, user: &str, item: &str) -> Result<bool> {
    let mut connection = app.db.acquire().await?;
    let sources: Vec<String> = sqlx::query_scalar(
        "SELECT DISTINCT f.source_id FROM fntv_watched w JOIN films f ON f.id=w.film_id \
         WHERE w.user_id=? AND w.item_id=?",
    )
    .bind(user)
    .bind(item)
    .fetch_all(&mut *connection)
    .await?;
    for source in sources {
        if access::source_allowed_on(&mut connection, user, &source).await? {
            return Ok(true);
        }
    }
    Ok(false)
}

async fn change_watched(app: &App, who: &Identity, v: &Value, method: Method) -> Result<()> {
    if !matches!(method, Method::POST | Method::PUT | Method::DELETE) {
        return Err(Error::bad("已看状态需要 POST、PUT 或 DELETE"));
    }
    let watched = method != Method::DELETE
        && watched_flag(&v["watched"])
            .or_else(|| watched_flag(&v["is_watched"]))
            .unwrap_or(true);
    let mut media = text(v, "media_guid");
    let target = ["item_guid", "guid"]
        .into_iter()
        .map(|key| text(v, key))
        .find(|id| !id.is_empty())
        .unwrap_or_else(|| media.clone());
    if target.is_empty() {
        return Err(Error::bad("请选择要标记的条目"));
    }
    let f = authorized_film(app, who, &target).await?;
    let work = identity::work(app, &f).await?;
    // 单集用统一集号身份；电影、作品和季保留各自的目录身份。
    let item = if f.kind != "TV" || target == work.id || target == f.id {
        work.id.clone()
    } else if target == work.season_id
        || target == season(&f.id)
        || source_season_info(app, &target).await?.is_some()
    {
        work.season_id.clone()
    } else if let Some((_, number)) = identity::episode_work(app, &target).await? {
        // Runner 只发 item_guid 时，缺集由其他来源补齐的单集必须关联实际提供它的来源。
        if watched && (media.is_empty() || media == target) {
            media = work_episodes(app, who, &f)
                .await?
                .into_iter()
                .find(|episode| catalog::episode_number(&episode.title) == Some(number))
                .ok_or_else(Error::missing)?
                .id;
        }
        target.clone()
    } else {
        let episode = catalog::episode(app, &target).await?;
        identity::episode_guid(app, &f, &episode).await?
    };
    let resolved = if media.is_empty() || media == target {
        f.clone()
    } else {
        let e = catalog::episode(app, &media).await?;
        let media_film = catalog::film(app, &e.film_id).await?;
        access::require_source(app, &who.user.id, &media_film.source_id).await?;
        if identity::key(&media_film) != work.group_key
            || (item != work.id
                && item != work.season_id
                && identity::episode_guid(app, &media_film, &e).await? != item)
        {
            return Err(Error::bad("媒体与要标记的条目不匹配"));
        }
        media_film
    };
    let user = &who.user.id;
    let mut tx = app.db.begin_with("BEGIN IMMEDIATE").await?;
    if !access::source_allowed_on(&mut tx, user, &f.source_id).await?
        || (resolved.source_id != f.source_id
            && !access::source_allowed_on(&mut tx, user, &resolved.source_id).await?)
    {
        return Err(Error::denied(access::UNAUTHORIZED_SOURCE));
    }
    if watched {
        sqlx::query("INSERT OR IGNORE INTO fntv_watched(user_id,item_id,film_id) VALUES(?,?,?)")
            .bind(user)
            .bind(&item)
            .bind(&resolved.id)
            .execute(&mut *tx)
            .await?;
    } else {
        // 同一条目可能在多个来源留下标记，清除后恢复来源授权也不应重新出现。
        sqlx::query("DELETE FROM fntv_watched WHERE user_id=? AND item_id=?")
            .bind(user)
            .bind(&item)
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    Ok(())
}

async fn change_item(
    app: &App,
    who: &Identity,
    v: &Value,
    action: Action,
    method: Method,
) -> Result<Response> {
    let (_, id) = reference(v);
    let reference = id.as_str();
    if action == Action::RemoveHistory {
        if reference.is_empty() {
            return Err(Error::bad("请选择要移除的观看记录"));
        }
        let f = resolve_film(app, reference).await?;
        playback::remove_history(app, &who.user.id, &[f.id]).await?;
        return Ok(data(true));
    }
    if action == Action::Favorite {
        if !matches!(method, Method::PUT | Method::DELETE) {
            return Err(Error::bad("收藏需要 PUT 或 DELETE"));
        }
        let f = if method == Method::PUT {
            authorized_film(app, who, reference).await?
        } else {
            resolve_film(app, reference).await?
        };
        if method == Method::PUT {
            catalog::favorite(app, &who.user.id, &f.id, true).await?;
        } else {
            let work = identity::work(app, &f).await?;
            let members = identity::members(app, &work.group_key).await?;
            let mut tx = app.db.begin_with("BEGIN IMMEDIATE").await?;
            for film in members {
                sqlx::query("DELETE FROM favorites WHERE user_id=? AND film_id=?")
                    .bind(&who.user.id)
                    .bind(&film.id)
                    .execute(&mut *tx)
                    .await?;
            }
            tx.commit().await?;
        }
        return Ok(data(true));
    }
    change_watched(app, who, v, method).await?;
    Ok(data(true))
}

async fn play(
    app: &App,
    who: &native_playback::Session<'_>,
    headers: &axum::http::HeaderMap,
    action: Action,
    v: Value,
) -> Result<Response> {
    let (item, id) = reference(&v);
    let reference = id.as_str();
    if action == Action::Record {
        if v["ts"].as_f64() == Some(0.0)
            && (v["play_link"].is_null() || v["play_link"].as_str() == Some(""))
        {
            // 继续观看的“从头开始播放”发生在新会话签发之前。
            let e = match catalog::episode(app, reference).await {
                Ok(e) => e,
                Err(error) if error.0 == axum::http::StatusCode::NOT_FOUND => {
                    resolve_episode(app, who, reference).await?
                }
                Err(error) => return Err(error),
            };
            validate_item_media(app, who, &item, &e).await?;
            playback::reset_position(app, who, &e).await?;
            return Ok(data(true));
        }
        if native_playback::record(app, who, &v).await? {
            return Ok(data(true));
        }
    }
    let mut e = resolve_episode(app, who, reference).await?;
    let selection = if matches!(action, Action::Stream | Action::Start) {
        native_playback::selected(
            app,
            who,
            &e,
            &v,
            action == Action::Start,
            runner_direct(app, headers),
        )
        .await?
    } else {
        None
    };
    if let Some((target, _)) = &selection {
        e = target.clone();
    } else {
        validate_item_media(app, who, &item, &e).await?;
    }
    catalog::available(app, &who.user.id, &e.id).await?;
    if action == Action::Record && v["play_link"].as_str().is_none_or(str::is_empty) {
        return Err(Error::bad("播放关联标识无效"));
    }
    let prepares = selection.is_none() && matches!(action, Action::Prepare | Action::Stream);
    let mut info = match probe::get(app, &e).await {
        Ok(info) => info,
        // 当前来源确认是网页或图片时先保留原因，交给起播准备寻找同集的可用来源；
        // 找不到替代时仍以这个原因拒绝起播。
        Err(error) if prepares && (error.1 == probe::WEB_PAGE || error.1 == probe::IMAGE) => {
            probe::MediaInfo {
                kind: "video".into(),
                warning: error.1,
                ..Default::default()
            }
        }
        Err(error) => return Err(error),
    };
    let mut preparation_notice = None;
    let mut preparation_from = None;
    let mut prepared_for_client = false;
    if prepares {
        let original = e.clone();
        (e, info, preparation_notice, prepared_for_client) =
            native_playback::prepare_start(app, who, &e, &info, v["media_guid"] == e.id).await?;
        // 缓存提示不代表再次换源，只承接本次真正换源前的单集位置。
        if action == Action::Prepare && e.id != original.id {
            preparation_from = Some(original);
        }
        validate_item_media(app, who, &item, &e).await?;
    }
    let f = catalog::film(app, &e.film_id).await?;
    let mut client_only = prepared_for_client;
    if action != Action::Record {
        if !client_only && probe::client_direct_eligible(&info, &e.url) {
            client_only = native_playback::client_only_delivery(app, who, &e).await?;
        }
        probe::require_native_available(&info, &e.url, client_only && *app.forbid_proxy.borrow())?;
    }
    native_playback::current_episode(app, &who.user.id, &e).await?;
    match action {
        Action::Prepare => {
            let prior: Option<(String, f64, i64)> = sqlx::query_as(
                "SELECT episode_id,position,updated_at FROM progress WHERE user_id=? AND film_id=?",
            )
            .bind(&who.user.id)
            .bind(&f.id)
            .fetch_optional(&app.db)
            .await?;
            let mut ts = 0.0;
            let mut target_updated_at = None;
            if let Some((previous, position, updated_at)) = prior {
                let same_episode = previous == e.id || {
                    let hint = catalog::switch_episode_hint(
                        app,
                        &who.user.id,
                        &f.id,
                        &f.id,
                        &previous,
                        Some(&e.line_name),
                        position,
                    )
                    .await?;
                    hint["matched"] == true && text(&hint, "episode_id") == e.id
                };
                if same_episode {
                    ts = position;
                    target_updated_at = Some(updated_at);
                }
            }
            let mut resumed = false;
            if let Some(original) = preparation_from {
                let prior: Option<(f64, i64)> = sqlx::query_as(
                    "SELECT position,updated_at FROM progress WHERE user_id=? AND film_id=? AND episode_id=?",
                )
                .bind(&who.user.id)
                .bind(&original.film_id)
                .bind(&original.id)
                .fetch_optional(&app.db)
                .await?;
                // 先按记录位置排除片尾，避免回退后把已看完的内容误作续播。
                if let Some((position, updated_at)) = prior
                    && target_updated_at.is_none_or(|target| updated_at > target)
                    && (info.duration <= 0.0 || position < (info.duration - 30.0).max(0.0))
                {
                    ts = (position - 5.0).max(0.0);
                    resumed = true;
                }
            }
            if info.duration > 0.0 {
                ts = ts.min(info.duration);
            }
            if resumed && let Some(notice) = preparation_notice.as_mut() {
                let seconds = ts as u64;
                notice.push_str(&format!(
                    "，并从原来源的 {} 分 {} 秒继续",
                    seconds / 60,
                    seconds % 60
                ));
                native_playback::update_preparation_notice(app, who, &e.id, notice).await?;
            }
            let item = row(app, who, &f, Some(&e), false).await?;
            Ok(data(native::PlaybackInfo {
                item,
                media: media(&e, &info),
                position: ts as u64,
            }))
        }
        Action::Stream => {
            // 手动为当前飞牛会话选择的转发只应用于该次播放；普通新播放仍优先直链。
            let previous = playback::latest(app, who, &e.id).await.ok().filter(|p| {
                selection.is_some()
                    || !p.recording_disabled
                        && p.mode == "proxy"
                        && p.state == "fallback"
                        && !*app.forbid_proxy.borrow()
            });
            let (delivered, play_id) = if let Some(ref p) = previous {
                if let Some((_, link)) = &selection {
                    (link.clone(), p.id.clone())
                } else {
                    playback::proxy_allowed(app, p).await?;
                    let access = random();
                    sqlx::query("UPDATE plays SET access_hash=? WHERE id=?")
                        .bind(hash(&access))
                        .bind(&p.id)
                        .execute(&app.db)
                        .await?;
                    let asset = playback::asset(app, p, &e.url).await?;
                    let base = native_playback::origin(app, headers)?;
                    playback::event(app, p, "proxy_issued", "已为飞牛当前播放交付转发地址").await?;
                    (
                        format!("{}/media/{access}/{asset}", base.trim_end_matches('/')),
                        p.id.clone(),
                    )
                }
            } else {
                let started = playback::start_native(app, who, &e.id, client_only).await?;
                let play_id = text(&started, "id");
                // 飞牛 STRM 以交付的 URL 作为 play_link。片段给每次播放独立身份，
                // 不改变上游 HTTP 地址或签名，也不会将本站凭据交给视频源。
                (playback_link(&e.url, &play_id)?, play_id)
            };
            // 选源时 activate 已按菜单和播放 ID 绑定，保留它用于后续进度和缓存分片。
            sqlx::query("UPDATE plays SET native_link_hash=COALESCE(?,native_link_hash),state=CASE WHEN mode='proxy' AND state='fallback' THEN 'issued' ELSE state END WHERE id=?")
                .bind(selection.is_none().then(|| hash(&delivered)))
                .bind(&play_id)
                .execute(&app.db)
                .await?;
            finish_source_switch(app, who, &f, &play_id).await?;
            let mut current = source_file(app, &who.user.id, &e, &info).await?;
            let menu = if let Some((_, link)) = &selection {
                native_playback::payload_for_link(app, who, link).await?
            } else {
                native_playback::stream_menu(
                    app,
                    who,
                    &e,
                    &native_playback::origin(app, headers)?,
                    &play_id,
                    client_only,
                )
                .await?
            };
            let mut play = playback::get(app, &play_id).await?;
            let link = menu
                .as_ref()
                .and_then(|menu| menu.options.get(menu.selected))
                .and_then(|option| option.link.as_deref());
            let runner = runner_direct(app, headers);
            let delivery = playback_delivery(app, who, runner, link).await?;
            // Runner 交付前重试时清单可能已经恢复。只撤销本次兜底提示，保留自动换源说明。
            if runner && delivery.is_none() && client_only {
                current.media.client_only = false;
                if prepared_for_client {
                    preparation_notice = None;
                }
            }
            if let Some(notice) = &preparation_notice {
                playback::event(
                    app,
                    &play,
                    if prepared_for_client {
                        "client_direct_issued"
                    } else {
                        "direct_source_selected"
                    },
                    notice,
                )
                .await?;
                native_playback::clear_preparation(app, who, &e.id).await?;
            }
            if info.kind == "hls" && !*app.forbid_proxy.borrow() && play.mode == "direct" {
                // 原生 HLS 通道需要携带本站认证读取同源资源；在协商时记录所选方式，
                // 客户端的文件信息与后续实际媒体交付保持一致。
                playback::fallback(app, who, &play_id, "headers").await?;
                play = playback::get(app, &play_id).await?;
                sqlx::query("UPDATE plays SET state='issued' WHERE id=? AND mode='proxy'")
                    .bind(&play_id)
                    .execute(&app.db)
                    .await?;
                playback::event(app, &play, "proxy_issued", "已为飞牛原生 HLS 准备转发").await?;
            }
            let stream = native::Stream {
                current,
                direct_url: menu.is_none().then_some(delivered),
                menu,
                notice: preparation_notice,
                mode: play.mode,
            };
            Ok((delivery, Json(stream)).into_response())
        }
        Action::Start => {
            let link = match selection {
                Some((_, link)) => Some(link),
                None => native_playback::current_link(app, who, &e.id).await?,
            };
            if let Some(link) = link {
                let playback = native::Playback {
                    link,
                    media: Some(media(&e, &info)),
                };
                let delivery =
                    playback_delivery(app, who, runner_direct(app, headers), Some(&playback.link))
                        .await?;
                return Ok((delivery, Json(playback)).into_response());
            }
            let p = match playback::latest(app, who, &e.id).await {
                Ok(p) if !p.recording_disabled => p,
                _ => {
                    let start = playback::start(app, who, &e.id).await?;
                    playback::get(app, &text(&start, "id")).await?
                }
            };
            let link = guid(&[&random()]);
            sqlx::query("UPDATE plays SET native_link_hash=? WHERE id=?")
                .bind(hash(&link))
                .bind(&p.id)
                .execute(&app.db)
                .await?;
            Ok(data(native::Playback { link, media: None }))
        }
        Action::Record => {
            let position = v["ts"].as_f64().ok_or_else(|| Error::bad("观看位置无效"))?;
            if let Ok(p) = playback::latest(app, who, &e.id).await {
                let link = text(&v, "play_link");
                let bound: Option<i64> = sqlx::query_scalar(
                    "SELECT seq FROM plays WHERE auth_hash=? AND native_link_hash=? ORDER BY seq DESC LIMIT 1",
                ).bind(&who.auth_hash).bind(hash(&link)).fetch_optional(&app.db).await?;
                let saved = playback::record(app, &p, position, info.duration, Some(&link)).await?;
                tracing::debug!(
                    seq = p.seq, previous_binding = bound, saved,
                    link_length = link.len(), link_is_url = link.starts_with("http"),
                    position,
                    fields = ?v.as_object().map(|o| o.keys().collect::<Vec<_>>()),
                    "飞牛进度关联结果"
                );
            }
            Ok(data(true))
        }
        _ => Err(Error::missing()),
    }
}
