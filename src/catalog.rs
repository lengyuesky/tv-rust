use crate::{access, core::*, net, probe, sources as connectors};
use axum::http::{HeaderMap, Method};
use futures_util::{StreamExt, TryStreamExt, stream};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashSet};
pub(crate) use tv_plugin_proto::episode::episode_number;
use tv_plugin_proto::{episode::clean, source::Work};

#[derive(Clone, Serialize, Deserialize, sqlx::FromRow)]
pub struct Source {
    pub id: String,
    pub subscription_id: String,
    pub source_key: String,
    pub plugin_id: String,
    #[serde(skip)]
    pub(crate) plugin_fields: String,
    #[sqlx(skip)]
    pub plugin_ready: bool,
    #[serde(skip)]
    #[sqlx(skip)]
    pub(crate) plugin_generation: u64,
    pub name: String,
    pub api: String,
    pub detail: String,
    pub enabled: bool,
    pub present: bool,
    pub upstream_enabled: bool,
    pub note: String,
}
impl Source {
    pub fn active(&self) -> bool {
        self.enabled && self.present && self.upstream_enabled && self.plugin_ready
    }
}
#[derive(Clone, Default, Serialize)]
pub(crate) struct SourceHealth {
    pub probed: u64,
    pub verified: u64,
    pub rejected: u64,
    pub web_pages: u64,
    pub last_probed_at: i64,
}
impl SourceHealth {
    fn rank(&self) -> u8 {
        if self.verified > 0 {
            0
        } else if self.probed > 0 && self.rejected == self.probed {
            2
        } else {
            1
        }
    }
}
#[derive(Clone, Serialize, Deserialize, sqlx::FromRow)]
pub struct Film {
    pub id: String,
    pub source_id: String,
    pub vod_id: String,
    pub title: String,
    pub year: String,
    pub kind: String,
    pub category: String,
    pub poster: String,
    pub overview: String,
    pub remarks: String,
    pub actor: String,
    pub director: String,
    pub updated_at: i64,
    pub detailed_at: i64,
}
#[derive(Clone, Serialize, Deserialize, sqlx::FromRow)]
pub struct Episode {
    pub id: String,
    pub film_id: String,
    pub line_name: String,
    pub line_order: i64,
    pub line_key: String,
    pub external_id: String,
    pub url_expires_at: Option<i64>,
    pub title: String,
    pub number: i64,
    pub url: String,
    pub active: bool,
    pub probe: String,
    pub probed_at: i64,
}

fn version_markers(f: &Film) -> Vec<&'static str> {
    let description = format!("{} {} {}", f.title, f.remarks, f.category);
    work_markers(&description)
}
fn work_markers(description: &str) -> Vec<&'static str> {
    [
        "合集",
        "合辑",
        "删减",
        "加长",
        "导演剪辑",
        "特别篇",
        "特别版",
        "重制",
        "修复",
        "剧场版",
        "抢先",
    ]
    .into_iter()
    .filter(|marker| description.contains(marker))
    .collect()
}

pub fn group_key(f: &Film) -> String {
    // 年份未知的条目无法确认是同一作品，明显不同的版本也各自展示。
    if f.year.trim().is_empty() {
        return f.id.clone();
    }
    json!([
        f.title.trim().to_lowercase(),
        f.year.trim(),
        f.kind,
        version_markers(f)
    ])
    .to_string()
}

fn is_non_feature_movie(title: &str) -> bool {
    let lower = title.to_lowercase();
    [
        "预告", "花絮", "特辑", "彩蛋", "片花", "宣传", "先导", "番外", "访谈", "幕后", "解说",
    ]
    .iter()
    .any(|word| lower.contains(word))
        || lower
            .split(|c: char| !c.is_ascii_alphanumeric())
            .any(|part| matches!(part, "mv" | "pv"))
}

fn is_movie_feature_label(title: &str) -> bool {
    let trimmed = title.trim();
    if trimmed.is_empty() || is_non_feature_movie(trimmed) || !work_markers(trimmed).is_empty() {
        return false;
    }
    const FEATURE_TOKENS: &[&str] = &[
        "中英双字",
        "中英字幕",
        "中文字幕",
        "双语字幕",
        "blu-ray",
        "bluray",
        "web-dl",
        "webdl",
        "bdrip",
        "hdrip",
        "dvdrip",
        "无水印",
        "2160p",
        "1080p",
        "720p",
        "480p",
        "uhd",
        "cam",
        "dvd",
        "web",
        "正片",
        "全集",
        "电影",
        "蓝光",
        "超清",
        "高清",
        "标清",
        "极清",
        "原画",
        "臻彩",
        "中字",
        "双字",
        "中英",
        "英字",
        "字幕",
        "国语",
        "粤语",
        "英语",
        "日语",
        "韩语",
        "原声",
        "双语",
        "配音",
        "4k",
        "hd",
        "bd",
        "tc",
        "ts",
    ];
    let mut rest = trimmed.to_lowercase();
    loop {
        rest = rest
            .trim_start_matches(|c: char| {
                c.is_whitespace()
                    || matches!(
                        c,
                        '-' | '_' | '/' | '·' | '(' | ')' | '（' | '）' | '[' | ']' | '【' | '】'
                    )
            })
            .to_owned();
        if rest.is_empty() {
            return true;
        }
        let Some(next) = FEATURE_TOKENS
            .iter()
            .find_map(|token| rest.strip_prefix(token))
        else {
            return false;
        };
        rest = next.to_owned();
    }
}

pub async fn switch_hint(app: &App, user: &str, target_id: &str, from_id: &str) -> Result<Value> {
    if target_id == from_id || from_id.is_empty() {
        return Ok(Value::Null);
    }
    // 只读取当前账号的原来源进度；匹配只产生选集建议，不合并收藏或进度。
    let prior: Option<(String, f64)> =
        sqlx::query_as("SELECT episode_id,position FROM progress WHERE user_id=? AND film_id=?")
            .bind(user)
            .bind(from_id)
            .fetch_optional(&app.db)
            .await?;
    let Some((episode_id, position)) = prior else {
        return Ok(
            json!({"matched":false,"message":"原来源尚无可用观看进度，请在新来源选择要播放的单集。"}),
        );
    };
    switch_episode_hint(app, user, target_id, from_id, &episode_id, None, position).await
}

/// 目录身份和换线必须对原线路使用相同的判定，重复集号只能用原始单集 ID。
pub(crate) async fn unique_episode_number(app: &App, episode: &Episode) -> Result<Option<u32>> {
    let Some(number) = episode_number(&episode.title) else {
        return Ok(None);
    };
    let titles: Vec<String> = sqlx::query_scalar(
        "SELECT title FROM episodes WHERE film_id=? AND line_name=? AND active=1",
    )
    .bind(&episode.film_id)
    .bind(&episode.line_name)
    .fetch_all(&app.db)
    .await?;
    let count = titles
        .iter()
        .filter(|title| episode_number(title) == Some(number))
        .take(2)
        .count();
    Ok((count == 1).then_some(number))
}

pub async fn switch_episode_hint(
    app: &App,
    user: &str,
    target_id: &str,
    from_id: &str,
    episode_id: &str,
    line: Option<&str>,
    position: f64,
) -> Result<Value> {
    let from = film(app, from_id).await?;
    let target = film(app, target_id).await?;
    access::require_source(app, user, &from.source_id).await?;
    access::require_source(app, user, &target.source_id).await?;
    let original = episode(app, episode_id).await?;
    if original.film_id != from.id {
        return Err(Error::bad("换源单集不属于当前影片"));
    }
    let source = source(app, &from.source_id).await?;
    let mut hint = json!({"matched":false,"from_episode":original.title,"from_position":position,"from_source":source.name,
        "message":"无法确认对应单集，请核对版本并重新选集。"});
    if from.id != target.id
        && (from.year.trim().is_empty()
            || group_key(&from) != group_key(&target)
            || !version_markers(&from).is_empty()
            || !version_markers(&target).is_empty())
    {
        hint["message"] = json!("标题、年份或版本无法确认一致，请在新来源重新选集。");
        return Ok(hint);
    }
    let candidates: Vec<_> = episodes(app, target_id)
        .await?
        .into_iter()
        .filter(|e| line.is_none_or(|name| e.line_name == name))
        .collect();
    let matching = if from.kind == "Movie" {
        // 花絮、预告和多个剪辑不猜测为正片；识别常见电影清晰度/音轨标签（HD、1080P、中字等）及单集线路。
        let original_is_feature = is_movie_feature_label(&original.title)
            || (!is_non_feature_movie(&original.title)
                && work_markers(&original.title).is_empty()
                && episodes(app, from_id)
                    .await?
                    .iter()
                    .filter(|e| e.line_name == original.line_name)
                    .count()
                    == 1);
        if !original_is_feature {
            None
        } else {
            let mut by_line = BTreeMap::<i64, Vec<&Episode>>::new();
            for e in &candidates {
                by_line.entry(e.line_order).or_default().push(e);
            }
            let mut matched_line: Option<Vec<&Episode>> = None;
            for line_eps in by_line.into_values() {
                let explicit: Vec<&Episode> = line_eps
                    .iter()
                    .copied()
                    .filter(|e| is_movie_feature_label(&e.title))
                    .collect();
                if !explicit.is_empty() {
                    matched_line = Some(explicit);
                    break;
                }
                if line_eps.len() == 1
                    && !is_non_feature_movie(&line_eps[0].title)
                    && work_markers(&line_eps[0].title).is_empty()
                {
                    matched_line = Some(line_eps);
                    break;
                }
            }
            matched_line.and_then(|matches| (matches.len() == 1).then(|| matches[0]))
        }
    } else if let Some(number) = unique_episode_number(app, &original).await? {
        let mut lines = BTreeMap::<i64, Vec<&Episode>>::new();
        for e in &candidates {
            if episode_number(&e.title) == Some(number) {
                lines.entry(e.line_order).or_default().push(e);
            }
        }
        // 同一线路重复标记相同集号时不猜测；线路之间的同集号可供用户切换。
        lines
            .into_values()
            .next()
            .and_then(|matches| (matches.len() == 1).then(|| matches[0]))
    } else {
        None
    };
    if let Some(e) = matching {
        hint["matched"] = json!(true);
        hint["episode_id"] = json!(e.id);
        hint["episode_title"] = json!(e.title);
        hint["message"] = json!(format!(
            "已找到对应的{}，播放前请核对版本。新来源使用自己的观看进度。",
            e.title
        ));
    }
    Ok(hint)
}

pub async fn playback_sources(
    app: &App,
    user: &str,
    id: &str,
    discover: bool,
    refresh: bool,
) -> Result<Value> {
    let current = film(app, id).await?;
    access::require_source(app, user, &current.source_id).await?;
    let status = if discover {
        let mode = if refresh {
            SearchMode::Refresh
        } else {
            SearchMode::Normal
        };
        search_inner(app, user, &current.title, 1, None, mode).await?["sources"].clone()
    } else {
        json!([])
    };
    let allowed: HashSet<_> = access::sources(app, user)
        .await?
        .into_iter()
        .filter(Source::active)
        .map(|s| s.id)
        .collect();
    let rows: Vec<Film> = sqlx::query_as::<_, Film>(
        "SELECT * FROM films WHERE lower(trim(title))=? AND trim(year)=? AND kind=? ORDER BY updated_at DESC,id",
    ).bind(current.title.trim().to_lowercase()).bind(current.year.trim()).bind(&current.kind)
        .fetch_all(&app.db).await?;
    let mut items = Vec::new();
    if known_year(current.year.trim()) {
        for f in rows {
            if !allowed.contains(&f.source_id) || group_key(&f) != group_key(&current) {
                continue;
            }
            let source = source(app, &f.source_id).await?;
            items.push(
                json!({"id":f.id,"title":f.title,"year":f.year,"kind":f.kind,
                "source_id":source.id,"source_name":source.name,"remarks":f.remarks}),
            );
            if items.len() >= 100 {
                break;
            }
        }
    }
    access::require_source(app, user, &current.source_id).await?;
    let fresh: HashSet<_> = access::sources(app, user)
        .await?
        .into_iter()
        .filter(Source::active)
        .map(|s| s.id)
        .collect();
    items.retain(|item| fresh.contains(&text(item, "source_id")));
    let sources: Vec<_> = status
        .as_array()
        .into_iter()
        .flatten()
        .filter(|s| fresh.contains(&text(s, "id")))
        .cloned()
        .collect();
    Ok(json!({"items":items,"sources":sources}))
}

pub async fn source_quality(
    app: &App,
    user: &str,
    target_id: &str,
    from_id: &str,
    episode_id: &str,
    refresh: bool,
    selected: bool,
) -> Result<Value> {
    let (_, from, _) = available(app, user, episode_id).await?;
    if from.id != from_id {
        return Err(Error::bad("画质参考单集不属于当前影片"));
    }
    let target = film(app, target_id).await?;
    access::require_source(app, user, &target.source_id).await?;
    if target.id != from.id
        && (!known_year(from.year.trim()) || group_key(&from) != group_key(&target))
    {
        return Err(Error::bad("只能比较同一作品的来源画质"));
    }
    if target.id != from.id || refresh {
        detail(app, user, target_id, refresh).await?;
    }
    let mut choices = Vec::new();
    if target.id == from.id {
        choices.push(available(app, user, episode_id).await?.0);
    } else {
        let lines: BTreeMap<_, _> = episodes(app, target_id)
            .await?
            .into_iter()
            .map(|episode| (episode.line_order, episode.line_name))
            .collect();
        for line in lines.into_values() {
            let hint =
                switch_episode_hint(app, user, target_id, from_id, episode_id, Some(&line), 0.0)
                    .await?;
            if hint["matched"] == true {
                choices.push(available(app, user, &text(&hint, "episode_id")).await?.0);
            }
        }
    }
    let mut measured = Vec::new();
    for e in choices {
        let quality = match probe::source_quality(app, user, &e, refresh, selected).await {
            Ok(info) => probe::quality(&info),
            Err(error)
                if matches!(
                    error.0,
                    axum::http::StatusCode::UNAUTHORIZED | axum::http::StatusCode::FORBIDDEN
                ) =>
            {
                return Err(error);
            }
            Err(_) => json!({}),
        };
        let fresh = available(app, user, &e.id).await?.0;
        if fresh.url != e.url {
            return Err(Error::bad("播放地址已更新，请重新识别画质"));
        }
        measured.push(json!({"episode_id":e.id,"episode_title":e.title,"line_name":e.line_name,"quality":quality}));
    }
    available(app, user, episode_id).await?;
    access::require_source(app, user, &target.source_id).await?;
    let rank = |item: &Value| {
        let q = &item["quality"];
        let width = q["width"].as_f64().unwrap_or(0.0) as u64;
        let height = q["height"].as_f64().unwrap_or(0.0) as u64;
        if width == 0 || height == 0 {
            (0, 0)
        } else {
            (height, width)
        }
    };
    measured.sort_by_key(|item| std::cmp::Reverse(rank(item)));
    let best = measured.first();
    Ok(json!({"id":target_id,"reference_episode_id":episode_id,
        "status":if best.is_none() {"episode_required"} else if best.is_some_and(|item|rank(item)>(0,0)) {"measured"} else {"unknown"},
        "quality":best.map(|item|item["quality"].clone()).unwrap_or(json!({})),
        "episode_id":best.map(|item|text(item,"episode_id")).unwrap_or_default(),
        "episode_title":best.map(|item|text(item,"episode_title")).unwrap_or_default(),
        "line_name":best.map(|item|text(item,"line_name")).unwrap_or_default(),
        "lines":measured}))
}
#[derive(sqlx::FromRow)]
struct Subscription {
    id: String,
    plugin_id: String,
    name: String,
    url: String,
    interval_seconds: i64,
    updated_at: i64,
    checked_at: i64,
    error: String,
    all_users: bool,
}

async fn download_config(app: &App, url: &str) -> Result<String> {
    tokio::time::timeout(net::JSON_TIMEOUT, async {
        let r = net::request(app, Method::GET, url, &HeaderMap::new()).await?;
        if !r.status().is_success() {
            return Err(Error::bad(format!("订阅返回 HTTP {}", r.status().as_u16())));
        }
        String::from_utf8(net::bytes(r, 4 * 1024 * 1024, false).await?)
            .map_err(|_| Error::bad("订阅不是 UTF-8 文本"))
    })
    .await
    .map_err(|_| Error::bad("订阅下载超时"))?
}
async fn apply_config(
    app: &App,
    id: &str,
    name: &str,
    url: &str,
    importer: &connectors::Importer,
    content: String,
    usage: Option<&access::Usage>,
) -> Result<()> {
    let content = if url.is_empty() {
        content
    } else {
        download_config(app, url).await?
    };
    let parsed = importer.parse(content).await?;
    let plugin = &importer.endpoint.id;
    let ttl = parsed.interval_seconds.clamp(300, 7 * 86400);
    let mut instances = Vec::with_capacity(parsed.sources.len());
    for source in parsed.sources {
        let source_id = guid(&["source", id, &source.key]);
        let fields = importer
            .prepare_fields(app, &source_id, &source.fields)
            .await?;
        instances.push((source_id, source, fields));
    }
    let mut tx = app.db.begin_with("BEGIN IMMEDIATE").await?;
    let previous: BTreeMap<_, _> =
        sqlx::query_as::<_, Source>("SELECT * FROM sources WHERE subscription_id=?")
            .bind(id)
            .fetch_all(&mut *tx)
            .await?
            .into_iter()
            .map(|s| (s.id.clone(), s))
            .collect();
    let mut changed_config = Vec::new();
    // 规范化的实例保存在 sources。订阅原文可能含私密字段，不再写入旧版快照列。
    let changed = sqlx::query(
        "INSERT INTO subscriptions(id,name,url,plugin_id,config,interval_seconds,updated_at,checked_at) \
         VALUES(?,?,?,?,'{}',?,?,?) ON CONFLICT(id) DO UPDATE SET \
         name=excluded.name,url=excluded.url,config=excluded.config,interval_seconds=excluded.interval_seconds,\
         updated_at=excluded.updated_at,checked_at=excluded.checked_at,error='' \
         WHERE subscriptions.plugin_id=excluded.plugin_id AND subscriptions.removed_at=0",
    ).bind(id).bind(name).bind(url).bind(plugin).bind(ttl).bind(now()).bind(now()).execute(&mut *tx).await?;
    if changed.rows_affected() == 0 {
        return Err(Error::bad("订阅已移除或已绑定其他影视源插件"));
    }
    sqlx::query("UPDATE sources SET present=0 WHERE subscription_id=?")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    for (source_id, source, fields) in instances {
        if previous.get(&source_id).is_some_and(|s| {
            s.api != fields.api || s.detail != fields.detail || s.plugin_fields != fields.encoded
        }) {
            changed_config.push(source_id.clone());
        }
        let changed = sqlx::query("INSERT INTO sources(id,subscription_id,source_key,name,api,detail,upstream_enabled,note,plugin_id,plugin_fields) \
            VALUES(?,?,?,?,?,?,?,?,?,?) ON CONFLICT(subscription_id,source_key) DO UPDATE SET \
            name=excluded.name,api=excluded.api,detail=excluded.detail,present=1,upstream_enabled=excluded.upstream_enabled,\
            note=excluded.note,plugin_fields=excluded.plugin_fields WHERE sources.plugin_id=excluded.plugin_id")
            .bind(source_id).bind(id).bind(source.key).bind(source.name).bind(fields.api)
            .bind(fields.detail).bind(!source.disabled).bind(source.note)
            .bind(plugin).bind(fields.encoded).execute(&mut *tx).await?;
        if changed.rows_affected() == 0 {
            return Err(Error::bad("来源已绑定其他影视源插件，请使用新的源 ID"));
        }
    }
    if importer.spec.instances == "single" {
        let count: i64 =
            sqlx::query_scalar("SELECT count(*) FROM sources WHERE plugin_id=? AND present=1")
                .bind(plugin)
                .fetch_one(&mut *tx)
                .await?;
        if count > 1 {
            return Err(Error::bad(format!("影视源插件 {plugin} 只支持一个实例")));
        }
    }
    for source_id in &changed_config {
        sqlx::query("UPDATE films SET detailed_at=0 WHERE source_id=?")
            .bind(source_id)
            .execute(&mut *tx)
            .await?;
        sqlx::query("UPDATE episodes SET url='',url_expires_at=NULL,probe='{}',probed_at=0 WHERE url_expires_at IS NOT NULL AND film_id IN (SELECT id FROM films WHERE source_id=?)")
            .bind(source_id).execute(&mut *tx).await?;
    }
    let mut inactive: Vec<String> = sqlx::query_scalar(
        "SELECT id FROM sources WHERE subscription_id=? AND (present=0 OR upstream_enabled=0)",
    )
    .bind(id)
    .fetch_all(&mut *tx)
    .await?;
    if let Some(usage) = usage {
        access::write_usage(&mut tx, id, usage).await?;
    }
    sqlx::query("DELETE FROM cache WHERE key LIKE 'search:%'")
        .execute(&mut *tx)
        .await?;
    {
        let _current = app
            .plugins
            .guard_endpoint(&importer.endpoint)
            .await
            .ok_or_else(|| Error::unavailable("影视源插件已停用或重启，请重新导入"))?;
        tx.commit().await?;
    }
    inactive.extend(changed_config);
    app.instances.forget(&inactive).await;
    if usage.is_some() || !inactive.is_empty() {
        app.access_changes
            .send_modify(|revision| *revision = revision.wrapping_add(1));
    }
    Ok(())
}
pub async fn import(app: &App, v: &Value) -> Result<String> {
    let _guard = app.refresh_lock.lock().await;
    let usage = v.get("usage").map(access::Usage::parse).transpose()?;
    let name = text(v, "name").trim().to_owned();
    let url = text(v, "url").trim().to_owned();
    if name.is_empty() || name.len() > 128 {
        return Err(Error::bad("请填写订阅名称（最多 128 字节）"));
    }
    let requested = v
        .get("plugin_id")
        .map(|value| {
            value
                .as_str()
                .filter(|id| tv_plugin_proto::valid_id(id))
                .ok_or_else(|| Error::bad("影视源插件 ID 无效"))
        })
        .transpose()?;
    let provided = text(v, "id");
    let (id, plugin) = if provided.is_empty() {
        let plugin = requested.ok_or_else(|| Error::bad("请选择提供订阅导入的影视源插件"))?;
        (guid(&[&random()]), plugin.to_owned())
    } else {
        let (removed, owner): (i64, String) =
            sqlx::query_as("SELECT removed_at,plugin_id FROM subscriptions WHERE id=?")
                .bind(&provided)
                .fetch_optional(&app.db)
                .await?
                .ok_or_else(Error::missing)?;
        if removed > 0 {
            return Err(Error::bad("订阅已移除，请重新导入为新订阅"));
        }
        if owner.is_empty() || requested.is_some_and(|id| id != owner) {
            return Err(Error::bad("不能更换订阅绑定的插件，请按影视源插件新建订阅"));
        }
        (provided, owner)
    };
    let importer = connectors::Importer::get(app, &plugin).await?;
    apply_config(
        app,
        &id,
        &name,
        &url,
        &importer,
        text(v, "content"),
        usage.as_ref(),
    )
    .await?;
    Ok(id)
}

pub async fn refresh(app: &App, id: &str) -> Result<()> {
    let _guard = app.refresh_lock.lock().await;
    let (name, url, plugin): (String, String, String) =
        sqlx::query_as("SELECT name,url,plugin_id FROM subscriptions WHERE id=? AND removed_at=0")
            .bind(id)
            .fetch_optional(&app.db)
            .await?
            .ok_or_else(Error::missing)?;
    if url.is_empty() {
        return Err(Error::bad("文本导入没有远端地址，请重新导入以更新"));
    }
    if plugin.is_empty() {
        return Err(Error::bad(
            "此旧订阅包含多个插件的来源，请按影视源插件分开导入",
        ));
    }
    let importer = connectors::Importer::get(app, &plugin).await?;
    let result = apply_config(app, id, &name, &url, &importer, String::new(), None).await;
    if let Err(ref e) = result {
        sqlx::query("UPDATE subscriptions SET checked_at=?,error=? WHERE id=?")
            .bind(now())
            .bind(&e.1)
            .bind(id)
            .execute(&app.db)
            .await?;
    }
    result
}
pub async fn remove_subscription(app: &App, id: &str) -> Result<()> {
    let _guard = app.refresh_lock.lock().await;
    let mut tx = app.db.begin().await?;
    let changed = sqlx::query(
        "UPDATE subscriptions SET removed_at=CASE WHEN removed_at=0 THEN ? ELSE removed_at END,url='',error='' WHERE id=?",
    )
    .bind(now())
    .bind(id)
    .execute(&mut *tx)
    .await?;
    if changed.rows_affected() == 0 {
        return Err(Error::missing());
    }
    sqlx::query("UPDATE sources SET present=0 WHERE subscription_id=?")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    sqlx::query("DELETE FROM cache WHERE key LIKE 'search:%'")
        .execute(&mut *tx)
        .await?;
    let inactive: Vec<String> =
        sqlx::query_scalar("SELECT id FROM sources WHERE subscription_id=?")
            .bind(id)
            .fetch_all(&mut *tx)
            .await?;
    tx.commit().await?;
    app.instances.forget(&inactive).await;
    app.access_changes
        .send_modify(|revision| *revision = revision.wrapping_add(1));
    Ok(())
}
pub async fn sources(app: &App) -> Result<Vec<Source>> {
    let mut sources = sqlx::query_as("SELECT * FROM sources ORDER BY name,id")
        .fetch_all(&app.db)
        .await?;
    connectors::mark_ready(app, &mut sources).await;
    Ok(sources)
}
/// 批量汇总指定视频源近七天的活跃线路；不触发探测，也不改变视频源启停。
async fn source_health(app: &App, source_ids: &[String]) -> Result<BTreeMap<String, SourceHealth>> {
    let mut health: BTreeMap<_, _> = source_ids
        .iter()
        .map(|id| (id.clone(), SourceHealth::default()))
        .collect();
    if health.is_empty() {
        return Ok(health);
    }
    let mut rows = sqlx::query_as::<_, (String, String, i64)>(
        "SELECT f.source_id,e.probe,e.probed_at FROM films f \
         JOIN episodes e ON e.film_id=f.id \
         WHERE f.source_id IN (SELECT value FROM json_each(?)) \
         AND e.active=1 AND e.probed_at>=?",
    )
    .bind(serde_json::to_string(source_ids).unwrap())
    .bind(now() - 7 * 86400)
    .fetch(&app.db);
    while let Some((source, raw, probed_at)) = rows.try_next().await? {
        let summary = health.get_mut(&source).unwrap();
        summary.probed += 1;
        summary.last_probed_at = summary.last_probed_at.max(probed_at);
        let Ok(info) = serde_json::from_str::<probe::MediaInfo>(&raw) else {
            continue;
        };
        if probe::rejected_status(&info.warning).is_some() {
            summary.rejected += 1;
        } else if info.warning == probe::WEB_PAGE {
            summary.web_pages += 1;
        } else if info.warning != probe::IMAGE
            && info
                .streams
                .iter()
                .any(|stream| probe::is_video_stream(stream) && stream["codec_name"] != "png")
        {
            summary.verified += 1;
        }
    }
    Ok(health)
}

/// 菜单只汇总候选所属的视频源，按影片 id 返回排序档位；查询次数不随线路数增长。
pub(crate) async fn source_health_ranks(
    app: &App,
    episodes: &[Episode],
) -> Result<BTreeMap<String, u8>> {
    let film_ids: HashSet<_> = episodes.iter().map(|episode| &episode.film_id).collect();
    if film_ids.len() < 2 {
        return Ok(BTreeMap::new());
    }
    let films: Vec<(String, String)> = sqlx::query_as(
        "SELECT id,source_id FROM films WHERE id IN (SELECT value FROM json_each(?))",
    )
    .bind(serde_json::to_string(&film_ids).unwrap())
    .fetch_all(&app.db)
    .await?;
    let source_ids: HashSet<_> = films.iter().map(|(_, source)| source.clone()).collect();
    if source_ids.len() < 2 {
        return Ok(BTreeMap::new());
    }
    let health = source_health(app, &source_ids.into_iter().collect::<Vec<_>>()).await?;
    Ok(films
        .into_iter()
        .map(|(film, source)| (film, health[&source].rank()))
        .collect())
}

pub async fn source(app: &App, id: &str) -> Result<Source> {
    let mut source: Source = sqlx::query_as("SELECT * FROM sources WHERE id=?")
        .bind(id)
        .fetch_optional(&app.db)
        .await?
        .ok_or_else(Error::missing)?;
    source.plugin_generation = app
        .plugins
        .endpoint(&source.plugin_id)
        .await
        .filter(|e| e.kind == tv_plugin_proto::PluginKind::Source)
        .map_or(0, |e| e.generation);
    source.plugin_ready = source.plugin_generation != 0;
    Ok(source)
}
pub async fn film(app: &App, id: &str) -> Result<Film> {
    sqlx::query_as("SELECT * FROM films WHERE id=?")
        .bind(id)
        .fetch_optional(&app.db)
        .await?
        .ok_or_else(Error::missing)
}
pub async fn episode(app: &App, id: &str) -> Result<Episode> {
    sqlx::query_as("SELECT * FROM episodes WHERE id=?")
        .bind(id)
        .fetch_optional(&app.db)
        .await?
        .ok_or_else(Error::missing)
}
pub async fn episodes(app: &App, id: &str) -> Result<Vec<Episode>> {
    Ok(sqlx::query_as(
        "SELECT * FROM episodes WHERE film_id=? AND active=1 ORDER BY line_order,number,id",
    )
    .bind(id)
    .fetch_all(&app.db)
    .await?)
}
pub(crate) async fn authorized_episode(
    app: &App,
    user: &str,
    episode_id: &str,
) -> Result<(Episode, Film, Source)> {
    let e = episode(app, episode_id).await?;
    let f = film(app, &e.film_id).await?;
    let s = source(app, &f.source_id).await?;
    access::require_source(app, user, &s.id).await?;
    if !e.active || !s.active() {
        return Err(Error::bad("来源已失效或被禁用，请切换视频源"));
    }
    Ok((e, f, s))
}

pub async fn available(app: &App, user: &str, episode_id: &str) -> Result<(Episode, Film, Source)> {
    let (mut e, f, s) = authorized_episode(app, user, episode_id).await?;
    connectors::resolve(app, user, &s, &f, &mut e).await?;
    Ok((e, f, s))
}
fn search_text(input: &str) -> String {
    clean(input.to_owned())
        .chars()
        .map(|c| {
            if ('\u{ff01}'..='\u{ff5e}').contains(&c) {
                char::from_u32(c as u32 - 0xfee0).unwrap()
            } else {
                c
            }
        })
        .flat_map(char::to_lowercase)
        .filter(|c| c.is_alphanumeric())
        .collect()
}
fn search_rank(title: &str, query: &str) -> Option<u8> {
    let title = search_text(title);
    let term = search_text(query);
    if term.is_empty() {
        return None;
    }
    if title == term {
        return Some(0);
    }
    if title.contains(&term) {
        return Some(1);
    }
    let words: Vec<String> = query
        .split(|c: char| c.is_whitespace() || ",，、/／|｜;；".contains(c))
        .map(search_text)
        .filter(|s| !s.is_empty())
        .collect();
    (words.len() > 1 && words.iter().all(|s| title.contains(s))).then_some(2)
}
pub fn compare_search_items(a: &Value, b: &Value) -> std::cmp::Ordering {
    a["search_rank"]
        .as_u64()
        .unwrap_or(u64::MAX)
        .cmp(&b["search_rank"].as_u64().unwrap_or(u64::MAX))
        .then(text(a, "search_title").cmp(&text(b, "search_title")))
        .then(text(a, "year").cmp(&text(b, "year")))
        .then(text(a, "source_name").cmp(&text(b, "source_name")))
        .then(text(a, "id").cmp(&text(b, "id")))
}
/// 插件提供外部标识，宿主管理稳定的目录身份、事务和媒体探测缓存。
pub async fn ingest_work(app: &App, source: &Source, work: &Work, detailed: bool) -> Result<Film> {
    if work.external_id.is_empty()
        || work.external_id.len() > 256
        || work.title.trim().is_empty()
        || !matches!(work.kind.as_str(), "Movie" | "TV")
        || work.lines.len() > 30
    {
        return Err(Error::bad("插件返回的影片信息无效"));
    }
    if !work.poster.is_empty() {
        net::valid_url(&work.poster)?;
    }
    let id = guid(&["film", &source.id, &work.external_id]);
    let update_episodes = detailed || !work.lines.is_empty();
    let detail_at = if update_episodes { now() } else { 0 };
    let mut tx = app.db.begin_with("BEGIN IMMEDIATE").await?;
    // 忽略订阅刷新前仍在途的结果，防止旧实例覆盖新配置对应的目录。
    source.check_current(app, &mut tx).await?;
    sqlx::query("INSERT INTO films(id,source_id,vod_id,title,year,kind,category,poster,overview,remarks,actor,director,updated_at,detailed_at) \
        VALUES(?,?,?,?,?,?,?,?,?,?,?,?,?,?) ON CONFLICT(id) DO UPDATE SET title=excluded.title,year=excluded.year,\
        kind=CASE WHEN excluded.detailed_at>0 THEN excluded.kind ELSE films.kind END,category=excluded.category,\
        poster=CASE WHEN excluded.poster<>'' THEN excluded.poster ELSE films.poster END,\
        overview=CASE WHEN excluded.overview<>'' THEN excluded.overview ELSE films.overview END,\
        remarks=excluded.remarks,actor=excluded.actor,director=excluded.director,updated_at=excluded.updated_at,\
        detailed_at=MAX(films.detailed_at,excluded.detailed_at)")
        .bind(&id).bind(&source.id).bind(&work.external_id).bind(&work.title).bind(&work.year)
        .bind(&work.kind).bind(&work.category).bind(&work.poster).bind(&work.overview)
        .bind(&work.remarks).bind(&work.actor).bind(&work.director).bind(now()).bind(detail_at)
        .execute(&mut *tx).await?;
    if update_episodes {
        sqlx::query("UPDATE episodes SET active=0 WHERE film_id=?")
            .bind(&id)
            .execute(&mut *tx)
            .await?;
    }
    for (index, line) in work.lines.iter().enumerate() {
        if line.name.trim().is_empty() || line.key.is_empty() || line.episodes.len() > 3000 {
            return Err(Error::bad("插件返回的线路无效"));
        }
        let order = line
            .key
            .parse::<u32>()
            .map(i64::from)
            .unwrap_or(index as i64);
        for ep in &line.episodes {
            let url = ep.playback_url.as_deref().unwrap_or_default();
            if !url.is_empty() {
                net::valid_url(url)?;
            }
            let display_title = ep.display_title();
            if ep.title.trim().is_empty()
                || display_title.trim().is_empty()
                || ep.external_id.is_empty()
                || ep.number < 1
            {
                return Err(Error::bad("插件返回的单集信息无效"));
            }
            let eid = guid(&[
                "episode",
                &id,
                &line.name,
                &ep.title,
                &ep.number.to_string(),
            ]);
            // 目录只带外部标识时，保留同一单集仍有效的取链及其探测记录。
            if url.is_empty() {
                let cached = sqlx::query("UPDATE episodes SET line_order=?,title=?,active=1 WHERE id=? AND line_key=? AND external_id=? AND url_expires_at>? AND url<>''")
                    .bind(order).bind(display_title).bind(&eid).bind(&line.key).bind(&ep.external_id).bind(now()).execute(&mut *tx).await?;
                if cached.rows_affected() != 0 {
                    continue;
                }
            }
            sqlx::query("INSERT INTO episodes(id,film_id,line_name,line_order,title,number,url,line_key,external_id) \
                VALUES(?,?,?,?,?,?,?,?,?) ON CONFLICT(id) DO UPDATE SET line_order=excluded.line_order,title=excluded.title,\
                probed_at=CASE WHEN episodes.url=excluded.url THEN episodes.probed_at ELSE 0 END,\
                probe=CASE WHEN episodes.url=excluded.url THEN episodes.probe ELSE '{}' END,\
                url=excluded.url,active=1,url_expires_at=NULL,line_key=excluded.line_key,external_id=excluded.external_id")
                .bind(eid).bind(&id).bind(&line.name).bind(order).bind(display_title).bind(ep.number).bind(url)
                .bind(&line.key).bind(&ep.external_id).execute(&mut *tx).await?;
        }
    }
    tx.commit().await?;
    film(app, &id).await
}

pub async fn detail(app: &App, user: &str, id: &str, force: bool) -> Result<Film> {
    let current = film(app, id).await?;
    access::require_source(app, user, &current.source_id).await?;
    let source = source(app, &current.source_id).await?;
    if !source.active() || (!force && current.detailed_at > now() - 1800) {
        return Ok(current);
    }
    let work = connectors::detail(app, &source, &current.vod_id).await?;
    let film = ingest_work(app, &source, &work, true).await?;
    access::require_source(app, user, &source.id).await?;
    Ok(film)
}

pub async fn search(
    app: &App,
    user: &str,
    query: &str,
    page: i64,
    source_filter: Option<&str>,
) -> Result<Value> {
    search_inner(app, user, query, page, source_filter, SearchMode::Normal).await
}

pub(crate) enum SearchMode<'a> {
    Normal,
    Refresh,
    Paged { remaining: &'a mut usize },
}

pub(crate) async fn search_inner(
    app: &App,
    user: &str,
    query: &str,
    page: i64,
    source_filter: Option<&str>,
    mode: SearchMode<'_>,
) -> Result<Value> {
    let query = query.trim();
    if search_text(query).is_empty() || query.chars().count() > 100 || !(1..=500).contains(&page) {
        return Err(Error::bad("关键词或页码无效"));
    }
    let enabled = access::sources(app, user)
        .await?
        .into_iter()
        .filter(|s| s.active() && source_filter.is_none_or(|id| s.id == id))
        .collect::<Vec<_>>();
    // 飞牛翻页要重放前面的结果。单个来源故障时保留成功页，普通搜索仍可立即重试。
    let paged = matches!(&mode, SearchMode::Paged { .. });
    let prefix = if paged {
        "search:v4:paged"
    } else {
        "search:v4"
    };
    let key = format!(
        "{prefix}:{}",
        hash(format!(
            "{query}|{page}|{}",
            enabled
                .iter()
                .map(Source::fingerprint)
                .collect::<Vec<_>>()
                .join(",")
        ))
    );
    if !matches!(mode, SearchMode::Refresh)
        && let Some(v) = app.cache_get(&key).await?
    {
        return filter_search(app, user, v).await;
    }
    if let SearchMode::Paged { remaining } = mode
        && !enabled.is_empty()
    {
        *remaining = remaining.checked_sub(1).ok_or_else(|| {
            Error::bad("搜索页跨度过大，已达到单次补查上限，请从前页继续或缩小搜索范围")
        })?;
    }
    let results = stream::iter(enabled.into_iter().map(|s| async move {
        let result = async {
            access::require_source(app, user, &s.id).await?;
            let result = connectors::search(app, &s, query, page).await?;
            let mut films = Vec::new();
            let mut seen = HashSet::new();
            let mut filtered = 0;
            for work in result.items.iter().take(100) {
                if search_rank(&work.title, query).is_none() {
                    filtered += 1;
                    continue;
                }
                if seen.insert(&work.external_id) {
                    films.push(ingest_work(app, &s, work, false).await?);
                }
            }
            Ok::<_, Error>((films, result.has_more && page < 500, filtered))
        }
        .await;
        (s, result)
    }))
    .buffer_unordered(12)
    .collect::<Vec<_>>()
    .await;
    let mut items = Vec::new();
    let mut status = Vec::new();
    let mut more = false;
    let active: HashSet<String> = access::sources(app, user)
        .await?
        .into_iter()
        .filter(Source::active)
        .map(|s| s.id)
        .collect();
    for (s, r) in results {
        if !active.contains(&s.id) {
            continue;
        }
        match r {
            Ok((films, has_more, filtered)) => {
                more |= has_more;
                status.push(json!({"id":s.id,"name":s.name,"count":films.len(),"ok":true,"filtered_count":filtered,"has_more":has_more}));
                items.extend(films.into_iter().map(|f| {
                    let key = group_key(&f);
                    let mut v = serde_json::to_value(f).unwrap();
                    v["source_name"] = json!(s.name);
                    v["group_key"] = json!(key);
                    v["search_rank"] = json!(search_rank(&text(&v, "title"), query));
                    v["search_title"] = json!(search_text(&text(&v, "title")));
                    v
                }));
            }
            Err(e) => {
                status.push(json!({"id":s.id,"name":s.name,"count":0,"ok":false,"error":e.1}))
            }
        }
    }
    items.sort_by(compare_search_items);
    let cacheable = if paged {
        status.iter().any(|source| source["ok"] == true)
    } else {
        status.iter().all(|source| source["ok"] == true)
    };
    let result = json!({"items":items,"sources":status,"page":page,"has_more":more});
    if cacheable {
        app.cache_put(&key, &result, 180).await?;
    }
    filter_search(app, user, result).await
}

async fn filter_search(app: &App, user: &str, mut result: Value) -> Result<Value> {
    let allowed: HashSet<String> = access::sources(app, user)
        .await?
        .into_iter()
        .filter(Source::active)
        .map(|s| s.id)
        .collect();
    if let Some(items) = result["items"].as_array_mut() {
        items.retain(|f| allowed.contains(&text(f, "source_id")));
    }
    if let Some(sources) = result["sources"].as_array_mut() {
        sources.retain(|s| allowed.contains(&text(s, "id")));
        result["has_more"] = json!(sources.iter().any(|s| s["has_more"] == true));
    }
    Ok(result)
}
pub async fn personal(app: &App, user: &str, kind: &str) -> Result<Vec<Value>> {
    let ids: Vec<String> = if kind == "favorites" {
        sqlx::query_scalar(
            "SELECT film_id FROM favorites WHERE user_id=? ORDER BY created_at DESC LIMIT 1000",
        )
        .bind(user)
        .fetch_all(&app.db)
        .await?
    } else {
        sqlx::query_scalar(
            "SELECT film_id FROM progress WHERE user_id=? ORDER BY updated_at DESC LIMIT 1000",
        )
        .bind(user)
        .fetch_all(&app.db)
        .await?
    };
    let mut rows = Vec::new();
    for id in ids {
        rows.push(view(app, user, &id, false).await?);
    }
    Ok(rows)
}

pub async fn continue_watching(app: &App, user: &str) -> Result<Vec<Value>> {
    continue_watching_with_limit(app, user, 6).await
}

pub async fn history(app: &App, user: &str) -> Result<Vec<Value>> {
    continue_watching_with_limit(app, user, 1000).await
}

pub async fn history_film_ids(app: &App, user: &str, id: &str) -> Result<Vec<String>> {
    let mut connection = app.db.acquire().await?;
    history_film_ids_on(&mut connection, user, id).await
}

pub(crate) async fn history_film_ids_on(
    connection: &mut sqlx::SqliteConnection,
    user: &str,
    id: &str,
) -> Result<Vec<String>> {
    let current: Film = sqlx::query_as("SELECT * FROM films WHERE id=?")
        .bind(id)
        .fetch_optional(&mut *connection)
        .await?
        .ok_or_else(Error::missing)?;
    let mut ids = vec![current.id.clone()];
    if !known_year(current.year.trim()) {
        return Ok(ids);
    }
    // 仅处理当前账号已有的观看记录或播放会话，包括已经失效的来源。
    let films: Vec<Film> = sqlx::query_as(
        "SELECT f.* FROM films f WHERE lower(trim(title))=? AND trim(year)=? AND kind=? \
         AND (EXISTS(SELECT 1 FROM progress p WHERE p.user_id=? AND p.film_id=f.id) \
         OR EXISTS(SELECT 1 FROM plays p WHERE p.user_id=? AND p.film_id=f.id))",
    )
    .bind(current.title.trim().to_lowercase())
    .bind(current.year.trim())
    .bind(&current.kind)
    .bind(user)
    .bind(user)
    .fetch_all(&mut *connection)
    .await?;
    for f in films {
        if f.id != current.id && group_key(&f) == group_key(&current) {
            ids.push(f.id);
        }
    }
    Ok(ids)
}

pub async fn continue_watching_with_limit(
    app: &App,
    user: &str,
    limit: usize,
) -> Result<Vec<Value>> {
    // 先按观看时间挑选每部作品最近使用的来源，再限制首页卡片数量。
    // 同一秒内的换源以播放会话序号判断先后，不能按位置大小挑选。
    let mut films = sqlx::query_as::<_, Film>(
        "SELECT f.* FROM films f JOIN progress p ON p.film_id=f.id WHERE p.user_id=? \
         ORDER BY p.updated_at DESC,p.authority DESC,f.id",
    )
    .bind(user)
    .fetch(&app.db);
    let mut seen = HashSet::new();
    let mut ids = Vec::new();
    while let Some(film) = films.next().await {
        let film = film?;
        let key = if known_year(film.year.trim()) {
            group_key(&film)
        } else {
            film.id.clone()
        };
        if seen.insert(key) {
            ids.push(film.id);
            if ids.len() == limit.clamp(1, 1000) {
                break;
            }
        }
    }
    drop(films);
    let mut rows = Vec::new();
    for id in ids {
        rows.push(view(app, user, &id, false).await?);
    }
    Ok(rows)
}

pub async fn view(app: &App, user: &str, id: &str, full: bool) -> Result<Value> {
    let f = film(app, id).await?;
    let s = source(app, &f.source_id).await?;
    let fav: i64 =
        sqlx::query_scalar("SELECT count(*) FROM favorites WHERE user_id=? AND film_id=?")
            .bind(user)
            .bind(id)
            .fetch_one(&app.db)
            .await?;
    let progress:Option<(String,f64,f64,i64)>=sqlx::query_as("SELECT episode_id,position,duration,updated_at FROM progress WHERE user_id=? AND film_id=?").bind(user).bind(id).fetch_optional(&app.db).await?;
    let authorized = access::source_allowed(app, user, &s.id).await?;
    if !authorized && (full || (fav == 0 && progress.is_none())) {
        return Err(Error::denied(access::UNAUTHORIZED_SOURCE));
    }
    let mut value = serde_json::to_value(&f).unwrap();
    value["source_name"] = json!(s.name);
    value["authorized"] = json!(authorized);
    value["available"] = json!(authorized && s.active());
    value["unavailable_reason"] = json!(if !authorized {
        access::UNAUTHORIZED_SOURCE
    } else if !s.active() {
        "来源已被移除或禁用"
    } else {
        ""
    });
    if !authorized {
        // 只保留用户自己的记录摘要，不继续交付未授权订阅的外部图片或详情。
        for key in ["poster", "overview", "actor", "director"] {
            value[key] = json!("");
        }
    }
    value["favorite"] = json!(fav > 0);
    value["progress"]=progress.map(|(episode_id,position,duration,updated_at)|json!({"episode_id":episode_id,"position":position,"duration":duration,"updated_at":updated_at})).unwrap_or(Value::Null);
    if full {
        value["episodes"]=json!(episodes(app,id).await?.into_iter().map(|e|json!({"id":e.id,"title":e.title,"number":e.number,"line_name":e.line_name,"line_order":e.line_order})).collect::<Vec<_>>());
    }
    Ok(value)
}
pub async fn favorite(app: &App, user: &str, id: &str, on: bool) -> Result<()> {
    let film = film(app, id).await?;
    if on {
        access::require_source(app, user, &film.source_id).await?;
        sqlx::query("INSERT OR IGNORE INTO favorites VALUES(?,?,?)")
            .bind(user)
            .bind(id)
            .bind(now())
            .execute(&app.db)
            .await?;
    } else {
        sqlx::query("DELETE FROM favorites WHERE user_id=? AND film_id=?")
            .bind(user)
            .bind(id)
            .execute(&app.db)
            .await?;
    }
    Ok(())
}
#[derive(Serialize)]
struct ImportOption {
    id: String,
    name: String,
    hint: String,
}

async fn importers(app: &App) -> Vec<ImportOption> {
    app.plugins
        .statuses()
        .await
        .into_iter()
        .filter(|p| p.status == tv_plugin_proto::PluginStatus::Ready)
        .filter_map(|p| {
            Some(ImportOption {
                id: p.id,
                name: p.name,
                hint: p.subscription_hint?,
            })
        })
        .collect()
}

pub async fn subscription_list(app: &App) -> Result<Value> {
    let rows:Vec<Subscription>=sqlx::query_as("SELECT id,plugin_id,name,url,interval_seconds,updated_at,checked_at,error,all_users FROM subscriptions WHERE removed_at=0 ORDER BY name,id").fetch_all(&app.db).await?;
    let members: Vec<(String, String)> =
        sqlx::query_as("SELECT subscription_id,user_id FROM subscription_users ORDER BY user_id")
            .fetch_all(&app.db)
            .await?;
    let mut current: Vec<Source> = sqlx::query_as("SELECT s.* FROM sources s JOIN subscriptions sub ON sub.id=s.subscription_id WHERE sub.removed_at=0 AND s.present=1 ORDER BY s.name,s.id").fetch_all(&app.db).await?;
    connectors::mark_ready(app, &mut current).await;
    let source_ids = current
        .iter()
        .map(|source| source.id.clone())
        .collect::<Vec<_>>();
    let health = source_health(app, &source_ids).await?;
    let current: Vec<_> = current
        .into_iter()
        .map(|source| {
            let summary = &health[&source.id];
            let mut value = json!(source);
            value["health"] = json!(summary);
            value
        })
        .collect();
    Ok(
        json!({"importers":importers(app).await,"subscriptions":rows.into_iter().map(|Subscription{id,plugin_id,name,url,interval_seconds,updated_at,checked_at,error,all_users}| {
            let user_ids: Vec<String> = members.iter().filter(|(sub,_)|sub==&id).map(|(_,user)|user.clone()).collect();
            // 仅管理员复用现有授权结构：非全员且未分配任何普通成员。
            let mode = if all_users {access::UsageMode::All} else if user_ids.is_empty() {access::UsageMode::Admins} else {access::UsageMode::Selected};
            let usage = access::Usage { mode, user_ids };
            json!({"id":id,"plugin_id":plugin_id,"name":name,"url":url,"interval_seconds":interval_seconds,"updated_at":updated_at,"checked_at":checked_at,"error":error,"usage":usage})
        }).collect::<Vec<_>>(),"sources":current}),
    )
}
pub async fn recommendations(app: &App, kind: &str) -> Result<Value> {
    let kind = if kind == "tv" { "tv" } else { "movie" };
    let key = format!("recommend:v2:{kind}");
    if let Some(v) = app.cache_get(&key).await? {
        return Ok(v);
    }
    let url = format!(
        "https://movie.douban.com/j/search_subjects?type={kind}&tag=%E7%83%AD%E9%97%A8&sort=recommend&page_limit=24&page_start=0"
    );
    let v = net::json(app, &url).await?;
    let list = v["subjects"]
        .as_array()
        .ok_or_else(|| Error::bad("推荐服务暂不可用，仍可使用搜索和收藏"))?;
    let result = json!({"items":list.iter().map(|v|json!({"id":text(v,"id"),"title":text(v,"title"),"cover":text(v,"cover"),"rate":text(v,"rate"),"recommendation_kind":kind})).collect::<Vec<_>>()});
    app.cache_put(&key, &result, 21600).await?;
    Ok(result)
}
pub(crate) fn known_year(year: &str) -> bool {
    year.len() == 4
        && year
            .parse::<u16>()
            .is_ok_and(|n| (1800..=2199).contains(&n))
}
async fn matching_posters(
    app: &App,
    user: &str,
    title: &str,
    year: &str,
    kind: &str,
    markers: &[&str],
) -> Result<Vec<String>> {
    if !known_year(year.trim()) {
        return Ok(Vec::new());
    }
    let films: Vec<Film> = sqlx::query_as(
        "SELECT f.* FROM films f JOIN sources s ON s.id=f.source_id \
         JOIN subscriptions sub ON sub.id=s.subscription_id \
         WHERE lower(trim(f.title))=? AND trim(f.year)=? AND f.kind=? AND f.poster<>'' \
         AND s.present=1 AND s.enabled=1 AND s.upstream_enabled=1 AND sub.removed_at=0 \
         ORDER BY f.updated_at DESC,f.id",
    )
    .bind(title.trim().to_lowercase())
    .bind(year.trim())
    .bind(kind)
    .fetch_all(&app.db)
    .await?;
    let mut seen = HashSet::new();
    let allowed: HashSet<_> = access::sources(app, user)
        .await?
        .into_iter()
        .filter(Source::active)
        .map(|s| s.id)
        .collect();
    Ok(films
        .into_iter()
        .filter(|f| {
            allowed.contains(&f.source_id)
                && version_markers(f) == markers
                && net::valid_url(&f.poster).is_ok()
        })
        .map(|f| f.poster)
        .filter(|url| seen.insert(url.clone()))
        .take(8)
        .collect())
}
pub async fn film_posters(app: &App, user: &str, id: &str) -> Result<Value> {
    let f = film(app, id).await?;
    access::require_source(app, user, &f.source_id).await?;
    let urls =
        matching_posters(app, user, &f.title, &f.year, &f.kind, &version_markers(&f)).await?;
    Ok(json!({"urls":urls}))
}
pub async fn recommendation_posters(app: &App, user: &str, id: &str, kind: &str) -> Result<Value> {
    if id.is_empty() || id.len() > 20 || !id.bytes().all(|c| c.is_ascii_digit()) {
        return Err(Error::missing());
    }
    let kind = if kind == "tv" { "tv" } else { "movie" };
    let list = recommendations(app, kind).await?;
    let subject = list["items"]
        .as_array()
        .and_then(|items| items.iter().find(|v| text(v, "id") == id))
        .ok_or_else(Error::missing)?;
    let title = text(subject, "title");
    // 仅为已有同名候选补元数据，不为每张失效推荐图发起全源搜索。
    let existing: Vec<String> = sqlx::query_scalar(
        "SELECT DISTINCT f.source_id FROM films f JOIN sources s ON s.id=f.source_id \
         JOIN subscriptions sub ON sub.id=s.subscription_id \
         WHERE lower(trim(f.title))=? AND f.poster<>'' AND f.year<>'' \
         AND s.present=1 AND s.enabled=1 AND s.upstream_enabled=1 AND sub.removed_at=0",
    )
    .bind(title.trim().to_lowercase())
    .fetch_all(&app.db)
    .await?;
    let allowed: HashSet<_> = access::sources(app, user)
        .await?
        .into_iter()
        .filter(Source::active)
        .map(|s| s.id)
        .collect();
    if !existing.iter().any(|s| allowed.contains(s)) {
        return Ok(json!({"urls":[]}));
    }
    let key = format!("recommendation-meta:v1:{id}");
    let _permit = app.recommendation_slots.acquire().await.unwrap();
    let metadata = match app.cache_get(&key).await? {
        Some(v) => v,
        None => {
            let url = format!("https://movie.douban.com/j/subject_abstract?subject_id={id}");
            let value = net::json(app, &url).await?;
            let subject = &value["subject"];
            let year = text(subject, "release_year");
            let category = match subject["is_tv"].as_bool() {
                Some(true) => "TV",
                Some(false) => "Movie",
                None => "",
            };
            let metadata = json!({"year":year,"kind":category});
            app.cache_put(&key, &metadata, 21600).await?;
            metadata
        }
    };
    let category = if kind == "tv" { "TV" } else { "Movie" };
    if text(&metadata, "kind") != category {
        return Ok(json!({"urls":[]}));
    }
    let urls = matching_posters(
        app,
        user,
        &title,
        &text(&metadata, "year"),
        category,
        &work_markers(&title),
    )
    .await?;
    Ok(json!({"urls":urls}))
}
pub async fn maintenance(app: App) {
    loop {
        tokio::time::sleep(std::time::Duration::from_secs(60)).await;
        app.plugin_store.clear_expired().await;
        let due: Vec<(String,String)> = sqlx::query_as(
            "SELECT id,plugin_id FROM subscriptions WHERE removed_at=0 AND url<>'' AND checked_at+interval_seconds<?",
        )
        .bind(now())
        .fetch_all(&app.db)
        .await
        .unwrap_or_default();
        let ready = importers(&app).await;
        for (id, plugin_id) in due {
            if !ready.iter().any(|plugin| plugin.id == plugin_id) {
                continue;
            }
            if let Err(e) = refresh(&app, &id).await {
                tracing::warn!(subscription=%id,reason=%e.1,"订阅更新失败，继续使用已有配置");
            }
        }
        let _ = sqlx::query("DELETE FROM auth_sessions WHERE expires_at<?")
            .bind(now())
            .execute(&app.db)
            .await;
        let _ = sqlx::query("DELETE FROM cache WHERE expires_at<?")
            .bind(now() - 86400)
            .execute(&app.db)
            .await;
        let _ = sqlx::query("DELETE FROM plays WHERE started_at<?")
            .bind(now() - 30 * 86400)
            .execute(&app.db)
            .await;
    }
}
