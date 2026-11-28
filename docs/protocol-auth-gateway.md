# Fluxer protocol spec: discovery, login, gateway, voice join

Scope: everything a native client needs to log in, list guilds and voice channels, join a voice
channel and mark itself as screen sharing. **LiveKit media (connecting with the grant, publishing
the track) is not covered here.**

Conventions:
- `DOCS/` = `/data/fluxer/fluxer_docs/src/content/docs/`
- `GW/` = `/data/fluxer/fluxer_gateway/src/fluxer_gateway/`
- `API/` = `/data/fluxer/fluxer_api/src/api/`
- `APP/` = `/data/fluxer/fluxer_app/src/`
- "Live" means checked against the production service on 2026-11-28.
- Snowflakes are always **decimal strings** in JSON (`DOCS/gateway/overview.md` "Framing").

---

## 1. Instance discovery

`GET {origin}/.well-known/fluxer`. No auth needed, any CORS origin is allowed, rate limit 60/min
(`DOCS/http-api/instance.mdx` "Get instance discovery").

The official client tries these URLs in order and uses the first one that answers
(`/data/fluxer/packages/instance_bootstrap/src/Discovery.ts:275-279`):
1. `{origin}/.well-known/fluxer`
2. `{origin}{user-supplied path}/.well-known/fluxer`
3. `{origin}/api/.well-known/fluxer`

**Default for the official service: `https://fluxer.com`**
(`/data/fluxer/packages/instance_bootstrap/src/OfficialInstance.ts:11-15`).

Live response from `https://fluxer.com/.well-known/fluxer`, trimmed:
```json
{
  "api_code_version": 1,
  "endpoints": {
    "api": "https://web.fluxer.app/api",
    "api_client": "https://web.fluxer.app/api",
    "api_public": "https://fluxer.com/api",
    "gateway": "wss://gateway.fluxer.com",
    "media": "https://fluxerusercontent.com",
    "webapp": "https://fluxer.com"
  },
  "captcha": { "provider": "altcha" },
  "features": { "voice_enabled": true, "account_identity": "email", "identifier_first": false,
                "email_codes": false, "phone_verification_enabled": false },
  "voice_origins": ["wss://*.fluxer.media"]
}
```

Which URL to use for what:
| Need | Field | Source |
|---|---|---|
| REST base | `endpoints.api_public` + `/v1/...` ("Third-party clients use `endpoints.api_public`") | `DOCS/http-api/index.md` "Base URL"; `DOCS/index.mdx:58` |
| Gateway | `endpoints.gateway` plus query params (§3) | `DOCS/gateway/overview.md` "Connecting" |
| Browser login page (§2.5) | `endpoints.webapp` + `/login?handoff=1` | `APP/features/auth/flow/BrowserLoginHandoffModal.tsx:107-113` |
| Captcha on/off | `captcha.provider` (`altcha` or `none`) | `DOCS/http-api/instance.mdx` "CAPTCHA providers" |
| Voice on/off | `features.voice_enabled` (if false, joins fail with `VOICE_TOKEN_FAILED`) | `DOCS/voice/index.md` |

Use the URLs exactly as published. Don't build them from the origin
(`DOCS/http-api/instance.mdx` "Instance endpoints object"). `api_transport` only exists for the
official desktop app, so ignore it.

---

## 2. Authentication

### 2.1 Token and headers

- A user session token starts with `flx_` (`DOCS/authentication.md` "Token formats").
- **HTTP:** `Authorization: flx_xxx`, which is the raw token. `Authorization: Bearer flx_xxx` also works.
  Scheme prefixes are case-sensitive (`DOCS/authentication.md` "Authorisation schemes").
- **Gateway:** the raw token in Identify `d.token`, with no prefix (`DOCS/gateway/commands.md` "Identify").
- JSON bodies use `Content-Type: application/json`. The API uses no cookies (`DOCS/http-api/index.md`).
- A session lasts until it is revoked. On revocation the gateway sends op 9 `d:false`
  (`DOCS/http-api/authentication.mdx` "Shared behaviour").

**Client fingerprint headers.** No header is required, and the server checks nothing that would
reject a third-party client:
- `User-Agent` is optional. It is only used to label the session in the session list. If the UA
  matches `^Fluxer (Android|iOS|Linux|Desktop|Client)(?=[/ ]|$)`, the server treats the client as
  native and also reads `X-Fluxer-Client-Properties`. That header is base64 JSON, for example
  `{"os":"linux","client_platform":"linux","client_version":"0.1.0","release_channel":"stable"}`,
  and it is display-only (`API/utils/SessionClientIdentity.ts:48-60,110-150`;
  `API/auth/AuthSession.ts:73-81`).
  Suggested UA: `Fluxer Client/0.1 (fluxshare)`, which shows up as "Fluxer Lite".
- There is no `X-Super-Properties` equivalent. The web app sends none of the client-properties
  headers (grep of `APP/` and `fluxer_desktop/` returns nothing).
- The gateway never checks `Origin` or `User-Agent` (grep of `GW/`).
- CORS only applies to browsers. A native client sends no `Origin` (`DOCS/http-api/index.md` "Cross-origin requests").

### 2.2 Password login: `POST {api_public}/v1/auth/login`

Source: `DOCS/http-api/authentication.mdx` "Log in with a password"; `API/auth/AuthController.ts:200-210`.
**A captcha is always required while `captcha.provider == "altcha"`** (§2.4). Rate limit: 10 per 10 s.

Request:
```http
POST /api/v1/auth/login
Content-Type: application/json
User-Agent: Fluxer Client/0.1 (fluxshare)
X-Captcha-Token: <base64 token, see 2.4>

{"login": "me@example.com", "password": "hunter2hunter2"}
```
Send either `login` (email or username, 1-320 characters) or the older `email`. `password` is
8-256 characters. `invite_code` is optional.

Possible responses:

a) 200, signed in (authentication token response):
```json
{"token": "flx_...", "user_id": "1189375284394692700",
 "user": {"id": "1189375284394692700", "username": "me", "discriminator": "0001", "global_name": "Me", "avatar": null}}
```
Check for the `token` key to tell this apart from (b).

b) 200, MFA required:
```json
{"mfa": true, "ticket": "mfa_ticket...", "allowed_methods": ["totp", "webauthn", "backup_codes"],
 "totp": true, "webauthn": false, "backup_codes": true}
```
The ticket is valid for 5 minutes or 5 wrong codes.

c) 400 `CAPTCHA_REQUIRED` or `INVALID_CAPTCHA`, carrying a challenge (§2.4). Solve it and retry the same request.

d) 400 `INVALID_FORM_BODY` with field code `INVALID_EMAIL_OR_PASSWORD`.

e) 403 `IP_AUTHORIZATION_REQUIRED`: a new IP on an account without MFA. The server emails a link.
```json
{"code": "IP_AUTHORIZATION_REQUIRED", "message": "...", "ip_authorization_required": true,
 "ticket": "ipticket...", "email": "m***@example.com", "resend_available_in": 30}
```
Poll `GET /v1/auth/ip-authorization/poll?ticket=...` (60/min) until you get
`{"completed": true, "token": "flx_...", "user_id": "...", "user": {...}}`. The token is only
returned for 60 s after the person clicks the link. You can resend once with
`POST /v1/auth/ip-authorization/resend {"ticket": "..."}`.
Sources: `DOCS/http-api/authentication.mdx` "Poll IP authorisation"; `DOCS/http-api/errors.md:77`.

f) 403 with codes `ACCOUNT_SUSPENDED_*`, `SSO_REQUIRED`, `GLOBAL_IP_BANNED` or
`GLOBAL_IP_TEMPORARILY_BANNED` (`DOCS/http-api/authentication.mdx` "Network block response",
"Enforcement notice object").

### 2.3 MFA

Only **TOTP, backup codes and WebAuthn** exist. **There is no SMS MFA.** `allowed_methods` can only
contain `totp`, `webauthn` or `backup_codes`, and live `phone_verification_enabled` is false
(`DOCS/http-api/authentication.mdx` "MFA challenge response object").

- **TOTP or backup code:** `POST /v1/auth/login/mfa/totp` with `{"code": "123456", "ticket": "mfa_ticket..."}`.
  It returns the token response (a). Errors: `INVALID_CODE`, or `SESSION_TIMEOUT` when the ticket
  expired. Limit: 5 per minute. A backup code goes in the same `code` field.
- **WebAuthn:** `POST /v1/auth/login/mfa/webauthn/authentication-options` with `{"ticket": "..."}`
  returns WebAuthn request options. Then send
  `POST /v1/auth/login/mfa/webauthn {"response": <assertion>, "challenge": "...", "ticket": "..."}`.
  The relying-party ID is `fluxer.com` or `fluxer.app` (`APP/features/auth/PasskeyAvailability.ts:7`).
  A native Linux client can't realistically produce this assertion, because synced passkeys are
  bound to the browser and the origin must match. **Use the browser handoff (§2.5) for
  WebAuthn-only accounts.**

### 2.4 Captcha: ALTCHA proof-of-work, solvable natively without any user interaction

Sources: `DOCS/topics/captcha.md`; `API/middleware/CaptchaMiddleware.ts`;
`/data/fluxer/fluxer_api/pkgs/captcha/src/providers/AltchaProvider.ts`;
`altcha-lib@2.8.0` `dist/esm/v2/pow.js` (`solveChallenge`, `PasswordBuffer`);
`APP/features/auth/altcha/AltchaSolver.ts`.

- **Provider:** ALTCHA v2, algorithm `PBKDF2/SHA-256`. It is not an image or behaviour captcha.
  A native client can always solve it.
- **When it's required:** always on `POST /v1/auth/login`, `/v1/auth/register` and `/v1/auth/forgot`,
  among others. `/v1/auth/identify` and `/v1/auth/email-code/*` only require it after heavy use.
  **It is not required for MFA, handoff or gateway routes.** The only exemptions are app-store
  reviewer accounts and some allow-listed email domains.
- **Flow:** send the request without the header, then read `altcha_challenge` from the 400. Live example:
```json
{"code": "CAPTCHA_REQUIRED", "message": "Verification required. Try again.", "captcha_provider": "altcha",
 "altcha_challenge": {"parameters": {"algorithm": "PBKDF2/SHA-256", "cost": 5000, "expiresAt": 1795899190,
   "keyLength": 32, "keyPrefix": "28e8609acec881b971070b49eb89ae09", "keySignature": "cf75...",
   "nonce": "cf2ffe765089b1ccacd283faa9c6b058", "salt": "683f8b38feb0ffb4b0e89d670b77361e"},
  "signature": "9404..."}}
```
- **Solve:**
```text
for counter in 0..:
    password = hex_decode(nonce) || u32_big_endian(counter)
    key = PBKDF2-HMAC-SHA256(password, salt=hex_decode(salt), iterations=cost, dkLen=keyLength)
    if key starts with hex_decode(keyPrefix):
        stop
```
  The server picks the target counter in `[max_counter/2, max_counter]`. Defaults are
  `max_counter=1000` and `cost=5000`; allowed ranges are `cost` 1000-20000 and `max_counter` 100-20000
  (`/data/fluxer/packages/schema/src/domains/admin/CaptchaSchemas.ts:7-36`).
  The cost can double up to 6 times under heavy use.
  **I verified this against the live challenge above: counter 722 matched in 0.57 s single-threaded (Python hashlib).**
- **Token:** `X-Captcha-Token: base64(JSON)` using standard base64, at most 4096 characters:
```json
{"challenge": {"parameters": {...copied unchanged...}, "signature": "..."},
 "solution": {"counter": 722, "derivedKey": "28e8609a...full 64 hex chars"}}
```
  A challenge works once and expires after 10 minutes. On `INVALID_CAPTCHA`, solve the new challenge
  that comes in that response.

### 2.5 Browser handoff login (recommended): the browser handles captcha, MFA, passkeys and IP authorization

This is what the official "log in with browser" flow uses. Sources: `DOCS/http-api/authentication.mdx`
"Initiate desktop handoff" through "Cancel a desktop handoff";
`APP/features/auth/flow/BrowserLoginHandoffModal.tsx` (polls every 2 s);
`APP/features/auth/commands/AuthenticationCommands.ts:696-742`. **I checked steps 1 and 5 live.**

1. Send `POST /v1/auth/handoff/initiate` with body `{}`. No auth or captcha is needed. Limit: 10 per minute.
   ```json
   {"code": "BHCENW-CT9497", "expires_at": "2026-11-28T20:48:43.182Z",
    "poll_secret": "8Z7R5yH-hBIBsJHwcKIGbu4r9CktC3Ovtkiu8ihHyXg", "return_method": "code"}
   ```
2. Open `{endpoints.webapp}/login?handoff=1` in the system browser. You can add `&email=<prefill>`.
3. Show `code` to the user. They log in in the browser and type the code to approve. The browser
   then calls `POST /v1/auth/handoff/complete` with its own session.
4. Every 2 s, send `POST /v1/auth/handoff/{code}/status` with `{"poll_secret": "..."}`. It returns
   `{"status": "pending"}` until approval, then
   `{"status": "completed", "token": "flx_...", "user_id": "...", "user": {...}}` **exactly once**.
   After that it reports `expired`. Other statuses are `denied` and `expired`. The code lives 5 minutes.
5. To cancel, send `DELETE /v1/auth/handoff/{code}` with `{"poll_secret": "..."}`, which returns 204.

### 2.6 Other options

- **Token paste:** accept a `flx_...` token and validate it with `GET /v1/users/@me` (§5). Nothing in
  the API prevents this.
- **QR or remote-auth (Discord-style):** **does not exist.** The handoff code in §2.5 is the only
  device-to-device flow.
- **Passwordless passkey login:** `POST /v1/auth/webauthn/authentication-options` and
  `/v1/auth/webauthn/authenticate`. Same WebAuthn problem as in §2.3.
- **Email-code login:** `/v1/auth/identify` followed by `/v1/auth/email-code/*`. It only works when
  `features.identifier_first` and `email_codes` are true. **Both are false live.**
- **Log out:** `POST /v1/auth/logout` with Authorization.

### 2.7 Things that can get a third-party client blocked

- **Repeated failed authentication** (including retrying a rejected token) can get the IP banned
  (`DOCS/authentication.md` "Authorisation outcomes"). Never retry a 401 in a loop.
- **Gateway limits:** more than 300 Identify/Resume per IP per minute, or more than 100 live
  sessions per user, closes with `4008` (`DOCS/gateway/limits-and-rate-limits.md`).
- **Account state:** `DATE_OF_BIRTH_REQUIRED` (403 on most operations until it's set) and
  unverified or unclaimed accounts can't join voice (§4.5). Neither is client-specific.
- **Policy:** the docs explicitly support third-party clients (`DOCS/index.mdx:58`). The only
  related moderation reason is `AUTOMATION_OR_SELFBOT` (`DOCS/admin-api/users.mdx:192`), which is
  about abuse, not about using a custom client.

---

## 3. Gateway

### 3.1 Connecting

URL: `{endpoints.gateway}?v=1&encoding=json`. Keep any query the URL already has.
Sources: `DOCS/gateway/overview.md` "Connection parameters"; `GW/gateway/socket.gleam:184-208`.

| Param | Value | Notes |
|---|---|---|
| `v` | `1` | **Required.** If it is missing or different, the server closes with `4012` before Hello |
| `encoding` | `json` | JSON is the only encoding. There is no ETF or other format |
| `compress` | omit it, or `zstd-stream` | **Optional.** Any value other than `zstd-stream`, or `zstd-stream` without `stream`, means no compression (`GW/gateway/compress.gleam:39-47`) |
| `stream` | `1` or `true` | Only needed together with `compress=zstd-stream` |

**Recommendation: no compression.** Every frame is then one UTF-8 JSON text frame in both
directions. **I verified this live:** `wss://gateway.fluxer.com/?v=1&encoding=json` sends a text frame
`{"d":{"heartbeat_interval":41250},"op":10}`.

If you do use `zstd-stream`, every server frame is binary and goes through one shared decompressor
for the whole connection. **The client must also zstd-stream-compress everything it sends**, because
the server decompresses every incoming frame on a zstd socket (`GW/gateway/socket.gleam:453-478`).
The server's window log is at most 21.

Framing: client messages are at most 16,384 bytes, or the server closes with `4002`.

### 3.2 Payload and opcodes

Envelope: `{"op": int, "d": any, "s": int?, "t": string?}`. `s` and `t` are only set on op 0.
Source: `DOCS/gateway/opcodes-and-close-codes.md`.

| Op | Name | Direction | Used by us |
|---|---|---|---|
| 0 | Dispatch | S→C | yes |
| 1 | Heartbeat | both | yes |
| 2 | Identify | C→S | yes |
| 3 | Presence Update | C→S | no |
| 4 | Voice State Update | C→S | **yes** |
| 5 | Voice Server Ping | reserved | never send (closes the connection) |
| 6 | Resume | C→S | yes |
| 7 | Reconnect | S→C | yes |
| 8 | Request Guild Members | C→S | no |
| 9 | Invalid Session (`d` is always `false`) | S→C | yes |
| 10 | Hello | S→C | yes |
| 11 | Heartbeat ACK | S→C | yes |
| 12 | Gateway Error (voice refusals) | S→C | **yes** |
| 13 | Voice Signal (P2P only) | C→S | no |
| 14 | Lazy Request | C→S | optional (§3.6) |
| 15, 16, 28 | counts and forum unreads | C→S | no |

Ignore any opcode you don't recognise.

### 3.3 Hello and heartbeat

The server sends Hello first: `{"op":10,"d":{"heartbeat_interval":41250}}`.

Send `{"op":1,"d":<last seq or null>}` every `heartbeat_interval` ms. The server replies
`{"op":11}`. If the server sends `{"op":1,"d":null}`, heartbeat immediately.

Timing and close rules (`DOCS/gateway/overview.md` "Heartbeats"; `DOCS/gateway/limits-and-rate-limits.md`):
- With no ACK for 45 s, the server closes with `4009`.
- Send Identify within one interval of Hello, or the server closes with `4003`.
- Before Identify, only ops 1, 2 and 6 are allowed. Anything else closes with `4003`.

### 3.4 Identify (op 2)

Source: `DOCS/gateway/commands.md` "Identify"; validator `GW/gateway/identify.gleam`.
Only `token` and `properties` (with string `os`, `browser` and `device`) are required. A missing
field closes with `4002 Invalid identify payload`.

```json
{"op": 2, "d": {
  "token": "flx_...",
  "properties": {"os": "Linux", "browser": "Fluxer Client", "device": "fluxshare",
                 "e2ee_capable": false},
  "presence": {"status": "online", "afk": false, "mobile": false},
  "flags": 0,
  "initial_guild_id": "1189375284394692608"
}}
```

| Field | Meaning |
|---|---|
| `properties.e2ee_capable` | Only `true` counts. Leave it false unless the LiveKit layer implements LiveKit frame encryption with `e2ee_key` (§4.5) |
| `properties.latitude` / `longitude` | Optional. They sort `rtc_regions` and help pick a voice region |
| `presence` | Optional. Omitting it uses the account's saved status |
| `flags` | Bitfield: `2` = debounce reactions, `4` = CHANNEL_THREADS, `8` = GUILD_VISITS. `0` is fine |
| `initial_guild_id` | Optional. Makes that guild "active" for the session without a Lazy Request (§3.6) |
| `ignored_events` | Optional, at most 256. Use it to drop noise, e.g. `["TYPING_START","PRESENCE_UPDATE","MESSAGE_CREATE"]` |
| `shard` | Bots only |

**There are no intents.** Filtering is done with `ignored_events` and the active/passive guild mechanism.

The web app also sends extra properties (`os_version`, `browser_version`, `user_agent`,
`build_version` and others; `APP/features/platform/utils/ClientInfo.ts:330-349`). The server ignores
them.

Identify failure close codes (`DOCS/gateway/overview.md` "Identify"):
| Code | Meaning |
|---|---|
| `4004` | Bad token. Don't retry with the same token |
| `4008` | Too many sessions, or the Identify rate limit |
| `4000` | Failed to start session |

The server can also hold the Identify silently while it is busy. Keep heartbeating until Ready.

### 3.5 Ready (op 0, `t: "READY"`, `s: 1`)

Source: `DOCS/gateway/events.md` "READY" and "Guild ready object"; builder `GW/session/ready.gleam`.

Fields we need:
- `session_id`: keep it for Resume.
- `user.id`: our user ID. `user` is the full private user object.
- `guilds[]`: each entry is a **guild ready object, with channels included. They are not lazy.**
  - `id`
  - `properties`: the guild object without arrays (`properties.name`, `properties.icon`, `properties.owner_id`)
  - `channels[]`: only the channels this session can view
  - `roles[]`
  - `members[]`: only our own member plus members currently in voice
  - `voice_states[]`
  - `member_count`
  - `unavailable?`
  - **An entry can be `{"id":"...","unavailable":true}`**, even for a user session, when the guild
    didn't load in time (`GW/session/ready.gleam:144-181`). Its full data arrives later as a
    `GUILD_CREATE` with the same shape.
- `rtc_regions[]`: the first entry is always `automatic`.
- `private_channels`, `relationships`, `read_states`, `user_settings` and so on can be ignored.

Voice channel = **channel `type == 2` (GUILD_VOICE)** (`DOCS/http-api/channels.mdx` "Channel types").
Voice-related channel fields:

| Field | Meaning |
|---|---|
| `bitrate` | Audio bitrate |
| `user_limit` | `0` = no limit |
| `voice_connection_limit` | Connections one user can have in the channel |
| `rtc_region` | Region ID, or null for automatic |
| `rtc_p2p` | Peer-to-peer pinned (§4.4) |
| `parent_id` / `position` | For sorting |
| `permission_overwrites` | Needed to compute CONNECT and STREAM yourself |

Minimal Ready example:
```json
{"op": 0, "t": "READY", "s": 1, "d": {
  "session_id": "6f1d0b7c9a2e4f83b5c1d9e7a4f20b13", "version": 1,
  "user": {"id": "1189375284394692700", "username": "me", "discriminator": "0001", "global_name": "Me"},
  "guilds": [
    {"id": "1189375284394692608",
     "properties": {"id": "1189375284394692608", "name": "My Server", "icon": null, "owner_id": "1189375284394692700"},
     "channels": [
       {"id": "1189375284394692609", "type": 0, "guild_id": "1189375284394692608", "name": "general", "position": 0, "parent_id": null},
       {"id": "1189375284394692610", "type": 2, "guild_id": "1189375284394692608", "name": "Voice", "position": 1,
        "bitrate": 64000, "user_limit": 0, "rtc_region": null, "rtc_p2p": false, "permission_overwrites": []}],
     "roles": [], "members": [], "voice_states": [], "member_count": 3, "online_count": 2,
     "emojis": [], "stickers": [], "presences": [], "joined_at": "2026-01-01T00:00:00.000Z"},
    {"id": "1189375284394699999", "unavailable": true}],
  "rtc_regions": [{"id": "automatic", "name": "Automatic", "emoji": "🌐"}]
}}
```

Guild events to handle (`DOCS/gateway/events.md`):
- `GUILD_CREATE` / `GUILD_SYNC`: replace that guild's channels, roles and voice states.
- `GUILD_DELETE {id, unavailable?}`
- `CHANNEL_CREATE`, `CHANNEL_UPDATE`, `CHANNEL_DELETE`: payload is a channel object.

### 3.6 Active and passive guilds (affects voice state events)

In guilds with **more than 250 members**, a user session is *passive*. A passive session gets voice
state changes **only through `PASSIVE_UPDATES`, batched every 30 s** (`DOCS/gateway/event-filtering.md`
"Active and passive guilds").

Before joining voice in a guild, do one of these:
- Pass that guild as `initial_guild_id` in Identify, or
- Send a Lazy Request:
```json
{"op": 14, "d": {"subscriptions": {"1189375284394692608": {"active": true}}}}
```
Our own `VOICE_SERVER_UPDATE` and Gateway Errors are sent directly to the session either way.

### 3.7 Resume, Reconnect and Invalid Session

Sources: `DOCS/gateway/overview.md` "Resuming a session", "Reconnect", "Invalid session".

- Resume: open a new socket and, after Hello, send
  `{"op":6,"d":{"token":"flx_...","session_id":"...","seq":42}}`.
  The server replays missed dispatches, then sends `t:"RESUMED"`.
- The resume window is **60 s**.
- A client close with code **1000 or 1001 ends the session immediately and drops voice**. Use 4000
  if you intend to resume.
- op 7: reconnect and resume. The server then closes the old socket with `4000`.
- op 9 `d:false`: you can't resume. Send Identify again on the same socket. The web app waits a
  random 0-~3.5 s first (`APP/features/gateway/transport/GatewaySocket.ts:1102-1133`).
- Close codes:
  - `4004`, `4010`, `4012`: fatal, don't reconnect unchanged
  - `4007`: bad seq
  - `4009`: heartbeat timeout
  - Others: reconnect and resume
  - Full table: `DOCS/gateway/opcodes-and-close-codes.md`
- Voice survives a successful resume. **If the session ends, all its voice connections are
  disconnected** (`GW/session/voice.gleam:125-128`).

---

## 4. Voice: join, stream flag, leave

Sources: `DOCS/gateway/commands.md` "Voice State Update"; `DOCS/gateway/events.md` "Voice and calls";
`DOCS/voice/index.md`; `GW/session/voice.gleam`, `GW/voice/client_update.gleam`,
`GW/voice/connection.gleam`, `GW/voice/p2p.gleam`.

### 4.1 Join (op 4 without `connection_id`)

```json
{"op": 4, "d": {
  "guild_id": "1189375284394692608", "channel_id": "1189375284394692610",
  "self_mute": true, "self_deaf": true, "self_video": false, "self_stream": false
}}
```

- **Don't send `connection_id` on a join.** Leaving it out opens a new connection.
- **Don't send `p2p`** (see 4.4).
- Flags are only set by `true` or `"true"`. A missing flag means `false`.
- `self_mute`/`self_deaf` true are sensible for a stream-only client. The web app sends
  `self_deaf:false` and `viewer_stream_keys:[]` (`APP/features/voice/engine/VoiceChannelConnector.tsx:170-198`).
- Optional fields: `latitude`/`longitude` (region pick) and `is_mobile`.
- The server ignores client-supplied `e2ee_capable` and `bot` and uses the session's values
  (`GW/session/voice.gleam:166-185`).
- Voice ops are limited to **2 per second per socket**. Extra ones are queued and applied one every
  500 ms, and a newer update for the same guild+connection replaces a queued one
  (`GW/gateway/voice_ops.gleam`; `GW/config/settings.gleam:627-628`).

### 4.2 Server responses

**(a) `VOICE_SERVER_UPDATE`**, sent only to our session. This is the LiveKit grant:
```json
{"op": 0, "t": "VOICE_SERVER_UPDATE", "s": 57, "d": {
  "token": "<LiveKit JWT>", "endpoint": "wss://xxx.fluxer.media",
  "connection_id": "b7f3c2a94e1d4c0f", "channel_id": "1189375284394692610",
  "guild_id": "1189375284394692608", "e2ee_key": "<only if E2EE is active>"
}}
```
- **Store `connection_id`.** Every later update and the leave need it.
- The LiveKit room is `guild_{guild_id}_channel_{channel_id}` and the identity is
  `user_{user_id}_{connection_id}`.
- The JWT is valid for 600 s and grants publishing the screen share only with the STREAM permission
  (`DOCS/voice/index.md` "Media transport").
- A new grant arrives when the connection opens, moves or changes region. Reconnect LiveKit with it.
- A P2P grant looks different: `{"p2p": true, "ice_servers": [...], "connection_id": ..., "channel_id": ..., "guild_id": ...}`
  with no `token` or `endpoint` (§4.4).

**(b) `VOICE_STATE_UPDATE`**, broadcast to every session that can view the channel, including ours.
Match ours on `session_id == READY.session_id` or on `connection_id`:
```json
{"op": 0, "t": "VOICE_STATE_UPDATE", "s": 58, "d": {
  "guild_id": "1189375284394692608", "channel_id": "1189375284394692610",
  "user_id": "1189375284394692700", "connection_id": "b7f3c2a94e1d4c0f",
  "session_id": "6f1d0b7c9a2e4f83b5c1d9e7a4f20b13", "member": {"user": {"id": "1189375284394692700"}, "roles": []},
  "mute": false, "deaf": false, "self_mute": true, "self_deaf": true, "self_video": false,
  "self_stream": false, "is_mobile": false, "suppress": false, "viewer_stream_keys": [],
  "e2ee_capable": false, "p2p": false, "version": 3
}}
```
`channel_id: null` means that connection left.

**(c) Refusal: op 12 Gateway Error.** It has no `s` or `t`, and the socket stays open:
```json
{"op": 12, "d": {"code": "VOICE_PERMISSION_DENIED", "message": "Missing voice permissions"}}
```
| Code | Cause |
|---|---|
| `VOICE_PERMISSION_DENIED` | Missing VIEW_CHANNEL or CONNECT |
| `VOICE_CHANNEL_FULL` | Channel at its user limit |
| `VOICE_CONNECTION_LIMIT_REACHED` | Too many connections for this user |
| `VOICE_MEMBER_TIMED_OUT` | Member is timed out |
| `VOICE_UNCLAIMED_ACCOUNT` | Account not claimed |
| `VOICE_ACCOUNT_VERIFICATION_REQUIRED` | Account not verified |
| `VOICE_E2EE_REQUIRED` | §4.5 |
| `VOICE_P2P_CONSENT_REQUIRED` | §4.4 |
| `VOICE_P2P_UNAVAILABLE` | §4.4 |
| `VOICE_TOKEN_FAILED` | Retry later |
| `VOICE_CAMERA_USER_LIMIT` | Camera only, not relevant here |

Unknown channel or member: silently dropped, no error. Source: `DOCS/gateway/opcodes-and-close-codes.md` "Gateway Error".

**(d) Follow-up and liveness:**
- **There is no voice-specific ack or heartbeat on the gateway.** The normal gateway heartbeat is enough.
- **The client must connect to LiveKit within 30 s.** The connection stays *pending* until LiveKit's
  `participant_joined` webhook makes the API confirm it with the gateway (`voice.confirm_connection`
  using the token nonce). The pending entry has a 30 s TTL (`GW/config/settings.gleam:899`
  `connection_pending_ttl_ms: 30_000`; `GW/voice/guild_rpc.gleam:209-225`;
  `API/infrastructure/LiveKitWebhookService.ts:303-318`).
  This is automatic server-side. Just join the LiveKit room promptly with the grant.

### 4.3 Signalling "I'm streaming"

There is **no separate go-live or stream op and no new grant**. A stream is a screen-share track
published on the existing LiveKit connection, plus `self_stream: true` on that connection
(`DOCS/voice/index.md` "Streams"; `APP/features/voice/engine/v2/VoiceEngineV2AppScreenShareStateSync.ts:18-33`).

After publishing the LiveKit screen-share track, send op 4 **with `connection_id` and the full flag
set**. The web app always resends every flag (`APP/features/voice/engine/VoiceChannelConnector.tsx:216-241`),
and a missing flag decodes as false (`GW/voice/client_update.gleam:120-130`):
```json
{"op": 4, "d": {
  "guild_id": "1189375284394692608", "channel_id": "1189375284394692610",
  "connection_id": "b7f3c2a94e1d4c0f",
  "self_mute": true, "self_deaf": true, "self_video": false, "self_stream": true
}}
```
- This sends no new grant. Everyone gets a `VOICE_STATE_UPDATE` with `self_stream: true`.
- Without the STREAM permission the server publishes `self_stream: false`, and LiveKit won't allow
  the track.
- Viewers identify the stream by key `{guild_id}:{channel_id}:{connection_id}`.
- To stop streaming, send the same payload with `self_stream: false`.
- Optional: upload a stream thumbnail with `POST /v1/streams/{stream_key}/preview`. The body is
  `{"channel_id", "thumbnail": <base64 JPEG ≤1 MB>}` (`DOCS/http-api/streams.mdx`). It isn't needed.

### 4.4 P2P mesh mode, and how to stay on the SFU (LiveKit)

Rules (`GW/voice/p2p.gleam:63-95`; `DOCS/gateway/events.md` "Peer-to-peer voice"):

| Channel state | Join without `p2p:true` (our default) | Join with `p2p:true` |
|---|---|---|
| Empty | **LiveKit (SFU)** | P2P initiator, or SFU if the instance declines P2P |
| Everyone already on SFU, or mixed | **LiveKit** | LiveKit |
| Everyone on P2P | **Refused: `VOICE_P2P_CONSENT_REQUIRED`** | P2P joiner, or `VOICE_CHANNEL_FULL` past the cap (2-4), or `VOICE_P2P_UNAVAILABLE` |

How this applies to us:
- **The server never picks P2P for a client that doesn't send `p2p: true`.** Bots never count as
  agreeing. So the client effectively opts out by never sending `p2p`. If we are first in the
  channel, the channel becomes SFU, and every later joiner is also put on LiveKit.
- **If the channel is already P2P** (small calls of 2-4 web users who agreed), we get
  `VOICE_P2P_CONSENT_REQUIRED`.

  The only way to force SFU then is (`GW/voice/connection.gleam:745-748`; `GW/voice/region.gleam:26-90`):
  1. Join with `"p2p": true`. We receive a P2P `VOICE_SERVER_UPDATE`.
  2. Immediately send op 4 with our `connection_id` and `"p2p": false`.
  3. The server converts the whole channel to SFU and reissues **LiveKit** `VOICE_SERVER_UPDATE`s
     to everyone, including us.
  4. The channel stays SFU until it empties.

  This interrupts the others' call briefly.

  **This doesn't work in a channel with `rtc_p2p: true`**, because pinned channels never convert.
  There the only options are WebRTC mesh via op 13 Voice Signal (out of scope) or showing the error.
  Note that `rtc_p2p` only blocks converting. An empty `rtc_p2p` channel still lets our non-P2P join
  go to SFU.

### 4.5 E2EE (affects the join)

- `e2ee_key` is a server-issued 32-byte base64url room key. It is only sent to sessions that
  identified with `e2ee_capable: true`, in guilds with the `VOICE_E2EE` feature (or platform-wide
  rollout; the default is guild-feature only) (`GW/voice/e2ee.gleam`; `GW/voice/connection.gleam:206-272`;
  `GW/config/rollout.gleam:180`).
- If we identify with `e2ee_capable: false`, the join is **refused with `VOICE_E2EE_REQUIRED` only
  when** E2EE is enabled for the guild **and** the channel is non-empty **and** everyone in it is
  e2ee-capable. Modern browsers report capable (`APP/features/platform/utils/ClientInfo.ts:314-327`).
- **Decision for the LiveKit agent:** either implement LiveKit frame E2EE with `e2ee_key` and
  identify with `e2ee_capable: true`, or accept refusals in `VOICE_E2EE` guilds.

### 4.6 Leave

Preferred: leave our own connection.
```json
{"op": 4, "d": {"guild_id": "1189375284394692608", "channel_id": null, "connection_id": "b7f3c2a94e1d4c0f",
                "self_mute": true, "self_deaf": true, "self_video": false, "self_stream": false}}
```
- `{"guild_id": "<g>", "channel_id": null}` with no `connection_id` disconnects every connection this
  session has in that guild (`GW/voice/connection.gleam:58-66`).
  Note: `DOCS/voice/index.md` says this case is refused with `VOICE_MISSING_CONNECTION_ID`. **That's
  outdated.** The code and `DOCS/gateway/commands.md` agree that it disconnects.
- `{"guild_id": null, "channel_id": null}` with no `connection_id` disconnects every voice membership
  of the session (`GW/session/voice.gleam:84-90,144-150`).
- You get back a `VOICE_STATE_UPDATE` with `channel_id: null`. Then close LiveKit.
- Closing the gateway with 1000 also ends the session and its voice connections.

---

## 5. HTTP endpoints we may need

All are `{api_public}/v1...` with `Authorization: flx_...`.

| Purpose | Request | Notes / source |
|---|---|---|
| Validate token / current user | `GET /v1/users/@me` → user object (`id`, `username`, `global_name`, `avatar`...) | 401 means bad token. `DOCS/http-api/users/current-user.mdx:55` |
| List guilds (fallback, Ready has them) | `GET /v1/users/@me/guilds?limit=200` → `[guild]` (`id`, `name`, `icon`...) | Pages with `after`. Limit 40 per 10 s. `DOCS/http-api/guilds.mdx:488-512` |
| List channels (fallback for unavailable guilds) | `GET /v1/guilds/{guild_id}/channels` → `[channel]`, filter `type == 2` | No pagination. Limit 60 per 10 s. `DOCS/http-api/guild-channels.mdx:77-87` |
| RTC regions (optional) | `GET /v1/channels/{channel_id}/rtc-regions` | `DOCS/http-api/channels.mdx` "List RTC regions" |
| Stream preview (optional) | `POST /v1/streams/{guild}:{channel}:{connection}/preview` | `DOCS/http-api/streams.mdx` |
| Log out | `POST /v1/auth/logout` | `DOCS/http-api/authentication.mdx` |

Error body: `{"code": "...", "message": "...", "errors"?: [{"path", "code", "message"}]}`.
On 429 `RATE_LIMITED` the body also has `retry_after` (seconds) and `global`, and there is a
`Retry-After` header. On 503 retry after 1 s (`DOCS/http-api/index.md`; `DOCS/http-api/errors.md:72`).

---

## 6. Happy-path sequence

1. `GET https://fluxer.com/.well-known/fluxer` gives `api_public` and `gateway`.
2. Get a token, in order of preference:
   - (a) Browser handoff (§2.5), or
   - (b) `POST /auth/login`, solve the ALTCHA from the 400, then retry with `X-Captcha-Token`.
     Then MFA TOTP if needed, or poll IP authorization if needed.
   - (c) Paste a token.
3. Save the token and check it with `GET /users/@me`.
4. Open `wss://gateway.fluxer.com/?v=1&encoding=json`, wait for op 10, start heartbeating, then
   send op 2 with `initial_guild_id` if known.
5. Wait for `READY`. Build the guild list from `guilds` and fill in `unavailable` ones from later
   `GUILD_CREATE`s. Voice channels are `type == 2`.
6. Optionally send op 14 `{active: true}` for the chosen guild.
7. Send op 4 join without `connection_id` and without `p2p`.
8. Wait for `VOICE_SERVER_UPDATE`, or op 12 meaning refused.
9. Hand `endpoint`, `token`, `connection_id` and optional `e2ee_key` to the LiveKit layer, which
   connects within 30 s.
10. After the screen-share track is published, send op 4 with `connection_id` and `self_stream: true`.
11. To stop, send op 4 `self_stream: false`, then op 4 with `channel_id: null` and `connection_id`,
    then close LiveKit.
