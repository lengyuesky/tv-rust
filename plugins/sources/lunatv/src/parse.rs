//! 将 MacCMS JSON 解析为协议对象。跨源聚合、匹配与标识生成由宿主完成。

use serde_json::Value;
use tv_plugin_proto::{
    episode::{clean, episode_number},
    source::{Episode, Line, Work},
};
use url::Url;

pub(super) fn text(v: &Value, key: &str) -> String {
    match &v[key] {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        _ => String::new(),
    }
}

pub(super) fn valid_url(value: &str) -> Result<Url, &'static str> {
    let url = Url::parse(value).map_err(|_| "地址格式无效")?;
    if !matches!(url.scheme(), "http" | "https")
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || value.len() > 8192
    {
        return Err("只支持不含登录凭据的 HTTP/HTTPS 地址");
    }
    Ok(url)
}

pub fn api_url(base: &str, params: &[(&str, &str)]) -> Result<String, &'static str> {
    build_url(base, params, 0)
}

fn build_url(base: &str, params: &[(&str, &str)], depth: u8) -> Result<String, &'static str> {
    if depth > 6 {
        return Err("视频源地址嵌套过深");
    }
    let mut u = valid_url(base)?;
    // 配置可在 ?url= 中封装上游，参数必须附加到内嵌地址。
    let pairs = u
        .query_pairs()
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect::<Vec<_>>();
    if let Some((_, inner)) = pairs
        .iter()
        .find(|(k, v)| k == "url" && (v.starts_with("http://") || v.starts_with("https://")))
    {
        let nested = build_url(inner, params, depth + 1)?;
        u.set_query(None);
        for (k, v) in pairs {
            u.query_pairs_mut()
                .append_pair(&k, if k == "url" { &nested } else { &v });
        }
    } else {
        let names = params.iter().map(|p| p.0).collect::<Vec<_>>();
        u.set_query(None);
        for (k, v) in pairs {
            if !names.contains(&k.as_str()) {
                u.query_pairs_mut().append_pair(&k, &v);
            }
        }
        u.query_pairs_mut().extend_pairs(params.iter().copied());
    }
    Ok(u.into())
}

fn poster_address(api: &str, detail: &str, input: &str) -> String {
    let input = input.trim();
    if input.is_empty() || input.len() > 8192 {
        return String::new();
    }
    if valid_url(input).is_ok() {
        return input.to_owned();
    }
    // 相对图片地址属于视频源，不属于本应用；优先使用配置中的网站地址。
    let base = if detail.is_empty() { api } else { detail };
    valid_url(base)
        .map(|mut base| {
            if detail.is_empty() {
                for _ in 0..6 {
                    let inner = base
                        .query_pairs()
                        .find(|(key, _)| key == "url")
                        .and_then(|(_, value)| valid_url(&value).ok());
                    match inner {
                        Some(url) => base = url,
                        None => break,
                    }
                }
            }
            base
        })
        .and_then(|base| base.join(input).map_err(|_| "封面地址无效"))
        .and_then(|url| valid_url(url.as_str()))
        .map(|url| url.to_string())
        .unwrap_or_default()
}

fn parse_lines(value: &Value) -> Vec<Line> {
    let names = text(value, "vod_play_from");
    let mut names = names.split("$$$");
    let urls = text(value, "vod_play_url");
    let mut lines = Vec::new();
    for (index, line) in urls.split("$$$").take(30).enumerate() {
        let name = names.next().filter(|s| !s.is_empty());
        let mut episodes = Vec::new();
        for part in line.split('#').filter(|p| !p.trim().is_empty()).take(3000) {
            let Some((label, url)) = part.split_once('$') else {
                continue;
            };
            let url = url.trim();
            if valid_url(url).is_err() {
                continue;
            }
            // 空标签沿用旧版身份名，展示名明确标示缺失，防止用线路内序号跨线匹配。
            let number = episodes.len() as i64 + 1;
            let label = label.trim();
            let (title, display_title) = if label.is_empty() {
                (
                    format!("第 {number} 集"),
                    Some(format!("未命名条目 {number}")),
                )
            } else {
                (label.chars().take(200).collect(), None)
            };
            episodes.push(Episode {
                external_id: number.to_string(),
                title,
                display_title,
                number,
                playback_url: Some(url.to_owned()),
            });
        }
        if !episodes.is_empty() {
            lines.push(Line {
                key: index.to_string(),
                name: name
                    .map(str::to_owned)
                    .unwrap_or_else(|| format!("线路 {}", index + 1)),
                episodes,
            });
        }
    }
    lines
}

/// 供旧版目录导入程序核对线路顺序与单集身份。
pub fn playlist(value: &Value) -> Vec<(String, i64, String, i64, String)> {
    let mut rows = Vec::new();
    for line in parse_lines(value) {
        let order = line.key.parse().expect("线路序号来自枚举索引");
        for episode in line.episodes {
            if let Some(url) = episode.playback_url {
                rows.push((line.name.clone(), order, episode.title, episode.number, url));
            }
        }
    }
    rows
}

pub fn parse_work(api: &str, detail: &str, value: &Value) -> Option<Work> {
    let external_id = text(value, "vod_id");
    let title = clean(text(value, "vod_name"));
    if external_id.is_empty() || title.is_empty() || external_id.len() > 256 {
        return None;
    }
    let category = text(value, "type_name");
    let lines = parse_lines(value);
    let max_episodes = lines
        .iter()
        .map(|line| line.episodes.len())
        .max()
        .unwrap_or(0);
    let tv_category = [
        "电视剧",
        "连续剧",
        "国产剧",
        "日韩剧",
        "欧美剧",
        "港台剧",
        "综艺",
        "动漫",
        "短剧",
    ]
    .iter()
    .any(|s| category.contains(s));
    let movie_category = !tv_category && (category.contains("电影") || category.ends_with('片'));
    let has_numbered_episode = lines
        .iter()
        .flat_map(|line| &line.episodes)
        .any(|ep| episode_number(ep.display_title()).is_some());
    let is_tv = tv_category || (max_episodes > 1 && (!movie_category || has_numbered_episode));
    let kind = if is_tv { "TV" } else { "Movie" };
    Some(Work {
        external_id,
        title,
        year: text(value, "vod_year"),
        kind: kind.into(),
        category,
        poster: poster_address(api, detail, &text(value, "vod_pic")),
        overview: clean(text(value, "vod_content")),
        remarks: text(value, "vod_remarks"),
        actor: clean(text(value, "vod_actor")),
        director: clean(text(value, "vod_director")),
        lines,
    })
}
