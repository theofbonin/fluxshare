# capture

Screen/window capture via xdg-desktop-portal ScreenCast (`ashpd`) + PipeWire (`pipewire` 0.10),
and per-app audio capture. Windows: see "Windows" at the end.

## API (as in ARCHITECTURE.md, plus these details)

- `pick(kind, restore_token)`: Screen = `MONITOR`, Window = `WINDOW`, cursor as metadata when
  the portal offers it (else embedded), persist
  mode `ExplicitlyRevoked`. A user cancel is an error. The restore token is single use: save the
  new one from `restore_token()` after every `pick`.
- `Capture::start(max_fps, on_frame)`: can be called once. `on_frame` runs on the PipeWire
  thread. Only SHM buffers (MemFd/MemPtr) in BGRx or BGRA are negotiated, never DMA-BUF. Frames
  arrive only when the screen changes (variable rate, at most `max_fps`, enforced by the
  compositor via `VideoMaxFramerate`), and only the newest queued frame is delivered. Rows are
  `stride` bytes apart.
- Cursor: with embedded cursor, `Frame::data` is the mapped buffer itself (no copy). With
  cursor metadata (`SPA_META_Cursor`, bitmap up to 512x512, cached until it changes), each
  new frame is copied once into one private buffer (reused, no per-frame allocation) and we
  draw the cursor on it, saving the pixels under it to undo next time. Buffers that only move
  the cursor produce a frame from that copy, throttled to `max_fps` (a timer delivers the last
  pending position). Why: with embedded cursor every mouse move made mutter render and read
  back a full frame on its main thread, which made the desktop stutter.
- `cursor_only_frames()`: how many delivered frames only changed the cursor.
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
- `playing_audio_apps()`: same, but only apps with a stream whose node is RUNNING (actually
  playing; paused/corked/idle streams don't count).
- `capture_app_audio(pid, on_pcm)`: 48 kHz stereo interleaved i16 in chunks of one PipeWire
  period (whole frames, usually 10–21 ms, **not** fixed 10 ms). The caller re-chunks if it
  needs exact sizes. Dropping the `AudioCapture` stops it.
- `capture_all_audio_except(exclude_pids, on_pcm)`: same machinery and format, but links every
  `Stream/Output/Audio` node (current and future) except those whose PID is in `exclude_pids`
  (pass our own PID to avoid echoing call audio). Streams with an unknown PID are included.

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
- `cargo run -p capture --example capture_test -- <screen|window> [out_dir]`: needs a click
  in the picker. It captures 5 s, prints frames/fps/format, writes `frame.ppm`, and saves the
  restore token. A second run should skip the picker.

Build deps: `libpipewire-0.3-dev libspa-0.2-dev libclang-dev`.

## Windows (`src/windows/`)

Same API, plus Windows-only items: `Source`, `list_sources(kind)`, `Capture::pid()`,
`Capture::set_max_size(w, h)` and `set_streaming_priority(on)`.

- `list_sources(kind)`: monitors (main first, id `m:<HMONITOR>`) or top-level windows (visible,
  titled, un-owned, not tool windows, not cloaked, not ours; id `w:<HWND>`) with title, exe name
  and PID. `pick(kind, Some(id))` opens one; `pick(Screen, None)` = main monitor.
  `restore_token()` returns the id.
- Video: Windows.Graphics.Capture, free-threaded frame pool (2 BGRA buffers) on our own D3D11
  device. The WGC callback only copies the frame into our texture; a `fluxshare-capture` thread
  delivers the newest one at most `max_fps` times per second (also the last frame of a burst).
  With `set_max_size`, frames are scaled on the GPU (D3D11 video processor) before the staging
  readback; if the driver lacks it, full-size frames are sent (media scales on the CPU).
  Cursor on, border off (Win 11), `MinUpdateInterval` = 1/fps (Win 11 24H2). `ended()` fires when
  the window closes. `size()` follows resizes (the frame pool is recreated).
- Audio: WASAPI process loopback (from Fluxer's `win-process-loopback`). `capture_app_audio(pid)`
  = INCLUDE mode on the process tree; a browser child process is moved up to the browser's main
  process. `capture_all_audio_except` = EXCLUDE mode on our own PID (Windows can exclude only one
  tree, other PIDs are ignored). 48 kHz stereo i16 via `AUTOCONVERTPCM`, one WASAPI packet per
  callback (~10 ms). Capture thread registered with MMCSS "Audio".
  `list_audio_apps`/`playing_audio_apps` enumerate audio sessions of all active output devices.
- `set_streaming_priority(true/false)`: process ABOVE_NORMAL, GPU scheduling priority HIGH
  (`D3DKMTSetProcessSchedulingPriorityClass`), display kept on; restored on `false`.
  `FLUXSHARE_NO_PRIORITY=1` disables it.
- Check from Linux: `cargo check --target x86_64-pc-windows-msvc -p capture`.
