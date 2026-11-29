# capture

Screen/window capture via xdg-desktop-portal ScreenCast (`ashpd`) + PipeWire (`pipewire` 0.10),
and per-app audio capture. Windows: see "Windows" at the end.

## API (as in ARCHITECTURE.md, plus these details)

- `pick(kind, restore_token)`: Screen = `MONITOR`, Window = `WINDOW`, cursor as metadata when
  the portal offers it (else embedded), persist
  mode `ExplicitlyRevoked`. A user cancel is an error. The restore token is single use: save the
  new one from `restore_token()` after every `pick`.
- `Capture::set_max_size(w, h)` (Linux and Windows, before `start`): frames larger than that
  are scaled down on the GPU (aspect kept, even sizes, never upscaled; 0x0 = off) before the
  readback. Linux: DMA-BUF frames only; SHM frames stay full size (media scales them).
- `Capture::start(max_fps, on_frame)`: can be called once. `on_frame` runs on the PipeWire
  thread. BGRx or BGRA. Buffers are DMA-BUF when possible, else SHM (MemFd/MemPtr); see
  "DMA-BUF" below. Frames
  arrive only when the screen changes (variable rate, at most `max_fps`, enforced by the
  compositor via `VideoMaxFramerate`), and only the newest queued frame is delivered. Rows are
  `stride` bytes apart.
- Cursor: with embedded cursor, `Frame::data` is the mapped buffer itself (no copy). With
  cursor metadata (`SPA_META_Cursor`, bitmap up to 512x512, cached until it changes), each
  new frame is copied once into one private buffer (reused, no per-frame allocation) and we
  draw the cursor on it, saving the pixels under it to undo next time. Buffers that only move
  the cursor produce a frame from that copy, throttled to `max_fps` (a timer delivers the last
  pending position; the thread sleeps while nothing is pending, no periodic timer). The cursor
  meta is only requested when the portal granted METADATA mode, so an embedded-cursor session
  never takes the copy path. Why: with embedded cursor every mouse move made mutter render and read
  back a full frame on its main thread, which made the desktop stutter.
- `cursor_only_frames()`: how many delivered frames only changed the cursor.
- `buffer_type()`: "DmaBuf", "MemFd", "MemPtr" or "none" (no frame yet).
- `Capture::from_node(node_id)` (hidden, tests): capture an existing PipeWire node on the
  default remote without the portal, e.g. one made with mutter's
  `org.gnome.Mutter.ScreenCast` D-Bus API (no picker).
- `size()`: the portal's size hint until the format is negotiated, then the live size. It
  updates when a shared window is resized.
- `ended().await` resolves when the cast ends on the system side (portal session `Closed`, e.g.
  GNOME's "stop sharing", or the PipeWire stream going to error/unconnected).
- `stop(self)` and `Drop` both stop the thread and close the portal session. That removes
  GNOME's "sharing" indicator.
- `AudioApp { pid, name, icon_name }`. `list_audio_apps()` lists every process with an open
  `Stream/Output/Audio` node, including paused ones, one entry per PID, minus our own process.
  The PID comes from the node's `application.process.id`, else the client's `pipewire.sec.pid`.
  Nodes are bound to read their full props, because the registry omits the PID for
  pipewire-pulse clients.
- `AudioApp::title`: the stream's `media.title`, else a non-generic `media.name`;
  `add_media_titles(&mut apps)` replaces it with the MPRIS "artist – title" of a playing/paused
  player owned by the app's process or a parent. `AudioApp::launcher`: `Name` of the desktop
  app whose systemd scope (`app-[gnome-]<id>-N.scope`) the process is in, if it differs.
- `shared_window(restore_token)` (GNOME): the shared window's (desktop app id, title), read from
  the portal's restore data in the permission store. `window_audio_pids(&win, &apps)`: the PIDs
  of that app (scope, process tree executables, `.desktop` Exec/StartupWMClass). See
  `docs/window-audio-detection.md`. `cargo run -p capture --example audio_apps -- [token|app:<id>]`
  prints both.
- `playing_audio_apps()`: same, but only apps with a stream whose node is RUNNING (actually
  playing; paused/corked/idle streams don't count).
- `capture_app_audio(pid, on_pcm)`: 48 kHz stereo interleaved i16 in chunks of one PipeWire
  period (whole frames, usually 10–21 ms, **not** fixed 10 ms). The caller re-chunks if it
  needs exact sizes. Dropping the `AudioCapture` stops it.
- `capture_all_audio_except(exclude_pids, on_pcm)`: same machinery and format, but links every
  `Stream/Output/Audio` node (current and future) except those whose PID is in `exclude_pids`
  (pass our own PID to avoid echoing call audio). Streams with an unknown PID are included.

## DMA-BUF

Why: with SHM buffers mutter reads every frame back from the GPU on its **main thread** (on
NVIDIA that made gnome-shell use 36 %+ CPU and the mouse stutter). With DMA-BUF mutter only
blits on the GPU; we do the readback on our capture thread (`linux/egl.rs`):

- On `start`, libEGL/libgbm are loaded (dlopen), an EGL display is opened on the first DRM render
  node (GBM platform) with a surfaceless desktop-GL context, and the importable modifiers of
  XRGB8888/ARGB8888 are queried. Formats are offered as DMA-BUF (modifier list, `DONT_FIXATE`)
  first, SHM second. When mutter leaves the modifier open, we pick one and renegotiate (same
  flow as OBS/libwebrtc).
- Per buffer (once): `eglCreateImage` (DMA-BUF planes + modifier) → texture → FBO, kept until
  PipeWire removes the buffer or the format is renegotiated (re-imported if its planes change).
  Per frame: with `set_max_size`, `glBlitFramebuffer` (linear) into a renderbuffer of the output
  size (halving steps first when the ratio is above 2, so no source pixels are skipped), then
  `glReadPixels` (BGRA) straight into the frame buffer (the private copy when the cursor is
  metadata, else one reused buffer). The cursor is scaled to match (position, and the bitmap
  nearest-neighbour, once per bitmap). `max_fps` works as with SHM. 2 PipeWire buffers.
- Tried and dropped: reading into a PBO and waiting on an `EGL_ANDROID_native_fence_sync` fd
  (sleeps instead of NVIDIA's busy wait) was slower than plain `glReadPixels` (1080p: 1.6 vs
  1.7 ms CPU per frame, 2560x1440: 4.8 vs 3.8 ms) and added ~30 MB RSS; `__GL_YIELD=USLEEP`
  changed nothing. The readback is all CPU time either way (copy out of driver memory).
- Measured (RTX 4070, 2560x1440 monitor, full-screen animation, `capture_test` on a mutter
  node, release build): 720p30 our CPU 8 → 3 %, RSS 88 → 72 MB; 1080p60 16 → 9 %, RSS
  87 → 81 MB; gnome-shell unchanged within noise (~2-3 % lower). media also skips its CPU
  scale step now, which `capture_test` doesn't include.
- Fallback to SHM, automatically: no EGL/GBM, missing extensions, no common modifier, or an
  import failure (that modifier is dropped and the stream renegotiated; none left = SHM). The
  GL context is freed when SHM is negotiated. `FLUXSHARE_NO_DMABUF=1` forces SHM.
- Explicit sync (`linux/syncobj.rs`): if the render node has DRM timeline syncobjs, we also
  offer `SPA_META_SyncTimeline` (mutter >= 48 uses it when its GPU supports it). Before the
  readback we wait (CPU, max 100 ms, else the frame is dropped) for the buffer's acquire point;
  after it we signal the release point of every dequeued buffer. Why: NVIDIA has no implicit
  sync and mutter only flushes before queueing, so ~2/3 of frames arrived before mutter's GPU
  work had finished (measured, RTX 4070): viewers saw black blocks. `FLUXSHARE_NO_EXPLICIT_SYNC=1`
  disables it. See `docs/black-artifacts.md`.
- Memory: glvnd loads every EGL vendor and Debian's libEGL_mesa pulls in libgallium + libLLVM
  (~48 MB) even on NVIDIA, so for an `nvidia` render node we set
  `__EGL_VENDOR_LIBRARY_FILENAMES` to NVIDIA's vendor file while libEGL initialises (removed
  right after; a user-set value is respected). Measured (RTX 4070, driver 595, debug build):
  NVIDIA EGL/GL adds ~+37 MB RSS, but DMA-BUF needs no mapped SHM buffers (3 frames, 25–44 MB),
  so a running share is about the same size as with SHM (1440p: 90 vs 79 MB).

## Per-app audio design (from Fluxer's `linux-audio-capture`, AGPL)

A private hidden `support.null-audio-sink` (`fluxshare-app-audio-<pid>-<n>`, `Audio/Sink/Internal`)
is created. Passive links go from every playback node of the PID into it, so the app still
plays to the speakers. A capture stream reads the sink monitor (`stream.capture.sink=true`).
The registry is watched, so streams the app opens later are linked automatically. All objects
belong to our PipeWire client, so the server removes them on drop and also if we crash.

Simplifications vs Fluxer: exact-PID match only (no process tree or name rules), no
real-time thread priority, S16 is requested directly from PipeWire (no f32 conversion step),
and there is no buffering or IPC layer.

## Testing

- `cargo test -p capture -- --ignored --test-threads=1` (quietly audible, ~7 s): plays 440 Hz
  and 1000 Hz from two processes (4 s files; players are killed even if a test fails).
  Per-app: 440 Hz via `paplay` opened after capture starts; checks both are listed and only
  440 Hz is captured. All-except: both must be in `playing_audio_apps`; excluding the 1000 Hz
  PID captures only 440 Hz, excluding nothing captures both.
- `cargo run -p capture --example capture_test -- <screen|window|node:ID> [out_dir] [secs] [fps] [WxH]`:
  needs a click in the picker. It captures 5 s (or `secs`), prints frames/fps/format, the
  buffer type (DmaBuf vs MemFd), frames with new content, cursor-only frames, its own CPU and RSS, writes `frame.ppm`,
  and saves the restore token. A second run should skip the picker. `RUST_LOG=1` shows debug
  logs (negotiated format/modifier, fallbacks); `FLUXSHARE_NO_DMABUF=1` compares with SHM.

Build deps: `libpipewire-0.3-dev libspa-0.2-dev libclang-dev`.

## Windows (`src/windows/`)

Same API, plus Windows-only items: `Source`, `list_sources(kind)`, `Capture::pid()` and
`set_streaming_priority(on)`.

- `list_sources(kind)`: monitors (main first, id `m:<HMONITOR>`) or top-level windows (visible,
  titled, un-owned, not tool windows, not cloaked, not ours; id `w:<HWND>`) with title, exe name
  and PID. `pick(kind, Some(id))` opens one; `pick(Screen, None)` = main monitor.
  `restore_token()` returns the id.
- Video: Windows.Graphics.Capture, free-threaded frame pool (3 BGRA buffers) on our own D3D11
  device. The WGC callback does no GPU work: it keeps only the newest frame (older ones go back
  to the pool, so frames the pacer skips cost nothing). A `fluxshare-capture` thread delivers
  the newest one at most `max_fps` times per second (also the last frame of a burst): GPU copy
  into one of two staging textures, give the frame back, wait on a D3D11 fence (else poll
  `Map(DO_NOT_WAIT)`), map, `on_frame`. No lock is held during the GPU wait or `on_frame`.
- Pacing is tolerant: a frame up to 1/4 interval early is taken, and `on_frame` calls are
  never closer than 0.97 × interval, so a consumer dropping frames faster than 0.95 × interval
  never drops ours.
- With `set_max_size`, frames are scaled on the GPU (D3D11 video processor) before the readback,
  to an output size fixed for the share: a resized window is letterboxed (black bars) and the
  output is refitted only once the new size has been stable for 500 ms (no encoder reset per
  drag step). If the driver lacks the video processor, full-size frames are sent (media scales
  on the CPU) and their size follows the window.
- Cursor on, border off (Win 11), popups/menus of a shared window included (Win 11 24H2),
  `MinUpdateInterval` = 0.9/fps (Win 11 24H2). `ended()` fires when the window closes. `size()`
  follows resizes (the frame pool is recreated only when the content outgrows it or uses less
  than half of it).
- Games in exclusive fullscreen give black/no frames with window capture; share the monitor
  instead (works for borderless and "fullscreen optimizations" games).
- Audio: WASAPI process loopback (from Fluxer's `win-process-loopback`). `capture_app_audio(pid)`
  = INCLUDE mode on the process tree; a browser child process is moved up to the browser's main
  process. `capture_all_audio_except` = EXCLUDE mode on our own PID (Windows can exclude only one
  tree, other PIDs are ignored). 48 kHz stereo i16 via `AUTOCONVERTPCM`, one WASAPI packet per
  callback (~10 ms). Capture thread registered with MMCSS "Audio".
  `list_audio_apps`/`playing_audio_apps` enumerate audio sessions of all active output devices.
- `set_streaming_priority(true/false)`: display kept on; with `FLUXSHARE_PRIORITY=1` also process
  ABOVE_NORMAL and GPU scheduling priority HIGH (`D3DKMTSetProcessSchedulingPriorityClass`), off
  by default because it let our encoder threads and GPU copies preempt games (stutter). Restored
  on `false` (unless the user changed the priority meanwhile). `FLUXSHARE_NO_PRIORITY=1`
  disables it all.
- Check from Linux: `cargo check --target x86_64-pc-windows-msvc -p capture`.
