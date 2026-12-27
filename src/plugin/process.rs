use std::{
    fs,
    os::unix::fs::{FileTypeExt, PermissionsExt},
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use axum::http::{
    Method, StatusCode,
    header::{AUTHORIZATION, HeaderValue},
};
use reqwest::{Client, RequestBuilder, redirect::Policy};
use serde::de::DeserializeOwned;
use subtle::ConstantTimeEq;
use tokio::{
    process::{Child, Command},
    time::{Instant, sleep, timeout},
};
use tv_plugin_proto::{
    ConfigureRequest, HandshakeResponse, PluginHealth, PluginKind, PluginStatus,
};

use super::discovery::Package;
use crate::{core::random, net};

const HEALTH_TIMEOUT: Duration = Duration::from_secs(3);
const CONTROL_LIMIT: usize = 64 * 1024;

/// 一个端点只对应一次启动，重启后旧的连接池、令牌和路径均不再使用。
#[derive(Clone)]
pub struct Endpoint {
    pub id: String,
    pub kind: PluginKind,
    pub generation: u64,
    authorization: HeaderValue,
    client: Client,
}

impl Endpoint {
    pub fn request(&self, method: Method, path: &str) -> RequestBuilder {
        self.client
            .request(method, format!("http://plugin.invalid{path}"))
            .header(AUTHORIZATION, self.authorization.clone())
    }

    pub(super) fn matches(&self, token: &str) -> bool {
        let raw = &self.authorization.as_bytes()[b"Bearer ".len()..];
        raw.ct_eq(token.as_bytes()).into()
    }

    async fn configure(&self, configuration: &ConfigureRequest) -> Result<()> {
        self.request(Method::POST, "/v1/configure")
            .json(configuration)
            .timeout(HEALTH_TIMEOUT)
            .send()
            .await
            .context("插件配置请求失败")?
            .error_for_status()
            .context("插件拒绝配置")?;
        Ok(())
    }

    pub(super) async fn healthy(&self) -> Result<()> {
        let response = self
            .request(Method::GET, "/v1/health")
            .timeout(HEALTH_TIMEOUT)
            .send()
            .await
            .context("插件健康检查失败")?;
        if response.status() == StatusCode::NO_CONTENT {
            return Ok(());
        }
        let health: PluginHealth = parse(response).await?;
        ensure!(health.status == PluginStatus::Ready, "插件尚未就绪");
        Ok(())
    }
}

async fn parse<T: DeserializeOwned>(response: reqwest::Response) -> Result<T> {
    ensure!(
        response.status().is_success(),
        "插件控制接口返回 HTTP {}",
        response.status().as_u16()
    );
    let bytes = net::bytes(response, CONTROL_LIMIT, false).await?;
    serde_json::from_slice(&bytes).context("插件控制响应无效")
}

pub(super) struct Process {
    pub endpoint: Endpoint,
    pub started: Instant,
    socket: PathBuf,
    child: Child,
}

impl Process {
    pub async fn start(
        package: &Package,
        host: &Path,
        generation: u64,
        configuration: &ConfigureRequest,
    ) -> Result<Self> {
        let manifest = &package.manifest;
        let socket = host.with_file_name(format!("p{generation}.sock"));
        let token = random();
        let mut authorization = HeaderValue::from_str(&format!("Bearer {token}"))?;
        authorization.set_sensitive(true);
        let client = Client::builder()
            .unix_socket(socket.clone())
            .no_proxy()
            .redirect(Policy::none())
            .connect_timeout(HEALTH_TIMEOUT)
            .timeout(Duration::from_secs(65))
            .build()?;
        let child = Command::new(package.executable()?)
            .current_dir(&package.directory)
            .env_clear()
            .env("TV_PLUGIN_ID", &manifest.id)
            .env("TV_PLUGIN_PROTOCOL", manifest.protocol.to_string())
            .env("TV_PLUGIN_SOCKET", &socket)
            .env("TV_HOST_SOCKET", host)
            .env("TV_PLUGIN_TOKEN", token)
            .env("TV_LOG_LEVEL", "info")
            .stdin(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .context("插件进程启动失败")?;
        let endpoint = Endpoint {
            id: manifest.id.clone(),
            kind: manifest.kind,
            generation,
            authorization,
            client,
        };
        let mut process = Self {
            endpoint,
            started: Instant::now(),
            socket,
            child,
        };
        timeout(Duration::from_secs(10), process.handshake())
            .await
            .context("插件握手超时")??
            .validate_against(manifest)?;
        process.endpoint.configure(configuration).await?;
        process.endpoint.healthy().await?;
        Ok(process)
    }

    async fn handshake(&mut self) -> Result<HandshakeResponse> {
        loop {
            ensure!(!self.exited(), "插件在握手前已退出");
            if self.socket.try_exists()? {
                let metadata = fs::symlink_metadata(&self.socket)?;
                ensure!(
                    metadata.file_type().is_socket(),
                    "插件监听路径不是 Unix 套接字"
                );
                fs::set_permissions(&self.socket, fs::Permissions::from_mode(0o600))?;
                match self
                    .endpoint
                    .request(Method::GET, "/v1/handshake")
                    .send()
                    .await
                {
                    Ok(response) => return parse(response).await,
                    Err(e) if !e.is_connect() => return Err(e).context("插件握手请求失败"),
                    Err(_) => {}
                }
            }
            sleep(Duration::from_millis(25)).await;
        }
    }

    pub fn exited(&mut self) -> bool {
        !matches!(self.child.try_wait(), Ok(None))
    }

    pub async fn stop(mut self) {
        let graceful = async {
            if !self.exited() {
                let _ = self
                    .endpoint
                    .request(Method::POST, "/v1/shutdown")
                    .send()
                    .await;
                let _ = self.child.wait().await;
            }
        };
        if timeout(Duration::from_secs(3), graceful).await.is_err() {
            drop(self.child.stdin.take());
            if timeout(Duration::from_secs(2), self.child.wait())
                .await
                .is_err()
            {
                let _ = self.child.kill().await;
            }
        }
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.socket);
    }
}
