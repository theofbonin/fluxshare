# Performance review: `crates/media`

Scope: `src/{share,yuv,watch,playback,codec,lib}.rs`, README, against livekit 0.12.1 /
libwebrtc 0.4.2 / webrtc-sys 0.3.55 (prebuilt libwebrtc `a545de4`). Code as of 2026-11-28
(b0c2264 plus uncommitted work by other agents: the self-preview in `share.rs` and changes in
`watch.rs`, so line numbers may move). Read-only: no source was changed.

## How this was measured

- **Loopback**: the existing debug `examples/loopback` binary (built 18:59, has the "scale before
  I420" change), `tools/livekit-server --dev` on its own ports (7990-7992), pub and sub as
  separate processes, 1920x1080 BGRx in, 720p30 out, watched at 960x540, E2EE on, stereo audio.
  Per-thread CPU comes from `/proc/<pid>/task/*/stat` over 8 s, memory from `smaps_rollup`.
  The machine was busy with other agents' builds (load 4-25), so CPU numbers come as ranges.
- **Micro-benchmarks**: small C programs linked against the same `libwebrtc.a` (libyuv, libvpx,
  OpenH264 at the release build's own optimisation), pinned with `taskset`, best of 15 runs.
  Ryzen 7 5800X.
- Not available: perf, heaptrack, valgrind. A release loopback was not built, because other
  agents were using cargo.
- **How to read the loopback numbers**:
  - About 21-25 MB of the RSS is the debug binary's code pages.
  - The publisher's test pattern holds 16 MB of buffers (2 x 8.1 MB) and does an 8 MB memcpy
    per frame, so the publisher's "lb" thread CPU does not represent the app.
  - The loopback uses `#[tokio::main]`, which starts 16 workers. The app uses 2
    (`app/src/backend.rs:167`).

### Baseline (loopback, debug)

| | Publisher | Viewer |
|---|---|---|
| Peak VmRSS | 82-94 MB (anon 61-66 MB, of which 16 MB is the test pattern) | 46-54 MB (anon 19-23 MB) |
| Connected only, nothing published or watched | - | 30 MB (anon 9 MB) |
| CPU | 27-55 % of a core | 11-17 % |
| Biggest threads | `VideoEncoderQueue` x4 (1 + 3 libvpx) **14-34 %**, test pattern + scale + convert 10-13 %, network 1-2 %, `AudioEncoderQueue` 1-1.4 %, FrameCryptor 0.1-0.4 % | `VideoDecoderQueue` 4.5-6.4 %, tokio 2-3 %, `SyntheticAudioDevice` 1.2-2.1 %, playback 0.6-0.8 %, FrameCryptor 0.1-0.4 % |
| Threads | 34 (18 of them tokio) | 28 (16 tokio) |
| With no viewer (dynacast paused) | encoder **0.1 %**, but the "lb" thread is still 7 % (convert keeps running) | - |

### Micro-benchmarks

**libyuv** (ms per frame, best of 15):

| Step | Box (current) | Bilinear |
|---|---|---|
| ARGBScale 2560x1440 → 1280x720 | 0.30-0.38 (spikes to 1.1-1.36) | 0.18-0.20 |
| ARGBScale 1920x1080 → 1280x720 | 0.67-1.16 | 0.47-0.51 |
| ARGBScale 2560x1440 → 1920x1080 | 1.98-2.67 | 1.28-1.49 |
| ARGBScale 3840x2160 → 1920x1080 | 1.96-2.52 | 1.33-1.89 |
| ARGBScale 3840x2160 → 1280x720 (>2x) | 1.16 | 1.09 |
| ARGBToI420 720p / 1080p | 0.15 / 0.35 | |
| Old order: ARGBToI420 1440p + I420Scale | 1.65 + 0.10 | |
| Viewer: I420Scale 720p → 540p / I420ToABGR 540p / 720p | 0.08 / 0.12 / 0.19 | |

**libvpx VP8** (realtime, cpu-used -6, screen-content mode 2, CBR 3 Mbps, 150 frames of a
text-like pattern with a 200-row moving band):

| Size | RSS right after init | RSS while encoding | Per frame (CPU / wall) |
|---|---|---|---|
| 720p | +25 MB | +36 MB | 6.0 ms with 1 thread; 2.8-3.5 ms wall with 3 threads |
| 1080p | +55 MB | +81 MB | 6.4 ms wall with 3 threads |
| 1440p | +96 MB | +139 MB | 10.8 ms wall with 3 threads |

- 1 thread and 3 threads use the same RSS.
- Destroying the encoder gives everything back except 3-7 MB.

**OpenH264** (the H.264 software encoder already compiled into libwebrtc; `SCREEN_CONTENT_REAL_TIME`, 1 thread as libwebrtc uses it):

| Size | RSS while encoding | Per frame |
|---|---|---|
| 720p | +23 MB | 7.3 ms |
| 1080p | +48 MB | 15.5 ms |
| 1440p | +82 MB | 23.7 ms |

**glibc tuning** (loopback):

| Setting | Publisher peak | Viewer peak |
|---|---|---|
| Default | 82-92 MB | 46-54 MB |
| `MALLOC_ARENA_MAX=2` | 91 MB | 48-49 MB |
| + `MALLOC_MMAP_THRESHOLD_=262144` | 79-83 MB | 43 MB (anon 23.3 → 18.9 MB) |
| + THP off (`PR_SET_THP_DISABLE`) | 81 MB (AnonHugePages 32 MB → 0) | 43 MB |

This system runs THP in `always` mode.

## Findings (ranked by impact / effort)

### 1. The share pipeline keeps converting while nobody watches. HIGH impact, S-M effort

- **Where**: `share.rs:281-320` (`push_video`), `lib.rs:74` (`dynacast = true`).
- **Measured**: with no viewer, dynacast turns the encoder off (`VideoEncoderQueue` 0.1 %).
  `push_video` still scales and converts every frame: 0.35-2.5 ms per frame depending on sizes,
  which is 1-15 % of a core at 30-60 fps. The capture crate also keeps copying frames upstream.
  Its review measured the copy alone at about 10 % of a core at 1440p60.
- **Audio**: Opus encoding keeps running too (`AudioEncoderQueue` about 1 %, plus the
  128 kbps upload). Dynacast only pauses video.
- **Fix**:
  - Keep the `LocalVideoTrack`. Every 1 s, have a tokio task call
    `LocalVideoTrack::publishing_layers()` (livekit `local_video_track.rs:357`, public) and store
    `any(active)` in an `AtomicBool`.
  - In `push_video`, return right after the rate limiter while it is false. Push one frame every
    ~1 s anyway, so that resuming is instant.
  - Expose `ShareHandle::has_viewers()` so the app can also pause capture.
  - Optionally `mute()` the screen-audio track while there are no viewers.
- **Saves**: all convert work while sharing to nobody, which is common: people start a share
  before anyone opens it. With the capture pause wired in, it also saves the capture CPU.
- **Effort**: S in media (about 30 lines), M including the capture/app side.

### 2. VP8 encoder memory is fixed by resolution: about 36 MB at 720p, 81 MB at 1080p. HIGH impact, information plus S-M fixes

- **Where**: inside libvpx. `vp8_alloc_compressor_data` allocates its token buffer with
  `vpx_calloc`, which memsets it. That is `mb_rows*mb_cols*384*16 B` = 22 MB at 720p and 50 MB
  at 1080p, all resident from the first frame. The rest is reference frames and per-thread state.
- **Measured**: see the table above. This is the largest single part of the publisher's RSS: about
  36 of the ~45 MB the app adds on top of a connected client at 720p. A 1080p share puts about
  45 MB more on top of that, a 1440p share about 100 MB more.
- **What cannot be changed**: webrtc-sys exposes no field trials (`peer_connection_factory.cpp`
  `CreateEnvironment` only knows zero-playout and WARP), and the thread count does not change
  memory. So encoder settings cannot help.
- **What can be done**:
  - (a) Keep 720p as the default and say so in the UI ("1080p uses ~45 MB more RAM").
  - (b) Avoid encoder re-inits. Every change of output size (resizing a shared window, a
    different `fit()` result) makes libwebrtc destroy and re-create libvpx. Each time that is a
    25-55 MB calloc+memset plus a keyframe. A drag-resize can do this many times per second,
    and since glibc's dynamic mmap threshold then rises to ~22 MB, later allocations fragment
    the heap. Fix in `push_video`: keep the previous output size until the new source size has
    been stable for ~300-500 ms (scale into the old size meanwhile), and round `fit()` to
    multiples of 8 or 16. Effort S.
  - (c) H.264 via OpenH264 (already linked, viewers decode it) uses 13 MB (720p) / 33 MB (1080p)
    less, but costs about 20 % more CPU per frame and runs single-threaded. 1080p60 is not
    sustainable (15.5 ms per frame), and screen-text quality would need checking. This only
    makes sense as an opt-in low-RAM mode, so it is not recommended by default.
- **Effort**: (a) XS, (b) S, (c) M.

### 3. `FILTER_BOX` for ARGB downscales of 2x or less. MEDIUM impact, XS effort

- **Where**: `yuv.rs:49,109` (`scale_argb` called from `share.rs:303`).
- **Measured**:
  - libyuv's ARGB box path costs 1.4-2x bilinear at the ratios we use: 1440p→1080p 2.0-2.7 vs
    1.3-1.5 ms, 1080p→720p 0.67-1.16 vs 0.47 ms, 1440p→720p 0.30 (spikes to 1.1+) vs 0.18 ms.
  - Above 2x (4K→720p) the two cost the same.
  - At 1080p60 from a 1440p source this is about 4-7 % of a core; at 720p30 about 0.5-3 %.
- **Fix**: `let filter = if dw * 2 >= sw && dh * 2 >= sh { 2 /* kFilterBilinear */ } else { FILTER_BOX };`
  Keep box for big reductions, where it is the same cost and looks better. The tradeoff is
  slightly softer antialiasing on small text at ratios between 1x and 2x, so check a text-heavy
  share by eye. `scale_i420` (viewer) does not need this, because it is cheap there
  (0.08 ms).
- **Better long-term**: let the GPU scale in capture (capture review #1), which removes this step
  and the scratch buffer (finding 6) entirely.
- **Effort**: XS (3 lines).

### 4. glibc malloc tuning at startup. LOW-MEDIUM impact, XS effort

- **Where**: app startup (`app/src/main.rs`), or `Call::connect` before the first `Room::connect`.
- **Measured**:
  - `M_ARENA_MAX=2` plus a fixed `M_MMAP_THRESHOLD=256 KiB`: viewer 47 → 43 MB, publisher
    84 → 79-83 MB. No visible CPU change within the noise.
  - The fixed threshold also turns off glibc's dynamic threshold. Big buffers (encoder, frame
    buffers) then always come from mmap and go back to the OS on free. After `stop_share` or a
    re-init, the 36-80 MB of encoder memory is returned instead of possibly lingering in an
    arena. This part is an estimate: there is no stop/start example to measure it.
  - THP off: AnonHugePages 32 MB → 0, RSS -0 to -2 MB.
- **Fix**: `libc::mallopt(libc::M_ARENA_MAX, 2); libc::mallopt(libc::M_MMAP_THRESHOLD, 256 << 10);`
  Optionally `prctl(PR_SET_THP_DISABLE, 1)`. Optionally `malloc_trim(0)` after `stop_share` /
  `WatchHandle` drop.
- **Not recommended**:
  - mimalloc or jemalloc as the Rust `#[global_allocator]`. libwebrtc's C++ (libvpx, I420
    buffers, jitter buffers) allocates through glibc malloc no matter what Rust uses, and the
    Rust-side allocations here are small. A full malloc override is possible but usually
    costs RSS rather than saving it. Measure first if it is ever tried.
  - The per-frame `I420Buffer` allocations are fine: about 0 µs, and glibc reuses them.
- **Effort**: XS (Linux only; Windows has its own heap).

### 5. Frames that libwebrtc's adapter drops are converted first. LOW impact, S effort

- **Where**: `share.rs:320`. The `bool` from `capture_frame` is ignored.
- **What happens**: under CPU overuse, `MaintainResolution` makes libwebrtc lower the frame rate
  by dropping frames in `AdaptFrame` (`webrtc-sys video_track.cpp:223`). We have already scaled
  and converted them, and this happens exactly when CPU is short.
- **Fix**: when `capture_frame` returns false, count it and stretch `min_interval`. For example,
  after N consecutive drops, double it for 2 s.
- **Effort**: S. Only matters on weak machines.

### 6. Persistent scratch buffer and the per-frame copy chain. LOW impact

- **Where**: `share.rs:302-306`.
- **What it costs**: the BGRx source is scaled into an output-size ARGB scratch buffer, then
  converted to I420. The scratch buffer stays resident: 3.7 MB at 720p, 8.3 MB at 1080p.
  The order (scale ARGB, then convert) is right; converting at source size first was measured
  slower (1440p: 1.75 ms vs 0.35-0.5 ms).
- **Fix**: none needed if capture-side GPU scaling lands (the scratch buffer then goes away).
  Otherwise, scaling in bands of about 32 rows (`ARGBScaleClip`) keeps the scratch buffer under
  200 KB.
- **Effort**: M. Not worth it on its own.

### 7. Viewer path: efficient, small leftovers. LOW impact

- **Where**: `watch.rs:100-111` (`video_loop`), `watch.rs:149-181` (`WatchFrame::new`),
  `watch.rs:211` (`write_rgba`).
- **What is good**:
  - The SDK queue holds 1 frame, so stale frames are dropped before conversion.
  - A same-size watch is zero-copy.
  - RGBA conversion happens only for frames the UI takes: 0.12 ms at 540p, 0.19 ms at 720p.
  - Decode (4.5-6.4 %) dominates, as it should.
- **Leftovers**:
  - (a) `WatchFrame::new` scales every decoded frame (0.08 ms at 720p→540p) and allocates a
    fresh ~0.8 MB `Vec`, even when the UI never takes the frame (window hidden). It could keep
    the decoded buffer in the slot and scale inside `write_rgba`, or recycle the `Vec`.
    That saves ≤0.5 % of a core. XS-S.
  - (b) When hidden or minimised, the app should drop the `WatchHandle`, or the media crate
    should offer a "paused" flag that unsubscribes video only. That saves decode (~5 %) and
    download.
- **Audio**:
  - The SDK allocates a `Vec` per 10 ms frame (`audio_stream.rs:93`, 3.8 KB, 100/s). Negligible.
  - The playback ring is pre-sized.
  - No resampling: we ask for 48 kHz stereo, which is what Opus delivers.
- **Effort**: XS-S.

### 8. libwebrtc configuration checks: all fine, nothing to change

- **Simulcast off**: one encoding (livekit `options.rs` `compute_video_encodings` with
  `simulcast: false` returns 1 preset). Confirmed: a single `VideoEncoderQueue` with 3 libvpx
  threads (libwebrtc's choice at 720p on ≥6 cores; memory is identical with 1 thread).
- **Screen-content mode**: `NativeVideoSource::new(_, true)` sets `is_screencast`, so libvpx runs
  in screen-content mode. `needs_denoising()` returns false (`video_track.cpp:149`).
- **Degradation**: `MaintainResolution`, so there is no quality scaler and the overuse detector
  only lowers fps. That is right for text.
- **Not tunable from Rust**: keyframe interval, cpu-used and temporal layers (libwebrtc
  defaults; no field-trial hook).
- **E2EE (AES-GCM frame cryptor)**: 0.1-0.4 % of a core. Negligible.
- **`red: true`**: livekit disables it whenever E2EE is on (`local_participant.rs:68`), so it
  costs nothing with E2EE. Without E2EE it roughly doubles the audio upload, not CPU.
- **Audio devices**: the platform ADM is created lazily and never, because we don't use
  `PlatformAudio` (`adm_proxy.cpp:49-50`). So there is no mic, no AEC, and no ALSA/Pulse device.
  `NativeAudioSource` is created with AEC/NS/AGC off. `push_audio` does not allocate
  (`Cow::Borrowed`).
- **`SyntheticAudioDevice`**: its 10 ms tick (100 wakeups per second, 0.1-0.2 % idle) is internal
  to the SDK and drives remote audio decoding. It cannot be avoided.
- **Threads**: the app should have about 18 (publisher) / 14 (viewer). The fixed libwebrtc ones
  are network, worker, signaling, rtc-low-prio and SyntheticAudioDevice. Per stream there are
  encoder + 3, audio encoder, 2 frame cryptors, decoder, and IncomingVideoStream. Nothing to trim.

### 9. VAAPI is compiled in, and probed at startup. LOW impact (unverified), information

- **Where**: webrtc-sys `build.rs:203-213`. It compiles VAAPI H.264 whenever `libva` headers exist
  at build time, which they do on the test machine.
- **What happens**: `VideoEncoderFactory` calls `VAAPIVideoEncoderFactory::IsSupported()`
  (`vaapi_encoder_factory.cpp:40-66`), which opens a VA display when the factory is created.
  - On this NVIDIA machine, only `libva`/`libva-drm`/`libdrm` get mapped (no driver loads).
  - On Intel/AMD, this loads `iHD`/`radeonsi_drv_video` (Mesa) into every FluxShare process at
    startup. It is closed again right after; the RSS effect is not measured and may leave
    heap residue.
- **Opportunity**: on Intel/AMD, VAAPI H.264 hardware encoding would remove most of the encode CPU
  (the 14-34 % above). It needs an H.264 publish option and testing with E2EE (H.264 + E2EE
  already worked with NVENC).
- **Fix if unwanted**: build release packages without `libva-dev` installed.
- **Effort**: measure XS on an AMD/Intel box. H.264-VAAPI publishing is M.

## Suggested order

1. Finding 3 (bilinear for ≤2x): one line.
2. Finding 4 (`mallopt` at startup): two lines.
3. Finding 1 (pause convert, and capture, with no viewers).
4. Finding 2b (debounce output-size changes) and the RAM note in the UI for 1080p.
5. Finding 7b (pause video decode when the watch view is hidden).
6. Later and optional: finding 9 (VAAPI H.264 on Intel/AMD), finding 2c (OpenH264 low-RAM mode).
