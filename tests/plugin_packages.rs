//! 使用真实插件程序验证插件包切换，下载测试只访问本地夹具。
mod support;

use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

use axum::{
    Json, Router,
    body::{Bytes, to_bytes},
    http::{Method, Request, header::CONTENT_TYPE},
    response::IntoResponse,
    routing::get,
};
use flate2::{Compression, write::GzEncoder};
use serde_json::{Value, json};
use tar::{Builder, EntryType, Header};
use tower::ServiceExt;
use tv_rust::{
    auth,
    core::{App, hash},
    plugin, router,
};

const ID: &str = "test-source";
const PREVIEW: &str = "/api/plugins/preview";
const SUBSCRIPTIONS: &str = "/api/subscriptions";

fn source_program() -> std::io::Result<Vec<u8>> {
    fs::read(Path::new(env!("CARGO_BIN_EXE_tv-rust")).with_file_name("tv-plugin-lunatv"))
}

fn manifest() -> Value {
    let mut data: Value =
        serde_json::from_str(include_str!("../plugins/sources/lunatv/plugin.json")).unwrap();
    data["id"] = json!(ID);
    let other = if cfg!(target_arch = "aarch64") {
        "linux-amd64"
    } else {
        "linux-arm64"
    };
    data["entry"] = json!({(plugin::target()):"bin/source", (other):"bin/other"});
    data
}

fn archive(manifest: &Value, program: &[u8], symlink: bool) -> anyhow::Result<Bytes> {
    let mut tar = Builder::new(GzEncoder::new(Vec::new(), Compression::fast()));
    let metadata = serde_json::to_vec(manifest)?;
    for (path, data) in [
        ("plugin.json", metadata.as_slice()),
        ("bin/source", program),
        ("bin/other", b"other-architecture"),
    ] {
        let mut header = Header::new_ustar();
        header.set_size(data.len() as u64);
        tar.append_data(&mut header, path, data)?;
    }
    if symlink {
        let mut header = Header::new_ustar();
        header.set_size(0);
        header.set_entry_type(EntryType::Symlink);
        tar.append_link(&mut header, "alias", "bin/source")?;
    }
    Ok(tar.into_inner()?.finish()?.into())
}

async fn initialized(dir: &Path) -> anyhow::Result<(App, String)> {
    let app = App::new(dir.into(), true, String::new()).await?;
    auth::setup(&app, &json!({"username":"admin", "password":"admin-test"})).await?;
    let (admin, _) = auth::login(&app, "admin", "admin-test", false).await?;
    Ok((app, admin))
}

async fn request(
    app: &App,
    token: &str,
    method: &str,
    path: &str,
    body: impl IntoResponse,
    expected: u16,
) -> Value {
    let (parts, body) = body.into_response().into_parts();
    let req = Request::builder()
        .method(method)
        .uri(path)
        .header("host", "localhost")
        .header("x-tv-request", "1")
        .header("authorization", format!("Bearer {token}"))
        .header(CONTENT_TYPE, &parts.headers[CONTENT_TYPE])
        .body(body)
        .unwrap();
    let response = router(app.clone(), "/nonexistent")
        .oneshot(req)
        .await
        .unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
    let data: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(status, expected, "{method} {path} {}", data["error"]);
    data
}

async fn install(app: &App, token: &str, preview: &Value, expected: u16) -> Value {
    let body = Json(json!({"token":preview["token"]}));
    request(app, token, "POST", "/api/plugins/install", body, expected).await
}

async fn installed(app: &App, admin: &str) -> Option<Value> {
    let list = request(app, admin, "GET", "/api/plugins", Json(json!({})), 200).await;
    list["plugins"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["id"] == ID)
        .cloned()
}

async fn subscriptions(app: &App, admin: &str) -> Value {
    request(app, admin, "GET", SUBSCRIPTIONS, Json(json!({})), 200).await
}

#[tokio::test]
async fn failed_upgrade_preserves_process_and_rollback_target() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let (app, admin) = initialized(dir.path()).await?;
    assert!(app.plugins.statuses().await.is_empty());
    assert_eq!(subscriptions(&app, &admin).await["importers"], json!([]));
    let (other_session, _) = auth::login(&app, "admin", "admin-test", false).await?;
    let root = dir.path().join("plugins");
    let current = root.join("sources").join(ID);
    let backup = root.join(".backup").join(ID);
    let on_disk = |path: &Path| -> anyhow::Result<Value> {
        let file = fs::File::open(path.join("plugin.json"))?;
        Ok(serde_json::from_reader(file)?)
    };
    let program = source_program()?;
    let mut original = manifest();
    original["source"]
        .as_object_mut()
        .unwrap()
        .remove("subscription_hint");
    let package = archive(&original, &program, false)?;
    let size = package.len();
    let plan = request(&app, &admin, "POST", PREVIEW, package, 200).await;
    assert_eq!(plan["size"], size);
    assert_eq!(plan["id"], ID);
    assert!(plan["installed_version"].is_null());
    install(&app, &other_session, &plan, 400).await;
    assert!(!current.exists());
    install(&app, &admin, &plan, 200).await;
    let replay = install(&app, &admin, &plan, 400).await;
    assert!(replay["error"].as_str().unwrap().contains("失效"));
    let first = installed(&app, &admin).await.unwrap();
    assert_eq!(first["status"], "ready");
    assert_eq!(first["rollback"], false);
    // 老清单仍可运行，只有声明导入能力后宿主才能调用解析端点。
    assert_eq!(subscriptions(&app, &admin).await["importers"], json!([]));
    let content = json!({"api_site":{}}).to_string();
    let body = Json(json!({"plugin_id":ID, "name":"测试", "content":content}));
    request(&app, &admin, "POST", SUBSCRIPTIONS, body, 400).await;
    for file in ["bin/source", "bin/other"] {
        let mode = fs::metadata(current.join(file))?.permissions().mode();
        assert_eq!(mode & 0o777, 0o700, "{file}");
    }
    let mode = fs::metadata(current.join("plugin.json"))?
        .permissions()
        .mode();
    assert_eq!(mode & 0o111, 0);

    // 同一个测试程序的握手版本固定，升级后的清单新增订阅导入能力。
    let mut updated = manifest();
    updated["name"] = json!("新版影视源");
    let package = archive(&updated, &program, false)?;
    let plan = request(&app, &admin, "POST", PREVIEW, package, 200).await;
    assert_eq!(plan["installed_version"], original["version"]);
    install(&app, &admin, &plan, 200).await;
    let active = installed(&app, &admin).await.unwrap();
    assert_ne!(active["generation"], first["generation"]);
    assert_eq!(active["name"], updated["name"]);
    assert_eq!(active["rollback"], true);
    let available = subscriptions(&app, &admin).await;
    assert_eq!(
        available["importers"],
        json!([{
            "id":ID,
            "name":updated["name"],
            "hint":updated["source"]["subscription_hint"]
        }])
    );
    let endpoint = app.plugins.endpoint(ID).await.unwrap();

    let mut incompatible = updated.clone();
    incompatible["version"] = json!("999.0.0");
    let package = archive(&incompatible, &program, false)?;
    let plan = request(&app, &admin, "POST", PREVIEW, package, 200).await;
    let failure = install(&app, &admin, &plan, 400).await;
    assert!(failure["error"].as_str().unwrap().contains("握手"));
    assert_eq!(
        installed(&app, &admin).await.unwrap()["generation"],
        active["generation"]
    );
    endpoint
        .request(Method::GET, "/v1/health")
        .send()
        .await?
        .error_for_status()?;
    assert_eq!(on_disk(&current)?, updated);
    assert_eq!(on_disk(&backup)?, original);

    let path = format!("/api/plugins/{ID}");
    let rollback = format!("{path}/rollback");
    request(&app, &admin, "POST", &rollback, Json(json!({})), 200).await;
    let restored = installed(&app, &admin).await.unwrap();
    assert_eq!(restored["status"], "ready");
    assert_eq!(restored["name"], original["name"]);
    assert_eq!(subscriptions(&app, &admin).await["importers"], json!([]));
    assert_eq!(on_disk(&current)?, original);
    request(&app, &admin, "DELETE", &path, Json(json!({})), 200).await;
    assert!(installed(&app, &admin).await.is_none());
    assert!(!current.exists() && !backup.exists());
    app.plugins.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn one_click_update_requires_the_installed_version_and_preserves_disabled_state()
-> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let (app, admin) = initialized(dir.path()).await?;
    // 旧包缺少必填设置，安装后即停用。新版移除此设置，仍应保留停用状态。
    let mut old = manifest();
    old["version"] = json!("0.0.1");
    old["settings"] = json!([{"key":"name","type":"string","required":true,"label":"名称"}]);
    let package = archive(&old, b"disabled fixture", false)?;
    let plan = request(&app, &admin, "POST", PREVIEW, package, 200).await;
    install(&app, &admin, &plan, 200).await;
    let local = installed(&app, &admin).await.unwrap();
    assert_eq!(local["origin"], "local");
    assert_eq!(local["status"], "stopped");

    let new = manifest();
    let package = archive(&new, &source_program()?, false)?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let update = json!({
        "id": ID, "kind": new["kind"], "expected_version": old["version"], "version": new["version"],
        "url": format!("http://{}/pkg", listener.local_addr()?),
        "size": package.len(), "sha256": hash(&package)
    });
    let downloads = Arc::new(AtomicUsize::new(0));
    let count = downloads.clone();
    let mock = Router::new().route(
        "/pkg",
        get(move || async move {
            count.fetch_add(1, Ordering::SeqCst);
            package
        }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, mock).await });
    for (field, value) in [
        ("kind", "service"),
        ("expected_version", "0.0.0"),
        ("expected_version", "0.0.1+stale"),
        ("version", "0.0.1"),
        ("version", "0.0.1+build"),
        ("version", "0.0.0"),
        ("version", "0.0.2-rc.1"),
    ] {
        let mut invalid = update.clone();
        invalid[field] = json!(value);
        request(&app, &admin, "POST", PREVIEW, Json(invalid), 400).await;
        assert_eq!(downloads.load(Ordering::SeqCst), 0, "{field}={value}");
    }
    let plan = request(&app, &admin, "POST", PREVIEW, Json(&update), 200).await;
    assert_eq!(plan["installed_version"], old["version"]);
    install(&app, &admin, &plan, 200).await;
    let upgraded = installed(&app, &admin).await.unwrap();
    assert_eq!(upgraded["version"], new["version"]);
    assert_eq!(upgraded["enabled"], false);
    assert_eq!(upgraded["status"], "stopped");
    assert_eq!(upgraded["rollback"], true);

    let path = format!("/api/plugins/{ID}");
    let rollback = format!("{path}/rollback");
    request(&app, &admin, "POST", &rollback, Json(json!({})), 200).await;
    let restored = installed(&app, &admin).await.unwrap();
    assert_eq!(restored["version"], old["version"]);
    assert_eq!(restored["status"], "stopped");
    request(&app, &admin, "DELETE", &path, Json(json!({})), 200).await;
    request(&app, &admin, "POST", PREVIEW, Json(update), 400).await;
    assert_eq!(downloads.load(Ordering::SeqCst), 1);
    assert!(installed(&app, &admin).await.is_none());
    server.abort();
    app.plugins.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn only_the_selected_ready_source_can_import_and_refresh_its_subscription()
-> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    support::install_plugin(dir.path(), "services", "fntv")?;
    support::install_plugin(dir.path(), "sources", "lunatv")?;
    let (app, admin) = initialized(dir.path()).await?;
    assert!(app.plugins.endpoint("fntv").await.is_some());
    assert!(app.plugins.endpoint("lunatv").await.is_some());

    let hits = Arc::new(AtomicUsize::new(0));
    let count = hits.clone();
    let mock = Router::new().route(
        "/config",
        get(move || async move {
            count.fetch_add(1, Ordering::SeqCst);
            Json(json!({"api_site":{"demo":{"name":"示例", "api":"https://example.com/api"}}}))
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}/config", listener.local_addr()?);
    let server = tokio::spawn(async move { axum::serve(listener, mock).await });

    // 即使已有唯一可用的源插件，缺失或错误的选择也不能让宿主下载配置。
    let mut body = json!({"name":"演示订阅", "url":url});
    request(&app, &admin, "POST", SUBSCRIPTIONS, Json(&body), 400).await;
    body["plugin_id"] = json!("fntv");
    request(&app, &admin, "POST", SUBSCRIPTIONS, Json(&body), 400).await;
    body["plugin_id"] = json!(ID);
    request(&app, &admin, "POST", SUBSCRIPTIONS, Json(&body), 503).await;
    let empty = subscriptions(&app, &admin).await;
    assert_eq!(empty["subscriptions"], json!([]));
    assert_eq!(empty["sources"], json!([]));
    assert_eq!(hits.load(Ordering::SeqCst), 0);

    let package = archive(&manifest(), &source_program()?, false)?;
    let plan = request(&app, &admin, "POST", PREVIEW, package.clone(), 200).await;
    install(&app, &admin, &plan, 200).await;
    let result = request(&app, &admin, "POST", SUBSCRIPTIONS, Json(&body), 200).await;
    let refresh = format!(
        "/api/subscriptions/{}/refresh",
        result["id"].as_str().unwrap()
    );
    let imported = subscriptions(&app, &admin).await;
    assert_eq!(imported["subscriptions"][0]["plugin_id"], ID);
    assert_eq!(imported["sources"][0]["plugin_id"], ID);
    assert_eq!(imported["sources"][0]["plugin_ready"], true);

    let mut replacement = body.clone();
    replacement["plugin_id"] = json!("lunatv");
    replacement["id"] = result["id"].clone();
    request(&app, &admin, "POST", SUBSCRIPTIONS, Json(replacement), 400).await;
    let path = format!("/api/plugins/{ID}");
    let disable = format!("{path}/disable");
    request(&app, &admin, "POST", &disable, Json(json!({})), 200).await;
    request(&app, &admin, "POST", SUBSCRIPTIONS, Json(&body), 503).await;
    request(&app, &admin, "POST", &refresh, Json(json!({})), 503).await;
    let enable = format!("{path}/enable");
    request(&app, &admin, "POST", &enable, Json(json!({})), 200).await;
    request(&app, &admin, "DELETE", &path, Json(json!({})), 200).await;
    request(&app, &admin, "POST", SUBSCRIPTIONS, Json(&body), 503).await;
    request(&app, &admin, "POST", &refresh, Json(json!({})), 503).await;
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    let offline = subscriptions(&app, &admin).await;
    assert_eq!(offline["subscriptions"].as_array().unwrap().len(), 1);
    assert_eq!(offline["sources"].as_array().unwrap().len(), 1);
    assert_eq!(offline["sources"][0]["plugin_ready"], false);
    assert_eq!(offline["importers"].as_array().unwrap().len(), 1);
    assert_eq!(offline["importers"][0]["id"], "lunatv");

    let plan = request(&app, &admin, "POST", PREVIEW, package, 200).await;
    install(&app, &admin, &plan, 200).await;
    request(&app, &admin, "POST", &refresh, Json(json!({})), 200).await;
    let restored = subscriptions(&app, &admin).await;
    assert_eq!(restored["subscriptions"][0]["id"], result["id"]);
    assert_eq!(restored["sources"], imported["sources"]);
    assert_eq!(hits.load(Ordering::SeqCst), 2);
    server.abort();
    app.plugins.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn upgrades_and_restarts_cannot_publish_saved_secrets() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let (app, admin) = initialized(dir.path()).await?;
    let mut original = manifest();
    original["settings"] = json!([
        {"key":"token","type":"string","required":true,"label":"令牌"},
        {"key":"name","type":"string","label":"名称"}
    ]);
    let mut private = original.clone();
    private["settings"][0]["type"] = json!("secret");
    private["source"]["fields"]
        .as_array_mut()
        .unwrap()
        .push(json!({"key":"key","type":"secret","label":"密钥"}));
    let program = source_program()?;
    // 首次缺少必填设置，插件保持停用。安装、回滚也必须检查这一状态。
    for spec in [&original, &private] {
        let package = archive(spec, &program, false)?;
        let plan = request(&app, &admin, "POST", PREVIEW, package, 200).await;
        install(&app, &admin, &plan, 200).await;
    }
    let settings = format!("/api/plugins/{ID}/settings");
    let patch = Json(json!({"settings":{"token":"plugin-secret", "name":"display"}}));
    request(&app, &admin, "PATCH", &settings, patch, 200).await;
    let enable = format!("/api/plugins/{ID}/enable");
    request(&app, &admin, "POST", &enable, Json(json!({})), 200).await;
    let active = installed(&app, &admin).await.unwrap();
    assert_eq!(active["status"], "ready");
    assert_eq!(active["settings"], json!({"token":true,"name":"display"}));
    let rollback = format!("/api/plugins/{ID}/rollback");
    request(&app, &admin, "POST", &rollback, Json(json!({})), 400).await;

    let site = json!({
        "name":"示例",
        "plugin":ID,
        "api":"https://example.com/api",
        "fields":{"key":"instance-secret"}
    });
    let content = json!({"api_site":{"demo":site}}).to_string();
    let mut body = json!({"plugin_id":ID, "name":"测试", "content":content});
    let result = request(&app, &admin, "POST", SUBSCRIPTIONS, Json(&body), 200).await;
    body["id"] = result["id"].clone();
    let mut conflict = private.clone();
    let fields = conflict["source"]["fields"].as_array_mut().unwrap();
    fields.last_mut().unwrap()["type"] = json!("string");
    let package = archive(&conflict, &program, false)?;
    let plan = request(&app, &admin, "POST", PREVIEW, package, 200).await;
    let rejected = install(&app, &admin, &plan, 400).await;
    assert!(rejected["error"].as_str().unwrap().contains("私密字段"));
    app.plugins.shutdown().await;
    app.db.close().await;
    drop(app);

    // 模拟更换镜像或离线改动清单后重启，绕过管理页的安装检查。
    conflict["settings"] = original["settings"].clone();
    let file = dir
        .path()
        .join("plugins/sources")
        .join(ID)
        .join("plugin.json");
    fs::write(file, serde_json::to_vec(&conflict)?)?;
    let app = App::new(dir.path().into(), true, String::new()).await?;
    let failed = installed(&app, &admin).await.unwrap();
    assert_eq!(failed["status"], "faulted");
    assert!(failed["message"].as_str().unwrap().contains("私密字段"));
    assert!(!failed.to_string().contains("plugin-secret"));
    let patch = Json(json!({"settings":{"name":"other"}}));
    request(&app, &admin, "PATCH", &settings, patch, 400).await;
    request(&app, &admin, "POST", SUBSCRIPTIONS, Json(body), 503).await;
    let (saved, fields, config): (String, String, String) = sqlx::query_as(
        "SELECT p.settings,s.plugin_fields,sub.config FROM sources s JOIN plugins p ON p.id=s.plugin_id \
         JOIN subscriptions sub ON sub.id=s.subscription_id WHERE p.id=?",
    ).bind(ID).fetch_one(&app.db).await?;
    assert!(saved.starts_with("v1:") && fields.starts_with("v1:"));
    assert!(!config.contains("instance-secret"));
    app.plugins.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn preview_rejects_links_truncated_archives_and_wrong_digests() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let (app, admin) = initialized(dir.path()).await?;
    let link = archive(&manifest(), b"fixture", true)?;
    request(&app, &admin, "POST", PREVIEW, link, 400).await;
    let package = archive(&manifest(), b"fixture", false)?;
    let user = Json(json!({"username":"member", "password":"member-test"}));
    request(&app, &admin, "POST", "/api/users", user, 200).await;
    let (member, _) = auth::login(&app, "member", "member-test", false).await?;
    request(&app, &member, "POST", PREVIEW, package.clone(), 403).await;
    let truncated = package.slice(..package.len() - 2);
    request(&app, &admin, "POST", PREVIEW, truncated, 400).await;

    let size = package.len();
    let digest = hash(&package);
    let mock = Router::new().route("/pkg", get(move || async move { package }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}/pkg", listener.local_addr()?);
    let server = tokio::spawn(async move { axum::serve(listener, mock).await });
    for data in [
        json!({"url":url,"sha256":"0".repeat(64),"size":size}),
        json!({"url":url,"sha256":digest,"size":size+1}),
        json!({"url":url,"sha256":digest,"size":size,"id":"another"}),
        json!({"url":url,"sha256":"0".repeat(64)}),
        json!({"url":"file:///package.tar.gz"}),
    ] {
        request(&app, &admin, "POST", PREVIEW, Json(data), 400).await;
    }
    let direct = Json(json!({"url":url,"sha256":digest}));
    let plan = request(&app, &admin, "POST", PREVIEW, direct, 200).await;
    assert_eq!(plan["sha256"], digest);
    assert!(installed(&app, &admin).await.is_none());
    server.abort();
    app.plugins.shutdown().await;
    Ok(())
}
