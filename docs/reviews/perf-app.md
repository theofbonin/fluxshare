# Performance review: app + fluxer-api

Scope: `app/` (src, ui, build.rs, Cargo.toml), `crates/fluxer-api`, workspace release profile.
Read-only review, 2026-11-28. Line numbers are from the tree at review time. Files were being
edited (`real.rs`/`ui.rs`) during the review, so numbers may be a little off.

## Measurements (Linux, Wayland/GNOME, 16 cores, `target/release/fluxshare`)

Sampled from `/proc` (no perf on the test machine). Wakeups = voluntary context switches over the window.

| Scenario | RSS | Anon | Binary file pages | softbuffer shm | CPU | Wakeups |
|---|---|---|---|---|---|---|
| `--mock`, login screen, 10 s idle | 31-34 MB | 6.7 MB | 12-13 MB (1.25 MB dirty) | 7-10 MB | 0 ticks | 21 / 10 s, all on `blocking-1` |
| real, saved token (logged in), 20 s idle | 36 MB | 7.2 MB | ~13 MB | 10 MB | 1 tick / 20 s | 66 / 20 s (41 of them `blocking-1`) |
| `--mock-demo`, watching 30 fps, ~0.4 MP view | 34-35 MB (HWM 38.8) | 9.7 MB | ~13 MB | 7.5 MB | 4-10 % of one core (UI thread) | UI 182/s, smithay-clipboard 156/s, tokio 45/s |
| `MALLOC_ARENA_MAX=2` (mock / demo) | same | 6.67 / 9.71 MB | | | | no measurable change |

Takeaways: idle is already very good (no timers, no repaints, tokio idle). Most of the RSS is
**not heap**: about 13 MB is the binary's own file pages and 7-17 MB is softbuffer's shared-memory
buffers (that number changes from run to run with window size and compositor buffering). Heap and
anonymous memory are only about 6.7 MB.

Binary composition (`cargo bloat --release --crates`, unstripped): `.text` = 26.4 MiB, of which
webrtc_sys is 9.3 MiB plus about 3.8 MiB "[Unknown]" (C++). zbus is 1.0 MiB (two versions),
i_slint_core 0.76, tiny_skia 0.65, livekit 0.63, winit backend 0.48, skrifa 0.44, usvg 0.43,
renderer-software 0.37, fluxshare 0.37, harfrust 0.31, rustls 0.27, reqwest 0.20, ring 0.19,
tokio 0.17, fluxer_api 0.15. Sections in the shipped binary: `.rela.dyn` 2.1 MB, `.eh_frame` 3.0 MB +
`.eh_frame_hdr` 0.5 MB, `.rodata` 6 MB, `.text` 27.6 MB.

---

## Findings (ranked by impact / effort)

### 1. Link with packed relative relocations (DT_RELR): -2.0 MB file, -2.1 MB RSS (measured)
- Where: workspace link flags (`.cargo/config.toml`), Linux only.
- Why: the PIE binary has 2.1 MB of `.rela.dyn` (mostly libwebrtc vtables). ld.so reads all of it
  at startup, so it counts toward RSS for the whole session.
- Measured (same source, `--mock` login screen, binary on ext4): binary file size 40.74 → 38.72 MB;
  resident binary pages 13.1-13.2 → 11.06 MB. `.rela.dyn` 2.1 MB → 5.4 KB + `.relr.dyn` 20 KB.
- Fix:
  ```toml
  [target.x86_64-unknown-linux-gnu]
  rustflags = ["-C", "link-arg=-Wl,-z,pack-relative-relocs"]
  ```
- Caveat: needs glibc ≥ 2.36 at runtime. Debian 12+ and Flatpak freedesktop 23.08+ are fine.
  Ubuntu 22.04 (glibc 2.35) would refuse to start it with a clear "GLIBC_ABI_DT_RELR" error. Also
  needs binutils ≥ 2.38 (Debian 13 has 2.44).
- Effort: XS.

### 2. Gateway parses every frame into a `serde_json::Value` tree, then deep-copies `d`
- Where: `crates/fluxer-api/src/gateway/mod.rs:270` (`from_str::<Value>`), `:279`
  (`p.get("d").cloned()`), then `gateway/model.rs:199-247` (`serde_json::from_value` into the typed
  `Raw*` structs).
- Impact (estimated): a `Value` tree takes roughly 5-10× the JSON text size (one 32 B node per value,
  map nodes, a heap allocation per string). READY and GUILD_CREATE are the big frames. They carry
  `private_channels`, `read_states`, `user_settings`, `relationships`, `roles`, emojis and stickers,
  none of which we use. The peak is text + full tree + **a second full tree** from `.cloned()`.
  glibc often keeps that peak resident afterwards. With this account the anonymous memory only grew
  by about 0.5 MB after login (small account). For accounts with many or large guilds this is the
  main way heap memory can blow up. Ignored and unknown events (`_ => Ok(vec![])`) are also fully
  parsed before being dropped.
- Fix:
  1. One line, halves the peak: take `d` out instead of cloning it (`let d = p.as_object_mut().and_then(|o| o.remove("d")).unwrap_or(Value::Null);`).
  2. Proper fix: enable serde_json's `raw_value` feature. Parse a borrowed envelope
     `struct Env<'a> { op: u8, s: Option<u64>, t: Option<&'a str>, #[serde(borrow)] d: Option<&'a RawValue> }`
     and deserialize `d.get()` straight into `RawReady`/`RawGuild`/... with `from_str`. Unused fields
     are then skipped without allocating, and unknown event types are never parsed at all.
     `Model::apply` would take `&str` instead of `Value`.
- Effort: S (step 1: XS).

### 3. Fat LTO: another -2.3 MB file, -0.3 to -0.5 MB RSS (measured)
- Where: `Cargo.toml:20` (`lto = "thin"`).
- Measured (with RELR on, same source): file 38.72 → 36.39 MB; resident binary pages 11.06 →
  10.6-10.8 MB; dirty binary pages 1.26 → 0.93 MB. Clean release build 2m44s → 5m10s.
- Fix: `lto = "fat"` (keep `opt-level = "s"`, `codegen-units = 1`). Not tested: `opt-level = "z"`.
  Only about half of `.text` is Rust, so expect ≤ 1 MB from it, at some CPU cost in the frame path.
- Effort: XS (cost: slower release builds).

### 4. Voice-state "event storm": full snapshot clone + full UI list rebuild per voice state
- Where:
  - `gateway/model.rs:244-247`: `PASSIVE_UPDATES` turns N voice states into ≥ N `VoiceStatesChanged` events.
  - `model.rs:384-411`: every state "changes" its channel, because it removes and re-adds the member even when nothing differs.
  - `real.rs:463-470`: each event does `snapshot()` (`real.rs:245` → `gateway/mod.rs:95-97`, clones *all* guilds, channels and members) and `send_channels`.
  - `ui.rs:175` / `ui.rs:258`: each one builds a brand-new `ModelRc`, so slint destroys and re-creates every ChannelRow/MemberRow and repaints the whole panel.
- Impact (estimated): guilds with > 250 members are passive and get a batch every 30 s. With
  30 people in voice that is about 30 full snapshot clones plus 30 list rebuilds every 30 s, even
  when nothing visible changed. Each event also queues one `invoke_from_event_loop`.
- Fix (in order of payoff):
  - In `real.rs`, after one gateway event, drain the rest with `try_recv` and rebuild once.
  - In `Model::voice_state`, only emit an event when the member entry really changed (compare before replacing). Dedupe events per batch.
  - In `ui::apply(Channels)`, skip when the `ChannelInfo` list equals the last one sent, or update the existing `VecModel` rows with `set_row_data` so the repeater keeps its instances.
  - Replace `GatewayHandle::state() -> Snapshot` with `with_state(|s| ...)` so callers borrow under the lock instead of cloning everything.
- Effort: M.

### 5. Tokio multi-thread runtime: two idle worker threads plus a blocking `backend` thread
- Where: `app/src/backend.rs:166` (`new_multi_thread().worker_threads(2)`); workspace `Cargo.toml:11` (`rt-multi-thread`).
- Impact (estimated): idle has 8 threads. `backend` sits in `block_on`, and 2 `tokio-rt-worker`
  threads run the tasks. A `current_thread` runtime on the existing `backend` thread removes 2
  threads (their stacks, and the extra malloc arenas they create once they allocate). Expect about
  0.1-0.5 MB and simpler scheduling. All the heavy work (libwebrtc decode/encode, PipeWire) runs on
  their own threads anyway. The only per-frame work left on tokio is `write_rgba` (one libyuv pass,
  about 1-2 ms for a 1080p frame) and the 1080p60 share path. Both fit easily on one thread.
- Fix: `tokio::runtime::Builder::new_current_thread().enable_all().build()`. `spawn_blocking`
  still works. Check that media/capture/livekit don't call `block_in_place` (it panics on
  current_thread). Then drop `rt-multi-thread` if nothing else needs it.
- Effort: XS to try. Verify with a real watch at 1080p60.

### 6. Duplicate D-Bus stacks: zbus 5 (slint) + zbus 6 (ashpd 0.14)
- Where: `crates/capture/Cargo.toml` (`ashpd = 0.14.3` → zbus 6.5); slint's winit backend uses zbus 5.19 for xdg-desktop settings, and you can't turn that off.
- Impact: zbus takes 1.0 MiB of `.text` across both versions (measured with cargo bloat).
  Unifying saves an estimated 0.4-0.5 MB of binary. Each stack also brings its own executor and
  connection threads once used.
- Fix: pin ashpd to the newest release that still uses zbus 5 (check `cargo tree -i zbus` after
  the change), until slint moves to zbus 6.
- Effort: S, if the ashpd API differences are small.

### 7. The only idle wakeup source is upstream: `blocking-1` thread, 2 wakeups/s forever
- Where: zbus 5 (used by slint's winit backend for xdg-desktop settings) → the `blocking` 1.7 crate.
  Its last pool thread loops on `wait_timeout(500 ms)` and never exits (`blocking-1.7.0/src/lib.rs:295-309`).
- Measured: 21 wakeups / 10 s on the login screen, 0 CPU. UI thread, tokio, async-io and zbus
  connection threads all show 0.
- Fix: none in our code. Report it upstream (smol-rs/blocking): let the last thread park without a
  timeout. Or `[patch]` a fork. Low value: the CPU cost is zero, but it stops the process from ever
  reaching zero wakeups.
- Effort: S (upstream PR).

### 8. Browser-login spinner animates for the whole browser round-trip
- Where: `app/ui/login.slint:86` (`Spinner { indeterminate: true; }`).
- Impact (estimated): while the user is in the browser, which can take minutes, slint redraws the
  spinner at the display refresh rate. That is about 60 wakeups/s and repaints of a tiny area,
  roughly 1-2 % of one core with the software renderer. Not measured, because it needs a click to
  reach that screen.
- Fix: use a static "Waiting for browser…" text, or an animated "…" driven by a 500 ms
  timer-backed property.
- Effort: XS.

### 9. Stream view: already efficient; one gap when fullscreen is larger than the stream
- Verified:
  - Frames are pre-scaled by `media` to the view's physical size (`real.rs` watch task → `set_target_size`), so the `Image` (`main_area.slint:155-160`, `image-fit: contain`) is drawn 1:1 through the renderer's contiguous fast path.
  - Rows go straight into the `SharedPixelBuffer` with a single libyuv pass, with no extra copy (`backend.rs:252`, `FrameSink`). Buffers are reused, and the queue depth is 1.
  - Partial repaint works (softbuffer buffer age → `RepaintBufferType::SwappedBuffers`, damage limited to the image).
  - RGBA with alpha = 255 takes the renderer's fast path. RGB8 would only skip the black background fill under the image, and livekit's `yuv_helper` has no I420→RGB24 function. Not worth it.
  - Frame memory is returned after a watch ends (checked glibc behaviour with a cross-thread alloc/free test). There is no lingering retention.
- Gap: `WatchHandle::set_target_size` never upscales (`media/src/watch.rs:258-260`). Fullscreen on a
  display larger than the stream, for example a 1080p stream on a 4K monitor, makes slint scale
  every frame with its per-pixel scalar sampler (non-contiguous path). That is 8.3 MP per frame on
  the UI thread, likely tens of percent of a core at 30-60 fps (estimated). Options: let media
  upscale with libyuv (SIMD, but 2-3 × 33 MB RGBA buffers at 4K), or accept it. Measure on a 4K
  screen before deciding.
- Upstream note: the `smithay-clipboard` thread wakes about 156/s while a stream plays (it shares
  the Wayland connection). Removing it would mean losing slint's clipboard ("Copy code").
- Effort: none, or M for the upscale option.

### 10. Upstream-forced binary weight in slint (for reference)
- `i-slint-backend-winit` forces `i-slint-core` features `svg` and `image-decoders`. That pulls in
  usvg, resvg, tiny-skia 0.12 and image, about 1.3 MiB of `.text` we don't use.
- winit's Wayland CSD (`sctk-adwaita`) brings tiny-skia 0.11 + ab_glyph + ttf-parser (about
  0.8 MiB). It's needed for a title bar on GNOME, so keep it.
- x11rb/x11-dl (about 0.16 MiB) are needed for X11 sessions.
- reqwest, rustls, ring, tungstenite and tokio-tungstenite are each a single version, shared with
  livekit. No duplicates there.
- Fix: none short of patching slint. Optionally ask upstream to make those features optional.

### 11. Unwind tables: `.eh_frame` is 3.5 MB despite `panic = "abort"`
- Where: release profile.
- Fix (not tested): `-C force-unwind-tables=no` for Rust code. Estimated ≤ 1 MB smaller file (the C++ part keeps its tables). Cost: no backtraces on panic.
- Effort: XS. Low priority.

### 12. Smaller items
- `IGNORED_EVENTS` (`gateway/mod.rs:150-163`): consider adding other noise events the server
  sends. Possible candidates, but check the names against the server's event list first: member
  add/update/remove, role create/update/delete, emoji/sticker updates, user/guild settings
  updates, relationship events, channel pins, invites, webhooks. Once finding 2 is done, unknown
  events cost almost nothing anyway.
- `Model::names` (`model.rs:274-278`) learns every user in READY `users[]` and never prunes. Small, and it only grows with the friends/DM list.
- Unbounded channels: UI→backend commands, internal results and gateway commands are all
  driven by user actions or task completion, so there is no growth risk. The gateway→backend
  channel is bounded (256). Frames use a latest-wins slot. Fine.
- `MALLOC_ARENA_MAX=2`: no measurable effect (above). Not worth setting.
- Self-preview (being added in `real.rs`): it is already rate-limited (`PREVIEW_MAX_FPS`) and
  scaled in media before RGBA conversion. Good.
