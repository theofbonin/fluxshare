# FluxShare architecture

FluxShare is a small native Fluxer client: log in, pick a server and voice channel, share a screen or
window (with app audio), watch other people's streams. It runs on Linux, Windows and (preview) macOS.
The main goal is the lowest possible memory use.

## Code map

A Cargo workspace with four members. The three crates do not depend on each other; only `app` glues
them together.

| Path | What it does |
|---|---|
| `crates/fluxer-api` | Fluxer instance discovery, login (browser, password + ALTCHA, MFA), token storage, gateway. |
| `crates/media` | LiveKit side: join the voice room, E2EE, publish a share, watch streams, play their audio. |
| `crates/capture` | Screen/window capture and per-app audio capture (PipeWire + portal on Linux, Windows.Graphics.Capture + process loopback on Windows, ScreenCaptureKit on macOS). |
| `app` | Slint UI (`app/ui/`), the real backend (`real.rs`), a fake backend for `--mock` (`mock.rs`), translations, updater. |
| `vendor/webrtc-sys` | Patched `webrtc-sys` with lazy GPU encoding (NVENC, Windows Media Foundation) and opt-in hardware decoding (see `crates/media/README.md`). |

Each crate has a README with its build notes and how it differs from the original interface sketch
below. Protocol specs and research notes are in [`docs/`](docs/README.md).

## Design decisions

- tokio runtime; errors with `anyhow`; logging with `tracing`.
- LiveKit Rust SDK (`livekit` 0.12.x, native + rustls). E2EE: shared key = raw UTF-8 bytes of
  `e2ee_key`, ratchet window 0, failure tolerance -1, legacy `e2ee` option (not data-channel encryption).
- Publish VP8, or H.264 when a hardware encoder works. Never AV1/VP9. Screen audio: Opus stereo 128 kbps.
- Calls pinned to P2P (no SFU) are not supported; the user gets a clear error.
- GUI: Slint with the software renderer (much less memory than GPU renderers).
- libwebrtc builds are slow and memory-hungry: run one heavy build at a time (`.cargo/config.toml` limits jobs).

## Original interface sketch

The shape each crate was built to (names were refined since; see each crate's README).

### crates/fluxer-api
```rust
pub struct Instance { pub api: Url, pub gateway: Url, .. }          // from /.well-known/fluxer
pub async fn discover(base: &str) -> Result<Instance>;              // default "https://fluxer.com"

// Login
pub async fn browser_login_start(&Instance) -> Result<BrowserLogin>; // { code, url_to_open }
pub async fn browser_login_poll(&Instance, &BrowserLogin) -> Result<Option<String /*token*/>>;
pub async fn password_login(&Instance, email, password) -> Result<LoginOutcome>; // solves ALTCHA itself
pub enum LoginOutcome { Token(String), MfaRequired { ticket: String, totp: bool, backup: bool } }
pub async fn mfa_totp(&Instance, ticket, code) -> Result<String /*token*/>;
pub fn load_token() / save_token(&str) / clear_token();               // ~/.config/fluxshare/token, mode 0600

// Gateway
pub async fn Gateway::connect(&Instance, token) -> Result<(GatewayHandle, mpsc::Receiver<Event>)>;
// handles heartbeat, resume/reconnect, IDENTIFY with e2ee_capable: true internally.
impl GatewayHandle (Clone) {
    fn join_voice(&self, guild_id, channel_id);         // voice state update
    fn leave_voice(&self);
    fn set_streaming(&self, on: bool);                   // self_stream (+ whatever spec requires)
    fn set_viewing(&self, stream_keys: Vec<String>);     // viewer_stream_keys
    fn state(&self) -> Snapshot;                         // cached user, guilds, channels, voice states
}
pub enum Event {
    Ready, GuildsChanged,
    VoiceStatesChanged { guild_id, channel_id },         // includes who is streaming + their stream key
    VoiceServer(VoiceServer),                            // SFU only
    VoiceError(String),                                  // incl. P2P-only / refused
    Disconnected(String),
}
pub struct VoiceServer { pub endpoint: String, pub token: String, pub connection_id: String,
                         pub guild_id: Option<String>, pub channel_id: Option<String>, pub e2ee_key: Option<String> }
// Snapshot: guilds (id, name, voice channels sorted by position), voice states per channel
// (user id, display name, connection id, self_stream, stream key), current user.
```

### crates/media   (no dependency on fluxer-api: takes plain strings)
```rust
pub async fn Call::connect(endpoint, token, e2ee_key: Option<String>) -> Result<(Call, mpsc::Receiver<CallEvent>)>;
impl Call {
    async fn start_share(&self, opts: ShareOptions) -> Result<ShareHandle>;  // creates + publishes tracks
    async fn stop_share(&self);
    async fn watch(&self, participant_identity) -> Result<WatchHandle>;      // subscribe screen video+audio
    async fn set_e2ee(&self, enabled: bool);                                  // follow channel-wide e2ee toggle
    async fn leave(self);
}
pub struct ShareOptions { width, height, fps, max_bitrate, with_audio: bool }
impl ShareHandle (Clone, Send) {
    fn push_video(&self, frame: &VideoFrame);   // BGRx/BGRA, any thread, converts to I420 once
    fn push_audio(&self, pcm: &[i16]);          // 48 kHz stereo interleaved
}
pub struct VideoFrame<'a> { pub width: u32, pub height: u32, pub stride: u32, pub data: &'a [u8], pub format: PixelFormat }
impl WatchHandle {
    fn next_frame(&mut self) -> latest RGBA frame scaled to a target size (queue depth 1, drop old frames);
    fn set_target_size(&self, w, h); fn set_volume(f32); // remote audio is played automatically
}
pub enum CallEvent { StreamStarted { identity }, StreamEnded { identity }, Disconnected(String) }
```
Also: the codec-negotiation data message from the spec (announce VP8/H.264 decode only).

### crates/capture
```rust
pub enum SourceKind { Screen, Window }
pub async fn pick(kind: SourceKind, restore_token: Option<String>) -> Result<Capture>; // xdg portal ScreenCast via ashpd
impl Capture {
    fn restore_token(&self) -> Option<String>;
    fn start(&self, on_frame: impl FnMut(&Frame) + Send + 'static) -> Result<()>;  // pipewire thread, BGRx (DMA-BUF, SHM fallback)
    fn stop(self);
    fn size(&self) -> (u32, u32);
}
pub struct Frame<'a> { pub width: u32, pub height: u32, pub stride: u32, pub data: &'a [u8], pub bgra: bool }
// Per-app audio (window shares only):
pub fn list_audio_apps() -> Result<Vec<AudioApp>>;           // { pid, name, icon_name? } currently playing apps
pub fn capture_app_audio(pid: u32, on_pcm: impl FnMut(&[i16]) + Send + 'static) -> Result<AudioCapture>; // 48k stereo, drop to stop
```

### app
slint UI: login (browser login primary, email+password+TOTP fallback) → servers → voice channels with who's in
and who's streaming → join → [Share screen] [Share window (+ pick audio app)] → watch a streamer in-window.
