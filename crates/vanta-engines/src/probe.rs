use crate::wire::{WsClient, http_get, transport};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::future::Future;
use std::net::SocketAddr;
use std::time::Duration;
use tokio::time::Instant;
use vanta_proto::{ErrorCode, VantaError};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProbeConfig {
    pub timeout: Duration,

    pub attempt_timeout: Duration,

    pub initial_backoff: Duration,
    pub max_backoff: Duration,
}

impl Default for ProbeConfig {
    fn default() -> Self {
        Self {
            timeout: Duration::from_secs(20),
            attempt_timeout: Duration::from_secs(2),
            initial_backoff: Duration::from_millis(10),
            max_backoff: Duration::from_millis(250),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CdpVersion {
    #[serde(rename = "Browser")]
    pub browser: String,
    #[serde(rename = "Protocol-Version", default)]
    pub protocol_version: Option<String>,
    #[serde(rename = "User-Agent", default)]
    pub user_agent: Option<String>,
    #[serde(rename = "webSocketDebuggerUrl")]
    pub web_socket_debugger_url: String,
}

pub async fn fetch_cdp_version(addr: SocketAddr) -> Result<CdpVersion, VantaError> {
    let body = http_get(addr, "/json/version").await?;
    let version: CdpVersion = serde_json::from_slice(&body)
        .map_err(|error| transport(format!("/json/version is not a CDP answer: {error}")))?;
    if version.browser.is_empty() {
        return Err(transport("/json/version has an empty Browser field"));
    }
    let url = &version.web_socket_debugger_url;
    if !url.starts_with("ws://") && !url.starts_with("wss://") {
        return Err(transport(
            "/json/version has no usable webSocketDebuggerUrl",
        ));
    }
    Ok(version)
}

pub async fn fetch_bidi_status(addr: SocketAddr) -> Result<String, VantaError> {
    let mut client = WsClient::connect(addr, "/session").await?;
    let status = client.call("session.status", &json!({})).await?;
    if status["ready"] == json!(true) {
        Ok(format!("ws://{addr}/session"))
    } else {
        Err(VantaError::with_detail(
            ErrorCode::NotReady,
            "WebDriver BiDi endpoint is not accepting sessions",
            status.to_string(),
        ))
    }
}

pub async fn wait_for_cdp(
    addr: SocketAddr,
    config: &ProbeConfig,
) -> Result<CdpVersion, VantaError> {
    retry(config, "CDP", || fetch_cdp_version(addr)).await
}

pub async fn wait_for_bidi(addr: SocketAddr, config: &ProbeConfig) -> Result<String, VantaError> {
    retry(config, "WebDriver BiDi", || fetch_bidi_status(addr)).await
}

pub(crate) async fn retry<T, F, Fut>(
    config: &ProbeConfig,
    what: &str,
    mut attempt: F,
) -> Result<T, VantaError>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<T, VantaError>>,
{
    let deadline = Instant::now() + config.timeout;
    let mut backoff = config.initial_backoff;
    let mut attempts = 0u32;
    let mut last_error = String::from("no attempt completed");
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(VantaError::with_detail(
                ErrorCode::Timeout,
                format!(
                    "{what} endpoint not ready after {:?} ({attempts} attempts)",
                    config.timeout
                ),
                last_error,
            ));
        }
        attempts = attempts.saturating_add(1);
        match tokio::time::timeout(remaining.min(config.attempt_timeout), attempt()).await {
            Ok(Ok(value)) => return Ok(value),
            Ok(Err(error)) => last_error = error.to_string(),
            Err(_) => last_error = "attempt timed out".into(),
        }
        tokio::time::sleep_until(deadline.min(Instant::now() + backoff)).await;

        backoff = (backoff * 2).clamp(
            Duration::from_millis(1),
            config.max_backoff.max(Duration::from_millis(1)),
        );
    }
}
