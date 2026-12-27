use std::{path::Path, time::Duration};

use anyhow::{Result, ensure};
use reqwest::{
    Client, StatusCode,
    header::{AUTHORIZATION, HeaderValue},
    redirect::Policy,
};
use serde::de::DeserializeOwned;
use serde_json::Value;

/// 通过独立的 Unix 连接池访问宿主，令牌不进入插件的外部 HTTP 请求。
#[derive(Clone)]
pub struct HostClient {
    client: Client,
    authorization: HeaderValue,
}

impl HostClient {
    pub fn from_env() -> Result<Self> {
        Self::new(
            super::required("TV_HOST_SOCKET")?,
            &super::required("TV_PLUGIN_TOKEN")?,
        )
    }

    pub fn new(socket: impl AsRef<Path>, token: &str) -> Result<Self> {
        ensure!(!token.is_empty(), "缺少插件访问令牌");
        let client = Client::builder()
            .unix_socket(socket.as_ref().to_owned())
            .no_proxy()
            .redirect(Policy::none())
            .connect_timeout(Duration::from_secs(3))
            .timeout(Duration::from_secs(60))
            .build()?;
        let mut authorization = HeaderValue::from_str(&format!("Bearer {token}"))?;
        authorization.set_sensitive(true);
        Ok(Self {
            client,
            authorization,
        })
    }

    pub async fn call<T: DeserializeOwned>(&self, operation: &str, payload: &Value) -> Result<T> {
        let valid = operation.split('/').all(|segment| {
            !segment.is_empty()
                && segment
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        });
        ensure!(valid, "宿主 API 路径无效");
        let response = self
            .client
            .post(format!("http://tv-host.invalid/v1/host/{operation}"))
            .header(AUTHORIZATION, self.authorization.clone())
            .json(payload)
            .send()
            .await?;
        let status = response.status();
        ensure!(
            status.is_success(),
            "宿主 API 返回 HTTP {}",
            status.as_u16()
        );
        if status == StatusCode::NO_CONTENT {
            return Ok(serde_json::from_value(serde_json::json!({}))?);
        }
        Ok(response.json().await?)
    }

    pub async fn call_value(&self, operation: &str, payload: &Value) -> Result<Value> {
        self.call(operation, payload).await
    }
}
