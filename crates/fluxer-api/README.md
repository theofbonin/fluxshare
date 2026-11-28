# fluxer-api

Discovery, login, token storage and gateway client for Fluxer. Spec: `docs/protocol-auth-gateway.md`.

Tests: `cargo test -p fluxer-api` (offline); `cargo test -p fluxer-api -- --ignored` (live, unauthenticated:
discovery, ALTCHA challenge fetch + solve, browser-login start/poll/cancel, gateway HELLO).
Manual: `FLUXER_TOKEN=flx_... cargo run -p fluxer-api --example smoke [GUILD_ID CHANNEL_ID]`.

## Deviations from ARCHITECTURE.md

- `Instance` also exposes `webapp`, `captcha`, `voice_enabled`.
- Added `browser_login_cancel`. `browser_login_poll` returns `Err` on denied/expired.
- `LoginOutcome::IpAuthorizationRequired { ticket, email }` + `ip_authorization_poll(&Instance, ticket)`
  (new IP on an account without MFA; the server emails a link). `MfaRequired` is never returned for
  passkey-only accounts (error telling the user to use browser login instead).
- `mfa_totp` also takes backup codes. API errors are `ApiError { status, code, message }` inside
  `anyhow::Error` (downcast to check e.g. `INVALID_CODE`).
- `Gateway::connect` returns after the first READY, so a bad token / network failure is an `Err`.
  Later failures reconnect (resume, backoff 1 s..60 s); only fatal ones emit `Event::Disconnected`.
  Dropping every `GatewayHandle` closes the gateway (code 1000, ends voice).
- `Snapshot { user, guilds, voice: Option<OwnVoice> }`; voice states live in
  `Guild.voice_channels[].members` (`VoiceMember` with `stream_key` and `identity()` = LiveKit identity).
- `Guild.voice_e2ee` (`VOICE_E2EE` feature) and `VoiceMember.e2ee_capable` for the runtime E2EE toggle.
- `Event::VoiceStatesChanged.channel_id` is `Option<String>`; one event per affected channel.
- IDENTIFY sends `e2ee_capable: true` (media must do LiveKit E2EE with `e2ee_key`).
- Voice joins use `self_mute: true, self_deaf: false`. Joining makes the guild active (op 14) first.
- P2P: on `VOICE_P2P_CONSENT_REQUIRED` it automatically applies the spec §4.4 workaround (join with
  `p2p:true`, then `p2p:false`) to move the call to the SFU; `rtc_p2p` channels give `VoiceError`.
