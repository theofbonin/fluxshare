//! Login flows (spec §2): browser handoff, password + ALTCHA, TOTP/backup-code MFA, IP authorization.

use anyhow::{Context, Result, bail};
use reqwest::Method;
use serde_json::{Value, json};

use crate::http::{ApiError, request, request_ok};
use crate::{Instance, altcha};

/// A pending browser handoff (spec §2.5). Show `code` to the user and open `url_to_open`.
#[derive(Clone, Debug)]
pub struct BrowserLogin {
    pub code: String,
    pub url_to_open: String,
    pub expires_at: String,
    poll_secret: String,
}

/// Starts a browser handoff login. Poll with [`browser_login_poll`] every 2 s.
pub async fn browser_login_start(inst: &Instance) -> Result<BrowserLogin> {
    let body = request_ok(inst, Method::POST, "/auth/handoff/initiate", &json!({})).await?;
    let s = |k: &str| body.get(k).and_then(Value::as_str).map(str::to_owned);
    let mut url = inst.webapp.join("/login")?;
    url.set_query(Some("handoff=1"));
    Ok(BrowserLogin {
        code: s("code").context("handoff response has no code")?,
        poll_secret: s("poll_secret").context("handoff response has no poll_secret")?,
        expires_at: s("expires_at").unwrap_or_default(),
        url_to_open: url.into(),
    })
}

/// `Ok(None)` while pending, `Ok(Some(token))` once approved (returned only once),
/// `Err` when denied or expired.
pub async fn browser_login_poll(inst: &Instance, login: &BrowserLogin) -> Result<Option<String>> {
    let path = format!("/auth/handoff/{}/status", login.code);
    let body = request_ok(inst, Method::POST, &path, &json!({"poll_secret": login.poll_secret})).await?;
    match body.get("status").and_then(Value::as_str) {
        Some("pending") => Ok(None),
        Some("completed") => Ok(Some(token_of(&body)?)),
        Some("denied") => bail!("browser login was denied"),
        Some("expired") => bail!("browser login code expired"),
        other => bail!("unexpected handoff status {other:?}"),
    }
}

/// Cancels a pending browser handoff.
pub async fn browser_login_cancel(inst: &Instance, login: &BrowserLogin) -> Result<()> {
    let path = format!("/auth/handoff/{}", login.code);
    request_ok(inst, Method::DELETE, &path, &json!({"poll_secret": login.poll_secret})).await?;
    Ok(())
}

#[derive(Clone, Debug, PartialEq)]
pub enum LoginOutcome {
    Token(String),
    /// Call [`mfa_totp`] with `ticket` (valid 5 min). `backup`: backup codes accepted too.
    MfaRequired { ticket: String, totp: bool, backup: bool },
    /// New IP on an account without MFA: the server emailed a link. Poll [`ip_authorization_poll`].
    IpAuthorizationRequired { ticket: String, email: Option<String> },
}

/// Password login. Solves the ALTCHA proof-of-work itself. `login` is an email or username.
pub async fn password_login(inst: &Instance, login: &str, password: &str) -> Result<LoginOutcome> {
    let body = json!({"login": login, "password": password});
    let mut captcha: Option<String> = None;
    for _ in 0..3 {
        let (status, resp) = request(inst, Method::POST, "/auth/login", &body, captcha.as_deref()).await?;
        if status.is_success() {
            return parse_login_success(&resp);
        }
        let code = resp.get("code").and_then(Value::as_str).unwrap_or_default();
        match code {
            "CAPTCHA_REQUIRED" | "INVALID_CAPTCHA" if resp.get("altcha_challenge").is_some() => {
                let challenge = resp["altcha_challenge"].clone();
                captcha = Some(tokio::task::spawn_blocking(move || altcha::solve(&challenge)).await??);
            }
            "IP_AUTHORIZATION_REQUIRED" => {
                return Ok(LoginOutcome::IpAuthorizationRequired {
                    ticket: resp.get("ticket").and_then(Value::as_str).context("no ticket")?.to_owned(),
                    email: resp.get("email").and_then(Value::as_str).map(str::to_owned),
                });
            }
            _ => return Err(ApiError::from_body(status, &resp).into()),
        }
    }
    bail!("captcha was rejected repeatedly")
}

fn parse_login_success(resp: &Value) -> Result<LoginOutcome> {
    if resp.get("token").is_some() {
        return Ok(LoginOutcome::Token(token_of(resp)?));
    }
    if resp.get("mfa").and_then(Value::as_bool) == Some(true) {
        let flag = |k: &str| resp.get(k).and_then(Value::as_bool).unwrap_or(false);
        let (totp, backup) = (flag("totp"), flag("backup_codes"));
        if !totp && !backup {
            bail!("this account only allows passkey verification; use browser login");
        }
        return Ok(LoginOutcome::MfaRequired {
            ticket: resp.get("ticket").and_then(Value::as_str).context("no MFA ticket")?.to_owned(),
            totp,
            backup,
        });
    }
    bail!("unexpected login response")
}

/// Completes MFA with a TOTP or backup code. On a wrong code the `ApiError` code is `INVALID_CODE`.
pub async fn mfa_totp(inst: &Instance, ticket: &str, code: &str) -> Result<String> {
    let code: String = code.chars().filter(|c| !c.is_whitespace()).collect();
    let body = request_ok(inst, Method::POST, "/auth/login/mfa/totp", &json!({"code": code, "ticket": ticket})).await?;
    token_of(&body)
}

/// `Ok(None)` until the emailed IP authorization link was clicked, then `Ok(Some(token))`.
pub async fn ip_authorization_poll(inst: &Instance, ticket: &str) -> Result<Option<String>> {
    let url = format!("{}/v1/auth/ip-authorization/poll", inst.api.as_str().trim_end_matches('/'));
    let resp = inst.http.get(url).query(&[("ticket", ticket)]).send().await?;
    let status = resp.status();
    let body: Value = resp.json().await.unwrap_or(Value::Null);
    if !status.is_success() {
        return Err(ApiError::from_body(status, &body).into());
    }
    if body.get("completed").and_then(Value::as_bool) == Some(true) {
        return Ok(Some(token_of(&body)?));
    }
    Ok(None)
}

fn token_of(body: &Value) -> Result<String> {
    Ok(body.get("token").and_then(Value::as_str).context("response has no token")?.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn login_token_response() {
        let r = json!({"token": "flx_abc", "user_id": "1", "user": {"id": "1", "username": "me"}});
        assert_eq!(parse_login_success(&r).unwrap(), LoginOutcome::Token("flx_abc".into()));
    }

    #[test]
    fn login_mfa_response() {
        let r = json!({"mfa": true, "ticket": "mfa_t", "allowed_methods": ["totp", "webauthn", "backup_codes"],
                       "totp": true, "webauthn": false, "backup_codes": true});
        assert_eq!(
            parse_login_success(&r).unwrap(),
            LoginOutcome::MfaRequired { ticket: "mfa_t".into(), totp: true, backup: true }
        );
    }

    #[test]
    fn login_webauthn_only_is_error() {
        let r = json!({"mfa": true, "ticket": "t", "totp": false, "webauthn": true, "backup_codes": false});
        assert!(parse_login_success(&r).is_err());
    }
}
