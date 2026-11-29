# Performance review: `crates/capture` (Linux)

Scope: `src/linux/{video,egl,audio,mod}.rs`, README. Target: 2560x1440 source, NVIDIA RTX 4070
(driver 595), share sizes 720p30 / 1080p30 / 1080p60 (`app/src/real.rs` quality presets).
Review of the code as of 2026-11-28 (commit b0c2264 + uncommitted work by other agents).

## Measurements

- Unit tests: `cargo test -p capture --lib` passes (1 test).
- Micro-benchmarks (Ryzen 7 5800X, `opt-level=s` like the release profile):
  - full-frame copy 2560x1440 BGRA (14.7 MB): **1.75 ms cold** (buffers bigger than L3, which is
    what a fresh compositor buffer looks like), 0.6 ms warm. At 60 fps a single cold copy uses
    about **10 % of one core**.
  - cursor blend (`Cursor::draw`): 48x48 = 10 µs, 96x96 = 38 µs, 256x256 = 284 µs. Not a problem.
- No `cargo bloat`, heaptrack, valgrind or perf installed, and a live capture needs a portal click,
  so the CPU/RAM numbers below are estimates unless marked "measured".
- Dependencies: 62 crates in the normal-deps tree. Biggest is `zbus` (through `ashpd`); nothing
  else heavy. No duplicate runtime crates.

## Findings (ranked by impact / effort)

### 1. Full-resolution readback, then CPU downscale (no `set_max_size` on Linux) - HIGH
- Where: `egl.rs:422-430` (`glReadPixels` at w x h), `video.rs:796-806`; the downscale happens later
  on the CPU in `media/src/share.rs:226-237` (`ARGBScale`, `FILTER_BOX`). `app/src/real.rs:805-807`
  calls `set_max_size` only on Windows.
- Cost: every frame reads back 14.7 MB from the GPU, then the CPU box-scales it to 1080p or 720p.
  `FILTER_BOX` with a non-integer ratio is one of libyuv's slowest paths (estimate: 3-6 ms per
  frame on one core). At 1080p60 that is roughly **20-35 % of one core**. It also keeps a
  14.7 MB `last`/`readback` buffer where 8.3 MB (1080p) or 3.7 MB (720p) would do.
- Fix: add `Capture::set_max_size(w, h)` on Linux (same API as Windows, then remove the
  `#[cfg(windows)]` in `real.rs`). In `Egl::read`, after the import, `glBlitFramebuffer` from the
  imported FBO into a second FBO with a `dw x dh` renderbuffer (`GL_LINEAR`), and `glReadPixels`
  from that. No shaders needed. Scale the cursor too: position x*dw/w, and the cached bitmap
  scaled once in `Cursor::update` (nearest is fine). `fit()` from media decides `dw x dh`
  (keep it even), so media's scale step is skipped.
- Saves: readback 14.7 MB -> 8.3 MB (1080p) / 3.7 MB (720p) per frame; CPU scale gone; RAM
  -6.4 MB (1080p) / -11 MB (720p). Cursor-only frames get cheaper by the same amount.
- Effort: M (about 60-100 lines in egl.rs, plus cursor scaling).

### 2. Synchronous `glReadPixels` into a plain `Vec` (pageable memory) - HIGH
- Where: `egl.rs:420-431`.
- Cost: on NVIDIA, a readback into client memory means GPU -> driver staging buffer -> memcpy
  into our `Vec` (the extra copy is the 1.75 ms/frame measured above at 1440p), and the thread
  waits for the PCIe transfer (about 1.2 ms for 14.7 MB). NVIDIA's driver waits with a
  `sched_yield()` loop by default (`__GL_YIELD` unset), so that wait burns CPU instead of sleeping.
  Estimate: **2-3 ms of CPU per frame at 1440p**, about 12-18 % of a core at 60 fps (less once #1
  shrinks the frame).
- Fix: read into a PBO (`GL_PIXEL_PACK_BUFFER`, `GL_STREAM_READ`), put a `glFenceSync` after it,
  then `glMapBufferRange` and give the mapped pointer to `on_frame` directly (embedded-cursor case:
  no copy into our memory at all). With cursor metadata, map it `READ|WRITE` and draw the cursor
  into the mapping, or copy into `last` once. Two PBOs in turn let frame N be mapped while N+1
  is in flight (one frame of latency, no wait). At minimum, set `__GL_YIELD=USLEEP` while
  libEGL loads (same pattern as `VendorGuard`), so the wait sleeps instead of spinning.
- Effort: M (PBO + fence, about 50 lines). `__GL_YIELD` alone: S.
- Measure: `capture_test` prints its own CPU. Compare before/after on DmaBuf at 1440p60.

### 3. CPU colour conversion: read back BGRA (4 B/px) instead of I420/NV12 (1.5 B/px) - MEDIUM-HIGH
- Where: `egl.rs` readback format; the conversion is in `media/src/share.rs:228-236` (`argb_to_i420`).
- Cost: `argb_to_i420` at 1080p is about 2-3 ms per frame (estimate). The readback is 2.7x larger
  than it needs to be.
- Fix: after #1, render the downscaled texture through a small shader into R8 (Y) and RG8/R8 (UV)
  targets, read those back, and hand I420 planes to media (needs a `Frame` variant with planes).
  This is item 4 in `docs/official-app-perf.md`. With #1+#2+#3, our share CPU is mostly the encoder.
- Effort: L (shader compile/link in egl.rs, `Frame` API change, media path).

### 4. EGLImage created and destroyed every frame; FBO reattached and re-validated - MEDIUM
- Where: `egl.rs:373-393` (`attrs` Vec allocated per frame), `398-404` (`eglCreateImageKHR`),
  `409-418` (`glEGLImageTargetTexture2DOES` + attach + `glCheckFramebufferStatus`), `433-434` (detach + destroy).
- Cost: each import is a DMA-BUF import into the driver (kernel ioctls + driver bookkeeping),
  estimated 0.1-0.5 ms on NVIDIA per frame, plus one small heap allocation per frame. PipeWire
  cycles the same 2-4 buffers for the whole stream, so the work repeats on identical inputs.
- Fix: one (EGLImage, texture, FBO) per PipeWire buffer. Create it in the stream's `add_buffer`
  callback (pipewire-rs 0.10 has `add_buffer`/`remove_buffer`) or lazily, keyed by the
  `pw_buffer` pointer. Destroy it in `remove_buffer` and on `param_changed`. Per frame: only bind
  the cached FBO and read. Put `attrs` in a fixed-size array on the stack.
- Effort: S-M.

### 5. Cursor meta is always requested, so the copy path can run in embedded-cursor mode - MEDIUM (verify)
- Where: `video.rs:682-705` (Meta param requested unconditionally), `784-787` (`has_meta` = "the
  buffer has a cursor meta region"), `827-832` (SHM + `has_meta` = full copy into `last`).
- Cost: if the portal fell back to `CursorMode::EMBEDDED` but mutter still attaches the (empty,
  `id == 0`) cursor meta region we asked for, every SHM frame is copied into `last` for nothing:
  **14.7 MB / 1.75 ms per frame (measured copy)**, plus a 14.7 MB buffer. DMA-BUF only switches
  between buffers, so no extra cost there.
- Fix: record the chosen cursor mode in `pick()` and pass it to `State`. Only add the Meta param,
  and only use the `last` path, when it is METADATA (`from_node`: keep requesting it). Check first
  with `capture_test` on a session forced to EMBEDDED (log `has_meta`).
- Effort: S.

### 6. Read back only the damaged area (`SPA_META_VideoDamage`) - MEDIUM
- Where: `video.rs:796-806` / `egl.rs:422` always read the whole frame.
- Cost: when sharing code or documents, a typical frame changes 1-5 % of the screen, yet we
  transfer and copy 100 %.
- Fix: request `SPA_META_VideoDamage` too. When `last` holds the previous frame (cursor-metadata
  mode), read back only the damaged rectangles into it (`glReadPixels` per rect, with
  `GL_PACK_SKIP_ROWS/PIXELS` set). Fall back to a full read when the damage is missing or large.
  Combine with #1 by scaling the rectangles. The encoder still converts the full frame (CPU), but
  the readback and memcpy drop to almost nothing for static content.
- Effort: M.

### 7. Periodic timer fires at `max_fps` forever - LOW (trivial fix)
- Where: `video.rs:566-570`.
- Cost: 30-120 wakeups/s of `pw-video` even when nothing is pending, which keeps the CPU from
  deep idle states during long static shares. CPU time is tiny (about 0.05 %), but it costs power
  and wakeups.
- Fix: arm a one-shot timer (`update_timer(Some(remaining), None)`) only when `pending` is set in
  `process` (`video.rs:854`), and disarm it in `emit`.
- Effort: S (about 10 lines).

### 8. Buffer count default 3 - LOW-MEDIUM (RAM/VRAM, mostly in gnome-shell)
- Where: `video.rs:671-679` (`default: 3, min: 2, max: 4`).
- Cost: each buffer is a full 14.7 MB frame. With DMA-BUF the buffers sit in mutter's VRAM; with
  SHM they are memfds mapped in **both** processes (counted in both RSS). We process
  synchronously and give every buffer back right away, so the third buffer is rarely used.
- Fix: `default: 2`. Check the mutter log / `pw-top` for skipped frames at 60 fps.
- Saves: 14.7 MB (VRAM in DMA mode; RSS in both processes in SHM mode).
- Effort: S.

### 9. Two (sometimes three) PipeWire contexts - LOW-MEDIUM (RAM, threads)
- Where: `video.rs:544-550` and `audio.rs:63-73`; `list_apps` (`audio.rs:87-89`) opens another
  connection on each call.
- Cost: each `pw_context` loads its SPA support plugins, opens its own socket and starts its own
  data-loop thread, plus our own loop thread. Estimate: 1-3 MB RSS and 2 threads per context.
- Fix: one shared `pw-capture` thread with one main loop/context; video and audio register on it
  (the video `core` uses the portal fd; audio needs the default remote, so use a second `core` on
  the same context). Lower priority than #1-#6.
- Effort: M. Measure first: `/proc/<pid>/status` VmRSS and Threads with and without audio.

### 10. Audio path - LOW (it is already lean)
- Process callback (`audio.rs:578-608`): no allocation in the normal (aligned) case, no locks,
  no logging. The `Vec` fallback for misaligned buffers practically never runs. OK.
- `sync_links` (`audio.rs:489-535`) runs for **every** Port/Client global, including video and
  unrelated ports. Each run allocates (`HashSet`, `Vec`, sorted port lists, `to_string` props) and
  costs O(streams x ports). That is a startup burst of a few hundred calls (about ms total) and then
  rare. Fix: only call it when the port's `node.id` is a tracked stream or the sink. Effort: S.
- With `Filter::Only(pid)`, every playback node of the system stays bound (proxy + listener) for
  the whole capture (`audio.rs:396-417`). Once the props show another PID, drop the proxy
  (a PID never changes). Small RAM and fewer events. Effort: S.
- Latency: no `node.latency` is set, so periods follow the graph quantum (often 1024 = 21 ms).
  media re-chunks to 10 ms, so audio can lag up to about 21 ms behind. Setting
  `node.latency = "480/48000"` brings that down to 10 ms but doubles wakeups. Keep it as is unless
  A/V sync complaints come in.
- Leaks: none found. Links, sink and capture stream belong to our client and are destroyed in
  `teardown`. Proxies are dropped on `global_remove`.

### 11. Other checks (no action needed)
- No logging in hot paths (video: only on negotiation/failure; audio: none per period).
- Per-frame allocations in video: only `attrs` in `Egl::read` (see #4). `bufs`, `under`,
  `pixels`, `last` and `readback` are reused. `resize` is a no-op at a constant size.
- No lock contention: per-frame state lives in a `RefCell` on one thread. The atomics are `Relaxed`.
- Cursor blending: up to 284 µs at 256x256, usually about 10 µs. Fine. Skipping alpha==0 pixels
  would help only marginally.
- Release `opt-level = "s"`: copies are `memcpy` (libc), and the colour/scale work is libyuv (C),
  so `s` costs nothing measurable here.
- Binary size: `ashpd` -> `zbus` is the only big piece and is needed for the portal. Nothing to cut cheaply.
- Outside this crate, related: `media/src/share.rs:224` allocates a new `I420Buffer` (3.1 MB at
  1080p) per frame. A small pool of 2-3 would avoid repeated large malloc/free (mmap churn).

## Suggested order
1. #7, #5, #8, #4 (small, safe; done in one pass).
2. #1 GPU downscale + Linux `set_max_size` (largest CPU win per line of code).
3. #2 PBO + fence (and `__GL_YIELD=USLEEP` right away as a stopgap).
4. #6 damage-based readback, then #3 GPU I420 if the CPU still matters.
Verify each with `capture_test` (CPU %, RSS) on DmaBuf at 1440p, and watch gnome-shell CPU in `top`.
