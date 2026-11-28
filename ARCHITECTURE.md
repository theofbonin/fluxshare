# FluxShare architecture

Minimal native Fluxer client: log in, pick server + voice channel, share screen/window (window audio only),
watch others' streams. Linux (GNOME Wayland) first, Windows later. Goal: lowest possible memory.

Specs (read the parts relevant to you):
- docs/protocol-auth-gateway.md   — discovery, login, gateway, voice join, self_stream, viewer_stream_keys
- docs/protocol-voice-screenshare.md — LiveKit connect, E2EE, publish/subscribe, codec negotiation, audio
- docs/stack.md                   — crates, versions, capture, GUI, memory notes

Decisions already made (do not revisit):
- Workspace with 4 members. Crates do NOT depend on each other except `app`, which glues them.
- tokio runtime. Errors: anyhow. Logging: tracing.
- LiveKit Rust SDK `livekit` 0.12.x, features native + rustls. E2EE: shared key = raw UTF-8 bytes of `e2ee_key`,
  ratchet window 0, failure tolerance -1, legacy `e2ee` option (not data-channel encryption).
- Publish VP8 (H.264 if NVENC works). Never AV1/VP9. Screen audio: Opus stereo 128 kbps.
- P2P mesh calls: unsupported in v1 (report a clear error).
- GUI: slint, software renderer (app crate, built last).
- Shared cargo target dir; builds serialize via cargo's lock. Machine has ~5 GB free RAM: never run more
  than one heavy build at a time, `.cargo/config.toml` sets jobs=6.

## Interfaces (public API each crate must expose — names may be refined, keep the shape)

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

### crates/capture  (Linux now, `#[cfg(windows)]` stubs for later)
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
