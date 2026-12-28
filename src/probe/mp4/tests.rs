use std::sync::{Arc, Mutex};

use axum::{Router, body::Body, extract::Request, response::Response};
use bytes::Bytes;

use super::*;
use crate::{
    catalog::Episode,
    core::now,
    probe::{self, MediaInfo},
};

fn atom(kind: &[u8; 4], payload: &[u8]) -> Vec<u8> {
    let size = (payload.len() as u32 + 8).to_be_bytes();
    [size.as_slice(), kind, payload].concat()
}

// 最小 mov_text 轨。用 free 把字幕移到首段外，避免在仓库中存放大视频。
fn movie(trailing: bool, padding: usize) -> Bytes {
    let ftyp = atom(b"ftyp", b"isom\0\0\0\x01isom");
    let mdhd = atom(
        b"mdhd",
        &[
            &[0; 12][..],
            &1000u32.to_be_bytes(),
            &1000u32.to_be_bytes(),
            b"\x15\xc7\0\0",
        ]
        .concat(),
    );
    let hdlr = atom(b"hdlr", &[&[0; 8][..], b"sbtl", &[0; 12]].concat());
    let tx3g = atom(b"tx3g", &[0; 38]);
    let stsd = atom(b"stsd", &[&[0; 4][..], &1u32.to_be_bytes(), &tx3g].concat());
    let minf = atom(b"minf", &atom(b"stbl", &stsd));
    let trak = atom(b"trak", &atom(b"mdia", &[mdhd, hdlr, minf].concat()));
    let moov = atom(b"moov", &[atom(b"free", &vec![0; padding]), trak].concat());
    let mdat = atom(b"mdat", &vec![0; 2 * padding]);
    if trailing {
        [ftyp, mdat, moov].concat().into()
    } else {
        [ftyp, moov, mdat].concat().into()
    }
}

fn episode(url: String) -> Episode {
    Episode {
        id: String::new(),
        film_id: String::new(),
        line_name: String::new(),
        line_order: 0,
        line_key: String::new(),
        external_id: String::new(),
        url_expires_at: None,
        title: String::new(),
        number: 1,
        url,
        active: true,
        probe: String::new(),
        probed_at: now(),
    }
}

#[tokio::test]
async fn probes_complete_subtitle_tracks_and_rejects_bad_ranges() {
    let dir = tempfile::tempdir().unwrap();
    let app = App::open(dir.path().into(), true, String::new())
        .await
        .unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let requests = Arc::new(Mutex::new(Vec::new()));
    let observed = requests.clone();
    let head = movie(false, 569_000);
    let tail = movie(true, 569_000);
    let small = movie(false, 0);
    let upstream = Router::new().fallback(move |req: Request| {
        let path = req.uri().path();
        let data = match path {
            "/tail" => &tail,
            "/small" => &small,
            _ => &head,
        };
        let (start, end) = req.headers()["range"]
            .to_str()
            .unwrap()
            .strip_prefix("bytes=")
            .unwrap()
            .split_once('-')
            .unwrap();
        let start = start.parse::<usize>().unwrap();
        let end = end.parse::<usize>().unwrap().min(data.len() - 1);
        observed.lock().unwrap().push((start, end));
        let mut body = data.slice(start..=end);
        let mut total = data.len();
        let mut response = Response::builder().status(StatusCode::PARTIAL_CONTENT);
        if path != "/tail" {
            response = response.header("etag", "\"movie\"");
            if start > 0 {
                assert_eq!(req.headers()["if-range"], "\"movie\"");
                assert_eq!(req.headers()["accept-encoding"], "identity");
            }
        }
        if start == 20 {
            match path {
                "/wrong-total" => total += 1,
                "/short" => body.truncate(body.len() - 1),
                "/ignored" => response = response.status(StatusCode::OK),
                "/changed" => {
                    let mut different = body.to_vec();
                    different[100] = 1;
                    body = different.into();
                }
                _ => {}
            }
        }
        if path == "/full-first" && start == 0 {
            response = response.status(StatusCode::OK);
            body = data.clone();
        } else {
            response = response.header("content-range", format!("bytes {start}-{end}/{total}"));
        }
        let response = response.body(Body::from(body)).unwrap();
        async { response }
    });
    let server = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    for (path, expected) in [("head", 3), ("tail", 4), ("small", 1), ("full-first", 3)] {
        let info = probe::inspect(&app, &episode(format!("{base}/{path}")))
            .await
            .unwrap();
        assert_eq!(info.kind, "mp4");
        assert_eq!(info.probe_version, probe::MP4_PROBE_VERSION);
        assert_eq!(info.streams.len(), 1, "{path}");
        assert_eq!(info.streams[0]["codec_name"], "mov_text");
        assert_eq!(info.streams[0]["tags"]["language"], "eng");
        let ranges = std::mem::take(&mut *requests.lock().unwrap());
        assert_eq!(ranges.len(), expected, "{path}: {ranges:?}");
        assert!(ranges.iter().all(|(start, end)| end - start < 570_000));
    }
    for path in ["wrong-total", "short", "ignored", "changed"] {
        let info = probe::inspect(&app, &episode(format!("{base}/{path}")))
            .await
            .unwrap();
        assert!(info.streams.is_empty(), "{path}");
        assert_eq!(std::mem::take(&mut *requests.lock().unwrap()).len(), 3);
    }
    server.abort();
}

#[test]
fn only_legacy_large_mp4_probes_expire_early() {
    let mut e = episode("https://example.org/test.mp4".to_string());
    for (kind, version, size, fresh) in [
        ("mp4", 3, SAMPLE_BYTES, true),
        ("mp4", 3, 3 * SAMPLE_BYTES, false),
        ("mp4", 4, 3 * SAMPLE_BYTES, true),
        ("hls", 3, 0, true),
        ("video", 3, 3 * SAMPLE_BYTES, true),
    ] {
        let info = MediaInfo {
            probe_version: version,
            kind: kind.to_owned(),
            size,
            ..Default::default()
        };
        e.probe = serde_json::to_string(&info).unwrap();
        assert_eq!(probe::cached(&e).is_some(), fresh);
        assert!(probe::last_known(&e).is_some());
    }
}

#[test]
fn validates_extended_and_invalid_box_sizes() {
    let mut header = b"\0\0\0\x01moov".to_vec();
    header.extend_from_slice(&300_000u64.to_be_bytes());
    assert_eq!(box_header(&header, 300_000), Some((*b"moov", 300_000)));
    assert_eq!(box_header(&header, 299_999), None);
    assert_eq!(box_header(&header[..12], 300_000), None);
    assert_eq!(box_header(b"\0\0\0\x04free", 300_000), None);
    assert_eq!(box_header(b"\0\0\0\0mdat", 123), Some((*b"mdat", 123)));
}
