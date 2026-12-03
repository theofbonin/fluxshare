//! Minimal Fluxer API client: instance discovery, login, token storage and the gateway.
//! See ARCHITECTURE.md and docs/protocol-auth-gateway.md.

mod altcha;
mod auth;
mod discovery;
mod gateway;
mod http;
mod rest;
mod token;

pub use auth::{
    BrowserLogin, LoginOutcome, browser_login_cancel, browser_login_poll, browser_login_start,
    ip_authorization_poll, mfa_totp, password_login,
};
pub use discovery::{Instance, discover};
pub use gateway::{
    Event, Gateway, GatewayHandle, Guild, OwnVoice, Snapshot, User, VoiceChannel, VoiceMember,
    VoiceServer,
};
pub use http::ApiError;
pub use rest::{accept_invite, create_guild, invite_code, save_guild_folders};
pub use token::{clear_token, load_token, save_token};

/// Shown in the account's session list as "Fluxer Lite" (spec §2.1).
pub(crate) const USER_AGENT: &str = "Fluxer Client/0.1 (fluxshare)";

/// Unauthenticated checks against the live service: `cargo test -p fluxer-api -- --ignored`.
#[cfg(test)]
mod live_tests {
    use futures_util::StreamExt;
    use reqwest::Method;
    use serde_json::{Value, json};

    #[tokio::test]
    #[ignore]
    async fn live_unauthenticated() {
        let inst = crate::discover("https://fluxer.com").await.unwrap();
        println!("{inst:?}");

        // ALTCHA: an empty login body gets the captcha challenge before any credential check.
        let (status, body) = crate::http::request(&inst, Method::POST, "/auth/login", &json!({}), None).await.unwrap();
        println!("{status} {}", body["code"]);
        assert_eq!(body["code"], "CAPTCHA_REQUIRED");
        let t = std::time::Instant::now();
        let token = crate::altcha::solve(&body["altcha_challenge"]).unwrap();
        println!("solved in {:?}, token {} chars", t.elapsed(), token.len());

        let login = crate::browser_login_start(&inst).await.unwrap();
        println!("handoff code {} url {}", login.code, login.url_to_open);
        assert_eq!(crate::browser_login_poll(&inst, &login).await.unwrap(), None);
        crate::browser_login_cancel(&inst, &login).await.unwrap();

        let mut url = inst.gateway.clone();
        url.query_pairs_mut().append_pair("v", "1").append_pair("encoding", "json");
        let (mut ws, _) = tokio_tungstenite::connect_async(url.as_str()).await.unwrap();
        let hello = ws.next().await.unwrap().unwrap();
        let hello: Value = serde_json::from_str(hello.to_text().unwrap()).unwrap();
        println!("{hello}");
        assert_eq!(hello["op"], 10);
    }
}
