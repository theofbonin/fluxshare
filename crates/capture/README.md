# capture

Screen/window capture via xdg-desktop-portal ScreenCast (`ashpd`) + PipeWire (`pipewire` 0.10),
and per-app audio capture. Linux only; Windows has stubs that return errors.

## API (as in ARCHITECTURE.md, plus these details)

- `pick(kind, restore_token)`: Screen = `MONITOR`, Window = `WINDOW`, cursor embedded, persist
  mode `ExplicitlyRevoked`. A user cancel is an error. The restore token is single use: save the
  new one from `restore_token()` after every `pick`.
- `Capture::start(on_frame)`: can be called once. `on_frame` runs on the PipeWire thread. Only
  SHM buffers (MemFd/MemPtr) in BGRx or BGRA are negotiated, never DMA-BUF. Frames arrive only
  when the screen changes (variable rate, 60 fps max), and only the newest queued buffer is
  delivered. `Frame::data` is the mapped buffer itself (no copy). Rows are `stride` bytes
  apart, and the slice may run past the last row.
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
- `capture_app_audio(pid, on_pcm)`: 48 kHz stereo interleaved i16 in chunks of one PipeWire
  period (whole frames, usually 10–21 ms, **not** fixed 10 ms). The caller re-chunks if it
  needs exact sizes. Dropping the `AudioCapture` stops it.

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

- `cargo test -p capture -- --ignored` (audible, ~4 s): plays 440 Hz via `paplay` (stream
  opened after capture starts) and 1000 Hz via `pw-play`. It checks both are listed, that the
  capture is non-silent, and that the 1000 Hz tone is absent.
- `cargo run -p capture --example capture_test -- <screen|window> [out_dir]`: needs a click
  in the picker. It captures 5 s, prints frames/fps/format, writes `frame.ppm`, and saves the
  restore token. A second run should skip the picker.

Build deps: `libpipewire-0.3-dev libspa-0.2-dev libclang-dev`.
