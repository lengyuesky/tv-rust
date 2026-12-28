//! 通过正常 HTTP 入口和独立插件进程验证启停、权限、会话与订阅的持久性。
mod support;

use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

use axum::{
    Json, Router,
    body::{Body, to_bytes},
    http::Request,
    routing::get,
};
use serde_json::{Value, json};
use tower::ServiceExt;
use tv_rust::{
    auth, catalog,
    core::{App, hash, now},
    router,
};

async fn request(
    app: &App,
    method: &str,
    path: &str,
    token: &str,
    body: Value,
    expected: u16,
) -> Value {
    let mut builder = Request::builder()
        .method(method)
        .uri(path)
        .header("host", "localhost")
        .header("content-type", "application/json")
        .header("x-tv-request", "1");
    if !token.is_empty() {
        builder = builder.header("authorization", format!("Bearer {token}"));
    }
    let response = router(app.clone(), "/nonexistent")
        .oneshot(builder.body(Body::from(body.to_string())).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
    let body: Value = serde_json::from_slice(&bytes).expect("接口必须返回 JSON");
    assert_eq!(status, expected, "{method} {path} {}", body["error"]);
    body
}

async fn read(app: &App, token: &str, path: &str) -> Value {
    request(app, "GET", path, token, json!({}), 200).await
}

async fn plugin(app: &App, admin: &str, id: &str) -> Value {
    let list = read(app, admin, "/api/plugins").await;
    list["plugins"]
        .as_array()
        .unwrap()
        .iter()
        .find(|plugin| plugin["id"] == id)
        .unwrap_or_else(|| panic!("未发现插件 {id}"))
        .clone()
}

async fn change(app: &App, admin: &str, action: &str) {
    let path = format!("/api/plugins/{action}");
    let result = request(app, "POST", &path, admin, json!({}), 200).await;
    assert_eq!(result["ok"], true);
}

async fn initialized(dir: &tempfile::TempDir) -> anyhow::Result<(App, String)> {
    support::install_plugin(dir.path(), "sources", "lunatv")?;
    support::install_plugin(dir.path(), "services", "fntv")?;
    let app = App::new(dir.path().into(), true, String::new()).await?;
    auth::setup(&app, &json!({"username":"admin", "password":"admin-test"})).await?;
    let (admin, _) = auth::login(&app, "admin", "admin-test", false).await?;
    Ok((app, admin))
}

#[tokio::test]
async fn v7_subscriptions_keep_their_sources_and_permissions_after_migration() -> anyhow::Result<()>
{
    use sqlx::{Connection, SqliteConnection, sqlite::SqliteConnectOptions};

    let dir = tempfile::tempdir()?;
    let options = SqliteConnectOptions::new()
        .filename(dir.path().join("tv.sqlite"))
        .create_if_missing(true)
        .foreign_keys(true);
    let mut db = SqliteConnection::connect_with(&options).await?;
    for migration in [
        include_str!("../migrations/0001.sql"),
        include_str!("../migrations/0002.sql"),
        include_str!("../migrations/0003.sql"),
        include_str!("../migrations/0004.sql"),
        include_str!("../migrations/0005.sql"),
        include_str!("../migrations/0006.sql"),
        include_str!("../migrations/0007.sql"),
    ] {
        sqlx::raw_sql(migration).execute(&mut db).await?;
    }
    sqlx::raw_sql(
        "PRAGMA user_version=7;
         INSERT INTO users(id,username,verifier,created_at) VALUES
            ('member','成员','unused',1), ('other','其他成员','unused',1);
         INSERT INTO subscriptions(id,name,url,config,updated_at,checked_at,all_users) VALUES
            ('current','当前单源','','{}',1,1,1),
            ('mixed','混合订阅','http://127.0.0.1/config','{}',1,1,0),
            ('past','已无来源','','{}',1,1,1),
            ('empty','空订阅','','{}',1,1,1);
         INSERT INTO subscription_users VALUES('mixed','member');
         INSERT INTO sources(id,subscription_id,source_key,name,api,plugin_id,present) VALUES
            ('new','current','a','当前源','','custom',1),
            ('old','current','b','历史源','','lunatv',0),
            ('one','mixed','a','来源甲','','lunatv',1),
            ('two','mixed','b','来源乙','','custom',1),
            ('gone','past','a','历史源','','custom',0);",
    )
    .execute(&mut db)
    .await?;
    type SourceRow = (String, String, String, String, bool);
    let sources = "SELECT id,subscription_id,source_key,plugin_id,present FROM sources ORDER BY id";
    let original = sqlx::query_as::<_, SourceRow>(sources)
        .fetch_all(&mut db)
        .await?;
    db.close().await?;

    let app = App::new(dir.path().into(), false, String::new()).await?;
    let version: i64 = sqlx::query_scalar("PRAGMA user_version")
        .fetch_one(&app.db)
        .await?;
    assert_eq!(version, 9);
    let owners: std::collections::BTreeMap<String, String> =
        sqlx::query_as::<_, (String, String)>("SELECT id,plugin_id FROM subscriptions")
            .fetch_all(&app.db)
            .await?
            .into_iter()
            .collect();
    assert_eq!(owners["current"], "custom");
    assert_eq!(owners["mixed"], "");
    assert_eq!(owners["past"], "custom");
    assert_eq!(owners["empty"], "lunatv");

    let refresh = catalog::refresh(&app, "mixed").await.unwrap_err();
    assert!(refresh.1.contains("分开导入"));
    let replacement = json!({
        "id":"mixed", "plugin_id":"lunatv", "name":"覆盖",
        "content":json!({"api_site":{}}).to_string(), "usage":{"mode":"all"}
    });
    let update = catalog::import(&app, &replacement).await.unwrap_err();
    assert_eq!(update.0, 400);
    let retained = sqlx::query_as::<_, SourceRow>(sources)
        .fetch_all(&app.db)
        .await?;
    assert_eq!(retained, original);
    for source in ["one", "two"] {
        assert!(tv_rust::access::source_allowed(&app, "member", source).await?);
        assert!(!tv_rust::access::source_allowed(&app, "other", source).await?);
    }
    app.plugins.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn only_admin_controls_service_and_disabling_survives_restart() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let (app, admin) = initialized(&dir).await?;
    let version = "/v/api/v1/sys/version";
    let login = "/v/api/v2/user/loginByPassword";
    let me = "/v/api/v1/user/info";
    let status = plugin(&app, &admin, "fntv").await;
    assert_eq!(status["status"], "ready", "{}", status["message"]);
    assert_eq!(status["kind"], "service");
    assert!(
        status["mounts"]
            .as_array()
            .unwrap()
            .iter()
            .any(|mount| mount == "/v")
    );
    assert_eq!(
        read(&app, "", version).await["data"]["serverName"],
        "TV Rust"
    );
    request(&app, "GET", "/api/plugins", "", json!({}), 401).await;
    request(&app, "GET", me, "", json!({}), 401).await;
    for path in ["/v", "/v/", "/tv-poster", "/fntv-source-poster"] {
        request(&app, "GET", path, &admin, json!({}), 404).await;
    }
    request(
        &app,
        "POST",
        "/api/users",
        &admin,
        json!({"username":"member", "password":"member-test"}),
        200,
    )
    .await;
    let credentials = json!({"username":"member", "password":hash("member-test")});
    let auth = request(&app, "POST", login, "", credentials.clone(), 200).await;
    let member = auth["data"]["token"].as_str().unwrap();
    assert_eq!(read(&app, member, me).await["data"]["username"], "member");
    request(&app, "GET", "/api/plugins", member, json!({}), 403).await;
    for op in ["disable", "enable", "restart"] {
        let path = format!("/api/plugins/fntv/{op}");
        request(&app, "POST", &path, member, json!({}), 403).await;
    }
    assert_eq!(
        plugin(&app, &admin, "fntv").await["generation"],
        status["generation"]
    );
    change(&app, &admin, "fntv/restart").await;
    let restarted = plugin(&app, &admin, "fntv").await;
    assert_ne!(restarted["generation"], status["generation"]);
    assert_eq!(restarted["status"], "ready");
    assert_eq!(read(&app, member, me).await["data"]["is_admin"], 0);
    change(&app, &admin, "fntv/disable").await;
    request(&app, "GET", version, "", json!({}), 503).await;
    request(&app, "POST", login, "", credentials, 503).await;
    assert_eq!(
        read(&app, member, "/api/me").await["user"]["username"],
        "member"
    );
    app.plugins.shutdown().await;
    app.db.close().await;
    drop(app);

    let app = App::new(dir.path().into(), true, String::new()).await?;
    let disabled = plugin(&app, &admin, "fntv").await;
    assert_eq!(disabled["enabled"], false);
    assert_eq!(disabled["status"], "stopped");
    request(&app, "GET", version, "", json!({}), 503).await;
    change(&app, &admin, "fntv/enable").await;
    assert_eq!(read(&app, member, me).await["data"]["username"], "member");
    request(
        &app,
        "POST",
        "/v/api/v1/user/logout",
        member,
        json!({}),
        200,
    )
    .await;
    request(&app, "GET", me, member, json!({}), 401).await;
    app.plugins.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn issued_menu_requires_its_service_and_accepts_legacy_choices() -> anyhow::Result<()> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let base = format!("http://{}", listener.local_addr()?);
    let config = json!({"api_site":{"demo":{"name":"演示源","api":format!("{base}/api")}}});
    let mock = Router::new().route("/api", get(move || async move {
        Json(json!({"pagecount":1,"list":[{
            "vod_id":"7", "vod_name":"Star", "vod_year":"2026", "type_name":"电影",
            "vod_play_from":"甲$$$乙", "vod_play_url":format!("正片${base}/a.mp4$$$正片${base}/b.mp4")
        }]}))
    }));
    let upstream = tokio::spawn(async move { axum::serve(listener, mock).await });
    let dir = tempfile::tempdir()?;
    let (app, admin) = initialized(&dir).await?;
    request(
        &app,
        "POST",
        "/api/subscriptions",
        &admin,
        json!({"name":"演示订阅","plugin_id":"lunatv","content":config.to_string()}),
        200,
    )
    .await;
    let search = read(&app, &admin, "/api/search?q=Star").await;
    let film_path = format!("/api/films/{}", search["items"][0]["id"].as_str().unwrap());
    let film = read(&app, &admin, &film_path).await;
    let episode = &film["episodes"][0]["id"];
    let probe = json!({"kind":"mp4", "duration":120.0, "size":8, "streams":[], "warning":""});
    sqlx::query("UPDATE episodes SET probe=?,probed_at=?")
        .bind(probe.to_string())
        .bind(now())
        .execute(&app.db)
        .await?;
    let stream = request(
        &app,
        "POST",
        "/v/api/v1/stream",
        &admin,
        json!({"media_guid":episode}),
        200,
    )
    .await;
    let choices = stream["data"]["direct_link_qualities"].as_array().unwrap();
    assert_eq!(choices.len(), 2);
    let link = choices[0]["url"].as_str().unwrap();
    let url = url::Url::parse(link)?;
    assert!(url.path().starts_with("/v/native-menu/"));
    let (owner, raw): (String, String) =
        sqlx::query_as("SELECT plugin_id, choices FROM fntv_playback_menus")
            .fetch_one(&app.db)
            .await?;
    assert_eq!(owner, "fntv");
    let mut legacy: Vec<Value> = serde_json::from_str(&raw)?;
    for (index, choice) in legacy.iter_mut().enumerate() {
        choice.as_object_mut().unwrap().remove("source");
        choice.as_object_mut().unwrap().remove("direct_first");
        choice["resolution"] = json!(format!("旧线路{index}"));
    }
    sqlx::query("UPDATE fntv_playback_menus SET choices=?")
        .bind(serde_json::to_string(&legacy)?)
        .execute(&app.db)
        .await?;
    change(&app, &admin, "fntv/disable").await;
    request(&app, "GET", url.path(), "", json!({}), 503).await;
    change(&app, &admin, "fntv/enable").await;
    let resumed = request(
        &app,
        "POST",
        "/v/api/v1/stream",
        &admin,
        json!({"media_guid":episode,"bitrate":legacy[0]["bitrate"]}),
        200,
    )
    .await;
    assert_eq!(
        resumed["data"]["direct_link_qualities"][0]["resolution"],
        "旧线路0"
    );
    let response = router(app.clone(), "/nonexistent")
        .oneshot(Request::builder().uri(url.path()).body(Body::empty())?)
        .await?;
    assert_eq!(response.status(), 307);
    sqlx::query("UPDATE fntv_playback_menus SET plugin_id='lunatv'")
        .execute(&app.db)
        .await?;
    request(&app, "GET", url.path(), "", json!({}), 503).await;
    request(
        &app,
        "POST",
        "/v/api/v1/play/quit",
        &admin,
        json!({"play_link":link}),
        403,
    )
    .await;
    app.plugins.shutdown().await;
    upstream.abort();
    Ok(())
}

#[tokio::test]
async fn native_menu_resolves_dynamic_hls_and_keeps_other_lines_when_one_fails()
-> anyhow::Result<()> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let base = format!("http://{}", listener.local_addr()?);
    let api = format!("{base}/api");
    let hls = format!("{base}/main.m3u8");
    let item = json!({
        "vod_id":"7", "vod_name":"Star", "vod_year":"2026", "type_name":"电影",
        "vod_play_from":"页面$$$主线$$$备用",
        "vod_play_url":format!("正片${base}/page$$$正片${hls}$$$正片${base}/b.mp4")
    });
    let mut work = tv_plugin_lunatv::parse_work(&api, "", &item).unwrap();
    // 模拟只提供单集标识的插件，第三条动态线路已在上游下架。
    let mut missing = work.lines[1].clone();
    missing.name = "失效".into();
    missing.key = "3".into();
    work.lines.push(missing);
    for line in &mut work.lines[1..] {
        line.episodes[0].playback_url = None;
    }
    let mock = Router::new()
        .route(
            "/api",
            get(move |request: Request<Body>| async move {
                let detail = request
                    .uri()
                    .query()
                    .is_some_and(|query| query.contains("ids=7"));
                Json(if detail {
                    json!({"list":[item]})
                } else {
                    json!({"list":[]})
                })
            }),
        )
        .route(
            "/page",
            get(|| async { axum::response::Html("<html></html>") }),
        )
        .route(
            "/main.m3u8",
            get(|| async {
                "#EXTM3U\n#EXT-X-TARGETDURATION:1\n#EXTINF:1,\nsegment.ts\n#EXT-X-ENDLIST\n"
            }),
        )
        .route(
            "/segment.ts",
            get(|| async { &include_bytes!("fixtures/hls-probe/image-prefixed.ts")[112..] }),
        )
        .route("/b.mp4", get(|| async { "01234567" }));
    let upstream = tokio::spawn(async move { axum::serve(listener, mock).await });
    let dir = tempfile::tempdir()?;
    let (app, admin) = initialized(&dir).await?;
    let config = json!({"api_site":{"demo":{"name":"演示源","api":api}}});
    catalog::import(
        &app,
        &json!({"name":"演示订阅","plugin_id":"lunatv","content":config.to_string()}),
    )
    .await?;
    let source = catalog::sources(&app).await?.remove(0);
    let film = catalog::ingest_work(&app, &source, &work, true).await?;
    let item = read(&app, &admin, &format!("/v/api/v1/item/{}", film.id)).await;
    let episode = &catalog::episodes(&app, &film.id).await?[1];
    assert_eq!(item["data"]["media_guid"], episode.id);
    assert!(episode.url.is_empty(), "展示目录时无需取链");
    tv_rust::playback::set_forbidden(&app, true).await?;
    let list = read(&app, &admin, &format!("/v/api/v1/stream/list/{}", film.id)).await;
    assert_eq!(
        list["data"]["qualities"].as_array().unwrap().len(),
        2,
        "{list}"
    );
    assert_eq!(catalog::episode(&app, &episode.id).await?.url, hls);
    let key = format!("native-direct-ready:v1:{}", hash(&hls));
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while app.cache_get(&key).await.unwrap().is_none() {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await?;
    assert_eq!(app.cache_get(&key).await?.unwrap()["ready"], true);
    let stream = request(
        &app,
        "POST",
        "/v/api/v1/stream",
        &admin,
        json!({"media_guid":episode.id}),
        200,
    )
    .await;
    let selected = &stream["data"]["direct_link_qualities"][0];
    assert_eq!(selected["resolution"], "演示源/主线");
    assert_eq!(selected["is_m3u8"], true);
    let url = url::Url::parse(selected["url"].as_str().unwrap())?;
    let response = router(app.clone(), "/nonexistent")
        .oneshot(Request::builder().uri(url.path()).body(Body::empty())?)
        .await?;
    assert_eq!(response.status(), 200);
    assert!(
        to_bytes(response.into_body(), 4096)
            .await?
            .starts_with(b"#EXTM3U")
    );
    app.plugins.shutdown().await;
    upstream.abort();
    Ok(())
}

#[tokio::test]
async fn source_switch_invalidates_cached_search_and_preserves_subscription_identity()
-> anyhow::Result<()> {
    let hits = Arc::new(AtomicUsize::new(0));
    let count = hits.clone();
    let mock = Router::new().route("/api", get(move || async move {
        let revision = count.fetch_add(1, Ordering::SeqCst) + 1;
        Json(json!({"pagecount":1,"list":[{"vod_id":"7","vod_name":"Star","vod_year":"2026","vod_remarks":revision.to_string()}]}))
    }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let api = format!("http://{}/api", listener.local_addr()?);
    let upstream = tokio::spawn(async move { axum::serve(listener, mock).await });
    let dir = tempfile::tempdir()?;
    let (app, admin) = initialized(&dir).await?;
    let config = json!({"api_site":{"demo":{"name":"演示源","api":api}}});
    let subscription = request(
        &app,
        "POST",
        "/api/subscriptions",
        &admin,
        json!({"name":"演示订阅","plugin_id":"lunatv","content":config.to_string()}),
        200,
    )
    .await;
    assert_eq!(plugin(&app, &admin, "lunatv").await["instances"], 1);
    let search = "/api/search?q=Star";
    let first = read(&app, &admin, search).await;
    assert_eq!(first["items"][0]["title"], "Star", "{first}");
    assert_eq!(read(&app, &admin, search).await["items"], first["items"]);
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    change(&app, &admin, "lunatv/disable").await;
    assert_eq!(
        read(&app, &admin, "/api/sources").await["sources"],
        json!([])
    );
    assert_eq!(read(&app, &admin, search).await["items"], json!([]));
    assert_eq!(
        read(&app, &admin, "/v/api/v1/search/list?q=Star").await["data"],
        json!([])
    );
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    let saved = read(&app, &admin, "/api/subscriptions").await;
    assert_eq!(saved["subscriptions"][0]["id"], subscription["id"]);
    assert_eq!(saved["sources"][0]["id"], first["items"][0]["source_id"]);
    assert_eq!(saved["sources"][0]["enabled"], true);
    assert_eq!(saved["sources"][0]["plugin_ready"], false);
    change(&app, &admin, "lunatv/enable").await;
    let second = read(&app, &admin, search).await;
    assert_eq!(hits.load(Ordering::SeqCst), 2);
    assert_eq!(second["items"][0]["id"], first["items"][0]["id"]);
    assert_eq!(second["items"][0]["remarks"], "2");
    change(&app, &admin, "lunatv/restart").await;
    let third = read(&app, &admin, search).await;
    assert_eq!(third["items"][0]["remarks"], "3");
    assert_eq!(
        third["items"][0]["source_id"],
        first["items"][0]["source_id"]
    );
    // 直接让子进程退出，宿主不会收到管理员重启或清空搜索缓存的操作。
    let previous = app.plugins.endpoint("lunatv").await.unwrap();
    previous
        .request(axum::http::Method::POST, "/v1/shutdown")
        .send()
        .await?
        .error_for_status()?;
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            if app
                .plugins
                .endpoint("lunatv")
                .await
                .is_some_and(|e| e.generation != previous.generation)
            {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
    })
    .await?;
    let recovered = read(&app, &admin, search).await;
    assert_eq!(recovered["items"][0]["remarks"], "4");
    assert_eq!(recovered["items"][0]["id"], first["items"][0]["id"]);
    app.plugins.shutdown().await;
    upstream.abort();
    Ok(())
}
