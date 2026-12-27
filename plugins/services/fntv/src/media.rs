//! 原生播放器的媒体字段、清晰度菜单及播放方式显示。

use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use serde_json::{Value, json};
use tv_plugin_sdk::proto::native::{
    Media, Playback, PlaybackInfo, PlaybackMenu, SourceFile, SourceLine, Stream, StreamList,
    selector,
};

use crate::{catalog, text};

/// 飞牛 1.13.0 只对通用直连类型展示来源按钮，单源 MP4 继续使用 STRM。
const DIRECT_MENU_STORAGE_TYPE: u64 = 9000;
const STRM_STORAGE_TYPE: u64 = 9001;

fn quality_label(quality: &Value, client_only: bool) -> String {
    let height = quality["height"].as_f64().unwrap_or_default() as u64;
    let width = quality["width"].as_f64().unwrap_or_default() as u64;
    if height == 0 || width == 0 {
        return if client_only {
            "客户端直连"
        } else {
            "画质待识别"
        }
        .to_owned();
    }
    let mut parts = vec![format!("{height}p"), format!("{width} × {height}")];
    let codec = text(quality, "codec");
    if !codec.is_empty() {
        parts.push(match codec.as_str() {
            "h264" => "H.264".to_owned(),
            "hevc" | "h265" => "H.265".to_owned(),
            _ => codec.to_uppercase(),
        });
    }
    let rate = quality["frame_rate"].as_f64().unwrap_or(0.0);
    if rate > 0.0 {
        parts.push(format!(
            "{} fps",
            format!("{rate:.2}")
                .trim_end_matches('0')
                .trim_end_matches('.')
        ));
    }
    parts.join(" · ")
}

pub(super) fn resolution(height: u64) -> String {
    match height {
        0 => String::new(),
        4320.. => "8k".to_owned(),
        2160.. => "4k".to_owned(),
        1440.. => "2k".to_owned(),
        _ => format!("{height}p"),
    }
}

fn line_label(source: &SourceLine) -> String {
    if source
        .line_name
        .chars()
        .any(|c| ('\u{4e00}'..='\u{9fff}').contains(&c))
    {
        source.line_name.clone()
    } else {
        format!("线路 {}", source.line_order + 1)
    }
}

fn menu_label(source: &SourceLine, duplicated: bool) -> String {
    // 客户端的三列按钮不会换行，只保留源名称和必要的线路编号。
    let name = source.source_name.trim().trim_start_matches('🎬').trim();
    if duplicated {
        format!("{name}/{}", line_label(source).trim_start_matches("线路 "))
    } else {
        name.to_owned()
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
        * 1000
}

fn source_file(file: &SourceFile) -> Value {
    let media = &file.media;
    let source = &file.source;
    let source_path = source.source_name.replace(['/', '\\'], "_");
    let line = line_label(source);
    let quality = quality_label(&media.quality, media.client_only);
    let title = media.title.replace(['/', '\\'], "_");
    let extension = if media.hls { "m3u8" } else { "mp4" };
    let timestamp = now_ms();
    json!({
        "guid": media.id, "path": format!("/视频源/{source_path}/{line} · {quality}/{title}.{extension}"),
        "file_name": format!("{} · {line} · {} · {quality}", source.source_name, media.title),
        "size": media.size, "timestamp":timestamp, "type":1, "can_play":1, "play_error":"",
        "create_time":timestamp, "update_time":timestamp, "file_birth_time":timestamp,
        "progress_thumb_hash_dir":"", "source_id":source.source_id, "source_name":source.source_name,
        "line_name":line, "quality":media.quality
    })
}

fn playback_mode_label(mode: &str, pending: bool) -> String {
    let label = if mode == "proxy" { "转发" } else { "直链" };
    if pending {
        format!("{label}（待播放）")
    } else {
        label.to_owned()
    }
}

fn show_file_playback_mode(file: &mut Value, mode: &str, pending: bool) {
    let label = playback_mode_label(mode, pending);
    file["file_name"] = json!(format!("{label} · {}", text(file, "file_name")));
    file["path"] = json!(format!("/播放方式/{label}{}", text(file, "path")));
    file["playback_mode"] = json!(mode);
    file["playback_mode_label"] = json!(label);
    file["playback_mode_pending"] = json!(pending);
}

fn show_video_playback_mode(video: &mut Value, mode: &str, pending: bool) {
    video["title"] = json!(format!(
        "{} · {}",
        playback_mode_label(mode, pending),
        text(video, "title")
    ));
}

#[derive(Default)]
struct Tracks {
    video: Vec<Value>,
    audio: Vec<Value>,
    subtitle: Vec<Value>,
}

fn tracks(file: &SourceFile) -> Tracks {
    let media = &file.media;
    let mut tracks = Tracks::default();
    let timestamp = now_ms();
    for track in &media.tracks {
        let mut v = track.attributes.clone();
        let kind = text(&v, "codec_type");
        v["guid"] = json!(track.id);
        v["media_guid"] = json!(media.id);
        v["duration"] = json!(media.duration);
        v["create_time"] = json!(timestamp);
        v["update_time"] = json!(timestamp);
        v["title"] = json!(text(&v["tags"], "title"));
        v["bps"] = json!(text(&v, "bit_rate").parse::<u64>().unwrap_or(0));
        match kind.as_str() {
            "video" => {
                let measured = track.quality.as_ref().unwrap_or(&media.quality);
                let height = measured["height"].as_f64().unwrap_or_default() as u64;
                v["title"] = json!(format!(
                    "{} · {} · {}",
                    file.source.source_name,
                    line_label(&file.source),
                    quality_label(measured, false)
                ));
                v["resolution_type"] = json!(resolution(height));
                v["color_range_type"] = json!(match text(&v, "color_transfer").as_str() {
                    "smpte2084" => "HDR10",
                    "arib-std-b67" => "HLG",
                    "bt709" | "bt470m" | "bt470bg" | "smpte170m" | "smpte240m" | "iec61966-2-1" =>
                        "SDR",
                    _ => "",
                });
                v["wrapper"] = json!(if media.hls {
                    "HLS"
                } else {
                    "mov,mp4,m4a,3gp,3g2,mj2"
                });
                v["progressive"] = json!(1);
                v["level"] = json!(text(&v, "level"));
                v["dv_profile"] = json!(0);
                v["rotation"] = json!(0);
                v["ext1"] = json!(0);
                v["is_bluray"] = json!(false);
                tracks.video.push(v);
            }
            "audio" => {
                v["audio_type"] = json!("Stereo");
                v["language"] = json!(text(&v["tags"], "language"));
                v["is_default"] = json!(v["disposition"]["default"].as_i64().unwrap_or(0));
                v["is_fake"] = json!(false);
                tracks.audio.push(v);
            }
            "subtitle" => {
                v["language"] = json!(text(&v["tags"], "language"));
                v["is_default"] = json!(0);
                v["forced"] = json!(0);
                v["is_external"] = json!(0);
                v["is_bitmap"] = json!(0);
                tracks.subtitle.push(v);
            }
            _ => {}
        }
    }
    tracks
}

fn active_track(media: &Media, kind: &str) -> String {
    media
        .tracks
        .iter()
        .find(|track| track.attributes["codec_type"] == kind)
        .map(|track| track.id.clone())
        .unwrap_or_default()
}

fn quality(label: &str, code: u64) -> Value {
    json!({"resolution": label, "bitrate": code, "progressive": true, "is_m3u8": false})
}

pub(super) fn stream_list(list: StreamList) -> Value {
    let StreamList {
        current,
        choices,
        mode,
        pending,
    } = list;
    let qualities = choices
        .iter()
        .enumerate()
        .map(|(index, source)| {
            let duplicate = choices
                .iter()
                .filter(|line| line.source_id == source.source_id)
                .count()
                > 1;
            quality(
                &menu_label(source, duplicate),
                source.selector.unwrap_or_else(|| selector(index)),
            )
        })
        .collect::<Vec<_>>();
    let mut file = source_file(&current);
    show_file_playback_mode(&mut file, &mode, pending);
    let mut tracks = tracks(&current);
    for video in &mut tracks.video {
        show_video_playback_mode(video, &mode, pending);
    }
    json!({
        "qualities": qualities, "files": [file], "video_streams": tracks.video,
        "audio_streams": tracks.audio, "subtitle_streams": tracks.subtitle,
        "playback_mode": mode, "playback_mode_label": playback_mode_label(&mode, pending),
        "playback_mode_pending": pending, "cloud_storage_info": null
    })
}

pub(super) fn playback_info(info: PlaybackInfo) -> Value {
    let item = catalog::row(info.item);
    json!({
        "guid":item["guid"], "grand_guid":item["grand_guid"], "parent_guid":item["parent_guid"],
        "type":item["type"], "media_guid":info.media.id, "video_guid":active_track(&info.media, "video"),
        "audio_guid":active_track(&info.media, "audio"), "subtitle_guid":"", "direct_link_audio_index":0,
        "ts":info.position, "play_config":{"skip_opening":null,"skip_ending":null}, "item":item
    })
}

pub(super) fn playback(play: Playback) -> Value {
    let Some(media) = play.media else {
        return json!({"play_link": play.link});
    };
    json!({
        "play_link": play.link, "media_guid":media.id, "video_guid":active_track(&media, "video"),
        "video_index":0, "audio_guid":active_track(&media, "audio"), "audio_index":0,
        "subtitle_guid":"", "subtitle_index":-1, "subtitle_link":"", "wrapper": if media.hls {"HLS"}else{"MP4"},
        "hls_time":6,"is_subtitle_external":0,"non_fatal_errno":null,"video_encoder":"",
        "not_supported_resolution":"","supported_highest_resolution":""
    })
}

fn apply_menu(response: &mut Value, menu: PlaybackMenu) -> Result<()> {
    let options = &menu.options;
    let qualities: Vec<_> = options
        .iter()
        .map(|option| {
            let label = if let Some(source) = &option.source {
                let duplicate = options
                    .iter()
                    .filter_map(|opt| opt.source.as_ref())
                    .filter(|line| line.source_id == source.source_id)
                    .count()
                    > 1;
                menu_label(source, duplicate)
            } else {
                option.legacy_label.clone()
            };
            quality(&label, option.selector)
        })
        .collect();
    let current = qualities.get(menu.selected).context("当前来源不可用")?;
    let mut direct = Vec::new();
    for &index in &menu.direct_order {
        let option = options.get(index).context("直链来源不可用")?;
        let mut value = qualities[index].clone();
        value["url"] = json!(option.link.as_ref().context("直链缺少地址")?);
        if option.hls {
            value["is_m3u8"] = json!(true);
            value["progressive"] = json!(false);
        }
        direct.push(value);
    }
    let selected = if direct.is_empty() {
        response["cloud_storage_info"] = Value::Null;
        menu.selected
    } else {
        response["cloud_storage_info"]["cloud_storage_type"] = json!(DIRECT_MENU_STORAGE_TYPE);
        menu.direct_order
            .iter()
            .position(|&index| index == menu.selected)
            .context("缺少当前直链")?
    };
    // 这两个字段定位菜单项，实际码率由 quality 和详情页给出。
    response["video_stream"]["resolution_type"] = current["resolution"].clone();
    response["video_stream"]["bps"] = current["bitrate"].clone();
    response["qualities"] = Value::Array(qualities);
    response["direct_link_qualities"] = Value::Array(direct);
    response["direct_link_quality_index"] = json!(selected);
    Ok(())
}

pub(super) fn stream(stream: Stream) -> Result<Value> {
    let file = source_file(&stream.current);
    let tracks = tracks(&stream.current);
    let media = &stream.current.media;
    let source = &stream.current.source;
    let mut response = json!({
        "file_stream":file,"video_stream":tracks.video.first(),"audio_streams":tracks.audio,
        "subtitle_streams":tracks.subtitle, "qualities":[], "direct_link_qualities":[],
        "quality":media.quality, "source_name":source.source_name, "header":{},
        "direct_link_audio_streams":[],
        "cloud_storage_info":{"cloud_nick_name":source.source_name,"is_vip":false,"cloud_storage_type":STRM_STORAGE_TYPE}
    });
    if let Some(menu) = stream.menu {
        apply_menu(&mut response, menu)?;
    } else {
        response["direct_link_qualities"] = json!([{
            "bitrate":media.quality["bitrate"].as_f64().unwrap_or_default() as u64,
            "resolution":quality_label(&media.quality, media.client_only),
            "progressive":false,"is_m3u8":media.hls,"url":stream.direct_url.context("来源缺少地址")?
        }]);
    }
    if let Some(notice) = stream.notice {
        response["playback_notice"] = json!(notice);
    }
    let mode = &stream.mode;
    show_file_playback_mode(&mut response["file_stream"], mode, false);
    show_video_playback_mode(&mut response["video_stream"], mode, false);
    response["playback_mode"] = json!(mode);
    response["playback_mode_label"] = json!(playback_mode_label(mode, false));
    response["playback_mode_pending"] = json!(false);
    Ok(response)
}
