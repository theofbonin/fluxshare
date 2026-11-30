# Black artifacts in shared screen (Linux, GNOME + NVIDIA)

Symptom: viewers of a share sometimes see black blocks/rectangles for a frame; the sharer's own
screen is fine. Seen with every streaming app on the machine (official Fluxer/Chromium, others).

Machine (2026-11-28): Debian 13, GNOME Shell / mutter 48.7, xdg-desktop-portal-gnome 48.0,
PipeWire 1.4.2, NVIDIA RTX 4070, driver 595.112.07, kernel 6.12, render node reports
`DRM_CAP_SYNCOBJ_TIMELINE = 1`.

## Cause: frames handed over before the GPU finished drawing them

1. With DMA-BUF screencasts, mutter renders the frame into the consumer's buffer on the GPU,
   calls only `cogl_framebuffer_flush()` (= `glFlush`, no wait) and queues the buffer right away
   (`meta-screen-cast-monitor-stream-src.c`, `record_to_framebuffer`;
   `meta-screen-cast-stream-src.c`, `do_record_frame`). The consumer is expected to wait via
   **implicit sync** (fences attached to the DMA-BUF) or **explicit sync**
   (`SPA_META_SyncTimeline`).
2. The NVIDIA driver provides no implicit sync for DMA-BUFs. That's why explicit sync (DRM
   timeline syncobjs) was added to Wayland, XWayland, mutter and PipeWire in 2024. NVIDIA's own
   OBS patch (below) says: *"It is possible for OBS to receive incomplete frames from the
   compositor if the graphics drivers in use do not support implicit synchronization."*
3. When mutter can't simply blit (window casts, several outputs, or when the blit fails), it
   repaints the stage with `CLUTTER_PAINT_FLAG_CLEAR`, which first clears the buffer to black.
   A consumer that reads too early gets black (cleared, not yet painted) or stale areas, the
   **black artifacts**. On the sharer's own screen nothing is wrong.
4. **Measured here** (probe build, 10 s monitor cast at about 18 fps): **43 of 64** full frames
   (67 %) arrived before mutter's GPU work was done. The acquire point signaled about 0.2 ms
   later. Our readback usually loses the race, but not always. That fits "sometimes".
5. Other apps: Chromium/Electron (libwebrtc PipeWire capturer: EGL import + readback, no
   `SyncTimeline` as far as we know), so Fluxer desktop, Discord and browsers all hit the same race.
   OBS ≥ 31.1 has explicit sync. This explains "all apps on the test machine".

SHM buffers (`FLUXSHARE_NO_DMABUF=1`) are not affected: mutter reads them back itself
(synchronously). That costs gnome-shell main-thread CPU, which is why we use DMA-BUF.

### Mutter already supports the fix

- mutter `c7105a70` "screen-cast: Add initial PipeWire explicit sync support" (Wim Taymans,
  Michel Dänzer; in 48.0): with `SPA_META_SyncTimeline` negotiated, mutter attaches an acquire
  point per frame and reuses a buffer only after the consumer signals its release point.
- mutter `7ecda415` (MR !4547, closes mutter#4224) advertises it only if cogl has `SYNC_FD`
  and the DRM device has `DRM_CAP_SYNCOBJ_TIMELINE`. mutter `8a8549a4` (MR !4629) advertises it
  only for DMA-BUF. Both are in Debian's 48.7. Verified: mutter negotiates it with us on this
  machine.
- So the fix belongs in every consumer. Most consumers don't have it yet.

## What we changed (crates/capture)

- `linux/syncobj.rs` (new): opens the render node, checks `DRM_CAP_SYNCOBJ_TIMELINE`, and waits on
  or signals timeline points (`SYNCOBJ_FD_TO_HANDLE` / `TIMELINE_WAIT` / `TIMELINE_SIGNAL`).
- `linux/video.rs`:
  - With DMA-BUF and syncobj support, it offers a `Buffers` param with mandatory
    `metaType = SyncTimeline` (first) plus the `SyncTimeline` meta, with the old params kept as
    fallback (same scheme as OBS).
  - Before `eglCreateImage`/`glReadPixels`, it waits on the CPU for the frame's acquire point
    (max 100 ms; on timeout the frame is dropped instead of sending a half-drawn one).
  - After processing, it signals the release point of every dequeued buffer (skipped ones too,
    each point once), so mutter can reuse them.
  - DMA-BUF plane count now counts only `DmaBuf` data blocks (the 2 syncobj blocks follow the
    planes).
  - Debug log `DMA-BUF frames, explicit sync: true|false` on the first DMA-BUF frame.
- `FLUXSHARE_NO_EXPLICIT_SYNC=1` disables it (back to the old behaviour).
  `FLUXSHARE_NO_DMABUF=1` still forces SHM.
- Tested with `capture_test` on a mutter node. Explicit sync was negotiated, frames kept flowing
  (64 full frames through 3–4 buffers, so releases work), and no frames were dropped. Captured
  frame looked correct. With the env var off, the old path is unchanged.

Not checked: the viewer side end to end (needs a real share). **Test:** share with FluxShare
and watch from another machine. Black blocks should be gone. Compare with
`FLUXSHARE_NO_EXPLICIT_SYNC=1`.

## Capture vs encoder artifacts

- **Capture race (this issue):** sharp black (or stale) rectangles that follow window/UI layout,
  last one frame, and appear on a fast, clean network too.
- **Encoder/network (VP8 via libwebrtc):** blocky, smeared, green or gray macroblocks, usually
  after motion or loss. They persist or spread until the next keyframe (libwebrtc answers
  PLI/FIR itself), then clear at once. Worse at low bitrate or with packet loss.
  If artifacts remain after this fix and look like the second kind, look at bitrate and loss,
  not capture.

## What the user can try system-wide (other apps)

- Nothing in mutter/NVIDIA settings fixes it for apps without explicit sync: mutter 48.7 already
  does its part, and NVIDIA has no implicit-sync switch. Env vars like `__GL_*` or
  `MUTTER_DEBUG_*` don't change this path.
- Use apps that support explicit sync (FluxShare after this change, OBS ≥ 31.1), or apps that
  use SHM screencast buffers (no race, more gnome-shell CPU).
- Keep `nvidia-drm.modeset=1` (default on recent drivers; needed for syncobjs) and a kernel
  ≥ 6.8 (NVIDIA's explicit-sync requirement; 6.12 OK).
- Fullscreen apps that use direct scanout are captured by blitting the app's own buffer. If
  artifacts appear only with a fullscreen game/video, try windowed mode.
- Check whether mutter negotiates explicit sync: `RUST_LOG=1 cargo run -p capture --example
  capture_test -- screen` prints `explicit sync: true`.

## Sources

- mutter source 48.7: `src/backends/meta-screen-cast-stream-src.c`,
  `meta-screen-cast-monitor-stream-src.c` (github.com/GNOME/mutter, tag 48.7)
- mutter commits c7105a70 (explicit sync), 7ecda415 (MR !4547, mutter#4224), 8a8549a4 (MR !4629);
  draft https://gitlab.gnome.org/GNOME/mutter/-/merge_requests/3682
- PipeWire explicit sync: https://gitlab.freedesktop.org/pipewire/pipewire/-/merge_requests/1964,
  commit 9bb5780c "meta: add explicit sync metadata and data type"
- OBS "linux-pipewire: Add explicit sync support" (c2b48230, Doğukan Korkmaztürk, NVIDIA),
  released in OBS 31.1
- KWin screencast explicit sync: https://invent.kde.org/plasma/kwin/-/merge_requests/6204
- NVIDIA forum, same symptom (Discord/Electron, GNOME Wayland, 555):
  https://forums.developer.nvidia.com/t/black-tearing-on-screenshare-output-in-electron-apps-like-discord-on-gnome-wayland-55-58-02/300042
- NVIDIA Wayland notes (explicit sync, kernel ≥ 6.8):
  https://download.nvidia.com/XFree86/Linux-x86_64/560.35.03/README/wayland-issues.html
- Related mutter issues: https://gitlab.gnome.org/GNOME/mutter/-/issues/2532,
  https://gitlab.gnome.org/GNOME/mutter/-/issues/3074
