# media

LiveKit side of FluxShare (`livekit` 0.12.1, `native` + `rustls-tls-webpki-roots`).
Spec: `docs/protocol-voice-screenshare.md`.

## Build requirements (important)

- **clang ≥ 21 for `webrtc-sys`.** The prebuilt libwebrtc uses Chromium's libc++; Debian 13's
  clang 19 is rejected by `webrtc-sys`'s build script. Chromium's own clang (the exact
  `CR_CLANG_REVISION`, ~70 MB) lives in `tools/clang/` (gitignored). Fetch it with:
  ```sh
  mkdir -p tools/clang && curl -sSL https://commondatastorage.googleapis.com/chromium-browser-clang/Linux_x64/clang-llvmorg-23-init-10931-g20b6ec66-11.tar.xz | tar xJ -C tools/clang
  ```
  Then build with `CXX=$PWD/tools/clang/bin/clang++` (absolute path; `cc` reruns the build
  script whenever `CXX` changes). Best set it once in `.cargo/config.toml`:
  `[env] CXX = { value = "tools/clang/bin/clang++", relative = true }`.
- **NVENC (Linux): compiled in, but lazy.** `vendor/webrtc-sys` (`[patch.crates-io]`) is
  webrtc-sys 0.3.55 with these changes, each marked `FluxShare`:
  1. `build.rs` also finds `cuda.h` in `~/.local/cuda` (headers only; `CUDA_HOME` still wins).
     Without `cuda.h` the build simply has no NVENC (`nvenc_available()` = false).
  2. `video_encoder_factory.cpp`: the NVENC factory is a lazy proxy. Nothing touches CUDA
     until a share asks for `Encoder::Gpu` (`fluxshare_nvenc_probe/enable`, called from
     `share.rs`); each NVENC encoder owns its own factory, so the CUDA context lives exactly
     as long as the encoder. NVENC uses NVENC-chosen H.264 levels (SDP's 3.1 rejected 1080p60).
  3. `video_decoder_factory.cpp`: upstream's NVDEC factory only with `LK_ENABLE_NVDEC` (it kept a
     CUDA context, +150 MB, in every process). Hardware decoding is our own lazy decoder instead
     (next section).
  4. `cuda_context.cpp`: `CU_CTX_SCHED_BLOCKING_SYNC` (waiting on the GPU no longer spins).
  `media::tune_allocator()` also sets `CUDA_DEVICE_MAX_CONNECTIONS=1` and
  `CUDA_SCALE_LAUNCH_QUEUES=0.25x`, which shrink every CUDA context by ~85 MB VmRSS.
  Result: viewers/idle pay nothing; an NVENC share costs ~+110 MB VmRSS while it runs (1080p60
  publisher peak 257 → 179 MB with the tuned environment), and ~+25-30 MB stays after it ends
  (CUDA driver state from `cuInit`, cannot be undone).
- **Windows GPU encoding: Media Foundation, lazy.** `Encoder::Gpu` on Windows uses
  `src/windows/fluxshare_mf_encoder.cpp`: the first hardware H.264 encoder MFT (NVIDIA, AMD,
  Intel) that accepts the settings, low-latency CBR, Constrained Baseline, no B-frames,
  keyframes on request, NV12 input in system memory. Registered in `video_encoder_factory.cpp`
  as the `Hardware` backend, offered only while a share wants it (`fluxshare_mfenc_probe/enable`;
  the probe only enumerates MFTs). Wrapped in libwebrtc's software fallback: if the MFT fails
  (init or mid-stream) the share continues in OpenH264; no frames at all still republishes in
  VP8. Memory cost not measured yet; not yet run on real Windows.

## Hardware video decoding (opt-in)

`media::set_hw_decode(true)` (app setting "Hardware video decoding", off by default):
H.264/VP8 streams watched from then on are decoded on NVDEC (Linux,
`vendor/webrtc-sys/src/nvidia/fluxshare_nvdec.cpp`), or H.264 via Media Foundation + D3D11/DXVA
(Windows, `src/windows/fluxshare_mf_decoder.cpp`, so far tested only under Wine). Each decoder
sits in libwebrtc's software-fallback wrapper, so any failure switches to libvpx/FFmpeg. The GPU
is touched only while such a watch runs. Linux cost: ~+60 MB PSS / ~+110 MB VmRSS while
watching, ~+29 MB VmRSS left after the first one. Saves 55-75 % of the decode thread's CPU.
`media::hw_decode_available()`, `WatchHandle::video_decoder()`. Measurements and options
(VA-API, Vulkan, CUDA tuning): `docs/gpu-decoding.md`.

## PipeWire symbol clash (app must call `media::init_pipewire()`)

libwebrtc.a contains weak `pw_*` stubs (its dlopen shim for the portal capturer). In any binary
that links this crate they replace libpipewire's real `pw_init`, `pw_stream_*`, … and segfault
until loaded. `media::init_pipewire()` loads them (`webrtc::InitializePipeWire()`); after that,
the pipewire crate works normally. **The app must call it at startup, before the capture crate
touches PipeWire.** `media`'s own playback calls it too.

## Allocator tuning (app should call `media::tune_allocator()`)

First thing in `main`: glibc `mallopt(M_ARENA_MAX, 2)` + fixed `M_MMAP_THRESHOLD` 256 KiB, so
big buffers (VP8 encoder state, frames) go back to the OS when freed. No-op off Linux/glibc.
Measured in `docs/reviews/perf-media.md` #4 (viewer peak 47 → 43 MB).

## API (vs ARCHITECTURE.md)

Same shape, with these refinements:
- `Call::connect(&str, &str, Option<String>)`: trailing `/` is stripped from the endpoint;
  E2EE uses the legacy `RoomOptions::e2ee` field (no data-channel encryption), shared key = raw
  UTF-8 bytes, ratchet window 0, failure tolerance -1, PBKDF2 with the default salt.
- `Call::identity()` added (our own LiveKit identity).
- `Call::watch(&str)` fails if the participant is not in the room. It subscribes to the
  screen-share video (not names containing `.candidate.`) and audio (source
  `screen_share_audio` or names `screenaudio`/`screenshareaudio`/`systemaudio`), and to ones
  published later. **Drop the `WatchHandle` to unsubscribe.**
- `WatchHandle::next_frame()` is `async` and returns `Option<WatchFrame>` (`None` once the
  participant left or the call ended). A `WatchFrame` holds I420 already scaled to the target
  size; `write_rgba(dst, stride)` converts straight into the GUI's pixel buffer (RGBA byte
  order). That avoids an extra RGBA copy, and frames the GUI never takes are never converted.
- `WatchHandle::set_video_paused(bool)`: for a hidden watch view. Disables the remote video
  track (the SFU stops forwarding: no download, decode or scaling); audio keeps playing;
  `next_frame` just waits. Resuming takes a moment (keyframe).
- `WatchHandle::set_target_size(w, h)`: max size, aspect kept, never upscaled; 0x0 (the
  default) = source size. `set_volume(f32)`: 1.0 = unchanged. `audio_level()` added (peak of the
  last 10 ms, before volume; used by the test, handy for a "has audio" indicator).
- `ShareOptions { width, height, fps, max_bitrate, with_audio, encoder }`: `Default` = 1280x720@30
  VP8 (free tier). `encoder: Encoder::{Vp8, H264, Nvenc, Auto}` (H264 = OpenH264 software; Nvenc =
  Linux only, offer it only if `media::nvenc_available()`; Auto = `Encoder::resolve`: VP8 up to
  1280x720, NVENC above that if available, else VP8). Falls back to VP8 if NVENC fails to
  probe, or if any participant advertised (codec negotiation) that it cannot decode H.264.
  Mid-share: with a non-VP8 encoder the outbound stats are read every 2 s; if no frame was
  encoded in 2 consecutive samples while frames were pushed and the layer was active (e.g. NVENC
  `nvEncInitializeEncoder` failing, which used to give viewers a black stream), the same source
  is published again as a VP8 track, then the broken track is unpublished and the NVENC guard
  dropped (`Published::fallback_to_vp8`). The `ShareHandle` keeps working; `encoder()` = VP8.
  `ShareHandle::encoder()` = the encoder in use (from the encoder stats after ~2 s; show this). `max_bitrate: 0` = Fluxer's formula (720p30 3 Mbps, 1080p30 4.5 Mbps, cap 9 Mbps).
  Frames larger than width x height are scaled down (aspect kept). Frames arriving faster than
  `fps` are dropped before conversion.
- `VideoFrame.format: PixelFormat::{Bgrx, Bgra, Nv12}`. `Nv12` = Y plane then interleaved UV,
  same `stride` (e.g. from a GPU video processor); skips the RGB → YUV conversion.
- Pacing: frames are accepted on a 1/fps grid, up to 0.45 interval early, so a source already
  paced to `fps` (with jitter) loses nothing; the long-run rate stays ≤ fps.
- Output size changes (window resize, different source size) take effect only after the new
  size has been stable 500 ms; meanwhile frames are scaled into the old size. Each size change
  re-creates libvpx (25-55 MB calloc + keyframe). ARGB downscales of ≤2x use bilinear (cheaper
  than box), bigger ones box.
- `ShareHandle::has_viewers()` / `viewers()` (a `tokio::sync::watch::Receiver<bool>`): whether
  dynacast keeps our encoding on (polled every 500 ms). The SFU turns it off ~10 s after the
  last viewer leaves (or after publishing with nobody watching). While `false`, `push_video`
  converts only one frame per second (unless a self-preview is on); the app may also pause
  capture. Audio keeps flowing.
- `ShareHandle::preview(max_fps) -> PreviewHandle`: self-preview tap on the frames being
  published (exact encoded size/crop/cursor, no SFU round trip). While the handle lives, at most
  `max_fps` frames are scaled to `set_target_size` and offered through `next_frame()` (a
  `WatchFrame`, latest only). Drop it to stop; when off the cost is one atomic load per frame.
- Remote audio is **not** played via `PlatformAudio`: that opens the microphone and has no
  per-stream volume. Each watched stream gets its own PipeWire playback stream (Linux) or
  WASAPI shared-mode stream on the default device, reopened when it changes (checked every
  second) or disappears (Windows).
- Codec negotiation (`fluxer.rtc.codec-negotiation.v1`): op 1 on connect, on participant
  active and on reconnect, plus one reply per identity. Decode and encode VP8/H.264.
  Remote advertisements only matter at share start (H.264 → VP8 if someone cannot decode
  H.264); no mid-share codec migration.
- Not implemented (per the spec, optional): publication migration, stream previews, op 14.

## Testing

```sh
tools/livekit-server --dev --bind 127.0.0.1 &
cargo run -p media --example loopback                         # E2EE, both clients in one process
cargo run -p media --example loopback -- --wrong-key          # must receive nothing decodable
cargo run -p media --example loopback -- --wrong-key --disable-e2ee  # set_e2ee(false) → plaintext
cargo run -p media --example loopback -- pub --secs 16 &  cargo run -p media --example loopback -- sub
cargo run -p media --example loopback -- --pause    # set_video_paused: no frames while paused
cargo run -p media --example loopback -- --nv12     # NV12 input
cargo run -p media --example loopback -- --src 2560x1440 --out 1920x1080 --fps 60
cargo run -p media --example loopback -- --encoder h264     # or nvenc / auto; pub prints the encoder used
cargo run -p media --example loopback -- --encoder h264 --hwdec  # sub decodes on the GPU; prints the decoder used
cargo run -p media --example loopback -- --encoder nvenc --src 4608x2592 --out 4608x2592 --fps 15 --secs 16
#   NVENC rejects > 4096 px: the share must fall back to VP8 (~7 s) and the sub must pass
```
Measured (debug build, 1920x1080 BGRx in, published at 720p30, watched at 960x540, E2EE on):
about 30 fps received, every frame had the right size and colours, stereo audio arrived (L ≠ R),
and `StreamEnded` fired. Wrong key: 0 frames and silence. VmRSS: publisher ~92 MB (16 MB of it
is the test-pattern buffers), subscriber ~55 MB. CPU: ~25-30 % / ~13 % of one core.

Release build, separate pub/sub processes, after the perf fixes (2026-11-28, busy machine,
load 5-20, so CPU is ±5 points; peak RSS from VmHWM; the test pattern itself costs a memcpy
of the whole source frame per frame):

| | before | after |
|---|---|---|
| 720p30 (1080p src), pub / sub peak RSS | 72-78 / 36-41 MB | 74-77 / 35-36 MB |
| 720p30 pub / sub CPU | 26-52 % / 9-15 % | 28-55 % / 10-17 % (noise) |
| 1080p60 (1440p src), sub frames received | 45 fps | 56 fps (jitter-tolerant pacing) |
| 1080p60 pub / sub peak RSS | 145-163 / 48-57 MB | 146-163 / 44-51 MB |
| No viewer, pub CPU 720p30 / 1080p60 | 12-17 % / 36-39 % | 7-8 % / 17 % (test pattern only) |
| Hidden watch view, sub CPU 720p30 / 1080p60 | 12 % / 48 % (still decoding) | 4 % / 4 % (`set_video_paused`) |

Encoders (2026-11-28, release, separate pub/sub processes, E2EE on, RTX 4070, busy machine
load 6-7; CPU = % of one core over 10 s, includes the test pattern; pub RSS = peak / 3 s after
`stop_share`):

| | VP8 | H.264 OpenH264 | H.264 NVENC |
|---|---|---|---|
| 720p30 pub CPU / RSS | 31 % / 74 → 58 MB | 26 % / 62 → 46 MB | 17 % / 235 → 70 MB |
| 1080p60 pub CPU / RSS | 201 % / 136 → 102 MB | 131 % / 112 → 72 MB | 67 % / 261 → 74 MB |
| sub RSS 720p30 / 1080p60 | 37 / 46 MB | 33 / 38 MB | 37 / 47 MB |

Wrong key with H.264 / NVENC: nothing decodable (E2EE applies).
