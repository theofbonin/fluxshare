# Why the official Fluxer app streams smoothly, and what FluxShare should copy

Status: research, 2026-11-28. Machine: Debian 13, GNOME Wayland (mutter), RTX 4070 proprietary
driver, 2560x1440@120 + 1920x1080@60.

Paths (relative to the Fluxer monorepo, <https://github.com/fluxerapp/fluxer>, and the local cargo registry): `D/` = `fluxer_desktop`, `A/` = `fluxer_app/src/features/voice`,
`R/` = `~/.cargo/registry/src/index.crates.io-*/`, `LW/` = the prebuilt libwebrtc that
webrtc-sys downloaded (`target/*/build/scratch-*/out/livekit_webrtc/livekit/linux-x64-release-webrtc-a545de4/linux-x64-release/`).

## TL;DR

- On the test machine the official app does **no hardware encoding** and has **no special capture
  code**. It uses stock Chromium: the PipeWire screen capturer inside libwebrtc and **software
  VP9** (SVC L1T3) at 1080p30 by default.
- It is smooth because Chromium's capturer asks mutter for **DMA-BUF** buffers. Mutter then only
  does a GPU blit per frame. The GPU→CPU readback happens in Chromium's own process, not on
  GNOME's main thread. We ask for SHM (MemFd/MemPtr), so mutter does a synchronous readback on
  its main thread for every frame. That is the 36–71 % gnome-shell CPU and the mouse stutter.
- That exact capturer (`webrtc::SharedScreenCastStream`, with DMA-BUF, EGL import, damage and
  cursor metadata) is **already compiled into the libwebrtc we link**. It is the cheapest way to
  get the same behaviour.

---

## 1. What the official app does

### 1.1 Capture (Linux)

| Item | Finding | Source |
|---|---|---|
| Chromium switches | Only `VaapiOnNvidiaGPUs` (decode) and `AcceleratedVideoEncoder` on Linux. It disables some throttling features (`IntensiveWakeUpThrottling`, …). It sets **no** PipeWire, DMA-BUF or capture flags. `WebRTCPipeWireCapturer` is on by default in Chromium on Wayland. | `D/src/main/ChromiumRuntime.ts:84-91,278-286`, `D/src/main/PreReadyChromium.ts:53-63` |
| Users can add flags | `~/.config/fluxer-flags.conf` is read at launch | `ChromiumRuntime.ts:249-275` |
| Source picking | Electron `desktopCapturer.getSources` → xdg-desktop-portal. It uses only the first stream. No custom PipeWire code for video (`native/linux-portals` has no screencast). | `D/src/main/DisplayMedia.ts:140-165` |
| getDisplayMedia constraints | `width/height: {ideal}`, `frameRate: {ideal: fps, max: fps}` (default 30). `cursor: 'always'` for monitors, `'never'` for windows. | `A/engine/voice_screen_share_manager/DisplayMediaCapture.ts:28-45`, `A/utils/ScreenShareOptions.ts:136-140` |
| Frame path inside Chromium (libwebrtc, not in this repo) | `SharedScreenCastStream` offers DMA-BUF with the modifiers EGL reports (`EglDmaBuf::QueryDmaBufModifiers`) and falls back to SHM. It imports the DMA-BUF as an EGLImage and reads it back with GL in **its own** thread. It honours the max frame rate (`UpdateScreenCastStreamFrameRate`), can use damage regions, and reads cursor shape/position from `spa_meta_cursor`. Chromium then scales in ARGB and converts the smaller frame to I420 on the CPU. | headers in `LW/include/modules/desktop_capture/linux/wayland/{shared_screencast_stream,egl_dmabuf}.h` |
| Native "zero-copy" | `voice_engine_v2` has errors for "native zero-copy capture/hardware encoder", but nothing uses them on Linux. The `hardware-encoder` addon only **checks** whether NVENC is present. It reports `nativeInputs: ["dmabuf"]` but does not encode. | `packages/voice_engine_v2/src/core/reducers/_zeroCopy.ts`, `D/native/hardware-encoder/src/lib.rs:5,265-270` |

### 1.2 Encoding

| Item | Finding | Source |
|---|---|---|
| HW encode on Linux+NVIDIA | **None.** The app knows this. Its UI text says *"Chromium on Linux does not expose NVIDIA NVENC to WebRTC, and the NVIDIA VA-API bridge … does not support encoding."* Native NVENC is ignored on Linux (`backend === 'nvenc'` → `platform !== 'linux'`). | `A/utils/CodecCapabilityDetector.ts:201-206,214-215,229,268-272` |
| Codec order | `av1, h265, h264, vp9, vp8`. AV1 and HEVC are **opt-in, off by default**. With no hardware H.264, the order becomes `vp9, h264, vp8` (or `vp9, vp8, h264` when clamped). **Result here: software VP9** (libvpx), unless a viewer can't decode it. | `A/utils/ScreenShareCodecSelection.ts:6-8,95-131`, `A/state/VoiceSettings.ts:469` |
| Codec negotiation | Per room, via `fluxer.rtc.codec-negotiation.v1`. It picks the best codec every viewer can decode, so with FluxShare (VP8/H.264 only) watching, it falls back to VP8/H.264. | `ScreenShareCodecSelection.ts:208-239` |
| SVC / simulcast | Never simulcast for screen share. VP9/AV1 use `L1T3` (3 temporal layers) with a software encoder and `L1T1` with a hardware one. | `A/utils/ScreenShareOptions.ts:434-444` |
| Default preset | `streamingMode = 'screenshare'` = 1080p30, `contentHint: 'text'` (the account tier can cap it to 720p). "gaming" = 1440p60 + `motion` (motion only for capture devices). | `VoiceSettings.ts:57,440`, `ScreenShareOptions.ts:101-110,366-380` |
| Degradation | `maintain-resolution` for text/detail and for source resolution. `maintain-framerate` only otherwise. | `ScreenShareOptions.ts:319-328` |
| Bitrate | `max(rung floor, 0.02 bit/px/frame)`, for example 1080p30 = 4.5 Mbps. `priority`/`networkPriority: 'high'`. A "limit classifier" uses encode duty, capture fps and fill to decide whether it is device-, link- or capture-limited. | `ScreenShareOptions.ts:41-48,85-95,466-494,547-563` |

We already match this. Our `default_bitrate` copies the formula. `NativeVideoSource::new(.., true)`
marks the source as screencast, which gives the same screen-content encoder mode as Chromium's
`text` hint. We use `MaintainResolution` and no simulcast.

### 1.3 Other "smoothness" code: none relevant on Linux

- `StreamingPriority.ts`: process and GPU-scheduling priority are **Windows-only**
  (`CAN_ELEVATE_PROCESS_PRIORITY = process.platform === 'win32'`, line 11). On Linux it only
  blocks display sleep (`powerSaveBlocker`) and turns off renderer background throttling.
- `native/rt-thread` (SCHED_FIFO guard) and `native/sample-pool` are used only for **audio**
  (`linux-audio-capture`, `win-process-loopback`, `mac-app-audio`).
- `win-game-capture` is Windows-only.

**Conclusion:** the only real difference from us is the capture buffer type (DMA-BUF vs SHM).
Their encode is no cheaper than ours. Software VP9 L1T3 costs more CPU than our VP8.

---

## 2. Where our CPU goes today

`crates/capture/src/linux/video.rs`: we accept only `SPA_DATA_MemFd | MemPtr` (in
`param_changed`) and use `CursorMode::EMBEDDED`.

- **Compositor:** for every recorded frame, mutter renders the stage offscreen and reads it back
  into our memfd on its main thread. On NVIDIA that is slow and blocks the main thread, so the
  cursor stutters. With an embedded cursor, mouse movement alone also forces full frames (up to
  `max_fps`).
- **Our process** (`crates/media/src/share.rs::push_video`): BGRx→I420 at **full source size**
  (2560x1440 = 3.7 Mpx), then `I420Scale` down to 720p, then libvpx VP8. The convert is done
  before the scale, so most of the convert work is thrown away.

## 3. What the LiveKit Rust SDK / libwebrtc can do (checked in source)

| Capability | Status | Where |
|---|---|---|
| PipeWire capturer with DMA-BUF + EGL import + damage + cursor metadata | **Compiled into our libwebrtc.a.** `SharedScreenCastStream::{CreateDefault, StartScreenCastStream(node_id, fd, w, h, is_cursor_embedded, cb), UpdateScreenCastStreamFrameRate, SetUseDamageRegion, CaptureFrame, CaptureCursor}` are all exported (`nm`). | `LW/include/.../shared_screencast_stream.h:58-97`, `LW/lib/libwebrtc.a` |
| Rust `DesktopCapturer` wrapper | Exists, but it runs its **own** portal flow (no restore token in the Rust API), only has `include_cursor`, no frame-rate cap, and you must poll `capture_frame()` | `R/libwebrtc-0.4.2/src/desktop_capturer.rs`, `R/webrtc-sys-0.3.55/src/desktop_capturer.cpp:26-66` |
| libyuv `ARGBScale`, `ARGBToI420`, `ARGBToNV12` | Exported from libwebrtc.a (same trick as our `I420Scale` extern) | `nm` |
| NVENC (H.264/H.265/AV1) in webrtc-sys | Built only with `cuda.h`. Input is **always** `ToI420()` + CUDA upload (`preferred_pixel_formats = {kI420}`), so no DMA-BUF/CUDA/NV12 zero-copy input. Measured cost: +150 MB (NVDEC probe; `LK_DISABLE_NVDEC=1` avoids it) + ~90 MB per encode, for ~5 points less CPU | `R/webrtc-sys-0.3.55/src/nvidia/h264_encoder_impl.cpp:289-297,417`, `crates/media/README.md:17-22` |
| `NativeBuffer::from_dmabuf` / `DmaBufVideoFrameBuffer` | **Jetson-only** (NvBufSurface, V4L2). Useless on desktop NVIDIA | `R/webrtc-sys-0.3.55/include/livekit/dmabuf_video_frame_buffer.h` |
| **Pre-encoded pass-through** | `NativeVideoSource::new_encoded()` + `capture_encoded_frame(EncodedVideoFrame{codec: H264/H265/VP8/VP9/AV1, payload, frame_type, ..})` + `take_keyframe_request()` + `take_rate_control_request()`, published with `video_encoder: VideoEncoderBackend::PreEncoded`. RTP packetizing, E2EE frame cryptor and RTCP still come from libwebrtc. This is the way in for **our own** zero-copy NVENC. | `R/libwebrtc-0.4.2/src/native/video_source.rs:110-232`, `R/webrtc-sys-0.3.55/include/livekit/{encoded_video_frame_buffer,passthrough_video_encoder}.h`, `R/livekit-0.12.1/src/room/options.rs:424-445` |
| Content hint | `is_screencast=true` already gives screen-content mode. `VideoTrack::set_content_hint` also exists | `R/webrtc-sys-0.3.55/src/video_track.cpp:104-146` |

VAAPI encode is not an option on NVIDIA. `nvidia-vaapi-driver` only decodes.

---

## 4. Ranked recommendations

Impact: effect on the two complaints (GNOME CPU / stutter, our CPU). Memory = expected change in our RSS.

| # | Change | Impact | Effort | Memory |
|---|---|---|---|---|
| 1 | **DMA-BUF capture through libwebrtc's `SharedScreenCastStream`** (what Chromium does) | **High.** Removes mutter's readback, which fixes the gnome-shell CPU and the cursor stutter | Medium | + EGL/NVIDIA GL libs, roughly +20–60 MB (estimate, measure) |
| 2 | Scale **before** converting (`ARGBScale` → `ARGBToI420` at output size) | Medium. For 1440p→720p, about 4x fewer pixels to convert | Tiny | −(no full-size I420 scratch, −5.5 MB) |
| 3 | Cursor as metadata (`CursorMode::METADATA`) | Medium on the SHM path (mouse moves stop forcing full frames). Small once #1 lands | Low–Medium (we must draw the cursor) | ~0 |
| 4 | GPU convert+scale after the EGL import (shader → I420/NV12 at output size, PBO readback) | Medium. Our convert/scale CPU drops to about zero and the readback is ~10x smaller | High (own EGL/GL code) | Same as #1 |
| 5 | Zero-copy NVENC via the pre-encoded path (DMA-BUF → EGL → CUDA → NVENC ARGB input, H.264) | High for our process (encode CPU close to 0, 1080p60/1440p60 become cheap) | High | +90–150 MB (CUDA context) |
| 6 | NVENC via webrtc-sys (`CUDA_HOME` build + `LK_DISABLE_NVDEC=1`) | Low (~5 pts CPU at 720p30, measured) | Low | ~+90 MB |
| — | Thread/process priority, rt-thread | None. The official app does not do this on Linux either | — | — |
| — | Switch to VP9/AV1 like the official app | Negative. VP9 L1T3 software costs more CPU than VP8. AV1 software is worse | — | — |

### #1 in detail: reuse libwebrtc's capturer, keep ashpd for the portal

Keep `capture::pick()` (ashpd: restore token, persist mode). Instead of our own pw stream, pass
`open_pipe_wire_remote` fd + `node_id` to libwebrtc:

- Add a ~150-line C++ shim in our crate (built with `cc`, the same `tools/clang`, headers from
  `webrtc_sys_build::webrtc_dir()/include`, `-std=c++20`, defines `WEBRTC_POSIX WEBRTC_LINUX
  WEBRTC_USE_PIPEWIRE`, as webrtc-sys's build.rs does). Expose
  `start(fd, node_id, w, h, max_fps, cursor_embedded)`, `stop()`, `latest_frame() ->
  (ptr, w, h, stride)` and a "frame ready" callback (`Observer::OnDesktopFrameChanged`).
  Call `UpdateScreenCastStreamFrameRate(max_fps)` and `SetUseDamageRegion(true)`.
- libwebrtc offers DMA-BUF with EGL-queried modifiers and falls back to SHM by itself (and
  marks failed modifiers). `media::init_pipewire()` already loads its pw shim.
- Frames come out as BGRx in CPU memory (`SharedDesktopFrame`), so `share.rs` keeps working.
- Risk: the `cc`/libc++ ABI must match libwebrtc (we already solved that for webrtc-sys). EGL
  needs the NVIDIA GBM/EGL stack. Chromium on this exact machine shows it works.
- Cheaper but worse option: the Rust `DesktopCapturer` (no code in C++, but it runs a second
  portal picker every run with no restore token, has no fps cap, and needs polling).

Before building, check that DMA-BUF is really what Chromium gets. While the official app is
streaming, run `pw-dump | grep -B2 -A8 '"dataType"'` or `pw-top`. You should see DmaBuf on the
`fluxer` / `chromium` consumer node, and gnome-shell CPU should stay low.

### #2 in detail

In `push_video`, when `(dw,dh) != (w,h)`: `ARGBScale(src, stride, w, h, tmp, dw*4, dw, dh,
kFilterBox)` then `argb_to_i420` into `out`. This is the order Chromium uses. Add `ARGBScale` to
`yuv.rs` the same way as `I420Scale`.

### #5 in detail (only if 1080p60+ becomes a goal)

`pipewire DMA-BUF fd` → `eglCreateImage(EGL_LINUX_DMA_BUF_EXT, modifier)` → GL texture →
(optional shader downscale into an RGBA texture) → `cuGraphicsGLRegisterImage` /
`cuGraphicsEGLRegisterImage` → NVENC with `NV_ENC_BUFFER_FORMAT_ARGB` (NVENC does RGB→YUV
itself), low-latency P1–P3, CBR, infinite GOP, intra-refresh or on-demand IDR →
`capture_encoded_frame`. Poll `take_keyframe_request()` and `take_rate_control_request()` on
every frame. Rust: dlopen `libcuda.so.1` and `libnvidia-encode.so.1` (as Fluxer's
`hardware-encoder` probe does with `libloading`), plus `khronos-egl` and `glow`. E2EE still
works because the frame cryptor runs after the (pass-through) encoder. Viewers decode H.264.
Do not load CUDA until a share starts, so idle RSS stays unchanged.
