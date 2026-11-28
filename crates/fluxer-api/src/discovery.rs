use anyhow::{Context, Result, bail};
use reqwest::Url;
use serde::Deserialize;

/// A Fluxer instance, from `/.well-known/fluxer` (spec §1).
#[derive(Clone, Debug)]
pub struct Instance {
    /// REST base (`endpoints.api_public`); requests go to `{api}/v1/...`.
    pub api: Url,
    /// Gateway URL as published (without `v`/`encoding` params).
    pub gateway: Url,
    /// Web app origin, used for the browser login page.
    pub webapp: Url,
    /// `captcha.provider == "altcha"`.
    pub captcha: bool,
    /// `features.voice_enabled`.
    pub voice_enabled: bool,
    pub(crate) http: reqwest::Client,
}

#[derive(Deserialize)]
struct WellKnown {
    endpoints: Endpoints,
    captcha: Option<Captcha>,
    features: Option<Features>,
}

#[derive(Deserialize)]
struct Endpoints {
    api: Option<String>,
    api_public: Option<String>,
    gateway: String,
    webapp: String,
}

#[derive(Deserialize)]
struct Captcha {
    provider: Option<String>,
}

#[derive(Deserialize)]
struct Features {
    #[serde(default)]
    voice_enabled: bool,
}

/// Discovers the instance at `base` (e.g. `"https://fluxer.com"` or `"fluxer.com"`).
pub async fn discover(base: &str) -> Result<Instance> {
    let base = base.trim().trim_end_matches('/');
    let base = if base.contains("://") { base.to_owned() } else { format!("https://{base}") };
    let base = Url::parse(&base).context("invalid instance URL")?;
    let origin = base.origin().ascii_serialization();
    let path = base.path().trim_end_matches('/');

    let mut candidates = vec![format!("{origin}/.well-known/fluxer")];
    if !path.is_empty() {
        candidates.push(format!("{origin}{path}/.well-known/fluxer"));
    }
    candidates.push(format!("{origin}/api/.well-known/fluxer"));

    let http = reqwest::Client::builder()
        .user_agent(crate::USER_AGENT)
        .timeout(std::time::Duration::from_secs(20))
        .build()?;

    let mut last_err = None;
    for url in candidates {
        match fetch(&http, &url).await {
            Ok(wk) => return from_well_known(wk, http),
            Err(e) => {
                tracing::debug!("discovery via {url} failed: {e:#}");
                last_err = Some(e);
            }
        }
    }
    Err(last_err.unwrap()).context("instance discovery failed")
}

async fn fetch(http: &reqwest::Client, url: &str) -> Result<WellKnown> {
    let resp = http.get(url).send().await?;
    if !resp.status().is_success() {
        bail!("HTTP {}", resp.status());
    }
    Ok(resp.json().await?)
}

fn from_well_known(wk: WellKnown, http: reqwest::Client) -> Result<Instance> {
    let e = wk.endpoints;
    let api = e.api_public.or(e.api).context("discovery has no API endpoint")?;
    Ok(Instance {
        api: Url::parse(&api)?,
        gateway: Url::parse(&e.gateway)?,
        webapp: Url::parse(&e.webapp)?,
        captcha: wk.captcha.and_then(|c| c.provider).is_some_and(|p| p == "altcha"),
        voice_enabled: wk.features.is_some_and(|f| f.voice_enabled),
        http,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_well_known() {
        let json = r#"{"api_code_version":1,"endpoints":{"api":"https://web.fluxer.app/api",
          "api_client":"https://web.fluxer.app/api","api_public":"https://fluxer.com/api",
          "gateway":"wss://gateway.fluxer.com","media":"https://fluxerusercontent.com","webapp":"https://fluxer.com"},
          "captcha":{"provider":"altcha"},"features":{"voice_enabled":true,"account_identity":"email"},
          "voice_origins":["wss://*.fluxer.media"]}"#;
        let i = from_well_known(serde_json::from_str(json).unwrap(), reqwest::Client::new()).unwrap();
        assert_eq!(i.api.as_str(), "https://fluxer.com/api");
        assert_eq!(i.gateway.host_str(), Some("gateway.fluxer.com"));
        assert!(i.captcha && i.voice_enabled);
    }
}
