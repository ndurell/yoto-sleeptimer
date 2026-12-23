//! REST: list the account's players.
use std::fmt;
use std::time::Duration;

use super::auth::AccessToken;
use super::endpoints::Endpoints;
use super::models::{Device, DevicesResponse};

#[derive(Debug)]
pub enum ApiError {
    /// 401/403: the access token is no good; refresh and try again.
    Unauthorized(u16),
    Http(u16),
    Network(String),
    Malformed(String),
}

impl fmt::Display for ApiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ApiError::Unauthorized(c) => {
                write!(f, "device list refused the access token (HTTP {c})")
            }
            ApiError::Http(c) => write!(f, "device list failed with HTTP {c}"),
            ApiError::Network(e) => write!(f, "device list request failed: {e}"),
            ApiError::Malformed(e) => write!(f, "device list reply was not understood: {e}"),
        }
    }
}

impl std::error::Error for ApiError {}

/// The HTTP client for every request to Yoto.
pub fn http_client() -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .user_agent(concat!("yoto-sleeptimer/", env!("CARGO_PKG_VERSION")))
        .build()
        .expect("HTTP client")
}

pub async fn list_devices(
    http: &reqwest::Client,
    ep: &Endpoints,
    token: &AccessToken,
) -> Result<Vec<Device>, ApiError> {
    let resp = http
        .get(ep.devices_url())
        .bearer_auth(&token.value)
        .send()
        .await
        .map_err(|e| ApiError::Network(e.without_url().to_string()))?;
    let status = resp.status();
    if status.as_u16() == 401 || status.as_u16() == 403 {
        return Err(ApiError::Unauthorized(status.as_u16()));
    }
    if !status.is_success() {
        return Err(ApiError::Http(status.as_u16()));
    }
    let body = resp
        .bytes()
        .await
        .map_err(|e| ApiError::Network(e.without_url().to_string()))?;
    let parsed: DevicesResponse =
        serde_json::from_slice(&body).map_err(|e| ApiError::Malformed(e.to_string()))?;
    Ok(parsed.devices)
}
