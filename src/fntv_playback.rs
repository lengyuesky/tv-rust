//! 飞牛播放中的清晰度菜单承载来源选择，菜单快照与实际播放会话分开。
use crate::{access, auth, catalog, core::*, fntv, hls_direct, net, playback, probe};
use axum::{
    extract::{Path, Request, State},
    http::{HeaderMap, Method, StatusCode},
    response::{IntoResponse, Redirect, Response},
};
use catalog::Episode;
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{collections::BTreeMap, sync::Arc, time::Duration};
use tv_plugin_proto::{
    PluginKind,
    native::{self, MenuOption, PlaybackMenu, SourceLine},
};

/// 同一个登录会话可访问多个客户端服务。菜单只接受签发它的服务发起的操作。
pub(crate) struct Session<'a> {
    pub plugin: &'a str,
    pub identity: Identity,
}

impl std::ops::Deref for Session<'_> {
    type Target = Identity;

    fn deref(&self) -> &Identity {
        &self.identity
    }
}

#[derive(Clone, Serialize, Deserialize)]
struct Choice {
    episode_id: String,
    source_id: String,
    bitrate: u64,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    resolution: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    source: Option<SourceLine>,
    media_url: String,
    link: String,
    #[serde(default)]
    kind: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    client_only: bool,
    // 在参考项上记录签发时是否作为 STRM 首项，交付权限仍读取当前转发策略。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    direct_first: Option<bool>,
}

impl Choice {
    fn offers_direct_links(&self, direct_hls: bool) -> bool {
        direct_hls || !self.is_hls()
    }

    fn is_hls(&self) -> bool {
        self.kind == "hls"
            || self.kind.is_empty()
                && net::valid_url(&self.media_url)
                    .is_ok_and(|url| url.path().to_ascii_lowercase().ends_with(".m3u8"))
    }
    fn play_link(&self) -> String {
        if self.is_hls() {
            format!("{}/stream.m3u8", self.link.rsplit_once('/').unwrap().0)
        } else {
            self.link.clone()
        }
    }
    fn switch_link(&self, play_id: &str) -> String {
        let base = self.link.rsplit_once('/').unwrap().0;
        format!("{base}/play-{play_id}.m3u8")
    }
    fn delivery_link(&self, direct_hls: bool) -> String {
        if direct_hls {
            self.link.clone()
        } else {
            self.play_link()
        }
    }
}

const ENCRYPTED: &str = "当前来源为加密 HLS，飞牛未能完成此格式的直链播放";
const NOT_MEDIA: &str = "当前来源未返回可识别的视频，无法直链播放";

async fn prepare_direct_hls(app: &App, url: &str) -> Result<()> {
    let mut url = url.to_owned();
    for _ in 0..4 {
        let response = net::request(app, Method::GET, &url, &HeaderMap::new()).await?;
        if !response.status().is_success() {
            return Err(Error::bad(format!(
                "HLS 清单返回 HTTP {}",
                response.status().as_u16()
            )));
        }
        let base = net::valid_url(response.url().as_str())?;
        let bytes = net::bytes(response, 4 * 1024 * 1024, false).await?;
        if !probe::is_hls(&bytes) {
            return Err(Error::bad("播放地址未返回 HLS 清单"));
        }
        let manifest = String::from_utf8(bytes).map_err(|_| Error::bad("HLS 清单编码无效"))?;
        if probe::encrypted_manifest(&manifest) {
            return Err(Error::bad(ENCRYPTED));
        }
        if manifest.contains("#EXT-X-STREAM-INF:") {
            let child = manifest
                .lines()
                .map(str::trim)
                .find(|line| !line.is_empty() && !line.starts_with('#'))
                .ok_or_else(|| Error::bad("HLS 主清单缺少媒体地址"))?;
            url = base
                .join(child)
                .map_err(|_| Error::bad("HLS 子清单地址无效"))?
                .to_string();
            continue;
        }
        // 图片头分片必须在起播前准备真实区间，慢源不让客户端无限等待整张清单。
        let ranges = hls_direct::ranges(app, &base, &manifest).await?;
        let segment = manifest
            .lines()
            .map(str::trim)
            .find(|line| !line.is_empty() && !line.starts_with('#'))
            .ok_or_else(|| Error::bad("HLS 清单缺少媒体分片"))?;
        let segment = base
            .join(segment)
            .map_err(|_| Error::bad("HLS 分片地址无效"))?;
        if !ranges.contains_key(segment.as_str()) {
            let offset = manifest
                .lines()
                .map(str::trim)
                .take_while(|line| line.is_empty() || line.starts_with('#'))
                .find_map(|line| line.strip_prefix("#EXT-X-BYTERANGE:"))
                .and_then(|range| range.split_once('@'))
                .and_then(|(_, offset)| offset.parse::<u64>().ok())
                .unwrap_or(0);
            let end = offset
                .checked_add(4095)
                .ok_or_else(|| Error::bad("HLS 分片区间无效"))?;
            let mut headers = HeaderMap::new();
            headers.insert("range", format!("bytes={offset}-{end}").parse().unwrap());
            let response = net::request(app, Method::GET, segment.as_str(), &headers).await?;
            if !response.status().is_success() {
                return Err(Error::bad(format!(
                    "首个媒体分片返回 HTTP {}",
                    response.status().as_u16()
                )));
            }
            let bytes = net::bytes(response, 4096, true).await?;
            let prefix = String::from_utf8_lossy(&bytes[..bytes.len().min(128)])
                .trim()
                .to_ascii_lowercase();
            if bytes.is_empty()
                || bytes.starts_with(b"\x89PNG\r\n\x1a\n")
                || prefix.starts_with("<!doctype")
                || prefix.starts_with("<html")
                || prefix.starts_with('{')
                || prefix.starts_with('[')
            {
                return Err(Error::bad("首个分片未返回可直接播放的媒体"));
            }
        }
        return Ok(());
    }
    Err(Error::bad("HLS 清单层级超出支持范围"))
}

struct PreparingDirect(App, String);
impl Drop for PreparingDirect {
    fn drop(&mut self) {
        self.0.direct_ready_jobs.lock().unwrap().remove(&self.1);
    }
}

fn cached_readiness(value: &Value) -> Result<()> {
    if value["ready"] == true {
        Ok(())
    } else {
        Err(Error::bad(text(value, "reason")))
    }
}

/// 探测、来源发现和 HLS 预热完成时，动态地址可能已过期并重新签发。
pub(crate) async fn current_episode(app: &App, user: &str, e: &Episode) -> Result<Episode> {
    let fresh = catalog::available(app, user, &e.id).await?.0;
    if fresh.url != e.url {
        return Err(Error::bad("播放地址已更新，请重新加载来源"));
    }
    Ok(fresh)
}

fn readiness_key(e: &Episode) -> String {
    format!("native-direct-ready:v1:{}", hash(&e.url))
}

async fn prepare_direct_hls_shared(app: &App, user: &str, e: &Episode) -> Result<()> {
    let e = current_episode(app, user, e).await?;
    let key = readiness_key(&e);
    if let Some(value) = app.cache_get(&key).await? {
        return cached_readiness(&value);
    }
    let pending = {
        let mut jobs = app.direct_ready_jobs.lock().unwrap();
        if let Some(pending) = jobs.get(&key) {
            pending.clone()
        } else {
            let (finished, pending) = tokio::sync::watch::channel(None);
            jobs.insert(key.clone(), pending.clone());
            let guard = PreparingDirect(app.clone(), key.clone());
            let (app, user, e) = (app.clone(), user.to_owned(), e.clone());
            tokio::spawn(async move {
                let result = async {
                    let result = {
                        let _slot = app.direct_ready_slots.acquire().await.unwrap();
                        let fresh = current_episode(&app, &user, &e).await?;
                        if let Some(info) = probe::last_known(&fresh) {
                            probe::require_available(&info)?;
                            if info.encrypted {
                                return Err(Error::bad(ENCRYPTED));
                            }
                        }
                        if let Some(value) = app.cache_get(&key).await? {
                            return cached_readiness(&value);
                        }
                        prepare_direct_hls(&app, &fresh.url).await
                    };
                    let fresh = current_episode(&app, &user, &e).await?;
                    let reason = result
                        .as_ref()
                        .err()
                        .map(|error| error.1.as_str())
                        .unwrap_or("");
                    // 只缓存实际完成的预检，前台等待超时不能盖掉后台的成功结果。
                    app.cache_put(
                        &key,
                        &json!({"ready":result.is_ok(),"reason":reason}),
                        if result.is_ok() { 30 } else { 5 },
                    )
                    .await?;
                    if reason == ENCRYPTED {
                        probe::mark_encrypted(&app, &fresh).await?;
                    }
                    result
                }
                .await;
                drop(guard);
                finished.send_replace(Some(Arc::new(result)));
            });
            pending
        }
    };
    let result = await_preparation(pending).await;
    current_episode(app, user, &e).await?;
    result
}

pub(crate) fn warm_direct_hls(app: &App, who: &Identity, e: &Episode) {
    let (app, user, e) = (app.clone(), who.user.id.clone(), e.clone());
    tokio::spawn(async move {
        if !*app.forbid_proxy.borrow() {
            return;
        }
        // 仅准备已授权的当前单集，与起播预检共享后台任务和缓存。
        let _ = prepare_direct_hls_shared(&app, &user, &e).await;
    });
}

async fn direct_ready(app: &App, user: &str, e: &Episode, info: &probe::MediaInfo) -> Result<()> {
    direct_ready_within(app, user, e, info, Duration::from_secs(3)).await
}

/// 这条来源的预检是否已经在后台进行。上一次起播没等到它，说明它准备得慢。
fn direct_ready_pending(app: &App, e: &Episode) -> bool {
    let key = readiness_key(e);
    app.direct_ready_jobs.lock().unwrap().contains_key(&key)
}

async fn direct_ready_within(
    app: &App,
    user: &str,
    e: &Episode,
    info: &probe::MediaInfo,
    wait: Duration,
) -> Result<()> {
    probe::require_available(info)?;
    if info.kind != "hls" {
        // STRM 直链只能交付真实的媒体文件。既没有识别出视频、地址也不是媒体文件形态的
        // 线路是网页播放器、分享页或拒绝页，不能当作可播放来源。地址是媒体文件但服务端
        // 未能识别时仍交给播放器尝试：播放器所在网络可能读得到。
        return if probe::verified(info) || fntv::media_like(e) {
            Ok(())
        } else {
            Err(Error::bad(NOT_MEDIA))
        };
    }
    if info.encrypted {
        return Err(Error::bad(ENCRYPTED));
    }
    tokio::time::timeout(wait, prepare_direct_hls_shared(app, user, e))
        .await
        .unwrap_or_else(|_| Err(Error::bad("当前来源未能及时完成直链准备")))
}

async fn ready_alternative(
    app: &App,
    user: &str,
    candidate: &Episode,
    known: Option<probe::MediaInfo>,
    forbid_proxy: bool,
) -> Option<probe::MediaInfo> {
    let info = match known {
        Some(info) if forbid_proxy || info.kind != "hls" => info,
        previous => {
            // 转发允许加密 HLS。重新探测清单与首段，使用宿主已有的媒体识别能力
            // 验证它能交付视频，不套用客户端直链对加密和分片区间的限制。
            tokio::time::timeout(
                Duration::from_secs(4),
                probe::source_quality(app, user, candidate, previous.is_some(), true),
            )
            .await
            .ok()?
            .ok()?
        }
    };
    if !probe::verified(&info) || probe::require_available(&info).is_err() {
        return None;
    }
    if forbid_proxy || *app.forbid_proxy.borrow() {
        // 之前没赶上起播期限的任务仍在后台运行，本次只短暂等待。
        let wait = if direct_ready_pending(app, candidate) {
            Duration::from_millis(500)
        } else {
            Duration::from_secs(3)
        };
        direct_ready_within(app, user, candidate, &info, wait)
            .await
            .ok()?;
    }
    Some(info)
}

async fn inactive_menu_choice(app: &App, who: &Session<'_>, episode: &str) -> Result<bool> {
    Ok(sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM fntv_playback_menus m JOIN plays p ON p.id=m.active_play_id \
         JOIN json_each(m.choices) c WHERE m.auth_hash=? AND m.plugin_id=? AND m.closed=0 \
         AND m.expires_at>? AND p.ended=0 AND p.expires_at>? AND p.episode_id<>? \
         AND json_extract(c.value,'$.episode_id')=?)",
    )
    .bind(&who.auth_hash)
    .bind(who.plugin)
    .bind(now())
    .bind(now())
    .bind(episode)
    .bind(episode)
    .fetch_one(&app.db)
    .await?)
}

pub(crate) async fn prepare_start(
    app: &App,
    who: &Session<'_>,
    current: &Episode,
    info: &probe::MediaInfo,
    requested_media: bool,
) -> Result<(Episode, probe::MediaInfo, Option<String>, bool)> {
    let forbid_proxy = *app.forbid_proxy.borrow();
    let result = if forbid_proxy {
        direct_ready(app, &who.user.id, current, info).await
    } else {
        probe::require_available(info)
    };
    let failure = match result {
        Ok(()) => {
            let notice = app
                .cache_get(&preparation_key(who, &current.id))
                .await?
                .map(|value| text(&value, "notice"))
                .filter(|notice| !notice.is_empty());
            return Ok((current.clone(), info.clone(), notice, false));
        }
        // 直接指定当前菜单中的另一条线路属于手动换源。目标失效时保留原会话。
        Err(error)
            if !forbid_proxy
                && requested_media
                && inactive_menu_choice(app, who, &current.id).await? =>
        {
            return Err(error);
        }
        Err(error) => error.1,
    };
    let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
    let original_film = catalog::film(app, &current.film_id).await?;
    // 来源发现只占一半时间，留出余量逐个确认备选；两者共用同一期限时，
    // 首次播放或识别结果过期后会在发现阶段耗尽时间，一个备选也来不及检查。
    let sources = tokio::time::timeout_at(
        deadline,
        fntv::source_choices_within(
            app,
            who,
            &current.id,
            false,
            Duration::from_secs(4),
            Duration::from_millis(1500),
        ),
    )
    .await;
    // 已识别出视频的备选按菜单顺序（画质从高到低）逐个确认；从未识别过的备选随后
    // 现场识别。全新账号或识别结果尚未就绪时，也能在起播前找到可用来源。
    let mut measured = Vec::new();
    let mut unknown = Vec::new();
    if let Ok(Ok(sources)) = sources {
        for file in sources {
            let id = file.media.id;
            if id == current.id {
                continue;
            }
            let Ok((candidate, candidate_film, source)) =
                catalog::available(app, &who.user.id, &id).await
            else {
                continue;
            };
            if crate::fntv_identity::key(&candidate_film)
                != crate::fntv_identity::key(&original_film)
            {
                continue;
            }
            if fntv::validate_item_media(app, who, &current.id, &candidate)
                .await
                .is_err()
            {
                continue;
            }
            // HLS 备选在下面实时检查清单与首个分片，识别结果过期不影响候选资格；
            // 文件直链没有实时检查，只采用仍在有效期内的识别结果。
            let cached = probe::cached(&candidate);
            let known =
                probe::last_known(&candidate).filter(|info| info.kind == "hls" || cached.is_some());
            match known {
                Some(info) if probe::verified(&info) => measured.push((candidate, info, source)),
                // 直链无法处理加密清单，两种模式都跳过已确认失效的地址。
                Some(info)
                    if cached.is_some()
                        && (probe::require_available(&info).is_err()
                            || forbid_proxy && info.encrypted) => {}
                _ => unknown.push((candidate, source)),
            }
        }
    }
    let mut selected = None;
    for (candidate, info, source) in measured {
        if let Ok(Some(info)) = tokio::time::timeout_at(
            deadline,
            ready_alternative(app, &who.user.id, &candidate, Some(info), forbid_proxy),
        )
        .await
        {
            selected = Some((candidate, info, source));
            break;
        }
        if tokio::time::Instant::now() >= deadline {
            break;
        }
    }
    if selected.is_none() && !unknown.is_empty() {
        let user = who.user.id.as_str();
        let checks =
            futures_util::stream::iter(unknown.into_iter().map(|(candidate, source)| async move {
                let info = ready_alternative(app, user, &candidate, None, forbid_proxy).await?;
                Some((candidate, info, source))
            }))
            .buffer_unordered(2);
        tokio::pin!(checks);
        while let Ok(Some(checked)) = tokio::time::timeout_at(deadline, checks.next()).await {
            if checked.is_some() {
                selected = checked;
                break;
            }
        }
    }
    if let Some((candidate, info, source)) = selected {
        let original = catalog::source(app, &original_film.source_id).await?;
        let preparation = if forbid_proxy {
            "直链准备"
        } else {
            "起播准备"
        };
        let notice = format!(
            "来源“{}”{preparation}失败（{}），已换用同集来源“{}”",
            original.name, failure, source.name
        );
        app.cache_put(
            &preparation_key(who, &candidate.id),
            &json!({"notice":notice}),
            30,
        )
        .await?;
        return Ok((candidate, info, Some(notice), false));
    }
    // 没有确认可用的同集来源时，才让播放器所在网络尝试被服务器拒绝或不可达的清单。
    if *app.forbid_proxy.borrow()
        && let Some(reason) = probe::client_direct_reason(info)
        && probe::require_native_available(info, &current.url, true).is_ok()
    {
        let original = catalog::source(app, &original_film.source_id).await?;
        let notice = format!(
            "服务器无法读取来源“{}”的清单（{reason}），已交给播放器直接连接上游尝试；如仍失败请换源",
            original.name
        );
        return Ok((current.clone(), info.clone(), Some(notice), true));
    }
    // 不改集、不改进度，也不突破禁止转发设置。
    probe::require_available(info)?;
    if failure == NOT_MEDIA {
        // 网页播放器交给飞牛只会得到含义不明的 -99985，这里直接说明原因。
        return Err(Error::bad(
            "当前来源没有返回可直接播放的视频（网页播放器或被上游拒绝）；暂时没有找到可用的同集来源，请稍后重试或换源",
        ));
    }
    Ok((current.clone(), info.clone(), None, false))
}

fn preparation_key(who: &Identity, episode: &str) -> String {
    format!("native-direct-selected:v1:{}:{episode}", who.auth_hash)
}

pub(crate) async fn update_preparation_notice(
    app: &App,
    who: &Identity,
    episode: &str,
    notice: &str,
) -> Result<()> {
    // 保留准备时的过期时间，让后续协商读到同一句提示。
    sqlx::query("UPDATE cache SET value=? WHERE key=?")
        .bind(json!({"notice":notice}).to_string())
        .bind(preparation_key(who, episode))
        .execute(&app.db)
        .await?;
    Ok(())
}

pub(crate) async fn clear_preparation(app: &App, who: &Identity, episode: &str) -> Result<()> {
    sqlx::query("DELETE FROM cache WHERE key=?")
        .bind(preparation_key(who, episode))
        .execute(&app.db)
        .await?;
    Ok(())
}

fn choice_index(selector: &str) -> Result<usize> {
    let index = match selector.split_once('.') {
        Some((index, "m3u8" | "mp4" | "mkv" | "webm" | "ts")) => index,
        Some(_) => return Err(Error::bad("播放来源地址无效")),
        None => selector,
    };
    index.parse().map_err(|_| Error::bad("播放来源序号无效"))
}

fn client_link(link: &str, relative: bool) -> Result<String> {
    if relative {
        let url = net::valid_url(link)?;
        Ok(url[url::Position::BeforePath..].to_owned())
    } else {
        Ok(link.to_owned())
    }
}

fn matches_link(expected: &str, actual: &str, relative: bool) -> bool {
    if relative {
        net::valid_url(expected).is_ok_and(|url| url.path() == actual)
    } else {
        expected == actual
    }
}

#[derive(sqlx::FromRow)]
struct Menu {
    id: String,
    plugin_id: String,
    user_id: String,
    auth_hash: String,
    reference_episode_id: String,
    choices: String,
    origin: String,
    active_play_id: Option<String>,
    expires_at: i64,
    recording_disabled: bool,
    closed: bool,
    #[sqlx(default)]
    position_reset: bool,
    #[sqlx(skip)]
    linked_play_id: Option<String>,
}

fn opaque_link(link: &str) -> bool {
    link.len() == 36
        && link.bytes().enumerate().all(|(index, value)| {
            if [8, 13, 18, 23].contains(&index) {
                value == b'-'
            } else {
                value.is_ascii_hexdigit()
            }
        })
}

fn record_binding(menu: &str, play: &str) -> String {
    // 原生 HLS 的媒体地址可以在换源时保持不变，进度权威仍须按实际会话区分。
    format!("fntv-menu:{menu}:play:{play}")
}

fn switched_play(selector: &str) -> Option<&str> {
    selector.strip_prefix("play-")?.strip_suffix(".m3u8")
}

fn return_key(menu: &str, play: &str) -> String {
    format!("native-return:{menu}:{play}")
}

impl Menu {
    async fn latest(app: &App, who: &Session<'_>, episode: &str) -> Result<Option<Self>> {
        Ok(sqlx::query_as(
            "SELECT m.*, (p.recording_disabled=1 AND m.recording_disabled=0) AS position_reset \
             FROM fntv_playback_menus m JOIN plays p ON p.id=m.active_play_id \
             WHERE m.auth_hash=? AND m.plugin_id=? AND (m.reference_episode_id=? OR p.episode_id=?) \
             AND m.closed=0 AND m.expires_at>? ORDER BY m.rowid DESC LIMIT 1",
        )
        .bind(&who.auth_hash)
        .bind(who.plugin)
        .bind(episode)
        .bind(episode)
        .bind(now())
        .fetch_optional(&app.db)
        .await?)
    }

    async fn require_service(&self, app: &App) -> Result<()> {
        if app
            .plugins
            .endpoint(&self.plugin_id)
            .await
            .is_none_or(|endpoint| endpoint.kind != PluginKind::Service)
        {
            return Err(Error::unavailable("签发播放菜单的客户端服务插件未就绪"));
        }
        Ok(())
    }

    fn choices(&self) -> Result<Vec<Choice>> {
        serde_json::from_str(&self.choices)
            .map_err(|_| Error::bad("播放来源菜单已失效，请重新播放"))
    }
    fn original_hls(&self) -> Result<Choice> {
        self.choices()?
            .into_iter()
            .find(|choice| choice.episode_id == self.reference_episode_id && choice.is_hls())
            .ok_or_else(Error::unauthorized)
    }
    fn token<'a>(&self, choice: &'a Choice) -> Result<&'a str> {
        choice
            .link
            .strip_prefix(&self.origin)
            .and_then(|path| path.strip_prefix("/v/native-menu/"))
            .and_then(|path| path.split_once('/'))
            .map(|(token, _)| token)
            .ok_or_else(Error::unauthorized)
    }
    fn authorized(&self, who: &Session<'_>) -> Result<()> {
        if self.plugin_id != who.plugin {
            return Err(Error::denied("播放来源菜单不属于当前客户端服务"));
        }
        if self.user_id != who.user.id || self.auth_hash != who.auth_hash {
            return Err(Error::denied("播放来源菜单不属于当前登录会话"));
        }
        if self.expires_at <= now() {
            return Err(Error::bad("播放来源菜单已结束，请重新播放"));
        }
        Ok(())
    }
    fn valid(&self, who: &Session<'_>) -> Result<()> {
        self.authorized(who)?;
        if self.closed {
            return Err(Error::bad("播放来源菜单已结束，请重新播放"));
        }
        Ok(())
    }
    async fn current_choice(&self, app: &App) -> Result<Choice> {
        let play = playback::get(
            app,
            self.active_play_id
                .as_deref()
                .ok_or_else(|| Error::bad("播放来源关联已失效"))?,
        )
        .await?;
        self.choices()?
            .into_iter()
            .find(|choice| choice.episode_id == play.episode_id)
            .ok_or_else(|| Error::bad("播放来源关联已失效"))
    }

    async fn delivery_link(&self, app: &App, choice: &Choice, play: &str) -> Result<String> {
        let direct = *app.forbid_proxy.borrow();
        if choice.is_hls() && !direct {
            let link = choice.switch_link(play);
            let switched: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM fntv_record_links WHERE auth_hash=? AND link_hash=? AND menu_id=? AND play_id=?)",
            )
            .bind(&self.auth_hash)
            .bind(hash(&link))
            .bind(&self.id)
            .bind(play)
            .fetch_one(&app.db)
            .await?;
            if switched {
                return Ok(link);
            }
        }
        Ok(choice.delivery_link(direct))
    }

    fn start_link(&self, app: &App, choice: &Choice, link: &str) -> Result<String> {
        // 原生 HLS 菜单的 play/play 通道由客户端补全服务地址，换到 MP4 时也沿用。
        client_link(
            link,
            !*app.forbid_proxy.borrow() && (choice.is_hls() || self.original_hls().is_ok()),
        )
    }
}

pub(crate) async fn list_sources(
    app: &App,
    who: &Session<'_>,
    episode: &str,
    files: &[native::SourceFile],
) -> Result<Vec<SourceLine>> {
    // 同一集切源后，客户端可能改用新来源的媒体 ID 刷新列表。
    // 用本次仍可用的线路与已签发的菜单取交集，避免选择码随排序变化。
    if let Some(menu) = Menu::latest(app, who, episode).await?
        && let Some(id) = &menu.active_play_id
    {
        let play = playback::owned(app, who, id).await?;
        if !play.ended && play.expires_at > now() {
            let available: BTreeMap<_, _> = files
                .iter()
                .map(|file| (file.media.id.as_str(), &file.source))
                .collect();
            // 同一媒体 ID 的临时地址可能已经换新。一次比对菜单快照与目录，
            // 保留签发顺序和选择码，避免为每条线路重复取链。
            let unchanged: Vec<(String, u64)> = sqlx::query_as(
                "SELECT e.id,json_extract(c.value,'$.bitrate') FROM fntv_playback_menus m \
                 JOIN json_each(m.choices) c JOIN episodes e ON e.id=json_extract(c.value,'$.episode_id') \
                 WHERE m.id=? AND m.active_play_id=? AND m.closed=0 AND e.active=1 \
                 AND e.url=json_extract(c.value,'$.media_url') \
                 AND (e.url_expires_at IS NULL OR e.url_expires_at>?) ORDER BY c.key",
            )
            .bind(&menu.id)
            .bind(id)
            .bind(now())
            .fetch_all(&app.db)
            .await?;
            let mut result = Vec::new();
            for (episode_id, bitrate) in unchanged {
                if let Some(&source) = available.get(episode_id.as_str()) {
                    let mut source = source.clone();
                    source.selector = Some(bitrate);
                    result.push(source);
                }
            }
            return Ok(result);
        }
    }
    Ok(files.iter().map(|file| file.source.clone()).collect())
}

pub(crate) fn origin(app: &App, headers: &HeaderMap) -> Result<String> {
    let origin = if app.public_url.is_empty() {
        let first = |key: &str| {
            headers
                .get(key)
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.split(',').next())
                .map(str::trim)
                .filter(|value| !value.is_empty())
        };
        let scheme = match first("x-forwarded-proto") {
            Some("https") => "https",
            Some("http") | None => "http",
            _ => return Err(Error::bad("反向代理协议无效")),
        };
        let host = first("x-forwarded-host")
            .or_else(|| first("host"))
            .ok_or_else(|| Error::bad("缺少服务地址"))?;
        let parsed = net::valid_url(&format!("{scheme}://{host}"))?;
        if parsed.path() != "/" || parsed.query().is_some() || parsed.fragment().is_some() {
            return Err(Error::bad("反向代理服务地址无效"));
        }
        parsed.origin().ascii_serialization()
    } else {
        app.public_url.clone()
    };
    let parsed = net::valid_url(&origin)?;
    if parsed.query().is_some() || parsed.fragment().is_some() {
        return Err(Error::bad("服务公开地址不能包含查询参数或片段"));
    }
    Ok(origin.trim_end_matches('/').to_owned())
}

async fn identity<'a>(app: &App, menu: &'a Menu) -> Result<Session<'a>> {
    let who = Session {
        plugin: &menu.plugin_id,
        identity: auth::identity_for_hash(app, &menu.auth_hash).await?,
    };
    menu.valid(&who)?;
    Ok(who)
}

async fn get(app: &App, access: &str) -> Result<Menu> {
    sqlx::query_as("SELECT * FROM fntv_playback_menus WHERE access_hash=?")
        .bind(hash(access))
        .fetch_optional(&app.db)
        .await?
        .ok_or_else(Error::unauthorized)
}

async fn for_link(app: &App, who: &Session<'_>, link: &str) -> Result<Option<(Menu, Choice)>> {
    // 播放器可能回传 SDK 标识或完整直链。片段只用于识别格式，身份以整串哈希为准。
    if opaque_link(link) || link.contains("#tv-rust-play=") || link.contains("&tv-rust-play=") {
        let binding: Option<(String, String)> = sqlx::query_as(
            "SELECT menu_id,play_id FROM fntv_record_links WHERE auth_hash=? AND link_hash=?",
        )
        .bind(&who.auth_hash)
        .bind(hash(link))
        .fetch_optional(&app.db)
        .await?;
        let Some((menu_id, play_id)) = binding else {
            return Ok(None);
        };
        let mut menu: Menu = sqlx::query_as("SELECT * FROM fntv_playback_menus WHERE id=?")
            .bind(menu_id)
            .fetch_one(&app.db)
            .await?;
        menu.authorized(who)?;
        let play = playback::owned(app, who, &play_id).await?;
        let choice = menu
            .choices()?
            .into_iter()
            .find(|choice| choice.episode_id == play.episode_id)
            .ok_or_else(|| Error::bad("播放来源关联已失效"))?;
        menu.linked_play_id = Some(play_id);
        return Ok(Some((menu, choice)));
    }
    let relative = link.starts_with('/') && !link.starts_with("//");
    let parsed = if relative {
        url::Url::parse(&format!("http://relative.invalid{link}"))
    } else {
        url::Url::parse(link)
    };
    let Ok(url) = parsed else {
        return Ok(None);
    };
    let parts: Vec<_> = url.path().split('/').collect();
    if parts.len() == 7 && parts[..6] == ["", "v", "api", "v1", "media", "range"] {
        let menu = Menu::latest(app, who, parts[6]).await?;
        let Some(menu) = menu else { return Ok(None) };
        menu.valid(who)?;
        if !relative && url.origin() != net::valid_url(&menu.origin)?.origin() {
            return Err(Error::bad("播放地址不属于本站"));
        }
        let Some(id) = &menu.active_play_id else {
            return Ok(None);
        };
        let p = playback::owned(app, who, id).await?;
        let choice = menu
            .choices()?
            .into_iter()
            .find(|choice| choice.episode_id == p.episode_id)
            .ok_or_else(|| Error::bad("播放来源关联已失效"))?;
        return Ok(Some((menu, choice)));
    }
    if parts.len() != 5 || parts[..3] != ["", "v", "native-menu"] {
        return Ok(None);
    }
    let menu = get(app, parts[3]).await?;
    menu.authorized(who)?;
    if let Some(play) = switched_play(parts[4]) {
        if menu.active_play_id.as_deref() != Some(play) {
            return Ok(None);
        }
        let choice = menu.current_choice(app).await?;
        if !choice.is_hls() || !matches_link(&choice.switch_link(play), link, relative) {
            return Err(Error::bad("播放地址与来源菜单不匹配"));
        }
        return Ok(Some((menu, choice)));
    }
    if parts[4] == "stream.m3u8" {
        let choice = menu.current_choice(app).await?;
        if !matches_link(&choice.play_link(), link, relative) || !choice.is_hls() {
            return Err(Error::bad("播放地址与来源菜单不匹配"));
        }
        return Ok(Some((menu, choice)));
    }
    let index = choice_index(parts[4])?;
    let choice = menu
        .choices()?
        .get(index)
        .cloned()
        .ok_or_else(|| Error::bad("播放来源序号无效"))?;
    if !matches_link(&choice.link, link, relative) {
        return Err(Error::bad("播放地址与来源菜单不匹配"));
    }
    Ok(Some((menu, choice)))
}

async fn bind_native_record_link(
    app: &App,
    who: &Session<'_>,
    link: &str,
    body: &Value,
    reference_required: bool,
) -> Result<Option<(Menu, Choice)>> {
    if !opaque_link(link) {
        return Ok(None);
    }
    let media = text(body, "media_guid");
    let item = text(body, "item_guid");
    if reference_required && media.is_empty() && item.is_empty() {
        return Ok(None);
    }
    let menus: Vec<Menu> = sqlx::query_as(
        "SELECT m.* FROM fntv_playback_menus m JOIN plays p ON p.id=m.active_play_id \
         WHERE m.auth_hash=? AND m.plugin_id=? AND m.closed=0 AND m.expires_at>? \
         AND p.ended=0 AND p.expires_at>? ORDER BY m.rowid DESC",
    )
    .bind(&who.auth_hash)
    .bind(who.plugin)
    .bind(now())
    .bind(now())
    .fetch_all(&app.db)
    .await?;
    let mut matching = Vec::new();
    for menu in menus {
        let choice = menu.current_choice(app).await?;
        if body["bitrate"]
            .as_u64()
            .is_some_and(|code| code >= 90_000_000 && code != choice.bitrate)
        {
            continue;
        }
        let e = catalog::episode(app, &choice.episode_id).await?;
        if fntv::validate_item_media(app, who, &item, &e)
            .await
            .is_err()
            || fntv::validate_item_media(app, who, &media, &e)
                .await
                .is_err()
        {
            continue;
        }
        validate_choice(app, who, &menu, &choice).await?;
        matching.push((menu, choice));
    }
    if matching.len() != 1 {
        return Ok(None);
    }
    let (menu, choice) = matching.remove(0);
    bind_record_link(app, who, link, menu, choice).await
}

/// 只有宿主签发的当前菜单项可以换成上游地址。未探测的备选也可能有
/// client_only 标记，必须以选中后实际探测的结果为准。
pub(crate) async fn direct_link(
    app: &App,
    who: &Session<'_>,
    menu_link: &str,
) -> Result<Option<crate::gateway::DirectLink>> {
    let Some((menu, choice)) = for_link(app, who, menu_link).await? else {
        return Ok(None);
    };
    if !choice.client_only || !choice.is_hls() || choice.link != menu_link {
        return Ok(None);
    }
    let e = validate_choice(app, who, &menu, &choice).await?;
    let info = probe::get(app, &e).await?;
    if !probe::client_direct_eligible(&info, &e.url) {
        return Ok(None);
    }
    // 画质探测失败的缓存可保留数小时。尊重刚通过的起播预检，其他情况
    // 与普通菜单一样再读一次清单，恢复可读后仍由宿主补全相对路径和分片区间。
    if app
        .cache_get(&readiness_key(&e))
        .await?
        .is_some_and(|value| value["ready"] == true)
    {
        return Ok(None);
    }
    match tokio::time::timeout(Duration::from_secs(3), read_direct_manifest(app, &e.url)).await {
        Ok(Ok((_, manifest))) => {
            if probe::encrypted_manifest(&manifest) {
                probe::mark_encrypted(app, &e).await?;
                return Err(Error::bad(ENCRYPTED));
            }
            return Ok(None);
        }
        Ok(Err(failure)) if failure.client_direct_reason.is_none() => return Err(failure.error),
        _ => {}
    }
    current_episode(app, &who.user.id, &e).await?;
    menu.require_service(app).await?;
    let play_id = menu
        .active_play_id
        .as_deref()
        .ok_or_else(Error::unauthorized)?;
    let direct_link = fntv::playback_link(&e.url, play_id)?;
    bind_record_link(app, who, &direct_link, menu, choice)
        .await?
        .ok_or_else(|| Error::bad("播放来源已切换，请重新选择"))?;
    Ok(Some(crate::gateway::DirectLink {
        menu_link: menu_link.to_owned(),
        direct_link,
    }))
}

// SDK 标识和完整直链都只是当次播放的别名，保留 plays 中的菜单绑定用于记进度。
async fn bind_record_link(
    app: &App,
    who: &Session<'_>,
    link: &str,
    menu: Menu,
    choice: Choice,
) -> Result<Option<(Menu, Choice)>> {
    let mut tx = app.db.begin_with("BEGIN IMMEDIATE").await?;
    // 结束之后只接受原已绑定的 SDK 身份，不能用首次出现的 UUID 来确认重播。
    let Some(mut fresh) = sqlx::query_as::<_, Menu>(
        "SELECT m.* FROM fntv_playback_menus m JOIN plays p ON p.id=m.active_play_id \
         WHERE m.id=? AND p.ended=0 AND p.expires_at>?",
    )
    .bind(&menu.id)
    .bind(now())
    .fetch_optional(&mut *tx)
    .await?
    else {
        return Ok(None);
    };
    fresh.valid(who)?;
    if fresh.active_play_id != menu.active_play_id {
        return Ok(None);
    }
    if !opaque_link(link) {
        let active: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM plays p JOIN episodes e ON e.id=p.episode_id \
             WHERE p.id=? AND p.auth_hash=? AND p.mode='direct' AND p.state<>'access_revoked' \
             AND e.id=? AND e.active=1 AND e.url=?)",
        )
        .bind(&fresh.active_play_id)
        .bind(&who.auth_hash)
        .bind(&choice.episode_id)
        .bind(&choice.media_url)
        .fetch_one(&mut *tx)
        .await?;
        if !active || !*app.forbid_proxy.borrow() {
            return Ok(None);
        }
        if !access::source_allowed_on(&mut tx, &who.user.id, &choice.source_id).await? {
            return Err(Error::denied(access::UNAUTHORIZED_SOURCE));
        }
    }
    let existing: Option<(String, String)> = sqlx::query_as(
        "SELECT menu_id,play_id FROM fntv_record_links WHERE auth_hash=? AND link_hash=?",
    )
    .bind(&who.auth_hash)
    .bind(hash(link))
    .fetch_optional(&mut *tx)
    .await?;
    let play_id = fresh
        .active_play_id
        .as_deref()
        .ok_or_else(|| Error::bad("播放来源关联已失效"))?;
    if existing
        .as_ref()
        .is_some_and(|(menu_id, existing_play)| menu_id != &fresh.id || existing_play != play_id)
    {
        return Ok(None);
    }
    sqlx::query("INSERT OR IGNORE INTO fntv_record_links(auth_hash,link_hash,menu_id,play_id) VALUES(?,?,?,?)")
        .bind(&who.auth_hash)
        .bind(hash(link))
        .bind(&fresh.id)
        .bind(play_id)
        .execute(&mut *tx)
        .await?;
    fresh.linked_play_id = fresh.active_play_id.clone();
    tx.commit().await?;
    Ok(Some((fresh, choice)))
}

async fn validate_choice(
    app: &App,
    who: &Session<'_>,
    menu: &Menu,
    choice: &Choice,
) -> Result<Episode> {
    menu.valid(who)?;
    let (e, f, _) = catalog::available(app, &who.user.id, &choice.episode_id).await?;
    if e.url != choice.media_url {
        return Err(Error::bad("播放地址已更新，请刷新来源"));
    }
    let original = catalog::episode(app, &menu.reference_episode_id).await?;
    if original.id != e.id {
        let hint = catalog::switch_episode_hint(
            app,
            &who.user.id,
            &f.id,
            &original.film_id,
            &original.id,
            Some(&e.line_name),
            0.0,
        )
        .await?;
        if hint["matched"] != true || text(&hint, "episode_id") != e.id {
            return Err(Error::bad("播放源已更新或无法确认同集，请重新选择来源"));
        }
    }
    Ok(e)
}

enum Activation {
    Select,
    BoundRead,
    ExplicitSwitch,
    ReturnToOriginal,
    Replay { sdk_hash: String },
}

async fn activate(
    app: &App,
    who: &Session<'_>,
    menu: &Menu,
    choice: &Choice,
    action: Activation,
) -> Result<playback::Play> {
    let cached = matches!(
        action,
        Activation::ReturnToOriginal | Activation::Replay { .. }
    );
    let e = validate_choice(app, who, menu, choice).await?;
    // 探测不占用切换锁，避免慢源阻塞其他会话。
    let info = probe::get(app, &e).await?;
    let client_only = choice.client_only && *app.forbid_proxy.borrow();
    probe::require_native_available(&info, &e.url, client_only)?;
    current_episode(app, &who.user.id, &e).await?;
    let _lock = app.native_switch_lock.lock().await;
    menu.require_service(app).await?;
    let fresh: Menu = sqlx::query_as("SELECT * FROM fntv_playback_menus WHERE id=?")
        .bind(&menu.id)
        .fetch_one(&app.db)
        .await?;
    fresh.valid(who)?;
    if let Some(id) = &fresh.active_play_id {
        let p = playback::owned(app, who, id).await?;
        if p.auth_hash != who.auth_hash || p.expires_at <= now() || p.state == "access_revoked" {
            return Err(Error::unauthorized());
        }
        if matches!(action, Activation::BoundRead)
            && (p.ended || fresh.active_play_id != menu.active_play_id)
        {
            return Err(Error::unauthorized());
        }
        let reset = p.recording_disabled && !fresh.recording_disabled;
        if matches!(action, Activation::ExplicitSwitch) {
            if menu.position_reset != reset {
                return Err(Error::bad("观看记录已更新，请重新播放"));
            }
        } else if reset && (p.ended || p.episode_id != e.id) {
            // 清零后旧清单可继续读当前媒体，但不能激活可写进度的新会话。
            return Err(Error::unauthorized());
        }
        if p.episode_id == e.id && !p.ended && !menu.position_reset {
            sqlx::query("UPDATE plays SET native_link_hash=? WHERE id=?")
                .bind(hash(record_binding(&menu.id, id)))
                .bind(id)
                .execute(&app.db)
                .await?;
            return playback::get(app, id).await;
        }
        if matches!(action, Activation::ReturnToOriginal) {
            // 退出和回切信号都属于同一播放，并发分片只有首个可以执行切换。
            let ended_recently: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM play_events WHERE play_id=? AND event='ended' AND at>?)",
            ).bind(id).bind(now() - 10).fetch_one(&app.db).await?;
            if !p.ended
                || !ended_recently
                || app.cache_get(&return_key(&fresh.id, id)).await? != Some(json!(true))
            {
                return Err(Error::unauthorized());
            }
        }
        if cached {
            playback::proxy_allowed(app, &p).await?;
        }
    }
    if fresh.active_play_id != menu.active_play_id {
        return Err(Error::bad("播放来源已切换，请重新选择"));
    }
    let started = playback::start_native(app, who, &e.id, client_only).await?;
    let id = text(&started, "id");
    if menu.position_reset && matches!(action, Activation::ExplicitSwitch) {
        // 从头播放只禁用旧播放，移除历史还会禁用菜单。前者沿用选择码和顺序，
        // 换掉整个菜单地址，让旧的 stream.m3u8、MP4 及 SDK 回传只命中旧会话。
        let reference = catalog::episode(app, &menu.reference_episode_id).await?;
        let mut choices = menu.choices()?;
        issue_menu(app, who, &reference, &menu.origin, &id, &e.id, &mut choices).await?;
        fntv::finish_source_switch(app, who, &catalog::film(app, &e.film_id).await?, &id).await?;
        return playback::get(app, &id).await;
    }
    if cached {
        // 发布 active_play_id 前完成转发协商，避免并发分片读到未就绪的直链。
        playback::fallback(app, who, &id, "headers").await?;
    }
    let mut tx = app.db.begin_with("BEGIN IMMEDIATE").await?;
    let current: Menu = sqlx::query_as("SELECT * FROM fntv_playback_menus WHERE id=?")
        .bind(&menu.id)
        .fetch_one(&mut *tx)
        .await?;
    current.valid(who)?;
    if !access::source_allowed_on(&mut tx, &who.user.id, &choice.source_id).await? {
        return Err(Error::denied(access::UNAUTHORIZED_SOURCE));
    }
    sqlx::query("UPDATE plays SET native_link_hash=?,recording_disabled=? WHERE id=?")
        .bind(hash(record_binding(&menu.id, &id)))
        .bind(current.recording_disabled)
        .bind(&id)
        .execute(&mut *tx)
        .await?;
    // 显式选源使用本次播放独有的清单地址，重试复用它。RPC 原位换源沿用 stream.m3u8。
    if matches!(action, Activation::ExplicitSwitch) && !*app.forbid_proxy.borrow() {
        bind_switch_link(&mut tx, who, &fresh.id, &id, choice).await?;
    }
    if let Some(play) = &fresh.active_play_id {
        sqlx::query("UPDATE plays SET native_link_hash=? WHERE id=? AND auth_hash=? AND ended=0")
            .bind(hash(record_binding(&fresh.id, play)))
            .bind(play)
            .bind(&who.auth_hash)
            .execute(&mut *tx)
            .await?;
        if let Activation::Replay { sdk_hash } = &action {
            let changed = sqlx::query("UPDATE fntv_record_links SET play_id=? WHERE auth_hash=? AND link_hash=? AND menu_id=? AND play_id=?")
                .bind(&id).bind(&who.auth_hash).bind(sdk_hash).bind(&fresh.id).bind(play)
                .execute(&mut *tx).await?;
            if changed.rows_affected() != 1 {
                return Err(Error::unauthorized());
            }
        }
    }
    sqlx::query("UPDATE fntv_playback_menus SET active_play_id=? WHERE id=?")
        .bind(&id)
        .bind(&menu.id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    if let Activation::Replay { sdk_hash } = action
        && let Some(previous) = fresh.active_play_id
    {
        // 在认证上报和事务提交之间进来的并发分片也要唤醒，锁内会复用已切换的播放。
        let _ = app.native_replays.send((previous, sdk_hash));
    }
    fntv::finish_source_switch(app, who, &catalog::film(app, &e.film_id).await?, &id).await?;
    playback::get(app, &id).await
}

pub(crate) async fn stream_menu(
    app: &App,
    who: &Session<'_>,
    e: &Episode,
    origin: &str,
    current_play: &str,
    client_only: bool,
) -> Result<Option<PlaybackMenu>> {
    create_menu(app, who, e, origin, current_play, false, client_only).await
}

pub(crate) async fn proxy_menu(
    app: &App,
    who: &Session<'_>,
    e: &Episode,
    origin: &str,
    current_play: &str,
) -> Result<()> {
    create_menu(app, who, e, origin, current_play, true, false).await?;
    Ok(())
}

async fn create_menu(
    app: &App,
    who: &Session<'_>,
    e: &Episode,
    origin: &str,
    current_play: &str,
    force_single: bool,
    client_only: bool,
) -> Result<Option<PlaybackMenu>> {
    // 起播不等待后台画质识别：未识别完的来源沿用上一次结论，识别继续在后台完成。
    let files = fntv::source_choices_within(
        app,
        who,
        &e.id,
        false,
        Duration::from_secs(8),
        Duration::from_millis(1500),
    )
    .await?;
    let current = current_episode(app, &who.user.id, e).await?;
    if !force_single
        && files.len() <= 1
        && probe::last_known(&current).is_none_or(|info| info.kind != "hls")
    {
        return Ok(None);
    }
    let mut choices = Vec::new();
    for (index, file) in files.iter().enumerate() {
        let (target, _, source) = catalog::available(app, &who.user.id, &file.media.id).await?;
        // 识别结果过期后仍按上一次识别的格式交付；尚未识别的线路按地址判断，
        // HLS 不会被当成 MP4 地址。
        let known = probe::last_known(&target);
        let kind = known
            .as_ref()
            .map(|info| info.kind.clone())
            .unwrap_or_default();
        let hls = kind == "hls"
            || kind.is_empty()
                && net::valid_url(&target.url)
                    .is_ok_and(|url| url.path().to_ascii_lowercase().ends_with(".m3u8"));
        let direct_hls = *app.forbid_proxy.borrow();
        let allow_client_direct = direct_hls
            && ((client_only && target.id == e.id)
                || known.as_ref().map_or_else(
                    || {
                        target.id != e.id
                            && net::valid_url(&target.url)
                                .is_ok_and(|url| url.path().to_ascii_lowercase().ends_with(".m3u8"))
                    },
                    |info| probe::client_direct_eligible(info, &target.url),
                ));
        choices.push(Choice {
            episode_id: target.id.clone(),
            source_id: source.id,
            bitrate: native::selector(index),
            resolution: String::new(),
            source: Some(file.source.clone()),
            media_url: target.url,
            link: String::new(),
            kind,
            // 本次准备选中的兜底项、已观测为服务端受阻的 `.m3u8` 菜单项，以及尚未探测的备选 `.m3u8`
            // 获准按需走客户端直连兜底；已探测为正常的常规菜单项不会因后续上游故障自动变成跳转通道。
            client_only: allow_client_direct,
            direct_first: (target.id == e.id).then_some(!hls || direct_hls),
        });
    }
    let selected = choices
        .iter()
        .position(|choice| choice.episode_id == e.id)
        .ok_or_else(|| Error::bad("当前播放源已不可用"))?;
    require_menu_sources(app, who, &choices).await?;
    issue_menu(app, who, e, origin, current_play, &e.id, &mut choices).await?;
    Ok(Some(menu_payload(
        &choices,
        selected,
        selected,
        *app.forbid_proxy.borrow(),
    )))
}

async fn bind_switch_link(
    tx: &mut sqlx::SqliteConnection,
    who: &Session<'_>,
    menu: &str,
    play: &str,
    choice: &Choice,
) -> Result<()> {
    if choice.is_hls() {
        sqlx::query(
            "INSERT INTO fntv_record_links(auth_hash,link_hash,menu_id,play_id) VALUES(?,?,?,?)",
        )
        .bind(&who.auth_hash)
        .bind(hash(choice.switch_link(play)))
        .bind(menu)
        .bind(play)
        .execute(tx)
        .await?;
    }
    Ok(())
}

async fn issue_menu(
    app: &App,
    who: &Session<'_>,
    reference: &Episode,
    origin: &str,
    current_play: &str,
    active_episode: &str,
    choices: &mut [Choice],
) -> Result<()> {
    let id = guid(&[&random()]);
    let token = random();
    for (index, choice) in choices.iter_mut().enumerate() {
        let extension = if choice.is_hls() { "m3u8" } else { "mp4" };
        choice.link = format!("{origin}/v/native-menu/{token}/{index}.{extension}");
    }
    let grouped = catalog::history_film_ids(app, &who.user.id, &reference.film_id).await?;
    let mut tx = app.db.begin_with("BEGIN IMMEDIATE").await?;
    let mut close = sqlx::QueryBuilder::<sqlx::Sqlite>::new(
        "UPDATE fntv_playback_menus SET closed=1 WHERE auth_hash=",
    );
    close
        .push_bind(&who.auth_hash)
        .push(" AND plugin_id=")
        .push_bind(who.plugin)
        .push(" AND reference_episode_id IN (SELECT id FROM episodes WHERE film_id IN (");
    let mut ids = close.separated(",");
    for id in &grouped {
        ids.push_bind(id);
    }
    close.push("))");
    close.build().execute(&mut *tx).await?;
    sqlx::query(
        "INSERT INTO fntv_playback_menus(id,plugin_id,access_hash,user_id,auth_hash,reference_episode_id,\
         choices,origin,active_play_id,expires_at,recording_disabled) \
         SELECT ?,?,?,?,?,?,?,?,?,?,recording_disabled FROM plays WHERE id=?",
    )
    .bind(&id)
    .bind(who.plugin)
    .bind(hash(&token))
    .bind(&who.user.id)
    .bind(&who.auth_hash)
    .bind(&reference.id)
    .bind(serde_json::to_string(&choices).unwrap())
    .bind(origin)
    .bind(current_play)
    .bind(now() + 6 * 3600)
    .bind(current_play)
    .execute(&mut *tx)
    .await?;
    // 在备用 HLS 上从头播放时，Runner 用此独立链接发送切回原画的信号。
    if active_episode != reference.id && !*app.forbid_proxy.borrow() {
        let active = choices
            .iter()
            .find(|choice| choice.episode_id == active_episode)
            .ok_or_else(|| Error::bad("当前播放源已不可用"))?;
        bind_switch_link(&mut tx, who, &id, current_play, active).await?;
    }
    sqlx::query("UPDATE plays SET native_link_hash=? WHERE id=?")
        .bind(hash(record_binding(&id, current_play)))
        .bind(current_play)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(())
}

async fn require_menu_sources(app: &App, who: &Session<'_>, choices: &[Choice]) -> Result<()> {
    let allowed: std::collections::HashSet<_> = access::sources(app, &who.user.id)
        .await?
        .into_iter()
        .filter(|s| s.active())
        .map(|s| s.id)
        .collect();
    if choices
        .iter()
        .any(|choice| !allowed.contains(&choice.source_id))
    {
        return Err(Error::denied("播放来源使用范围已更新，请重新播放"));
    }
    Ok(())
}

fn direct_order(choices: &[Choice], reference: usize, direct_hls: bool) -> Vec<usize> {
    // STRM 默认读取第一项，按签发时的参考来源置顶，原生 qualities 和选择码沿用原顺序。
    // 旧菜单只为禁止转发的 HLS 置顶，继续按原规则解析已有的直链序号。
    let mut order: Vec<_> = (0..choices.len()).collect();
    let original = &choices[reference];
    if original
        .direct_first
        .unwrap_or_else(|| original.is_hls() && direct_hls)
    {
        order.remove(reference);
        order.insert(0, reference);
    }
    order
}

fn menu_payload(
    choices: &[Choice],
    selected: usize,
    reference: usize,
    direct_hls: bool,
) -> PlaybackMenu {
    let deliver_links = choices[selected].offers_direct_links(direct_hls);
    let direct_order = if deliver_links {
        direct_order(choices, reference, direct_hls)
    } else {
        Vec::new()
    };
    let options = choices
        .iter()
        .map(|choice| MenuOption {
            source: choice.source.clone(),
            legacy_label: choice.resolution.clone(),
            selector: choice.bitrate,
            hls: choice.is_hls(),
            link: deliver_links.then(|| choice.link.clone()),
        })
        .collect();
    PlaybackMenu {
        options,
        selected,
        direct_order,
    }
}

pub(crate) async fn current_link(
    app: &App,
    who: &Session<'_>,
    episode: &str,
) -> Result<Option<String>> {
    let Some(menu) = Menu::latest(app, who, episode).await? else {
        return Ok(None);
    };
    let Some(play) = &menu.active_play_id else {
        return Ok(None);
    };
    let choice = menu.current_choice(app).await?;
    let link = menu.delivery_link(app, &choice, play).await?;
    Ok(Some(menu.start_link(app, &choice, &link)?))
}

/// 后续协商只沿用已签发菜单的兜底标记，不因本次探测失败临时放宽。
pub(crate) async fn client_only_delivery(
    app: &App,
    who: &Session<'_>,
    e: &Episode,
) -> Result<bool> {
    if !*app.forbid_proxy.borrow() {
        return Ok(false);
    }
    let menu = Menu::latest(app, who, &e.id).await?;
    let Some(menu) = menu else { return Ok(false) };
    menu.valid(who)?;
    Ok(menu
        .choices()?
        .iter()
        .any(|choice| choice.client_only && choice.episode_id == e.id && choice.media_url == e.url))
}

async fn validate_alternative(
    app: &App,
    who: &Session<'_>,
    menu: &Menu,
    choice: &Choice,
) -> Result<()> {
    let episode = validate_choice(app, who, menu, choice).await?;
    if let Some(info) = probe::cached(&episode) {
        let client_only = choice.client_only && *app.forbid_proxy.borrow();
        probe::require_native_available(&info, &episode.url, client_only)?;
    }
    Ok(())
}

pub(crate) async fn payload_for_link(
    app: &App,
    who: &Session<'_>,
    link: &str,
) -> Result<Option<PlaybackMenu>> {
    let Some((menu, selected)) = for_link(app, who, link).await? else {
        return Ok(None);
    };
    menu.valid(who)?;
    let direct_hls = *app.forbid_proxy.borrow();
    let choices = if selected.offers_direct_links(direct_hls) {
        // 直链选项已在激活前逐个确认。交付时集中复查使用范围，避免重复取链。
        let choices = menu.choices()?;
        require_menu_sources(app, who, &choices).await?;
        choices
    } else {
        // 原生 HLS 按签发的选择码换线，可直接省略失效备选，保留剩余选择码。
        let mut visible = Vec::new();
        for choice in menu.choices()? {
            if choice.episode_id == selected.episode_id
                || validate_alternative(app, who, &menu, &choice).await.is_ok()
            {
                visible.push(choice);
            }
        }
        visible
    };
    let index = choices
        .iter()
        .position(|choice| choice.episode_id == selected.episode_id)
        .ok_or_else(|| Error::bad("当前播放源已不可用"))?;
    let reference = choices
        .iter()
        .position(|choice| choice.episode_id == menu.reference_episode_id)
        .unwrap_or(index);
    Ok(Some(menu_payload(&choices, index, reference, direct_hls)))
}

pub(crate) async fn record(app: &App, who: &Session<'_>, body: &Value) -> Result<bool> {
    let link = text(body, "play_link");
    let parsed = url::Url::parse(&link).ok();
    tracing::debug!(
        link_length = link.len(),
        relative = link.starts_with('/'),
        absolute = parsed.is_some(),
        query = parsed.as_ref().is_some_and(|url| url.query().is_some()),
        fragment = parsed.as_ref().is_some_and(|url| url.fragment().is_some()),
        source_code = body["bitrate"].as_u64().unwrap_or(0),
        "飞牛播放回传地址类型"
    );
    let resolved = match for_link(app, who, &link).await? {
        Some(known) => Some(known),
        None => bind_native_record_link(app, who, &link, body, true).await?,
    };
    let Some((menu, choice)) = resolved else {
        return Ok(false);
    };
    if menu.closed {
        return Ok(true);
    }
    if menu
        .linked_play_id
        .as_ref()
        .is_some_and(|id| Some(id) != menu.active_play_id.as_ref())
    {
        return Ok(true);
    }
    if let Some(code) = body["bitrate"].as_u64()
        && code >= 90_000_000
        && code != choice.bitrate
    {
        // 飞牛 1.13.1 切回原画时不再请求 play/play。带新选择码的最后一次
        // record 和旧来源的 quit 可能并发，只给这个播放留一个短时回切信号。
        if !*app.forbid_proxy.borrow()
            && let Some(id) = menu.active_play_id.as_deref()
            && choice.episode_id != menu.reference_episode_id
            && choice.is_hls()
            && matches_link(&choice.switch_link(id), &link, true)
            && text(body, "media_guid") == menu.reference_episode_id
            && let Ok(original) = menu.original_hls()
            && original.bitrate == code
        {
            let e = catalog::episode(app, &menu.reference_episode_id).await?;
            fntv::validate_item_media(app, who, &text(body, "item_guid"), &e).await?;
            app.cache_put(&return_key(&menu.id, id), &json!(true), 10)
                .await?;
        }
        return Ok(true);
    }
    if menu.recording_disabled {
        return Ok(true);
    }
    let e = validate_choice(app, who, &menu, &choice).await?;
    fntv::validate_item_media(app, who, &text(body, "item_guid"), &e).await?;
    fntv::validate_item_media(app, who, &text(body, "media_guid"), &e).await?;
    let Some(id) = &menu.active_play_id else {
        return Ok(true);
    };
    let p = playback::owned(app, who, id).await?;
    if p.episode_id != e.id {
        return Ok(true);
    }
    if p.ended {
        if menu.linked_play_id.is_some()
            && p.state == "ended"
            && p.episode_id == menu.reference_episode_id
            && body["ts"].as_f64() == Some(0.0)
            && body["bitrate"].as_u64() == Some(choice.bitrate)
            && text(body, "media_guid") == e.id
        {
            let _ = app.native_replays.send((p.id, hash(link)));
        }
        return Ok(true);
    }
    let info = probe::get(app, &e).await?;
    let position = body["ts"]
        .as_f64()
        .ok_or_else(|| Error::bad("观看位置无效"))?;
    playback::record(
        app,
        &p,
        position,
        info.duration,
        Some(&record_binding(&menu.id, id)),
    )
    .await?;
    Ok(true)
}

pub(crate) async fn range(
    app: &App,
    who: &Session<'_>,
    e: &Episode,
    query: &std::collections::HashMap<String, String>,
    method: Method,
    headers: HeaderMap,
) -> Result<Option<Response>> {
    let linked = query
        .get("playlink")
        .or_else(|| query.get("play_link"))
        .map(String::as_str)
        .or_else(|| {
            headers
                .get("play-link")
                .and_then(|value| value.to_str().ok())
        });
    let menu = if let Some(link) = linked {
        let resolved = match for_link(app, who, link).await? {
            Some(known) => Some(known),
            None => {
                // SDK 在首次媒体读取时已经附带独立 UUID，进度回传尚未绑定它。
                bind_native_record_link(app, who, link, &json!({"media_guid":e.id}), true).await?
            }
        };
        resolved.map(|(menu, _)| menu)
    } else {
        Menu::latest(app, who, &e.id).await?
    };
    let Some(menu) = menu else { return Ok(None) };
    menu.valid(who)?;
    let id = menu
        .active_play_id
        .as_deref()
        .ok_or_else(Error::unauthorized)?;
    if menu
        .linked_play_id
        .as_deref()
        .is_some_and(|linked| linked != id)
    {
        return Err(Error::unauthorized());
    }
    let play = playback::owned(app, who, id).await?;
    if play.ended || play.expires_at <= now() || play.auth_hash != who.auth_hash {
        return Err(Error::unauthorized());
    }
    // range 必须使用这次读取已验证的菜单，旧 SDK 请求不能按新菜单重新选源。
    let choices = menu.choices()?;
    let choice = match selection(&json!(query))? {
        Some(selection) => selection.resolve(app, &menu, &choices)?,
        None => choices
            .iter()
            .find(|choice| choice.episode_id == play.episode_id)
            .ok_or_else(|| Error::bad("播放来源关联已失效"))?,
    };
    fntv::validate_item_media(
        app,
        who,
        &e.id,
        &catalog::episode(app, &choice.episode_id).await?,
    )
    .await?;
    let token = menu.token(choice)?;
    let selector = choice
        .link
        .rsplit('/')
        .next()
        .ok_or_else(Error::unauthorized)?;
    let mut request = Request::builder()
        .method(method)
        .body(axum::body::Body::empty())
        .unwrap();
    *request.headers_mut() = headers;
    Ok(Some(
        media_inner(app, token, selector, request, Some(id)).await?,
    ))
}

enum Selection {
    Direct(usize),
    Bitrate(u64),
}

fn selection(body: &Value) -> Result<Option<Selection>> {
    let number = |value: &Value| value.as_u64().or_else(|| value.as_str()?.parse().ok());
    if let Some(index) = body.get("direct_link_quality_index") {
        let index = number(index).ok_or_else(|| Error::bad("播放来源序号无效"))?;
        return Ok(Some(Selection::Direct(index as usize)));
    }
    Ok(number(&body["bitrate"])
        .filter(|code| *code >= 90_000_000)
        .map(Selection::Bitrate))
}

impl Selection {
    fn resolve<'a>(&self, app: &App, menu: &Menu, choices: &'a [Choice]) -> Result<&'a Choice> {
        match *self {
            Self::Direct(index) => {
                let reference = choices
                    .iter()
                    .position(|choice| choice.episode_id == menu.reference_episode_id)
                    .ok_or_else(|| Error::bad("播放来源菜单已失效，请重新播放"))?;
                direct_order(choices, reference, *app.forbid_proxy.borrow())
                    .get(index)
                    .and_then(|index| choices.get(*index))
            }
            Self::Bitrate(code) => choices.iter().find(|choice| choice.bitrate == code),
        }
        .ok_or_else(|| Error::bad("播放来源选择已失效，请刷新来源"))
    }
}

pub(crate) async fn selected(
    app: &App,
    who: &Session<'_>,
    e: &Episode,
    body: &Value,
    start: bool,
    runner: bool,
) -> Result<Option<(Episode, String)>> {
    let (menu, choice) = if let Some(selection) = selection(body)? {
        let menu = Menu::latest(app, who, &e.id)
            .await?
            .ok_or_else(|| Error::bad("播放来源菜单已失效，请重新播放"))?;
        let choice = selection.resolve(app, &menu, &menu.choices()?)?.clone();
        (menu, choice)
    } else if start {
        // Runner 有时退出后只发 play/play。上游直链不会再触发本站的媒体 GET，
        // 因此在显式起播时复用活动播放，或为已结束的播放签发新身份。
        let Some(menu) = Menu::latest(app, who, &e.id).await? else {
            return Ok(None);
        };
        let choice = menu.current_choice(app).await?;
        if !(menu.position_reset || runner && choice.client_only && choice.is_hls()) {
            return Ok(None);
        }
        (menu, choice)
    } else {
        return Ok(None);
    };
    let target = validate_choice(app, who, &menu, &choice).await?;
    // 激活会替换菜单中的播放并结束原会话。先校验客户端提交的单集身份。
    fntv::validate_item_media(app, who, &text(body, "item_guid"), &target).await?;
    if !start && choice.offers_direct_links(*app.forbid_proxy.borrow()) {
        // STRM 只回传直链数组下标，删除中间项会把旧下标指向其他来源。
        // 在替换播放前要求刷新，保留原会话和此前发出的菜单顺序。
        for other in menu.choices()? {
            if other.episode_id != target.id {
                validate_alternative(app, who, &menu, &other)
                    .await
                    .map_err(|error| {
                        Error(error.0, format!("{}。请退出并重新播放以刷新菜单", error.1))
                    })?;
            }
        }
    }
    let play = activate(app, who, &menu, &choice, Activation::ExplicitSwitch).await?;
    let (menu, choice) = if menu.position_reset {
        let renewed = Menu::latest(app, who, &target.id)
            .await?
            .filter(|menu| menu.active_play_id.as_ref() == Some(&play.id))
            .ok_or_else(|| Error::bad("播放来源已切换，请重新选择"))?;
        let choice = renewed.current_choice(app).await?;
        (renewed, choice)
    } else {
        (menu, choice)
    };
    let link = menu.delivery_link(app, &choice, &play.id).await?;
    let link = if start {
        menu.start_link(app, &choice, &link)?
    } else {
        link
    };
    Ok(Some((target, link)))
}

pub(crate) async fn quit(app: &App, who: &Session<'_>, link: &str) -> Result<bool> {
    let Some((menu, choice)) = for_link(app, who, link).await? else {
        return Ok(false);
    };
    if menu.closed {
        return Ok(true);
    }
    if menu
        .linked_play_id
        .as_ref()
        .is_some_and(|id| Some(id) != menu.active_play_id.as_ref())
    {
        return Ok(true);
    }
    if let Some(play) = menu.active_play_id {
        let p = playback::owned(app, who, &play).await?;
        if p.episode_id == choice.episode_id {
            playback::end(app, &p).await?;
        }
    }
    Ok(true)
}

pub(crate) async fn rpc(app: &App, who: &Session<'_>, body: &Value) -> Result<Option<Value>> {
    let link = text(body, "playLink");
    let resolved = match for_link(app, who, &link).await? {
        Some(known) => Some(known),
        None => bind_native_record_link(app, who, &link, body, false).await?,
    };
    let Some((menu, choice)) = resolved else {
        return Ok(None);
    };
    if menu
        .linked_play_id
        .as_ref()
        .is_some_and(|id| Some(id) != menu.active_play_id.as_ref())
    {
        return Err(Error::bad("播放会话已结束，请重新播放"));
    }
    match text(body, "req").as_str() {
        "media.resetQuality" => {
            let code = body["quality"]["bitrate"]
                .as_u64()
                .ok_or_else(|| Error::bad("播放来源选择无效"))?;
            let target = menu
                .choices()?
                .into_iter()
                .find(|choice| choice.bitrate == code)
                .ok_or_else(|| Error::bad("播放来源选择已失效"))?;
            if choice.is_hls() && !target.is_hls() {
                return Err(Error::bad("来源媒体格式不同，请重新进入该来源播放"));
            }
            let play = activate(app, who, &menu, &target, Activation::Select).await?;
            if opaque_link(&link) {
                // 原位 RPC 换源继续使用相同 SDK 身份；play/play 换源则保留旧身份，
                // 防止客户端随后发送的旧 quit 结束新播放。
                sqlx::query("UPDATE fntv_record_links SET play_id=? WHERE auth_hash=? AND link_hash=? AND menu_id=?")
                    .bind(&play.id).bind(&who.auth_hash).bind(hash(&link)).bind(&menu.id)
                    .execute(&app.db).await?;
            }
            return Ok(Some(
                json!({"id":body["reqid"],"link":client_link(&target.delivery_link(*app.forbid_proxy.borrow()), target.is_hls() && !*app.forbid_proxy.borrow())?}),
            ));
        }
        "media.quit" => {
            quit(app, who, &choice.link).await?;
        }
        _ => {}
    }
    Ok(Some(json!({"id":body["reqid"]})))
}

pub(crate) async fn media(
    State(app): State<App>,
    Path((token, selector)): Path<(String, String)>,
    request: Request,
) -> Response {
    media_inner(&app, &token, &selector, request, None)
        .await
        .unwrap_or_else(|error| {
            // 播放器只显示状态码。记录原因（不含地址和令牌），便于从服务日志判断起播失败在哪一步。
            tracing::warn!(status = error.0.as_u16(), reason = %error.1, "飞牛媒体入口未能交付");
            error.into_response()
        })
}

fn playlist_link(
    p: &playback::Play,
    menu: &Menu,
    token: &str,
    url: &str,
    resources: &mut BTreeMap<String, String>,
) -> Result<String> {
    let asset = playback::direct_asset(p, url, "m3u8", resources)?;
    Ok(format!(
        "{}/v/native-menu/{token}/playlist-{asset}",
        menu.origin.trim_end_matches('/')
    ))
}

struct DirectManifestError {
    error: Error,
    client_direct_reason: Option<String>,
}

impl From<Error> for DirectManifestError {
    fn from(error: Error) -> Self {
        Self {
            error,
            client_direct_reason: None,
        }
    }
}

async fn read_direct_manifest(
    app: &App,
    url: &str,
) -> std::result::Result<(url::Url, String), DirectManifestError> {
    // 只读取并解压有界清单。视频、音频、密钥和初始化分片仍由客户端直接读取上游。
    let response = net::request(app, Method::GET, url, &HeaderMap::new())
        .await
        .map_err(|error| {
            let reason = error.1.clone();
            DirectManifestError {
                error: Error(error.0, format!("HLS 清单读取失败：{}", error.1)),
                client_direct_reason: (error.0 != StatusCode::FORBIDDEN).then_some(reason),
            }
        })?;
    if !response.status().is_success() {
        let status = response.status().as_u16();
        let eligible = probe::client_only_status(status) || matches!(status, 408 | 429 | 500..=599);
        return Err(DirectManifestError {
            error: Error::bad(format!("HLS 清单返回 HTTP {status}，请刷新来源或换源")),
            client_direct_reason: eligible.then(|| format!("HTTP {status}")),
        });
    }
    let base = net::valid_url(response.url().as_str())?;
    let bytes = net::bytes(response, 4 * 1024 * 1024, false)
        .await
        .map_err(|error| {
            let reason = error.1.clone();
            let retryable = reason == "上游响应未完整读取";
            DirectManifestError {
                error: Error(error.0, format!("HLS 清单读取失败：{}", error.1)),
                client_direct_reason: retryable.then_some(reason),
            }
        })?;
    if !probe::is_hls(&bytes) {
        return Err(Error::bad("播放地址未返回有效 HLS 清单，请刷新来源或换源").into());
    }
    let input = String::from_utf8(bytes).map_err(|_| Error::bad("HLS 清单编码无效"))?;
    Ok((base, input))
}

async fn direct_manifest(
    app: &App,
    p: &playback::Play,
    menu: &Menu,
    token: &str,
    url: &str,
) -> std::result::Result<String, DirectManifestError> {
    static URI: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r#"URI="([^"]+)""#).unwrap());
    let (base, input) = read_direct_manifest(app, url).await?;
    let ranges = hls_direct::ranges(app, &base, &input).await?;
    let mut resources = BTreeMap::new();
    let has_version = input
        .lines()
        .any(|line| line.trim().starts_with("#EXT-X-VERSION:"));
    let mut out = String::new();
    let mut next_playlist = false;
    let mut ranged = false;
    let mut encrypted = false;
    for raw in input.trim_start_matches('\u{feff}').lines() {
        let line = raw.trim();
        if line.starts_with('#') {
            if let Some(key) = line.strip_prefix("#EXT-X-KEY:") {
                encrypted = !key.split(',').any(|part| part.trim() == "METHOD=NONE");
            }
            if line.starts_with("#EXT-X-BYTERANGE:") {
                ranged = true;
            }
            if !ranges.is_empty() {
                if line == "#EXTM3U" && !has_version {
                    out.push_str("#EXTM3U\n#EXT-X-VERSION:4\n");
                    continue;
                }
                if let Some(version) = line.strip_prefix("#EXT-X-VERSION:") {
                    let version = version
                        .parse::<u64>()
                        .map_err(|_| Error::bad("HLS 版本字段无效"))?;
                    out.push_str(&format!("#EXT-X-VERSION:{}\n", version.max(4)));
                    continue;
                }
            }
            let playlist_attribute = [
                "#EXT-X-MEDIA:",
                "#EXT-X-I-FRAME-STREAM-INF:",
                "#EXT-X-RENDITION-REPORT:",
            ]
            .iter()
            .any(|prefix| line.starts_with(prefix));
            let mut previous = 0;
            for capture in URI.captures_iter(line) {
                let value = capture.get(1).unwrap();
                out.push_str(&line[previous..value.start()]);
                let resolved = base
                    .join(value.as_str())
                    .map_err(|_| Error::bad("HLS 资源地址无效"))?;
                net::valid_url(resolved.as_str())?;
                let link = if playlist_attribute {
                    playlist_link(p, menu, token, resolved.as_str(), &mut resources)?
                } else {
                    resolved.to_string()
                };
                out.push_str(&link);
                previous = value.end();
            }
            out.push_str(&line[previous..]);
            if line.starts_with("#EXT-X-STREAM-INF:") {
                next_playlist = true;
            }
        } else if !line.is_empty() {
            let resolved = base
                .join(line)
                .map_err(|_| Error::bad("HLS 资源地址无效"))?;
            net::valid_url(resolved.as_str())?;
            if next_playlist || resolved.path().to_ascii_lowercase().ends_with(".m3u8") {
                out.push_str(&playlist_link(
                    p,
                    menu,
                    token,
                    resolved.as_str(),
                    &mut resources,
                )?);
            } else if hls_direct::image_segment(&resolved) {
                // HLS 解复用器会拒绝图片扩展名。此地址只做重定向，媒体字节仍从上游直读。
                if !ranged
                    && !encrypted
                    && let Some(range) = ranges.get(resolved.as_str())
                {
                    out.push_str(&format!(
                        "#EXT-X-BYTERANGE:{}@{}\n",
                        range.length, range.offset
                    ));
                }
                let asset = playback::direct_asset(p, resolved.as_str(), "ts", &mut resources)?;
                out.push_str(&format!(
                    "{}/v/native-menu/{token}/segment-{asset}",
                    menu.origin.trim_end_matches('/')
                ));
            } else {
                out.push_str(resolved.as_str());
            }
            next_playlist = false;
            ranged = false;
        }
        out.push('\n');
    }
    playback::register_assets(app, p, &resources).await?;
    Ok(out)
}

fn proxy_access(token: &str, play_id: &str) -> String {
    hash(format!("native-proxy:{token}:{play_id}"))
}

async fn bind_proxy_access(app: &App, play: &playback::Play, token: &str) -> Result<String> {
    let access = proxy_access(token, &play.id);
    let digest = hash(&access);
    if play.access_hash != digest {
        sqlx::query("UPDATE plays SET access_hash=? WHERE id=? AND ended=0 AND mode='proxy'")
            .bind(digest)
            .bind(&play.id)
            .execute(&app.db)
            .await?;
    }
    Ok(access)
}

pub(crate) async fn require_proxy_service(app: &App, play: &playback::Play) -> Result<()> {
    if play.mode != "proxy" || play.native_link_hash.is_empty() {
        return Ok(());
    }
    let menu: Option<Menu> = sqlx::query_as(
        "SELECT * FROM fntv_playback_menus WHERE auth_hash=? AND active_play_id=? ORDER BY rowid DESC LIMIT 1",
    ).bind(&play.auth_hash).bind(&play.id).fetch_optional(&app.db).await?;
    if let Some(menu) = menu {
        if menu.closed || menu.expires_at <= now() {
            return Err(Error::unauthorized());
        }
        menu.require_service(app).await?;
    }
    Ok(())
}

async fn issuing_menu(
    app: &App,
    issued: &playback::Play,
    access: &str,
    asset_id: &str,
) -> Result<(Menu, Choice)> {
    let url: String = sqlx::query_scalar("SELECT url FROM media_assets WHERE play_id=? AND id=?")
        .bind(&issued.id)
        .bind(asset_id)
        .fetch_optional(&app.db)
        .await?
        .ok_or_else(Error::unauthorized)?;
    // SDK 原位重播后会把自己的 UUID 绑定到新播放。原始菜单身份以签发记录为准。
    let mut candidates = sqlx::query_as::<_, Menu>(
        "SELECT * FROM fntv_playback_menus WHERE auth_hash=? AND user_id=? AND reference_episode_id=? AND expires_at>? ORDER BY rowid DESC",
    ).bind(&issued.auth_hash).bind(&issued.user_id).bind(&issued.episode_id).bind(now()).fetch(&app.db);
    while let Some(candidate) = candidates.next().await {
        let menu = candidate?;
        if issued.native_link_hash == hash(record_binding(&menu.id, &issued.id)) {
            let original = menu.original_hls()?;
            if original.media_url != url
                && proxy_access(menu.token(&original)?, &issued.id) == access
            {
                return Ok((menu, original));
            }
            break;
        }
    }
    Err(Error::unauthorized())
}

async fn replay_confirmation(
    app: &App,
    play: &playback::Play,
    mut reports: tokio::sync::broadcast::Receiver<(String, String)>,
) -> Result<Activation> {
    // 片尾的“重新播放”沿用同一 SDK 身份，不经过 /stream。客户端先读缓存分片，
    // 约五秒后才发送带认证的零位置上报。普通退出或单独重放旧地址无法打开媒体。
    let at_end: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM progress WHERE user_id=? AND film_id=? AND episode_id=? \
         AND authority=? AND duration>0 AND position>0 AND position>=duration-16)",
    )
    .bind(&play.user_id)
    .bind(&play.film_id)
    .bind(&play.episode_id)
    .bind(play.seq)
    .fetch_one(&app.db)
    .await?;
    if !at_end || play.recording_disabled {
        return Err(Error::unauthorized());
    }
    let wait = async {
        while let Ok((id, sdk_hash)) = reports.recv().await {
            if id == play.id {
                return Ok(Activation::Replay { sdk_hash });
            }
        }
        Err(Error::unauthorized())
    };
    tokio::time::timeout(Duration::from_secs(7), wait)
        .await
        .map_err(|_| Error::unauthorized())?
}

/// 飞牛 SDK 重新起播、切回原画时可能跳过 media/range，直接读取旧清单。
/// 旧会话只提供已经登记过的资源映射，交付和后续子清单都使用当前播放。
pub(crate) async fn cached_proxy_target(
    app: &App,
    issued: &playback::Play,
    access: &str,
    asset_id: &str,
    method: &Method,
    reports: tokio::sync::broadcast::Receiver<(String, String)>,
) -> Result<(playback::Play, String)> {
    let (previous, original) = issuing_menu(app, issued, access, asset_id).await?;
    let who = Session {
        plugin: &previous.plugin_id,
        identity: auth::identity_for_hash(app, &issued.auth_hash).await?,
    };
    let menu = Menu::latest(app, &who, &issued.episode_id)
        .await?
        .ok_or_else(Error::unauthorized)?;
    menu.valid(&who)?;
    menu.require_service(app).await?;
    let target = menu.original_hls()?;
    if menu.reference_episode_id != issued.episode_id
        || menu.origin != previous.origin
        || target.source_id != original.source_id
        || target.media_url != original.media_url
    {
        return Err(Error::unauthorized());
    }
    playback::proxy_allowed(app, issued).await?;
    let active = menu
        .active_play_id
        .as_deref()
        .ok_or_else(Error::unauthorized)?;
    let mut play = playback::owned(app, &who, active).await?;
    if play.auth_hash != who.auth_hash || play.expires_at <= now() || play.seq < issued.seq {
        return Err(Error::unauthorized());
    }
    if play.ended {
        if method != Method::GET || play.state != "ended" || play.mode != "proxy" {
            return Err(Error::unauthorized());
        }
        let action = if play.episode_id == target.episode_id {
            replay_confirmation(app, &play, reports).await?
        } else {
            Activation::ReturnToOriginal
        };
        play = activate(app, &who, &menu, &target, action).await?;
    } else {
        if play.episode_id != target.episode_id || play.mode != "proxy" {
            return Err(Error::unauthorized());
        }
        validate_choice(app, &who, &menu, &target).await?;
    }
    let access = bind_proxy_access(app, &play, menu.token(&target)?).await?;
    Ok((play, access))
}

/// 飞牛会沿用同一媒体上一次起播时取得的清单，其中的子清单与分片地址属于已经结束的
/// 菜单或播放会话。这些地址只用于空认证头的直读：登录仍然有效、来源仍获准使用且播放
/// 地址没有变化时照常交付，不激活来源，也不改变当前播放和进度归属。
async fn stale_direct_asset(
    app: &App,
    menu: &Menu,
    token: &str,
    asset: &str,
    segment: bool,
) -> Result<Option<Response>> {
    let who = auth::identity_for_hash(app, &menu.auth_hash).await?;
    if menu.user_id != who.user.id {
        return Ok(None);
    }
    let row: Option<(String, String)> = sqlx::query_as(
        "SELECT a.url,p.id FROM media_assets a JOIN plays p ON p.id=a.play_id \
         WHERE a.id=? AND p.user_id=? AND p.auth_hash=?",
    )
    .bind(asset)
    .bind(&who.user.id)
    .bind(&who.auth_hash)
    .fetch_optional(&app.db)
    .await?;
    let Some((url, play_id)) = row else {
        return Ok(None);
    };
    let p = playback::get(app, &play_id).await?;
    let Some(choice) = menu
        .choices()?
        .into_iter()
        .find(|choice| choice.episode_id == p.episode_id)
    else {
        return Ok(None);
    };
    // 转发会话沿用原有的严格路径；已由服务端生成并登记子资源的直链清单可继续直读。
    if p.mode != "direct" || !choice.is_hls() {
        return Ok(None);
    }
    let (e, _, _) = catalog::available(app, &who.user.id, &choice.episode_id).await?;
    if e.url != choice.media_url {
        return Err(Error::bad("播放地址已更新，请刷新来源"));
    }
    if segment {
        return Ok(Some(Redirect::temporary(&url).into_response()));
    }
    let manifest = direct_manifest(app, &p, menu, token, &url)
        .await
        .map_err(|error| error.error)?;
    current_episode(app, &who.user.id, &e).await?;
    menu.require_service(app).await?;
    Ok(Some(
        Response::builder()
            .header("cache-control", "no-store")
            .header("content-type", "application/vnd.apple.mpegurl")
            .body(axum::body::Body::from(manifest))
            .unwrap(),
    ))
}

async fn media_inner(
    app: &App,
    token: &str,
    selector: &str,
    request: Request,
    range_play: Option<&str>,
) -> Result<Response> {
    if !matches!(*request.method(), Method::GET | Method::HEAD) {
        return Err(Error::bad("媒体仅支持 GET/HEAD"));
    }
    let menu = get(app, token).await?;
    if range_play.is_some() && menu.active_play_id.as_deref() != range_play {
        return Err(Error::unauthorized());
    }
    // 宿主直接交付旧菜单和子清单；这些链接同样受服务停用、故障和卸载约束。
    menu.require_service(app).await?;
    let child_asset = selector.strip_prefix("playlist-");
    let segment_asset = selector.strip_prefix("segment-");
    let unauthenticated = !["authorization", "cookie", "authx"]
        .iter()
        .any(|name| request.headers().contains_key(*name));
    if let Some(asset) = child_asset.or(segment_asset)
        && request.method() == Method::GET
        && unauthenticated
        && range_play.is_none()
        && (menu.closed || menu.expires_at <= now() || {
            // 同一菜单内换源后，播放器也可能读取先前来源的清单。
            let current = menu.active_play_id.as_deref().unwrap_or("");
            !sqlx::query_scalar::<_, bool>(
                "SELECT EXISTS(SELECT 1 FROM media_assets WHERE id=? AND play_id=?)",
            )
            .bind(asset)
            .bind(current)
            .fetch_one(&app.db)
            .await?
        })
        && let Some(response) =
            stale_direct_asset(app, &menu, token, asset, segment_asset.is_some()).await?
    {
        return Ok(response);
    }
    let who = identity(app, &menu).await?;
    let switched = switched_play(selector);
    if let Some(id) = switched
        && (menu.active_play_id.as_deref() != Some(id)
            || playback::owned(app, &who, id).await?.ended)
    {
        return Err(Error::unauthorized());
    }
    let force_proxy = range_play.is_some() || switched.is_some();
    let choice = if switched.is_some()
        || selector == "stream.m3u8"
        || child_asset.is_some()
        || segment_asset.is_some()
    {
        let choice = menu.current_choice(app).await?;
        if !choice.is_hls() {
            return Err(Error::bad("播放来源格式已变更，请重新播放"));
        }
        choice
    } else {
        menu.choices()?
            .get(choice_index(selector)?)
            .cloned()
            .ok_or_else(|| Error::bad("播放来源序号无效"))?
    };
    let e = validate_choice(app, &who, &menu, &choice).await?;
    let media_url = if let Some(asset) = child_asset.or(segment_asset) {
        sqlx::query_scalar::<_, String>(
            "SELECT a.url FROM media_assets a JOIN plays p ON p.id=a.play_id \
             WHERE a.id=? AND p.id=? AND p.episode_id=?",
        )
        .bind(asset)
        .bind(menu.active_play_id.as_deref().unwrap_or(""))
        .bind(&e.id)
        .fetch_optional(&app.db)
        .await?
        .ok_or_else(Error::missing)?
    } else {
        e.url.clone()
    };
    let carries_auth = ["authorization", "cookie", "authx"]
        .iter()
        .any(|name| request.headers().contains_key(*name));
    if request.method() == Method::HEAD {
        let info = probe::get(app, &e).await?;
        current_episode(app, &who.user.id, &e).await?;
        menu.require_service(app).await?;
        probe::require_native_available(
            &info,
            &e.url,
            choice.client_only && *app.forbid_proxy.borrow(),
        )?;
        let play = playback::owned(
            app,
            &who,
            menu.active_play_id
                .as_deref()
                .ok_or_else(|| Error::bad("播放来源关联已失效"))?,
        )
        .await?;
        if segment_asset.is_some() && play.mode == "direct" && !carries_auth && !force_proxy {
            return Ok(Redirect::temporary(&media_url).into_response());
        }
        if play.mode == "direct" && !carries_auth && !force_proxy && info.kind != "hls" {
            return Ok(Redirect::temporary(&e.url).into_response());
        }
        if play.mode == "proxy" || force_proxy || carries_auth {
            playback::proxy_allowed(app, &play).await?;
        }
        let mut builder = Response::builder()
            .header("cache-control", "no-store")
            .header(
                "content-type",
                if info.kind == "hls" {
                    "application/vnd.apple.mpegurl"
                } else {
                    "video/mp4"
                },
            );
        if info.size > 0 {
            builder = builder
                .header("content-length", info.size)
                .header("accept-ranges", "bytes");
        }
        return Ok(builder.body(axum::body::Body::empty()).unwrap());
    }
    let action = if force_proxy {
        Activation::BoundRead
    } else {
        Activation::Select
    };
    let mut p = activate(app, &who, &menu, &choice, action).await?;
    // 认证头只留在本站。原生 STRM 空头请求可直接跟随到源，其他端安全地同源转发。
    if p.mode == "direct" && !carries_auth && !force_proxy {
        if segment_asset.is_some() {
            return Ok(Redirect::temporary(&media_url).into_response());
        }
        if choice.is_hls() {
            let manifest = match direct_manifest(app, &p, &menu, token, &media_url).await {
                Ok(manifest) => manifest,
                Err(error)
                    if choice.client_only
                        && *app.forbid_proxy.borrow()
                        && error.client_direct_reason.is_some() =>
                {
                    let reason = error.client_direct_reason.unwrap();
                    menu.require_service(app).await?;
                    let fresh_who = identity(app, &menu).await?;
                    validate_choice(app, &fresh_who, &menu, &choice).await?;
                    let source = catalog::source(app, &choice.source_id).await?;
                    let notice = format!(
                        "服务器无法读取来源“{}”的清单（{reason}），已交给播放器直连上游尝试；如仍失败请换源",
                        source.name
                    );
                    playback::event(app, &p, "client_direct_attempt", &notice).await?;
                    return Ok(Redirect::temporary(&media_url).into_response());
                }
                Err(error) => {
                    playback::event(app, &p, "manifest_error", &error.error.1).await?;
                    return Err(error.error);
                }
            };
            menu.require_service(app).await?;
            let fresh_who = identity(app, &menu).await?;
            validate_choice(app, &fresh_who, &menu, &choice).await?;
            return Ok(Response::builder()
                .header("cache-control", "no-store")
                .header("content-type", "application/vnd.apple.mpegurl")
                .body(axum::body::Body::from(manifest))
                .unwrap());
        }
        return Ok(Redirect::temporary(&e.url).into_response());
    }
    if p.mode == "direct" {
        playback::fallback(app, &who, &p.id, "headers").await?;
        p = playback::get(app, &p.id).await?;
    }
    let access = bind_proxy_access(app, &p, token).await?;
    let root = playback::asset(app, &p, &media_url).await?;
    playback::proxy(
        app,
        &access,
        &root,
        request.method().clone(),
        request.headers().clone(),
    )
    .await
}
