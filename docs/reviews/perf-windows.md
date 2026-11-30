# Windows performance & resource review

Status: review only, 2026-11-28. Nothing was run on Windows; findings come from reading the code,
Microsoft docs and the official app (`fluxer_desktop` in <https://github.com/fluxerapp/fluxer>). Scope:
`crates/capture/src/windows/*`, the Windows half of `crates/media/src/playback.rs`, and the
`cfg(windows)` parts of `app/src/real.rs` (picker, priority).

Paths: `V` = `crates/capture/src/windows/video.rs`, `AU` = `crates/capture/src/windows/audio.rs`,
`P` = `crates/capture/src/windows/priority.rs`, `PB` = `crates/media/src/playback.rs`,
`SH` = `crates/media/src/share.rs`, `R` = `app/src/real.rs`.

## Cross-build

`cargo xwin check --target x86_64-pc-windows-msvc -p fluxshare` **fails**, but not in the Windows
code: `crates/media/src/watch.rs:170` calls `src.width()/height()` on `&I420Buffer` without
`use livekit::webrtc::prelude::VideoBuffer`. That line comes from an **uncommitted edit by another
agent** (git diff: `+16` lines in `watch.rs`), so it probably breaks the Linux build as well.
`capture` (all Windows code under review) builds cleanly.

## What is already good

- WGC: free-threaded pool, 2 × BGRA8, our own device, `ContentSize` used for the copy region,
  pool recreated only when the size changes, cursor on, border off, `MinUpdateInterval` set.
- Pacing thread uses a condvar (no spinning), always delivers the newest frame incl. the last of a burst.
- GPU downscale before readback with the fixed-function video processor (no shader); falls back to CPU.
- Process loopback and playback are **event-driven** (`EVENTCALLBACK`), on MMCSS "Audio"
  threads, with no per-packet allocation (`AU:183`, `PB` ring with fixed capacity).
- Priority boost is scoped: on in `start_share` (`R:830`), off in `stop_share` (`R:858`), which
  every path calls (stop button, capture ended `R:722`, leave voice `R:552`, gateway `R:486`); on
  quit the process exits. Only raises the class, never lowers a user-set HIGH/REALTIME.
- No handle/COM leaks found: kernel handles are `OwnedHandle`/`Event` with `CloseHandle`,
  COM objects are RAII, `CoInitializeEx`/`CoUninitialize` paired per thread, `ensure_mta` once.

## Findings (ranked by expected impact)

### 1. Blocking readback + encode work run while holding the lock the WGC callback needs — HIGH
`V:389-411`, `V:527-536`, `V:361`.
The delivery thread holds `Shared::state` for the whole of `Gpu::read`: VP blit → `CopyResource`
→ `Map(D3D11_MAP_READ, flags 0)` (blocks until the GPU has finished all queued work) →
`on_frame` (= `push_video`: ARGB→I420 on the CPU, 3 MB `I420Buffer` alloc, `capture_frame`) →
`Unmap`. The WGC `FrameArrived` handler (`V:361`) takes the same mutex, so it waits for all of
that. When a game saturates the GPU the `Map` wait alone can be a full game frame (5–20 ms).
Meanwhile the WGC worker is blocked and both pool buffers can be held → WGC drops frames, and
the stream stutters exactly when streaming games.
**Fix:** take the GPU wait and the CPU work out of the lock:
1. Under the lock: VP blit + `CopyResource` into `staging[i]`, then signal a fence
   (`ID3D11Device5::CreateFence` + `ID3D11DeviceContext4::Signal`, Win10 1703+) and `Flush`.
2. Unlock; wait on `ID3D11Fence::SetEventOnCompletion` (or poll `Map(..., D3D11_MAP_FLAG_DO_NOT_WAIT)`
   returning `DXGI_ERROR_WAS_STILL_DRAWING` with short sleeps).
3. Lock only around `Map` (now instant), unlock, run `on_frame`, lock again for `Unmap`.
   Use 2 staging textures so the callback/next blit never touches the mapped one.
**Effort:** medium (~60 lines).

### 2. A full-size GPU copy for every WGC frame, also the ones pacing throws away — HIGH (GPU contention)
`V:355-376`, `V:474-484`.
Each `FrameArrived` copies the whole frame into `latest`. Before Windows 11 24H2 (no
`MinUpdateInterval`, i.e. Win10 and Win11 ≤23H2, most users) WGC sends up to the monitor refresh
rate while a game runs: on a 144/240 Hz 1440p monitor that is 144–240 copies × 14.7 MB/s
(2–3.5 GB/s of GPU bandwidth on the game's GPU) to deliver 30–60 frames. Plus the pool frame is
held during the copy under the (contended, see #1) mutex.
**Fix:** don't copy in the callback. Keep the newest `Direct3D11CaptureFrame` itself
(`latest: Option<Direct3D11CaptureFrame>`; replacing it drops/`Close`s the older one), make the
pool 3 buffers (one held, one being written, one spare), and let the delivery thread feed the
held frame's surface straight to the video processor / `CopyResource`. Dropped frames then cost
zero GPU work. Cache VP input views per surface (≤3 textures). **Effort:** medium.
(Cheaper partial fix: in the callback, skip the copy when `pending` is set and the next delivery
is more than one refresh away — still copies every frame that might be delivered.)

### 3. Readback in BGRA and convert on the CPU; the video processor can output NV12 — HIGH (CPU)
`V:541-592`, `V:527-535`, `SH:293-307`.
At 1080p the readback is 8.3 MB/frame (BGRA) and `push_video` then runs `argb_to_i420` on the CPU
(~1.5–3 ms per 1080p frame, more at 60 fps). The D3D11 video processor does RGB→YUV for free.
**Fix:** create the VP output texture as `DXGI_FORMAT_NV12` (check
`CheckVideoProcessorFormat(NV12) & OUTPUT`), set `VideoProcessorSetOutputColorSpace` to BT.601
studio range (`YCbCr_Matrix = 0`, `Nominal_Range = 16_235`, matching libyuv `ARGBToI420`), always
run the VP (even without scaling), read back NV12 (1.5 B/px: 2.7× less bandwidth) and hand it to
media as a new `PixelFormat::Nv12` → `yuv_helper::nv12_to_i420` (just a UV de-interleave) or a
livekit `NV12Buffer`. Keep the BGRA path as fallback when the VP lacks NV12. **Effort:** medium.

### 4. Double pacing with mismatched tolerance drops already read-back frames — MEDIUM-HIGH (smoothness)
`V:399-405` vs `SH:174`, `SH:288-290`.
The capture thread schedules deliveries on a strict grid (`next += interval`). After a late
delivery (GPU wait from #1, Windows timer wake-up granularity of up to 15.6 ms when the process
is minimised/occluded) the next delivery comes less than `0.95 × interval` after the previous one
in wall time, and `push_video` silently drops it — after the full GPU readback was paid for.
Also, at `fps == refresh rate` (60 on 60 Hz) a frame arriving 0.1 ms "early" goes into
`wait_timeout(0.1 ms)`, which can sleep a whole timer tick → the frame is replaced by the next
one → visible judder at 60 fps.
**Fix:** one pacer only. In `deliver`, accept a frame when `now >= next - interval/4` and set
`next = max(next + interval, now + interval*3/4)`; on Windows let `push_video` skip its own check
(or lower its tolerance to ~0.5). For the trailing-frame timer use a high-resolution waitable
timer (`CreateWaitableTimerExW(.., CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, ..)`), not a condvar
timeout, if precise timing matters. **Effort:** low.

### 5. `MinUpdateInterval` exactly 1/fps aliases with vsync — MEDIUM (24H2 only)
`V:346`. `10_000_000 / fps` = 16.6666 ms at 60 fps, 33.333 ms at 30. WGC frames are vsync-aligned;
with timestamp jitter a frame arriving one tick short of the interval is held to the next vsync,
so 60 fps on 60 Hz sometimes becomes a 33 ms gap. **Fix:** set it to ~0.9 × the interval
(`9_000_000 / fps`) and let our pacer (#4) do the exact cap. **Effort:** trivial.

### 6. Resizing a shared window rebuilds everything every frame and resets the encoder — MEDIUM
`V:369-372`, `V:466-470`, `V:502-511`, `SH:294-295`.
While a window is being drag-resized, every frame has a new `ContentSize`: pool `Recreate`, new
`latest` texture, new VP enumerator + processor + output texture + view, new staging texture, and
a new output resolution for libwebrtc, which re-initialises the VP8 encoder and sends a keyframe
per size change (bitrate spikes, freezes for viewers).
**Fix:** (a) only recreate the pool when content grows beyond the pool size or shrinks a lot,
copying the `ContentSize` sub-rect otherwise (already done for the copy); (b) keep the
**output** size fixed for the share (the fitted size at start, or change it only after the size
has been stable for ~500 ms) and letterbox via `VideoProcessorSetStreamDestRect` /
`SetOutputTargetRect`; (c) only rebuild the VP when the input exceeds the enumerator's declared
size (the VP accepts smaller source rects). **Effort:** medium.

### 7. Per-frame allocations/objects — LOW-MEDIUM
- `V:594-611`: `CreateVideoProcessorInputView` for every frame although the input texture
  (`latest`) is the same until a resize. Cache it in `Scaler` keyed by the texture pointer.
  Effort: trivial.
- `SH:295`: `I420Buffer::new(dw, dh)` per frame (3 MB at 1080p, 60×/s). Not Windows-specific;
  keep a small pool of buffers (libwebrtc frames are refcounted, so recycle when the encoder drops
  them) or accept it. Effort: low–medium.

### 8. Priority boost: order and side effects — LOW-MEDIUM
- `R:806-830`: the D3D11 device is created in `cap.start()` before `set_streaming_priority(true)`.
  dxgkrnl applies the process class to existing contexts as far as is documented, but to be safe
  (and so the first frames are boosted) call `set_streaming_priority(true)` before `cap.start`.
  Effort: trivial.
- ABOVE_NORMAL process class applies to libvpx encoder threads too; on a CPU-bound game they
  now preempt the game's threads. Same as the official app, and `FLUXSHARE_NO_PRIORITY=1` exists;
  consider applying ABOVE_NORMAL only to the capture/audio threads (`SetThreadPriority`) instead
  of the whole process. Effort: low.
- GPU class HIGH is appropriate (our GPU work is a few copies/blits; software UI renderer, so
  no UI GPU load). The official app re-applies every 20 s only because Chromium spawns new GPU
  processes; we don't need that.

### 9. Video processor quality/usage hints — LOW
`V:557-566`: `D3D11_VIDEO_USAGE_PLAYBACK_NORMAL` and a 60/1 frame rate are fine; for text
legibility use `D3D11_VIDEO_USAGE_OPTIMAL_QUALITY`. Consider
`VideoProcessorSetStreamColorSpace` explicitly (full-range RGB) so drivers don't guess.

### 10. Audio loopback buffer — LOW
`AU:238/251`: `hnsBufferDuration = 0` (engine default). Microsoft's ApplicationLoopback sample
passes 20 ms (`200000`); with 0 some drivers pick a larger buffer, adding latency. Event-driven
already; passing `200_000` is harmless. Effort: trivial.

### 11. Device adapter on hybrid-GPU laptops — LOW (investigate)
`V:415-437`: `D3D11CreateDevice(None, HARDWARE)` uses the default adapter. If it is not the
adapter DWM composes the captured monitor on, every frame is a cross-adapter copy. Pick the
adapter that owns the monitor (`IDXGIFactory1::EnumAdapters1` → `EnumOutputs` → match
`DXGI_OUTPUT_DESC::Monitor`), which also keeps work off the game's dGPU when the panel is on the iGPU.

### 12. Dirty regions — LOW (later)
`GraphicsCaptureSession.DirtyRegionMode` (24H2) gives `Direct3D11CaptureFrame.DirtyRegions`.
WGC already sends frames only on change, so the gain is only partial copies/readbacks for
mostly-static desktops; not worth it before #1–#3.

### 13. Playback — LOW
`PB:306-367`: event-driven, 40 ms buffer, MMCSS, fine. Pre-fill silence before `Start()` (MS
recommends it; avoids a start-up glitch). `pop_front` per sample under the mutex is fine at
480 frames.

## Correctness bugs noticed

1. **Default output change is not followed** (`PB:254-268`, `PB:310-312`). The thread reopens
   only after an error (`AUDCLNT_E_DEVICE_INVALIDATED`, i.e. device unplugged). Switching the
   default device in Windows raises no error, so audio stays on the old device. README.md
   ("follows device changes") and media README ("reopened when it changes") claim otherwise.
   Fix: activate via `ActivateAudioInterfaceAsync` with `DEVINTERFACE_AUDIO_RENDER` (automatic
   stream routing, Win10 1607+), or register an `IMMNotificationClient` and reopen on
   `OnDefaultDeviceChanged(eRender, eConsole)`.
2. **Window shares miss menus/popups/dialogs.** Set `SetIncludeSecondaryWindows(true)` (Windows
   11 24H2, ignore the error elsewhere) next to the other optional knobs at `V:344-346`.
3. **Games in exclusive fullscreen** give black/no frames with window capture; monitor capture
   works for flip-model/"fullscreen optimizations" games. Worth a hint in the picker/README.
4. **`FrameArrived` handler is never unregistered** (`V:355`, token discarded). `pool.Close()`
   should release it, but a callback already running can still call `Recreate` on the closed
   pool (`V:371`) because `stop` is set only after `Close` (`V:282-284`). Harmless error today;
   set `stop` first and `RemoveFrameArrived(token)` before `Close`.
5. **Only one frame taken per `FrameArrived`** (`V:357`). After a stall (see #1) queued events
   process stale frames one by one; loop `TryGetNextFrame` and keep the newest.
6. `Capture` drop joins the delivery thread from a tokio worker (`R:841-842`), which can block
   that worker for a `Map` wait + `push_video`. Use `spawn_blocking` for the drop.
7. Restoring the process class (`P:517-519`) overwrites a priority the user changed during
   the share. Minor; compare with the value we set before restoring.

## Suggested order

#5 + #4 + #7a + bug 2 (trivial, smoothness) → #1 (lock/stall) → #2 (no copy per WGC frame) →
#3 (NV12 from the VP) → #6 (resize) → bug 1 (device follow).

## Follow-up 2026-11-29: "PC lags while sharing"

Report: a Windows user shared and the whole PC started lagging. Changes (conservative):

- **Priority boost off by default** (`P`). Process ABOVE_NORMAL applies to every thread,
  including libvpx's encoder threads (VP8 1080p30 ≈ 1-2 cores, 1080p60 ≈ 2 cores, see
  `crates/media/README.md`), so on a CPU-bound game they preempted the game's threads. GPU
  scheduling priority HIGH puts our copies/blits ahead of the game's rendering. Both are now
  opt-in (`FLUXSHARE_PRIORITY=1`); the display-awake request stays; MMCSS "Audio" stays on the
  audio threads only (~10 ms packets, negligible CPU).
- **Default quality 720p30** (was 1080p30 in the app): roughly half the pixels to convert and
  encode. The quality choice is not saved, so this applies to everyone.
- **Encoder "Auto" default**: VP8 at 720p; at 1080p NVENC if available (Linux only), else VP8.
- **Picker always shown** on Windows (also with one screen), so nothing is captured unasked.

Checked and left as is: capture is capped at the share fps (`MinUpdateInterval` 0.9/fps on
24H2, our pacer everywhere, `push_video` pacing), the WGC callback does no GPU work, 3-buffer
pool, fenced readback off the lock, GPU downscale before readback, idle capture without viewers.
Still open from the list above: NV12 output from the video processor (#3, saves the CPU
BGRA→I420 step) and picking the monitor's adapter on hybrid-GPU laptops (#11).
