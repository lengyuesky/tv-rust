//! 启动随包编译的真实插件，通过 Unix 套接字校验双向协议和多源隔离。

use std::{process::Stdio, time::Duration};

use axum::{Json, Router, http::HeaderMap, routing::post};
use reqwest::{Client, StatusCode};
use serde_json::{Value, json};
use tokio::{
    net::UnixListener,
    process::Command,
    time::{sleep, timeout},
};
use tv_plugin_proto::{HandshakeResponse, PluginManifest, source::*};
use url::Url;

const TOKEN: &str = "test-token";
const PLUGIN: &str = "http://plugin.invalid/v1";

async fn fetch(headers: HeaderMap, Json(payload): Json<Value>) -> Json<Value> {
    assert_eq!(headers["authorization"], "Bearer test-token");
    let url = Url::parse(payload["url"].as_str().unwrap()).unwrap();
    let params: std::collections::HashMap<_, _> = url.query_pairs().collect();
    let site = url.host_str().unwrap();
    assert_eq!(params["key"], "configured");
    if params["ac"] == "detail" {
        // 不支持 detail 的站点会触发 videolist 回退。
        return Json(json!({"error":"unsupported"}));
    }
    assert_eq!(params["ac"], "videolist");
    if params.contains_key("wd") {
        assert_eq!(params["pg"], "2");
        assert_eq!(params["wd"], "林海");
        return Json(json!({"pagecount":"3", "total":51, "list":[{
            "vod_id":42, "vod_name":"<b>林海</b>", "type_name":"电视剧", "vod_pic":"/poster.jpg"
        }]}));
    }
    assert_eq!(params["ids"], "42");
    Json(json!({"list":[
        {"vod_id":999, "vod_name":"无关作品"},
        {"vod_id":"42", "vod_name":"林海", "vod_play_from":"原始$$$备用",
         "vod_play_url":format!("预告$file:///wrong$$$第03集$https://{site}/3.m3u8?q=y#第04集$https://{site}/4.mp4")}
    ]}))
}

fn source(client: &Client, operation: &str, body: Value) -> reqwest::RequestBuilder {
    client
        .post(format!("{PLUGIN}/source/{operation}"))
        .bearer_auth(TOKEN)
        .json(&body)
}

#[tokio::test]
async fn process_supports_authenticated_search_detail_playback_and_unload() -> anyhow::Result<()> {
    let manifest: PluginManifest = serde_json::from_str(include_str!("../plugin.json"))?;
    manifest.validate()?;
    assert!(
        manifest
            .source
            .as_ref()
            .unwrap()
            .subscription_hint
            .is_some()
    );
    let dir = tempfile::tempdir_in("/tmp")?;
    let socket = dir.path().join("plugin.sock");
    let host = dir.path().join("host.sock");
    let listener = UnixListener::bind(&host)?;
    let mock = Router::new().route("/v1/host/network/json", post(fetch));
    let server = tokio::spawn(async move { axum::serve(listener, mock).await });
    let mut process = Command::new(env!("CARGO_BIN_EXE_tv-plugin-lunatv"))
        .env_clear()
        .env("TV_PLUGIN_ID", &manifest.id)
        .env("TV_PLUGIN_PROTOCOL", manifest.protocol.to_string())
        .env("TV_PLUGIN_SOCKET", &socket)
        .env("TV_HOST_SOCKET", &host)
        .env("TV_PLUGIN_TOKEN", TOKEN)
        .stdin(Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;
    let client = Client::builder()
        .unix_socket(socket.clone())
        .no_proxy()
        .timeout(Duration::from_secs(5))
        .build()?;
    timeout(Duration::from_secs(5), async {
        while !socket.exists() {
            assert!(process.try_wait().unwrap().is_none(), "插件启动失败");
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await?;
    let handshake = format!("{PLUGIN}/handshake");
    assert_eq!(
        client.get(&handshake).send().await?.status(),
        StatusCode::UNAUTHORIZED
    );
    let identity = client
        .get(handshake)
        .bearer_auth(TOKEN)
        .send()
        .await?
        .json::<HandshakeResponse>()
        .await?;
    identity.validate_against(&manifest)?;
    let response = client
        .post(format!("{PLUGIN}/configure"))
        .bearer_auth(TOKEN)
        .json(&json!({"settings":{}}))
        .send()
        .await?;
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    let health = client
        .get(format!("{PLUGIN}/health"))
        .bearer_auth(TOKEN)
        .send()
        .await?
        .json::<Value>()
        .await?;
    assert_eq!(health["status"], "ready");

    let mut content = json!({"cache_time": 1, "api_site": {
        "alpha": {"plugin":manifest.id, "name":"甲", "api":"https://alpha.example/api?key=configured&pg=1"},
        "beta": {"name":"乙", "api":"https://beta.example/api?key=configured&pg=1"}
    }}).to_string();
    // 外层请求需要容纳转义后的 4 MiB 订阅，解析时按原始文本计算大小。
    content.push_str(&"\n".repeat(4 * 1024 * 1024 - content.len()));
    let imported = source(&client, "subscriptions/parse", json!({"content":content}))
        .send()
        .await?
        .error_for_status()?
        .json::<ImportResponse>()
        .await?;
    assert_eq!(imported.interval_seconds, 300);
    assert_eq!(imported.sources.len(), 2);
    for entry in [
        &imported.sources[0],
        &imported.sources[1],
        &imported.sources[0],
    ] {
        let body = json!({"handle": entry.key, "settings":entry.fields});
        let loaded = source(&client, "instances/load", body)
            .send()
            .await?
            .error_for_status()?
            .json::<LoadInstanceResponse>()
            .await?;
        assert!(loaded.capabilities.iter().any(|s| s == "playback"));
    }
    let invalid = json!({"handle":"alpha", "settings":{"api":"file:///invalid"}});
    assert_eq!(
        source(&client, "instances/load", invalid)
            .send()
            .await?
            .status(),
        StatusCode::BAD_REQUEST
    );
    let search = json!({"handle":"alpha", "query":"林海", "page":2, "page_size":100});
    let result = source(&client, "search", search.clone())
        .send()
        .await?
        .error_for_status()?
        .json::<SearchResponse>()
        .await?;
    assert_eq!(result.total, Some(51));
    assert!(result.has_more);
    assert_eq!(result.items[0].title, "林海");
    assert_eq!(result.items[0].poster, "https://alpha.example/poster.jpg");
    let detail = json!({"handle":"beta", "external_id":"42"});
    let result = source(&client, "detail", detail)
        .send()
        .await?
        .error_for_status()?
        .json::<DetailResponse>()
        .await?;
    assert_eq!(result.work.external_id, "42");
    assert_eq!(result.work.kind, "TV");
    assert_eq!(result.lines.len(), 1);
    let line = &result.lines[0];
    assert_eq!(line.key, "1");
    assert_eq!(line.name, "备用");
    assert_eq!(line.episodes[0].number, 1);
    let selection = json!({"handle":"beta", "work_external_id":"42", "line_key":line.key, "episode_external_id":line.episodes[0].external_id});
    let result = source(&client, "playback", selection)
        .send()
        .await?
        .error_for_status()?
        .json::<PlaybackResponse>()
        .await?;
    assert_eq!(result.media.url, "https://beta.example/3.m3u8?q=y");
    assert_eq!(result.media.kind, "hls");
    for _ in 0..2 {
        source(&client, "instances/unload", json!({"handle":"alpha"}))
            .send()
            .await?
            .error_for_status()?;
    }
    assert_eq!(
        source(&client, "search", search).send().await?.status(),
        StatusCode::NOT_FOUND
    );
    client
        .post(format!("{PLUGIN}/shutdown"))
        .bearer_auth(TOKEN)
        .send()
        .await?
        .error_for_status()?;
    assert!(
        timeout(Duration::from_secs(5), process.wait())
            .await??
            .success()
    );
    server.abort();
    Ok(())
}
