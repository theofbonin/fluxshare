# FluxShare — Rust stack recommendations

Status: research, 2026-11-28. Target: tiny native app that logs into Fluxer, joins a voice channel's
LiveKit room, **publishes** a screen/window share (+ that app's audio only) and **watches** other
people's shares (video + audio), with optional LiveKit E2EE. Linux first (Debian 13, GNOME Wayland,
RTX 4070, driver 595.112), Windows later.

All versions below were checked on crates.io on 2026-11-28. Source of the LiveKit / ashpd /
pipewire crates was read directly (not just docs).

---

## 0. TL;DR

| Concern | Pick |
|---|---|
| WebRTC / SFU | `livekit` 0.12.1 (pulls `libwebrtc` 0.4.2 → `webrtc-sys` 0.3.55, prebuilt libwebrtc download) |
| Token | **None needed** — Fluxer's gateway `VOICE_SERVER_UPDATE` already gives `{token, endpoint, e2ee_key}`. Skip `livekit-api`. |
| E2EE | `KeyProvider::with_shared_key`, `ratchet_window_size = 8`, PBKDF2, salt `LKFrameEncryptionKey` (matches Fluxer web) |
| Screen capture (Linux) | `ashpd` 0.14.3 (portal ScreenCast, restore token) + `pipewire` 0.10.1 (frames, SHM/memfd BGRx) |
| App-audio capture (Linux) | `pipewire` 0.10.1 — copy Fluxer's `linux-audio-capture` core (napi-free parts) |
| Encode | libwebrtc's built-in NVENC (H.264/H.265/AV1), enabled at build time by `cuda.h` |
| Decode/render (watch) | `NativeVideoStream` → I420 → `I420Buffer::scale` to view size → `i420_to_abgr` → slint `SharedPixelBuffer` |
| Audio playback (watch) | `PlatformAudio` (libwebrtc ADM, PulseAudio API → pipewire-pulse); fallback `NativeAudioStream` + `cpal` |
| GUI | **slint 1.19, software renderer + winit** (measured 20 MB RSS idle vs 110–190 MB for egui/glow on NVIDIA); video via downscaled RGBA `Image` |
| Windows later | `windows-capture` 2.0.1 + process-loopback code copied from `win-process-loopback` |

---

## 1. LiveKit Rust SDK

### Versions (crates.io, 2026-11-28)

| crate | version | notes |
|---|---|---|
| `livekit` | 0.12.1 | high-level Room API; default feature `native` |
| `libwebrtc` | 0.4.2 | safe wrappers (sources, streams, frames, yuv helpers, desktop capturer) |
| `webrtc-sys` | 0.3.55 | cxx bindings + C++ glue (NVENC/VAAPI encoders live here) |
| `webrtc-sys-build` | 0.3.21 | downloads prebuilt libwebrtc |
| `livekit-api` | 0.11.0 | server APIs / access-token minting — **not needed** for this app |
| `livekit-protocol` | 0.9.0 | transitively |

### How libwebrtc is obtained

- `webrtc-sys/build.rs` → `webrtc_sys_build::download_webrtc()` downloads
  `https://github.com/livekit/rust-sdks/releases/download/webrtc-a545de4/webrtc-linux-x64-release.zip`
  (**~156 MB zip**) once into a shared `scratch` dir (outside `target/`, survives `cargo clean`).
- Override with `LK_CUSTOM_WEBRTC=/path/to/webrtc` (self-built; building libwebrtc from source needs
  tens of GB and lots of RAM — do **not** do that on the test machine).
- Prebuilt is built with Chromium's hermetic libc++ (`use_custom_libcxx=true`), `rtc_use_h264=true`
  (OpenH264 + ffmpeg decoder, symbols prefixed `LK_`), `enable_libaom=true`, `rtc_use_pipewire=true`.
- The C++ glue (`webrtcsys-cxx`) is compiled locally with `cc` — this is the heaviest part of a build
  (a few hundred MB–1.5 GB RAM). Build with `CARGO_BUILD_JOBS=2` here.

### Debian build deps (webrtc-sys + livekit)

Checked with `dpkg-query` on the test machine:

```
# already installed: build-essential clang pkg-config libglib2.0-dev libx11-dev libxext-dev libgl-dev
sudo apt install \
  libssl-dev \                     # only if using native-tls; skip with rustls features
  libva-dev \                      # enables VAAPI H.264 encoder code path (dlopened; harmless on NVIDIA)
  libdrm-dev libgbm-dev \          # desktop_capturer lazy-loads drm/gbm (headers not strictly needed)
  libxfixes-dev libxdamage-dev libxrandr-dev libxcomposite-dev   # X11 capturer (lazy-loaded)
```

`webrtc-sys` only needs headers for glib/gio (pkg-config), and lazy-loads (`dlopen`) drm, gbm,
X11*, va, cuda, nvcuvid — so the final binary does not hard-link them.

### Publishing a screen-share track from raw frames

```rust
use livekit::prelude::*;
use livekit::options::{TrackPublishOptions, VideoCodec, VideoEncoding};
use livekit::webrtc::video_source::{native::NativeVideoSource, RtcVideoSource, VideoResolution};
use livekit::webrtc::video_frame::{I420Buffer, VideoFrame, VideoRotation};
use livekit::webrtc::native::yuv_helper;

let source = NativeVideoSource::new(VideoResolution { width: w, height: h }, /*is_screencast*/ true);
let track  = LocalVideoTrack::create_video_track("screen", RtcVideoSource::Native(source.clone()));
room.local_participant().publish_track(LocalTrack::Video(track), TrackPublishOptions {
    source: TrackSource::Screenshare,
    video_codec: VideoCodec::H264,            // NVENC path; VP8 is the default (software)
    video_encoding: Some(VideoEncoding { max_bitrate: 6_000_000, max_framerate: 30.0 }),
    simulcast: false,                         // screen share: one layer saves CPU/RAM
    video_encoder: VideoEncoderBackend::Nvenc,// Auto/Software/Hardware/Nvenc/Vaapi; falls back with a warning
    // degradation_preference: None => MaintainResolution for Screenshare (good for text)
    ..Default::default()
}).await?;

// per frame (PipeWire BGRx == libyuv "ARGB" byte order B,G,R,X):
let mut buf = I420Buffer::new(w, h);
let (sy, su, sv) = buf.strides();
let (y, u, v) = buf.data_mut();
yuv_helper::argb_to_i420(bgrx, stride, y, sy, u, su, v, sv, w as i32, h as i32);
source.capture_frame(&VideoFrame { rotation: VideoRotation::VideoRotation0, timestamp_us: 0, buffer: buf, frame_metadata: None });
```

- Buffer types: `I420Buffer`, `I420ABuffer`, `I422Buffer`, `I444Buffer`, `I010Buffer`, `NV12Buffer`,
  `NativeBuffer`. Helpers in `livekit::webrtc::native::yuv_helper`: `argb_to_i420`, `abgr_to_i420`,
  `argb_to_nv12`, `abgr_to_nv12`, `nv12_to_i420`, `i420_to_{argb,bgra,abgr,rgba}`, …
- `NativeBuffer::from_dmabuf` exists but is **Jetson-only** (NV12/YUV420M NvBufSurface); it is not a
  zero-copy path for desktop NVIDIA. The desktop NVENC encoder calls `ToI420()` and uploads via CUDA,
  so plan on one CPU BGRx→I420 conversion per frame (libyuv, SIMD: ~2–4 ms for 1080p on one core).
- `TrackSource` variants: `Camera, Microphone, Screenshare, ScreenshareAudio`.
- `TrackPublishOptions` fields (0.12.1): `video_encoding, audio_encoding, video_codec, dtx, red,
  simulcast, simulcast_layers, source, stream, preconnect_buffer, frame_metadata_features,
  video_encoder, scalability_mode, degradation_preference`.
- Fluxer web uses for screen share: `maxFramerate 30`, bitrate ceiling from settings, `dynacast: true`,
  `adaptiveStream: false`. Mirror that.

### Hardware encoding (NVENC / VAAPI)

Compiled into `webrtc-sys` C++ glue **at build time, Linux x86_64/aarch64 only**:

- **NVENC**: enabled if `$CUDA_HOME/include/cuda.h` exists (default `CUDA_HOME=/usr/local/cuda`).
  Encoders: H.264, H.265, AV1 (+ NVDEC decoders H.264/H.265). `libcuda`/`libnvcuvid` are dlopened.
  Runtime libs already installed here (`libcuda1`, `libnvidia-encode1`, `libnvcuvid1` 595.112).
  Only the **header** is needed. Avoid `apt install nvidia-cuda-dev` (2.5 GB installed). Instead get
  just the header, e.g. NVIDIA's small `cuda_cudart` redist tarball
  (`developer.download.nvidia.com/compute/cuda/redist/cuda_cudart/linux-x86_64/`), extract
  `include/cuda.h` into e.g. `~/.local/cuda/include/` and build with `CUDA_HOME=~/.local/cuda`.
  The build prints `cargo:warning=cuda.h not found; building without … NVidia` if missing — check for it.
- **VAAPI**: enabled if `pkg-config libva` resolves (`libva-dev`). H.264 only. Irrelevant on NVIDIA
  unless `nvidia-vaapi-driver` is used; NVENC is better.
- Runtime selection: per-track `TrackPublishOptions.video_encoder` (`VideoEncoderBackend`), or env
  `LIVEKIT_PREFERRED_HW_ENCODER=nvenc|vaapi`. Falls back to software if unavailable.
- **Windows: no NVENC/VAAPI in webrtc-sys** (only commented-out VAAPI) → software OpenH264/VP8/VP9/AV1.
- Codec choice: H.264 via NVENC = lowest CPU. Viewers on Fluxer web all decode H.264. AV1 (NVENC on
  RTX 40xx) gives better quality per bit but costs viewers decode CPU.

### E2EE

```rust
use livekit::e2ee::{E2eeOptions, EncryptionType, key_provider::{KeyProvider, KeyProviderOptions}};

let kp = KeyProvider::with_shared_key(
    KeyProviderOptions { ratchet_window_size: 8, ..Default::default() }, // salt + PBKDF2 are defaults
    e2ee_key.as_bytes().to_vec(),   // the string from VOICE_SERVER_UPDATE.e2ee_key, raw UTF-8 bytes
);
let mut opts = RoomOptions::default();
opts.encryption = Some(E2eeOptions { encryption_type: EncryptionType::Gcm, key_provider: kp });
// (RoomOptions.e2ee is deprecated in 0.12 — use .encryption)
```

Compatibility with Fluxer web (vendored `livekit-client`, `fluxer_app/pkgs/livekit-client`):

| param | Fluxer web (JS) | Rust default | action |
|---|---|---|---|
| key type | shared key, `setKey(string)` → PBKDF2 key material | `KeyDerivationAlgorithm::PBKDF2` | match |
| salt | `LKFrameEncryptionKey` | `DEFAULT_RATCHET_SALT = "LKFrameEncryptionKey"` | match |
| PBKDF2 | SHA-256, 100 000 iters, AES-GCM 128 | same in libwebrtc frame cryptor | match |
| ratchet window | **8** | 16 | **set 8** (only matters when ratcheting) |
| key ring | 16 | 16 | match |
| failure tolerance | -1 | -1 | match |

Note: if the JS side ever switches to `setKey(ArrayBuffer)` it uses **HKDF** → then set
`key_derivation_algorithm: HKDF`. Verify interop early with a 2-party test (Rust publisher, web viewer).

### Receiving (watching shares)

```rust
use livekit::webrtc::{video_stream::native::NativeVideoStream, audio_stream::native::NativeAudioStream};
// RoomEvent::TrackSubscribed { track: RemoteTrack::Video(t), publication, participant }
let mut stream = NativeVideoStream::new(t.rtc_track(), Some(1)); // queue 1 = drop stale frames
while let Some(frame) = stream.next().await {          // futures::StreamExt
    let i420 = frame.buffer.to_i420();
    // convert to RGBA for the GUI (libyuv "ABGR" == bytes R,G,B,A):
    yuv_helper::i420_to_abgr(y, sy, u, su, v, sv, &mut rgba, w*4, w as i32, h as i32);
    // hand `rgba` (or the I420 planes) to the GUI thread, request repaint
}
```

- Keep queue size 1 so the decoder never piles frames in RAM. Reuse the RGBA `Vec` (double buffer).
- Scale in YUV to the view size before converting (`i420.scale(w, h)`), see §4.
- Memory per 1080p stream: I420 ≈ 3 MB, full-size RGBA ≈ 8 MB (≈ 2 MB at 960×540).
- Request lower layers when the view is small (`RemoteTrackPublication::set_video_dimensions` /
  quality), so the SFU sends less and the decoder works less.

### Audio playback of remote tracks

Option A (simplest, recommended): `livekit::PlatformAudio::new()?` — enables libwebrtc's Audio
Device Module; remote audio tracks are mixed and played automatically (Linux: PulseAudio API → works
on pipewire-pulse; Windows: WASAPI). Select output with `set_playout_device`. Dropping it disables
the ADM. Caveat to verify in a test: that creating it doesn't open the mic unless a track uses
`rtc_source()`.

Option B (manual): `NativeAudioStream::new(track.rtc_track(), 48000, 2, None)` yields
`AudioFrame { data: i16 PCM, sample_rate, num_channels, samples_per_channel }` → ring buffer →
`cpal` 0.17 output stream (or a `pipewire` playback stream, since `pipewire` is already a dependency
on Linux). Gives per-user volume, more code.

### Publishing app audio

```rust
use livekit::webrtc::audio_source::{native::NativeAudioSource, AudioSourceOptions, RtcAudioSource};
let src = NativeAudioSource::new(AudioSourceOptions { echo_cancellation: false, noise_suppression: false, auto_gain_control: false },
                                 48000, 2, 100 /* queue ms, multiple of 10 */);
let track = LocalAudioTrack::create_audio_track("screen-audio", RtcAudioSource::Native(src.clone()));
publish_track(LocalTrack::Audio(track), TrackPublishOptions { source: TrackSource::ScreenshareAudio, dtx: false, ..Default::default() })
// feed 10 ms chunks of i16 interleaved: src.capture_frame(&AudioFrame { … }).await
```

### Memory footprint (estimates — confirm with a test build)

- libwebrtc static lib adds ~20–35 MB to the stripped binary.
- Connected, idle: ~40–70 MB RSS (threads, SSL, peer connections).
- Publishing 1080p30: + ~30–60 MB (capture/I420 buffers, encoder; NVENC keeps most state in VRAM,
  but the CUDA context costs ~20–40 MB host RSS). Software VP8/AV1 encoders use more.
- Each watched 1080p stream: + ~20–40 MB (jitter buffer, decoder, RGBA copy).

### Alternative: libwebrtc's own DesktopCapturer

`libwebrtc::desktop_capturer::DesktopCapturer` (Linux prebuilt has `rtc_use_pipewire=true`) can do
the portal + PipeWire capture itself (`DesktopCaptureSourceType::{Screen, Window, Generic}`,
`set_include_cursor`, returns BGRA `DesktopFrame`). Needs a GLib main loop (`livekit` feature
`glib-main-loop`). Fewer deps, but: no persisted restore token across restarts, polling
`capture_frame()`, less control of formats/DMA-BUF, no access to the portal stream's metadata.
Good for a first prototype; use ashpd + pipewire for the real thing (we need `pipewire` for audio
anyway).

---

## 2. Linux Wayland capture (ashpd + pipewire-rs)

### Debian packages (currently missing on the test machine)

```
sudo apt install libpipewire-0.3-dev libspa-0.2-dev libclang-dev
```
(+ `libfontconfig-dev` for slint, see §4.)
(`pipewire` crate uses bindgen → needs `libclang-dev`; `clang` and `pkg-config` are already
installed. Runtime `pipewire 1.4.2`, `pipewire-pulse`, `xdg-desktop-portal-gnome 48` are installed.
`ashpd` is pure Rust over zbus — no system deps.)

### Flow

1. `Screencast::new()` → `create_session(CreateSessionOptions::default())`
2. `select_sources(&session, SelectSourcesOptions::default()
      .set_sources(SourceType::Monitor | SourceType::Window)   // user picks screen or window
      .set_cursor_mode(CursorMode::Embedded)                     // or Metadata to draw it yourself / Hidden
      .set_persist_mode(PersistMode::ExplicitlyRevoked)           // keep permission
      .set_restore_token(saved_token.as_deref()))`                // skip picker next time
3. `start(&session, None, StartCastOptions::default()).await?.response()?` → `Streams`:
   `streams()[0].pipe_wire_node_id()`, `.size()`, `.source_type()` (Monitor/Window),
   and `restore_token()` — **save it to disk** (single-use: every Start returns a new one).
4. `open_pipe_wire_remote(&session, Default::default())` → `OwnedFd`.
5. On a dedicated thread: `pw::init()`, `MainLoopRc::new`, `ContextRc::new`,
   `context.connect_fd_rc(fd, None)`, `StreamBox::new(&core, "fluxshare", props{MEDIA_TYPE=Video,
   MEDIA_CATEGORY=Capture, MEDIA_ROLE=Screen})`, connect to `node_id` with
   `StreamFlags::AUTOCONNECT | MAP_BUFFERS`.
6. EnumFormat param: `VideoFormat::BGRx` (+ `BGRA`, `RGBx`, `RGBA`), size range, framerate range
   `0/1..=60/1` (portal streams are variable-rate: frames only arrive on damage).
7. Buffers param: request `SPA_DATA_MemFd | SPA_DATA_MemPtr` (SHM) — **not DmaBuf** — because the
   encoder path needs CPU I420 anyway. GNOME/Mutter then does the GPU→CPU copy itself (efficient).
   DMA-BUF would only pay off with a zero-copy CUDA import into NVENC, which LiveKit's encoder does
   not support. If DMA-BUF is ever wanted: advertise `VideoModifier` and import via EGL/GBM.
8. `process` callback: `dequeue_buffer()` → `datas[0].data()` + `chunk().stride()`; skip buffers whose
   `chunk().size()==0` or that carry the `SPA_META_Header` corrupted flag; convert
   `argb_to_i420` → `NativeVideoSource::capture_frame`. Do the conversion on this thread
   (no extra copy), drop frames if > 30 fps to match `max_framerate`.
9. Window shares can change size: watch `param_changed`, re-create the `I420Buffer` on size change
   (NativeVideoSource adapts; the resolution passed at creation is just a hint).

### Code sketch (portal → pipewire → livekit)

```rust
// Cargo: ashpd = { version = "0.14.3", default-features = false, features = ["tokio", "screencast"] }
//        pipewire = "0.10.1"
use ashpd::desktop::{PersistMode, screencast::*};
use pipewire as pw;
use pw::{properties::properties, spa};

async fn start_share(token: Option<String>, video: NativeVideoSource) -> ashpd::Result<String> {
    let proxy = Screencast::new().await?;
    let session = proxy.create_session(Default::default()).await?;
    proxy.select_sources(&session, SelectSourcesOptions::default()
        .set_sources(SourceType::Monitor | SourceType::Window)
        .set_cursor_mode(CursorMode::Embedded)
        .set_persist_mode(PersistMode::ExplicitlyRevoked)
        .set_restore_token(token.as_deref())).await?;
    let streams = proxy.start(&session, None, Default::default()).await?.response()?;
    let node = streams.streams()[0].pipe_wire_node_id();
    let new_token = streams.restore_token().unwrap_or_default().to_owned();
    let fd = proxy.open_pipe_wire_remote(&session, Default::default()).await?;
    std::thread::spawn(move || pw_video_thread(fd, node, video)); // keep `session` alive until stop
    Ok(new_token)
}

fn pw_video_thread(fd: std::os::fd::OwnedFd, node: u32, video: NativeVideoSource) -> Result<(), pw::Error> {
    pw::init();
    let ml = pw::main_loop::MainLoopRc::new(None)?;
    let ctx = pw::context::ContextRc::new(&ml, None)?;
    let core = ctx.connect_fd_rc(fd, None)?;
    let stream = pw::stream::StreamBox::new(&core, "fluxshare", properties! {
        *pw::keys::MEDIA_TYPE => "Video", *pw::keys::MEDIA_CATEGORY => "Capture", *pw::keys::MEDIA_ROLE => "Screen" })?;
    let mut fmt = spa::param::video::VideoInfoRaw::default();
    let _l = stream.add_local_listener_with_user_data(())
        .param_changed(move |_, _, id, p| { /* parse VideoInfoRaw into fmt when id == Format */ })
        .process(move |s, _| {
            let Some(mut b) = s.dequeue_buffer() else { return };
            let d = &mut b.datas_mut()[0];
            let (stride, size) = (d.chunk().stride(), d.chunk().size());
            if size == 0 { return; }
            if let Some(px) = d.data() {
                /* argb_to_i420(px, stride as u32, …) → video.capture_frame(&frame) */
            }
        })
        .register()?;
    // build EnumFormat pod: MediaType=Video, Subtype=Raw, VideoFormat=Choice[BGRx,BGRA,RGBx,RGBA],
    // Size=Range, Framerate=Range(0/1..60/1)  (see pipewire-rs examples/streams.rs)
    let params = [/* serialized format pod */];
    stream.connect(spa::utils::Direction::Input, Some(node),
        pw::stream::StreamFlags::AUTOCONNECT | pw::stream::StreamFlags::MAP_BUFFERS, &mut params)?;
    ml.run();
    Ok(())
}
```

(`ashpd` 0.14 moved to option structs — `CreateSessionOptions`, `SelectSourcesOptions`,
`StartCastOptions`, `OpenPipeWireRemoteOptions`; older blog examples with positional args won't
compile.)

### Per-application audio capture (share only the shared window's app audio)

How Fluxer does it (`fluxer_desktop/native/linux-audio-capture`, pipewire 0.10.1):
- Watches the PipeWire registry; matches `Stream/Output/Audio` nodes by `application.process.id`
  (also binary / display name / prefix rules, include/exclude, ignores its own process).
- Creates a private virtual sink (`support.null-audio-sink`, `node.virtual=true`) / a capture stream
  with `stream.capture.sink=true`, and **links** the matching app's output ports to it
  (`link-factory`, FL/FR/mono port pairing), then reads f32 PCM from it. The app still plays to the
  speakers normally (links are additive).
- Output: interleaved f32 48 kHz stereo → convert to i16 10 ms chunks → `NativeAudioSource`.

Finding the PID of the shared window on GNOME Wayland is the hard part: the portal does **not**
return a PID. Fluxer's `linux-portals` uses `org.gnome.Shell.Eval` (blocked on stock GNOME 41+
unless unsafe-mode), KWin scripting, or X11 `_NET_WM_PID` (XWayland windows only). Practical plan:
1. Show a small "Share audio from:" dropdown listing current PipeWire audio streams
   (`application.name` + `application.process.id`), preselecting the entry whose name fuzzy-matches
   the portal window title / app id if available.
2. If the window is XWayland, try `_NET_WM_PID` (via `x11rb`).
3. Include the PID's process tree (browsers/Electron play audio from child processes).

Reuse: the napi-free modules `src/pipewire/*`, `routing.rs`, `direct_buffer.rs`,
`pipewire_bridge.rs`, `audio_contract.rs`, `self_identity.rs` (~1.6 k lines) depend only on
`pipewire` and `fluxer_rt_thread` (path crate, only `libc`/`windows`). **Copy them** into a
`fluxshare-audio` module; drop `lib.rs` (napi glue). Using the crate as a path dependency would drag
in `napi`/`napi-build` (its `build.rs` calls `napi_build::setup()`) and the `cdylib` crate type.
License is AGPL-3.0-or-later → FluxShare must be AGPL-compatible if code is copied.

---

## 3. Windows (later)

- **Video**: `windows-capture` 2.0.1 (Windows.Graphics.Capture, Win10 1903+), monitor or window,
  callback gives BGRA frames (`frame.buffer()`), optional cursor/border control. Feed
  `argb_to_i420` → `NativeVideoSource` exactly like Linux. Picker: enumerate
  `Monitor::enumerate()` / `Window::enumerate()` in our own GUI (no system picker).
- **App audio**: Windows process loopback (`ActivateAudioInterfaceAsync` with
  `AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK`, include process tree; Win10 2004 / build 19041+).
  Fluxer's `win-process-loopback` (~2.8 k lines, `windows` 0.62) implements it incl. `pidFromHwnd`,
  `resolveAudioRootPid`, session mixer fallback. Same story: copy the non-napi parts
  (`lib.rs` has 41 napi references mixed in → needs some untangling), plus `fluxer_sample_pool`.
  Window → PID is easy on Windows (`GetWindowThreadProcessId`).
- **Encoding**: webrtc-sys has no Windows HW encoder → software (OpenH264/VP8). Accept, or later add
  pre-encoded frames via `NativeVideoSource::new_encoded` + `capture_encoded_frame` with our own
  NVENC (Fluxer's `hardware-encoder` only *probes* NVENC; it doesn't encode).
- **Playback**: `PlatformAudio` uses WASAPI — no change.

---

## 4. GUI

Requirements: login form, server list, channel list, share button, **plus a video view for watched
shares**, low idle RAM, Wayland + Windows.

Measured on the test machine (release, `opt-level="s"`, thin LTO, stripped; tiny window with a text
input, 2-item list and a button; idle after 6 s; GNOME Wayland, NVIDIA 595; test projects in the
session scratchpad):

| toolkit (config) | binary | RSS | PSS | private dirty | native Wayland |
|---|---|---|---|---|---|
| fltk-rs 1.5 (`fltk-bundled`) | 1.0 MB | 13 MB | 3 MB | 2 MB | **no** — bundled lib is X11 → runs via XWayland |
| **slint 1.19 (`backend-winit` + `renderer-software`)** | 15 MB | **20–22 MB** | 14 MB | 12 MB | yes |
| egui/eframe 0.37 (`glow`, NVIDIA EGL) | 7 MB | 108–188 MB | 62 MB | 32–75 MB | yes |
| egui/eframe 0.37 (`glow`, forced Mesa llvmpipe) | 7 MB | 120 MB | — | — | yes |

Not built (heavier by design, not worth the RAM/compile here): iced 0.14 (wgpu → Vulkan driver,
expect ≥ egui/glow; last release Dec 2025), gtk4-rs 0.11 (GTK + GL renderer, typically 40–90 MB,
needs `libgtk-4-dev`; Windows bundling heavy), egui + wgpu (Vulkan, > glow).

Takeaway: **any GPU-rendered toolkit pays ~90–170 MB for the NVIDIA GL/EGL driver**. CPU-rendered
toolkits (slint software, fltk) stay ~15–20 MB.

| toolkit | Wayland | Windows | video view | notes |
|---|---|---|---|---|
| **slint (software renderer)** | yes (winit + softbuffer, SHM) | yes | `slint::Image::from_rgba8(SharedPixelBuffer)` set on an `Image` element each frame | declarative `.slint` UI, partial redraws, ~0 idle CPU. License GPLv3 / royalty-free / commercial (GPLv3 is fine for an AGPL app). Build needs `libfontconfig-dev`. |
| fltk-rs | XWayland only (unless building FLTK 1.4 from source with Wayland+cairo+pango dev libs) | yes | `draw::draw_image` RGB blit | smallest, dated look; Linux build needs many X/pango/cairo `-dev` packages |
| egui/eframe + glow | yes | yes | `TextureHandle::set` (GPU scales) | easiest video + UI code, but ~100+ MB more RAM on NVIDIA |
| iced / gtk4 | yes | yes / painful | image handle / GdkTexture | heavier |

**Recommendation: slint with the software renderer.** Lowest RAM that is native on both Wayland
and Windows; GPU-free also means no GL context competing with the CUDA/NVENC context.

Watching with a CPU renderer — keep it cheap:
1. Decode task gets the I420 frame (`NativeVideoStream`, queue 1).
2. Scale **in YUV** to the on-screen size first: `i420.scale(view_w, view_h)` (libyuv, SIMD) —
   1080p→~960×540 costs ~1 ms and shrinks every later step 4×.
3. `yuv_helper::i420_to_abgr` into a reused `SharedPixelBuffer<Rgba8Pixel>` (RGBA byte order).
4. `slint::invoke_from_event_loop(move || ui.set_frame(Image::from_rgba8(buf)))`; the software
   renderer then blits without scaling.
Memory per watched stream at 960×540: ~2 MB RGBA ×2 (double buffer) + ~0.8 MB I420 — negligible
next to libwebrtc's jitter buffer/decoder. Fullscreen 1080p: ~8 MB ×2. CPU at 30 fps ≈ a few %
of one core. If CPU ever matters more than RAM, switching the view to egui/glow is a contained change
(only the GUI layer).

---

## 5. Fluxer native crates — reuse?

| crate | what it is | verdict |
|---|---|---|
| `linux-portals` | napi addon: GlobalShortcuts, Background, Settings (color scheme), LauncherEntry, session-lock monitor, window→PID via GNOME Shell Eval / KWin / X11. **No ScreenCast.** | Not needed for capture (use `ashpd`). Maybe copy `gnome_shell.rs`/`x11.rs` PID helpers later. Not usable as a path dep (napi build script, `cdylib`). |
| `hardware-encoder` | napi addon that only **probes** NVENC (dlopens libcuda/libnvidia-encode, opens a session, lists codecs). No encoding. | Not useful — libwebrtc already does NVENC on Linux. Could borrow the probe to show "HW encoding: on/off" in the UI. |
| `linux-audio-capture` | per-app PipeWire audio capture (routing by PID, virtual sink + links) | **Copy** napi-free modules (see §2). |
| `win-process-loopback` | WASAPI process loopback | **Copy/untangle later** for Windows (see §3). |

All are AGPL-3.0-or-later, edition 2024.

---

## 5b. Debian packages still missing (Fluxer itself is a Flatpak, so no -dev libs came with it)

Checked with `dpkg-query` on 2026-11-28. Already present: `build-essential clang pkg-config
libglib2.0-dev libx11-dev libxext-dev libgl-dev`, runtime `pipewire pipewire-pulse
xdg-desktop-portal-gnome libcuda1 libnvidia-encode1 libnvcuvid1`.

```
# required
sudo apt install libpipewire-0.3-dev libspa-0.2-dev libclang-dev libfontconfig-dev
# recommended (webrtc-sys optional code paths / lazy-loaded capturer libs)
sudo apt install libva-dev libdrm-dev libgbm-dev libxfixes-dev libxdamage-dev libxrandr-dev libxcomposite-dev
# only if using native-tls instead of rustls
sudo apt install libssl-dev
# NVENC: NOT nvidia-cuda-dev (2.5 GB). Just place cuda.h under $CUDA_HOME/include (see §1).
```
Remote-audio playback through `PlatformAudio` uses the PulseAudio client lib at runtime
(`libpulse0`, present via pipewire-pulse); `cpal` instead would need `libasound2-dev`.

---

## 6. Cargo.toml

```toml
[package]
name = "fluxshare"
version = "0.1.0"
edition = "2024"
license = "AGPL-3.0-or-later"   # if Fluxer code is copied

[dependencies]
livekit = { version = "0.12.1", default-features = false, features = ["native", "rustls-tls-webpki-roots"] }
tokio = { version = "1.54", features = ["rt-multi-thread", "macros", "sync", "time"] }
futures-util = "0.3"
slint = { version = "1.19", default-features = false, features = ["std", "compat-1-2", "backend-winit", "renderer-software"] }
serde = { version = "1", features = ["derive"] }
serde_json = "1"
# Fluxer HTTP API + gateway websocket:
reqwest = { version = "0.12", default-features = false, features = ["json", "rustls-tls"] }
tokio-tungstenite = { version = "0.27", features = ["rustls-tls-webpki-roots"] }
# optional manual playback instead of PlatformAudio:
# cpal = "0.17"

[target.'cfg(target_os = "linux")'.dependencies]
ashpd = { version = "0.14.3", default-features = false, features = ["tokio", "screencast"] }
pipewire = "0.10.1"

[target.'cfg(windows)'.dependencies]
windows-capture = "2.0.1"
windows = { version = "0.62", features = ["Win32_Media_Audio", "Win32_System_Com", "Win32_UI_WindowsAndMessaging"] }

[profile.release]
opt-level = "s"
lto = "thin"
codegen-units = 1
strip = true
panic = "abort"
```

(Check `reqwest` / `tokio-tungstenite` / `cpal` exact latest with `cargo search` when scaffolding;
livekit itself already pulls a tungstenite version — reuse the same one to avoid duplicates.)

Build env for NVENC:
```
CUDA_HOME=$HOME/.local/cuda CARGO_BUILD_JOBS=2 cargo build --release
```

---

## 7. Risks

1. **Fluxer P2P mode**: `VOICE_SERVER_UPDATE` can be `{p2p: true, ice_servers}` (mesh, no SFU) for
   small calls — the LiveKit SDK can't join that. Only SFU rooms are supported unless we implement
   Fluxer's mesh signaling.
2. **E2EE interop** must be proven early (ratchet window 8, PBKDF2 from the raw string). Fluxer's
   `livekit-client` is a fork (custom codec exclusions, H.264 HW profiles) — check it doesn't add
   frame-trailer changes.
3. **NVENC only at build time** and only with `cuda.h` present; silent fallback to software if
   missing. Windows has no HW encoder in the SDK.
4. **Window→PID on GNOME Wayland** is not available from the portal → audio-app picker UX needed.
5. **Build cost**: 156 MB libwebrtc download + C++ glue compile; keep `CARGO_BUILD_JOBS=2` here.
   Binary will be ~40–60 MB (libwebrtc ~25–35 MB + slint 15 MB).
6. **libwebrtc RSS floor** (~40–70 MB) dominates total memory — plus the CUDA context when NVENC is
   used (est. 20–40 MB). A GPU GUI would add another ~90–170 MB on NVIDIA — hence slint-software.
7. Fluxer login/gateway protocol (auth, MFA/captcha, voice state update op codes) must be
   re-implemented natively; a captcha on login could force a webview or token-paste fallback.
8. AGPL obligations if copying Fluxer native code.
