use std::fmt;

use anyhow::{Result, bail};
use reqwest::{Method, StatusCode};
use serde_json::Value;

use crate::Instance;

/// Error body returned by the Fluxer API (`{"code", "message"}`).
/// Returned inside `anyhow::Error`; downcast to inspect `code` (e.g. `INVALID_CODE`).
#[derive(Debug, Clone)]
pub struct ApiError {
    pub status: u16,
    pub code: String,
    pub message: String,
}

impl fmt::Display for ApiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.message.is_empty() {
            write!(f, "{} (HTTP {})", self.code, self.status)
        } else {
            write!(f, "{} ({})", self.message, self.code)
        }
    }
}

impl std::error::Error for ApiError {}

impl ApiError {
    pub(crate) fn from_body(status: StatusCode, body: &Value) -> Self {
        let s = |k: &str| body.get(k).and_then(Value::as_str).unwrap_or_default().to_owned();
        let mut code = s("code");
        if code.is_empty() {
            code = "HTTP_ERROR".into();
        }
        ApiError { status: status.as_u16(), code, message: s("message") }
    }
}

/// Sends a JSON request to `{api}/v1{path}` and returns status + parsed body (`Null` if empty).
pub(crate) async fn request(
    inst: &Instance,
    method: Method,
    path: &str,
    body: &Value,
    captcha: Option<&str>,
) -> Result<(StatusCode, Value)> {
    send(inst, None, method, path, body, captcha).await
}

async fn send(
    inst: &Instance,
    token: Option<&str>,
    method: Method,
    path: &str,
    body: &Value,
    captcha: Option<&str>,
) -> Result<(StatusCode, Value)> {
    let url = format!("{}/v1{}", inst.api.as_str().trim_end_matches('/'), path);
    let mut req = inst.http.request(method, url).json(body);
    if let Some(t) = token {
        req = req.header("Authorization", t);
    }
    if let Some(c) = captcha {
        req = req.header("X-Captcha-Token", c);
    }
    let resp = req.send().await?;
    let status = resp.status();
    let bytes = resp.bytes().await?;
    let body = if bytes.is_empty() { Value::Null } else { serde_json::from_slice(&bytes).unwrap_or(Value::Null) };
    Ok((status, body))
}

/// Like [`request`], but turns non-2xx into an [`ApiError`].
pub(crate) async fn request_ok(inst: &Instance, method: Method, path: &str, body: &Value) -> Result<Value> {
    let (status, body) = request(inst, method, path, body, None).await?;
    if !status.is_success() {
        return Err(ApiError::from_body(status, &body).into());
    }
    Ok(body)
}

/// Signed-in request (`Authorization: token`); non-2xx becomes an [`ApiError`]. Solves the
/// ALTCHA proof-of-work when the server asks for it.
pub(crate) async fn request_auth(inst: &Instance, token: &str, method: Method, path: &str, body: &Value) -> Result<Value> {
    let mut captcha: Option<String> = None;
    for _ in 0..3 {
        let (status, resp) = send(inst, Some(token), method.clone(), path, body, captcha.as_deref()).await?;
        if status.is_success() {
            return Ok(resp);
        }
        let code = resp.get("code").and_then(Value::as_str).unwrap_or_default();
        if !matches!(code, "CAPTCHA_REQUIRED" | "INVALID_CAPTCHA") || resp.get("altcha_challenge").is_none() {
            return Err(ApiError::from_body(status, &resp).into());
        }
        let challenge = resp["altcha_challenge"].clone();
        captcha = Some(tokio::task::spawn_blocking(move || crate::altcha::solve(&challenge)).await??);
    }
    bail!("captcha was rejected repeatedly")
}
