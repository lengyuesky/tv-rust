//! 影视源分类和宿主跨来源匹配共用的季集标题识别规则。

pub fn clean(s: String) -> String {
    static TAG: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new("<[^>]*>").unwrap());
    TAG.replace_all(&s, " ")
        .replace("&nbsp;", " ")
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .trim()
        .chars()
        .take(10000)
        .collect()
}

fn strip_episode_suffixes(label: &str) -> String {
    static TRAILING_BRACKET: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"(?i)\s*[\(\[（【]([^\)\]）】]+)[\)\]）】]\s*$").unwrap()
    });
    static SAFE_TAG: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"(?i)^(?:完结|大结局|全集|更新|无水印|hd|bd|uhd|4k|2160p|1080p|720p|480p|蓝光|超清|高清|标清|极清|原画|臻彩|中英双字|中英字幕|中文字幕|双语字幕|中字|双字|中英|英字|字幕|国语|粤语|英语|日语|韩语|原声|双语|配音|[\s\-_/·]+)+$").unwrap()
    });
    let mut s = label.trim().to_owned();
    loop {
        if let Some(cap) = TRAILING_BRACKET.captures(&s) {
            let inner = cap.get(1).unwrap().as_str().trim();
            if SAFE_TAG.is_match(inner) {
                s.truncate(cap.get(0).unwrap().start());
                s = s.trim_end().to_owned();
                continue;
            }
        }
        if let Some(next) = strip_trailing_safe_token(&s) {
            s = next;
            continue;
        }
        break;
    }
    s
}

fn strip_trailing_safe_token(input: &str) -> Option<String> {
    const TOKENS: &[&str] = &[
        "中英双字",
        "中英字幕",
        "中文字幕",
        "双语字幕",
        "大结局",
        "无水印",
        "2160p",
        "1080p",
        "720p",
        "480p",
        "uhd",
        "完结",
        "全集",
        "更新",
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
    ];
    let trimmed = input.trim_end();
    for token in TOKENS {
        let Some(split) = trimmed.len().checked_sub(token.len()) else {
            continue;
        };
        if !trimmed.is_char_boundary(split) || !trimmed[split..].eq_ignore_ascii_case(token) {
            continue;
        }
        let prefix = &trimmed[..split];
        let Some(last) = prefix.chars().last() else {
            continue;
        };
        // 纯 ASCII 后缀（如 hd/1080p）或中文后缀必须紧跟分隔符或“集/话/期”，
        // 避免把 "1080p" 单独拆空或误剥离其他词尾。
        let boundary =
            last.is_whitespace() || matches!(last, '-' | '_' | '/' | '·' | '集' | '话' | '期');
        if boundary {
            let cleaned = prefix.trim_end_matches(|c: char| {
                c.is_whitespace() || matches!(c, '-' | '_' | '/' | '·')
            });
            if !cleaned.is_empty() {
                return Some(cleaned.to_owned());
            }
        }
    }
    None
}

pub fn episode_number(label: &str) -> Option<u32> {
    static LABEL: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"(?i)^(?:第?\s*([0-9零〇一二两三四五六七八九十百千]+)\s*[集话期]|(?:s0?1\s*e|ep?|episode)\s*([0-9]+)|([0-9]+))$").unwrap()
    });
    let normalized = strip_episode_suffixes(label);
    let captures = LABEL.captures(normalized.trim())?;
    let number = captures.iter().skip(1).flatten().next()?.as_str();
    parse_number(number)
}

pub fn season_number(title: &str) -> Option<u32> {
    static SUFFIX: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(
            r"(?i)(?:第\s*([0-9零〇一二两三四五六七八九十百千]+)\s*季|\bseason\s+([0-9]+))(?:\s*[)）\]】])?$",
        )
        .unwrap()
    });
    let captures = SUFFIX.captures(title.trim())?;
    parse_number(captures.iter().skip(1).flatten().next()?.as_str())
}

fn parse_number(number: &str) -> Option<u32> {
    if let Ok(n) = number.parse::<u32>() {
        return (n > 0 && n <= 9999).then_some(n);
    }
    let mut total = 0;
    let mut digit = 0u32;
    let mut last_unit = 10000;
    for c in number.chars() {
        if let Some(n) = "零一二三四五六七八九".chars().position(|v| v == c) {
            digit = digit.checked_mul(10)?.checked_add(n as u32)?;
        } else if c == '〇' {
            digit = digit.checked_mul(10)?;
        } else if c == '两' {
            digit = 2;
        } else {
            let unit = match c {
                '十' => 10,
                '百' => 100,
                '千' => 1000,
                _ => return None,
            };
            if unit >= last_unit || digit > 9 {
                return None;
            }
            total += digit.max(1) * unit;
            digit = 0;
            last_unit = unit;
        }
    }
    let n = digit.checked_add(total)?;
    (n > 0 && n <= 9999).then_some(n)
}
