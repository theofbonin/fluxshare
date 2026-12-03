//! Signed-in REST calls: create and join servers, save the server-list order.

use anyhow::{Context, Result};
use reqwest::Method;
use serde_json::{Value, json};

use crate::Instance;
use crate::http::request_auth;

/// Creates a server named `name`; returns its id.
pub async fn create_guild(inst: &Instance, token: &str, name: &str) -> Result<String> {
    let body = request_auth(inst, token, Method::POST, "/guilds", &json!({"name": name})).await?;
    Ok(body.get("id").and_then(Value::as_str).context("response has no guild id")?.to_owned())
}

/// Accepts an invite (a code or link, see [`invite_code`]); returns the server's id.
pub async fn accept_invite(inst: &Instance, token: &str, code: &str) -> Result<String> {
    let body = request_auth(inst, token, Method::POST, &format!("/invites/{code}"), &json!({})).await?;
    let id = body.pointer("/guild/id").and_then(Value::as_str);
    Ok(id.context("this invite is not for a server")?.to_owned())
}

/// Saves the server-list order (`guild_folders` from [`crate::GatewayHandle::move_guild`]).
pub async fn save_guild_folders(inst: &Instance, token: &str, folders: &Value) -> Result<()> {
    request_auth(inst, token, Method::PATCH, "/users/@me/settings", &json!({"guild_folders": folders})).await?;
    Ok(())
}

/// The invite code in a pasted code or link (`https://fluxer.gg/abc`, `fluxer.gg/invite/abc`).
pub fn invite_code(input: &str) -> Option<String> {
    let s = input.trim();
    let s = s.split(['?', '#']).next().unwrap_or_default().trim_end_matches('/');
    let code = s.rsplit('/').next().unwrap_or_default();
    (!code.is_empty() && code.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'))
        .then(|| code.to_owned())
}

#[cfg(test)]
mod tests {
    use super::invite_code;

    #[test]
    fn invite_codes() {
        assert_eq!(invite_code(" abc123 ").as_deref(), Some("abc123"));
        assert_eq!(invite_code("https://fluxer.gg/abc123").as_deref(), Some("abc123"));
        assert_eq!(invite_code("fluxer.gg/invite/abc123/?x=1").as_deref(), Some("abc123"));
        assert_eq!(invite_code("https://web.fluxer.app/invite/Ab-9#top").as_deref(), Some("Ab-9"));
        assert_eq!(invite_code(""), None);
        assert_eq!(invite_code("not an invite"), None);
    }
}
