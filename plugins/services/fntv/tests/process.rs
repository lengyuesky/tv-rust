//! 使用真实可执行文件检验服务路由、控制面和一次性交付，不需要外网或影视源。
use std::{process::Stdio, time::Duration};

use axum::{Json, Router, http::HeaderMap, routing::post};
use reqwest::{Client, StatusCode};
use serde_json::{Value, json};
use tokio::{
    net::UnixListener,
    process::Command,
    time::{sleep, timeout},
};
use tv_plugin_sdk::proto::{HandshakeResponse, PluginHealth, PluginManifest, PluginStatus};

const PLUGIN: &str = "http://plugin.invalid";
const TOKEN: &str = "service-test-token";

async fn host(headers: HeaderMap, Json(call): Json<Value>) -> Json<Value> {
    assert_eq!(headers["authorization"], "Bearer service-test-token");
    assert_eq!(call["request_id"], "request-1");
    match call["action"]["operation"].as_str() {
        Some("identify") => {
            Json(json!({"data": {"id":"alice-id","username":"alice","admin":false}}))
        }
        Some("media") => {
            assert_eq!(call["action"]["id"], "episode-1");
            Json(json!({"ticket":"delivery-1"}))
        }
        Some("login") => Json(json!({"ticket":"login-1"})),
        _ => panic!("宿主收到未预期的操作"),
    }
}

#[tokio::test]
async fn native_plugin_handles_routes_and_returns_delivery_tickets() -> anyhow::Result<()> {
    let manifest: PluginManifest = serde_json::from_str(include_str!("../plugin.json"))?;
    manifest.validate()?;
    let dir = tempfile::tempdir_in("/tmp")?;
    let socket = dir.path().join("plugin.sock");
    let host_socket = dir.path().join("host.sock");
    let listener = UnixListener::bind(&host_socket)?;
    let router = Router::new().route("/v1/host/native/execute", post(host));
    let host_task = tokio::spawn(async move { axum::serve(listener, router).await });
    let mut process = Command::new(env!("CARGO_BIN_EXE_tv-plugin-fntv"))
        .env_clear()
        .env("TV_PLUGIN_ID", &manifest.id)
        .env("TV_PLUGIN_PROTOCOL", manifest.protocol.to_string())
        .env("TV_PLUGIN_SOCKET", &socket)
        .env("TV_HOST_SOCKET", &host_socket)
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
            assert!(process.try_wait().unwrap().is_none(), "飞牛插件启动失败");
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await?;
    let get = |path: &str| {
        client
            .get(format!("{PLUGIN}{path}"))
            .bearer_auth(TOKEN)
            .header("x-tv-request-id", "request-1")
    };
    let post = |path: &str| {
        client
            .post(format!("{PLUGIN}{path}"))
            .bearer_auth(TOKEN)
            .header("x-tv-request-id", "request-1")
    };
    for path in ["/v1/handshake", "/v/api/v1/user/info", "/trimcon"] {
        assert_eq!(
            client.get(format!("{PLUGIN}{path}")).send().await?.status(),
            StatusCode::UNAUTHORIZED
        );
    }
    let identity = get("/v1/handshake")
        .send()
        .await?
        .json::<HandshakeResponse>()
        .await?;
    identity.validate_against(&manifest)?;
    let configured = post("/v1/configure")
        .json(&json!({"settings":{}}))
        .send()
        .await?;
    assert_eq!(configured.status(), StatusCode::NO_CONTENT);
    let health = get("/v1/health")
        .send()
        .await?
        .json::<PluginHealth>()
        .await?;
    assert_eq!(health.status, PluginStatus::Ready);
    let version = get("/v/api/v1/sys/version")
        .send()
        .await?
        .json::<Value>()
        .await?;
    assert_eq!(version["data"]["serverName"], "TV Rust");
    let user = get("/v/api/v1/user/info")
        .send()
        .await?
        .json::<Value>()
        .await?;
    assert_eq!(
        user,
        json!({"code":0,"msg":"","data":{"guid":"alice-id","username":"alice","is_admin":0}})
    );
    let media = get("/v/api/v1/media/range/episode-1").send().await?;
    assert_eq!(media.status(), StatusCode::NO_CONTENT);
    assert_eq!(media.headers()["x-tv-deliver"], "delivery-1");
    assert!(media.bytes().await?.is_empty());
    let login = post("/v/api/v2/user/loginByPassword").send().await?;
    assert_eq!(login.status(), StatusCode::NO_CONTENT);
    assert_eq!(login.headers()["x-tv-deliver"], "login-1");
    post("/v1/shutdown").send().await?.error_for_status()?;
    assert!(
        timeout(Duration::from_secs(5), process.wait())
            .await??
            .success()
    );
    host_task.abort();
    Ok(())
}
