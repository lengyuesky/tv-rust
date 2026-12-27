use std::path::PathBuf;
use tv_rust::{auth, backup, catalog, core::App};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();
    let dir = PathBuf::from(std::env::var("TV_DATA_DIR").unwrap_or_else(|_| "data".into()));
    let args = std::env::args().collect::<Vec<_>>();
    let allow_private = std::env::var("TV_ALLOW_PRIVATE_UPSTREAM").is_ok_and(|v| v == "1");
    let public_url = std::env::var("TV_PUBLIC_URL").unwrap_or_default();
    let app = match args.get(1).map(String::as_str) {
        Some("backup" | "reset-password") => App::open(dir, allow_private, public_url).await?,
        _ => App::new(dir, allow_private, public_url).await?,
    };
    if args.get(1).is_some_and(|s| s == "reset-password") {
        let username = args.get(2).ok_or_else(|| {
            anyhow::anyhow!("用法：tv-rust reset-password 用户名；新密码从标准输入读取")
        })?;
        let mut input = String::new();
        std::io::stdin().read_line(&mut input)?;
        auth::reset_password(&app, username, input.trim_end_matches(['\r', '\n'])).await?;
        println!("密码已重置，该用户的旧登录和播放会话已撤销");
        return Ok(());
    }
    if args.get(1).is_some_and(|s| s == "backup") {
        let path = args.get(2).ok_or_else(|| {
            anyhow::anyhow!("用法：tv-rust backup 新备份文件.tar.gz 或 新备份文件.sqlite")
        })?;
        let bundled = path.ends_with(".tar.gz");
        let destination = std::path::absolute(path)?;
        let directory = destination
            .parent()
            .ok_or_else(|| anyhow::anyhow!("备份路径无效"))?;
        backup::create(&app, directory, bundled)
            .await?
            .persist_noclobber(destination)?;
        if !bundled && app.data_dir.join("plugin.key").try_exists()? {
            println!("数据库快照已创建，请单独保存 plugin.key 或导出 .tar.gz 归档");
        } else {
            println!("备份已创建");
        }
        return Ok(());
    }
    let address = std::env::var("TV_BIND").unwrap_or_else(|_| "0.0.0.0:3000".into());
    let web = std::env::var("TV_WEB_DIR").unwrap_or_else(|_| "web/dist".into());
    let listener = tokio::net::TcpListener::bind(&address).await?;
    tracing::info!(address=%listener.local_addr()?,"TV Rust 已启动，首次使用请在网页设置管理员并按需安装插件");
    let maintenance = tokio::spawn(catalog::maintenance(app.clone()));
    let result = axum::serve(listener, tv_rust::router(app.clone(), &web))
        .with_graceful_shutdown(shutdown_signal())
        .await;
    maintenance.abort();
    app.plugins.shutdown().await;
    result?;
    Ok(())
}

async fn shutdown_signal() {
    #[cfg(unix)]
    if let Ok(mut terminate) =
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
    {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {},
            _ = terminate.recv() => {},
        }
        return;
    }
    let _ = tokio::signal::ctrl_c().await;
}
