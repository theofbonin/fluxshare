//! Screen/window capture: xdg-desktop-portal ScreenCast (ashpd) + a PipeWire video stream
//! on its own thread, BGRx/BGRA.
//!
//! Buffers are DMA-BUF when the GPU can import them (see `egl.rs`): the compositor then only
//! blits on the GPU and we read the frame back on our thread. Otherwise (no EGL, no common
//! modifier, import failure) SHM (MemFd/MemPtr), where the compositor reads back on its main
//! thread. `FLUXSHARE_NO_DMABUF=1` forces SHM.
//!
//! The cursor is requested as metadata when the portal supports it, so mouse movement doesn't
//! make the compositor render and read back a whole new frame: we keep a private copy of the
//! last frame and draw the cursor onto it ourselves.

use std::cell::RefCell;
use std::os::fd::OwnedFd;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use ashpd::desktop::screencast::{CursorMode, Screencast, SelectSourcesOptions, SourceType};
use ashpd::desktop::{PersistMode, Session};
use pipewire as pw;
use pw::properties::properties;
use pw::spa;
use spa::param::ParamType;
use spa::param::format::{FormatProperties, MediaSubtype, MediaType};
use spa::param::video::{VideoFormat, VideoInfoRaw};
use spa::pod::{
    ChoiceValue, Object, Pod, Property, PropertyFlags, Value, serialize::PodSerializer,
};
use spa::utils::{Choice, ChoiceEnum, ChoiceFlags, Fraction, Id, Rectangle, SpaTypes};

use super::egl::{self, Egl, Plane};
use super::syncobj::SyncObj;
use crate::{Frame, SourceKind};

static GPU_CAPTURE: AtomicBool = AtomicBool::new(true);

/// "GPU screen capture" setting (default on): read frames from the GPU (DMA-BUF + EGL).
/// Off, the compositor copies them into shared memory instead: the GPU driver is not loaded
/// (~45 MB less with NVIDIA), but the compositor does the readback on its own main thread.
/// Applies to captures started afterwards.
pub fn set_gpu_capture(on: bool) {
    GPU_CAPTURE.store(on, Ordering::Relaxed);
}

/// A screen or window chosen in the portal picker. Dropping it (or `stop`) ends the cast.
pub struct Capture {
    session: Option<Session<Screencast>>,
    restore_token: Option<String>,
    node_id: u32,
    /// `Some` until started; the inner `None` means the default PipeWire remote (`from_node`).
    fd: Mutex<Option<Option<OwnedFd>>>,
    size: Arc<AtomicU64>,
    buffer_type: Arc<AtomicU8>,
    worker: Mutex<Option<Worker>>,
    ended: Arc<tokio::sync::watch::Sender<bool>>,
    cursor_only: Arc<AtomicU64>,
    /// The cursor comes as metadata (else it is embedded in the frames).
    cursor_meta: bool,
    max_size: Mutex<(u32, u32)>,
    idle: Arc<AtomicBool>,
}

struct Worker {
    quit: pw::channel::Sender<()>,
    thread: JoinHandle<()>,
}

/// Show the portal picker (or silently reuse `restore_token`) and open the PipeWire remote.
pub async fn pick(kind: SourceKind, restore_token: Option<String>) -> Result<Capture> {
    let proxy = Screencast::new()
        .await
        .context("screencast portal unavailable")?;
    let session = proxy.create_session(Default::default()).await?;
    // Cursor as metadata: otherwise every mouse move makes the compositor render and read back
    // a full frame for us.
    let cursor_mode = match proxy.available_cursor_modes().await {
        Ok(m) if m.contains(CursorMode::METADATA) => CursorMode::METADATA,
        _ => CursorMode::EMBEDDED,
    };
    tracing::debug!("cursor mode {cursor_mode:?}");
    let sources = match kind {
        SourceKind::Screen => SourceType::MONITOR,
        SourceKind::Window => SourceType::WINDOW,
    };
    proxy
        .select_sources(
            &session,
            SelectSourcesOptions::default()
                .set_sources(sources)
                .set_cursor_mode(cursor_mode)
                .set_persist_mode(PersistMode::ExplicitlyRevoked)
                .set_restore_token(restore_token.as_deref()),
        )
        .await?
        .response()?;
    let streams = proxy
        .start(&session, None, Default::default())
        .await?
        .response()
        .context("screen share was cancelled or refused")?;
    let stream = streams
        .streams()
        .first()
        .ok_or_else(|| anyhow!("portal returned no stream"))?;
    let (w, h) = stream.size().unwrap_or((0, 0));
    let node_id = stream.pipe_wire_node_id();
    let restore_token = streams.restore_token().map(str::to_owned);
    let fd = proxy
        .open_pipe_wire_remote(&session, Default::default())
        .await?;
    Ok(Capture {
        session: Some(session),
        restore_token,
        node_id,
        fd: Mutex::new(Some(Some(fd))),
        size: Arc::new(AtomicU64::new(pack(w.max(0) as u32, h.max(0) as u32))),
        buffer_type: Arc::default(),
        worker: Mutex::new(None),
        ended: Arc::new(tokio::sync::watch::channel(false).0),
        cursor_only: Arc::default(),
        cursor_meta: cursor_mode == CursorMode::METADATA,
        max_size: Mutex::new((0, 0)),
        idle: Arc::default(),
    })
}

impl Capture {
    /// Capture an existing PipeWire node on the default remote, without the portal
    /// (for tests, e.g. a node from mutter's `org.gnome.Mutter.ScreenCast` D-Bus API).
    #[doc(hidden)]
    pub fn from_node(node_id: u32) -> Capture {
        Capture {
            session: None,
            restore_token: None,
            node_id,
            fd: Mutex::new(Some(None)),
            size: Arc::default(),
            buffer_type: Arc::default(),
            worker: Mutex::new(None),
            ended: Arc::new(tokio::sync::watch::channel(false).0),
            cursor_only: Arc::default(),
            cursor_meta: true,
            max_size: Mutex::new((0, 0)),
            idle: Arc::default(),
        }
    }

    /// Kind of buffers the last frame came in: "DmaBuf", "MemFd", "MemPtr" or "none" (no frame yet).
    pub fn buffer_type(&self) -> &'static str {
        match self.buffer_type.load(Ordering::Relaxed) {
            BUF_MEMFD => "MemFd",
            BUF_MEMPTR => "MemPtr",
            BUF_DMABUF => "DmaBuf",
            _ => "none",
        }
    }

    /// Token to pass to the next `pick` to skip the picker (single use; save it every time).
    pub fn restore_token(&self) -> Option<String> {
        self.restore_token.clone()
    }

    /// DMA-BUF frames larger than `width`x`height` are scaled down on the GPU (aspect kept, even
    /// sizes) before they are read back. SHM frames stay full size. 0x0 = never scale.
    /// Call before [`Capture::start`].
    pub fn set_max_size(&self, width: u32, height: u32) {
        *self.max_size.lock().unwrap() = (width, height);
    }

    /// While idle (e.g. nobody watches), at most one frame per [`crate::IDLE_INTERVAL`] is
    /// processed; the others are given back before any import, readback or copy. Takes effect
    /// with the next frame. Can be called any time, also before [`Capture::start`].
    pub fn set_idle(&self, idle: bool) {
        self.idle.store(idle, Ordering::Relaxed);
    }

    /// Start the PipeWire stream. `on_frame` runs on the capture thread for every new frame.
    /// Can only be called once per `Capture`.
    /// `max_fps` caps how often the compositor copies a frame for us (it does that work on its own
    /// main thread, so uncapped capture of a high-refresh monitor makes the whole desktop stutter).
    pub fn start(&self, max_fps: u32, on_frame: impl FnMut(&Frame) + Send + 'static) -> Result<()> {
        let fd = self
            .fd
            .lock()
            .unwrap()
            .take()
            .ok_or_else(|| anyhow!("capture already started"))?;
        let (quit, quit_rx) = pw::channel::channel();
        let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel(1);
        let node_id = self.node_id;
        let size = self.size.clone();
        let ended = self.ended.clone();
        let cursor_only = self.cursor_only.clone();
        let buffer_type = self.buffer_type.clone();
        let cursor_meta = self.cursor_meta;
        let max_size = *self.max_size.lock().unwrap();
        let idle = self.idle.clone();
        let on_frame: Box<dyn FnMut(&Frame) + Send> = Box::new(on_frame);
        let thread = std::thread::Builder::new()
            .name("pw-video".into())
            .spawn(move || {
                let mut state = State::new(on_frame, max_fps.max(1), size, ended, cursor_only);
                state.buffer_type = buffer_type;
                state.cursor_meta = cursor_meta;
                state.max_size = max_size;
                state.idle = idle;
                state.init_dmabuf();
                if let Err(e) = run(fd, node_id, state, quit_rx, &ready_tx) {
                    let _ = ready_tx.send(Err(e));
                }
            })?;
        match ready_rx.recv() {
            Ok(Ok(())) => {
                *self.worker.lock().unwrap() = Some(Worker { quit, thread });
                Ok(())
            }
            Ok(Err(e)) => {
                let _ = thread.join();
                Err(e)
            }
            Err(_) => bail!("pipewire video thread died"),
        }
    }

    /// Resolves when the cast ends on the system side: the portal session was closed (e.g.
    /// GNOME's "stop sharing" button) or the PipeWire stream errored / disconnected.
    pub async fn ended(&self) {
        use futures_util::StreamExt;
        let mut rx = self.ended.subscribe();
        let stream_ended = async move {
            let _ = rx.wait_for(|e| *e).await;
        };
        let portal_closed = async {
            match &self.session {
                Some(s) => match s.receive_closed().await {
                    Ok(mut closed) => {
                        closed.next().await;
                    }
                    Err(_) => std::future::pending().await,
                },
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            () = stream_ended => {}
            () = portal_closed => {}
        }
    }

    /// Stop capturing and close the portal session.
    pub fn stop(self) {}

    /// Frames delivered so far that only moved/changed the cursor (no new screen content).
    pub fn cursor_only_frames(&self) -> u64 {
        self.cursor_only.load(Ordering::Relaxed)
    }

    /// Current frame size (portal hint until the stream negotiates, then the real size).
    pub fn size(&self) -> (u32, u32) {
        let v = self.size.load(Ordering::Relaxed);
        ((v >> 32) as u32, v as u32)
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        if let Some(w) = self.worker.lock().unwrap().take() {
            let _ = w.quit.send(());
            let _ = w.thread.join();
        }
        if let Some(session) = self.session.take() {
            let close = async move {
                let _ = session.close().await;
            };
            match tokio::runtime::Handle::try_current() {
                Ok(h) => {
                    h.spawn(close);
                }
                Err(_) => {
                    if let Ok(rt) = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                    {
                        rt.block_on(close);
                    }
                }
            }
        }
    }
}

const BUF_MEMFD: u8 = 1;
const BUF_MEMPTR: u8 = 2;
const BUF_DMABUF: u8 = 3;

fn pack(w: u32, h: u32) -> u64 {
    (u64::from(w) << 32) | u64::from(h)
}

struct State {
    on_frame: Box<dyn FnMut(&Frame) + Send>,
    info: VideoInfoRaw,
    size: Arc<AtomicU64>,
    ended: Arc<tokio::sync::watch::Sender<bool>>,
    max_fps: u32,
    /// Minimum time between cursor-only frames.
    interval: Duration,
    /// Buffers dequeued in one `process` call (reused).
    bufs: Vec<*mut pw::sys::pw_buffer>,
    cursor: Cursor,
    /// Private copy of the last frame, only used when the cursor comes as metadata.
    last: Vec<u8>,
    last_dims: Option<(u32, u32, u32, bool)>,
    /// Source size of `last` (larger than `last_dims` when scaled on the GPU).
    last_src: (u32, u32),
    /// Top-left of the crop region `last` shows, in buffer coordinates (cursor positions use them).
    last_origin: (u32, u32),
    /// DMA-BUF frames are scaled to fit this (0 = no limit).
    max_size: (u32, u32),
    /// Pixels under the cursor drawn into `last`, and where (x0, y0, x1, y1).
    under: Vec<u8>,
    saved: Option<(usize, usize, usize, usize)>,
    pending: bool,
    last_emit: Option<Instant>,
    cursor_only: Arc<AtomicU64>,
    buffer_type: Arc<AtomicU8>,
    /// Cursor metadata requested (portal cursor mode METADATA). Without it the cursor is in
    /// the frames and no private copy is needed.
    cursor_meta: bool,
    /// DMA-BUF importer; `None` = SHM only.
    egl: Option<Egl>,
    /// Importable modifiers per format (empty list = format offered as SHM only).
    modifiers: Vec<(VideoFormat, Vec<u64>)>,
    /// Negotiated DMA-BUF modifier, `None` for SHM.
    modifier: Option<u64>,
    /// Readback target for DMA-BUF frames when the cursor is embedded (reused).
    readback: Vec<u8>,
    /// Explicit sync (`SPA_META_SyncTimeline`) for DMA-BUF; `None` = not offered.
    sync: Option<SyncObj>,
    /// See [`Capture::set_idle`].
    idle: Arc<AtomicBool>,
    /// Last frame with new video that was processed.
    last_video: Option<Instant>,
    /// Last release point signaled per syncobj fd (cursor-only buffers repeat the old one).
    released: Vec<(i32, u64)>,
}

impl State {
    fn new(
        on_frame: Box<dyn FnMut(&Frame) + Send>,
        max_fps: u32,
        size: Arc<AtomicU64>,
        ended: Arc<tokio::sync::watch::Sender<bool>>,
        cursor_only: Arc<AtomicU64>,
    ) -> Self {
        Self {
            on_frame,
            info: VideoInfoRaw::default(),
            size,
            ended,
            max_fps,
            interval: Duration::from_secs(1) / max_fps,
            bufs: Vec::with_capacity(8),
            cursor: Cursor::default(),
            last: Vec::new(),
            last_dims: None,
            last_src: (0, 0),
            last_origin: (0, 0),
            max_size: (0, 0),
            under: Vec::new(),
            saved: None,
            pending: false,
            last_emit: None,
            cursor_only,
            buffer_type: Arc::default(),
            cursor_meta: true,
            egl: None,
            modifiers: vec![(VideoFormat::BGRx, Vec::new()), (VideoFormat::BGRA, Vec::new())],
            modifier: None,
            readback: Vec::new(),
            sync: None,
            idle: Arc::default(),
            last_video: None,
            released: Vec::new(),
        }
    }

    /// Set up DMA-BUF import (on the capture thread: the GL context is current there).
    fn init_dmabuf(&mut self) {
        if std::env::var_os("FLUXSHARE_NO_DMABUF").is_some_and(|v| v != "0") {
            tracing::info!("DMA-BUF disabled by FLUXSHARE_NO_DMABUF");
            return;
        }
        if !GPU_CAPTURE.load(Ordering::Relaxed) {
            tracing::info!("DMA-BUF disabled by the GPU capture setting");
            return;
        }
        match Egl::new() {
            Ok(e) => {
                for (fmt, mods) in &mut self.modifiers {
                    *mods = e.modifiers(drm_fourcc(*fmt));
                }
                tracing::debug!("DMA-BUF modifiers: {:x?}", self.modifiers);
                self.egl = Some(e);
                match SyncObj::open() {
                    Ok(s) => self.sync = Some(s),
                    Err(e) => tracing::info!("DMA-BUF explicit sync unavailable: {e:#}"),
                }
            }
            Err(e) => tracing::info!("DMA-BUF capture unavailable, using SHM: {e:#}"),
        }
    }

    /// Stop offering DMA-BUF and free the GL context.
    fn disable_dmabuf(&mut self) {
        self.egl = None;
        self.sync = None;
        for (_, mods) in &mut self.modifiers {
            mods.clear();
        }
    }

    /// EnumFormat params: DMA-BUF variants first (if any), then SHM.
    fn enum_formats(&self) -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        if self.egl.is_some() {
            for (fmt, mods) in &self.modifiers {
                if !mods.is_empty()
                    && let Ok(p) = serialize(enum_format(self.max_fps, &[*fmt], Some((mods, true))))
                {
                    out.push(p);
                }
            }
        }
        if let Ok(p) = serialize(enum_format(self.max_fps, &[VideoFormat::BGRx, VideoFormat::BGRA], None)) {
            out.push(p);
        }
        out
    }

    fn due(&self) -> bool {
        self.last_emit.is_none_or(|t| t.elapsed() >= self.interval)
    }

    /// How long the loop may sleep: until a pending cursor-only frame is due, else forever.
    fn timeout(&self) -> pw::loop_::Timeout {
        if !self.pending {
            return pw::loop_::Timeout::Infinite;
        }
        let left = self.last_emit.map_or(Duration::ZERO, |t| self.interval.saturating_sub(t.elapsed()));
        // Whole milliseconds, rounded up (rounding down would spin until due).
        pw::loop_::Timeout::Finite(Duration::from_millis(left.as_nanos().div_ceil(1_000_000) as u64))
    }

    /// Deliver `last` with the cursor drawn on it.
    fn emit(&mut self, cursor_only: bool) {
        let Some((w, h, stride, bgra)) = self.last_dims else {
            return;
        };
        let stride_u = stride as usize;
        if let Some((x0, y0, x1, y1)) = self.saved.take() {
            let row = (x1 - x0) * 4;
            for (i, y) in (y0..y1).enumerate() {
                let o = y * stride_u + x0 * 4;
                self.last[o..o + row].copy_from_slice(&self.under[i * row..(i + 1) * row]);
            }
        }
        self.saved = self.cursor.draw(
            &mut self.last,
            (w as usize, h as usize),
            stride_u,
            (self.last_src.0 as usize, self.last_src.1 as usize),
            (self.last_origin.0 as i64, self.last_origin.1 as i64),
            &mut self.under,
        );
        (self.on_frame)(&Frame {
            width: w,
            height: h,
            stride,
            data: &self.last,
            bgra,
        });
        self.last_emit = Some(Instant::now());
        self.pending = false;
        if cursor_only {
            self.cursor_only.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn flush_pending(&mut self) {
        if self.pending && self.due() {
            self.emit(true);
        }
    }
}

/// Cursor state from `SPA_META_Cursor`, bitmap cached as premultiplied BGRA.
#[derive(Default)]
struct Cursor {
    visible: bool,
    x: i32,
    y: i32,
    hot_x: i32,
    hot_y: i32,
    w: usize,
    h: usize,
    pixels: Vec<u8>,
    /// `pixels` scaled for a downscaled frame, and the (frame size, source size) it is for.
    scaled: Vec<u8>,
    scaled_for: Option<((usize, usize), (usize, usize))>,
}

/// Room for a cursor meta with a `w`x`h` RGBA bitmap.
fn cursor_meta_size(w: u32, h: u32) -> i32 {
    (size_of::<spa::sys::spa_meta_cursor>() + size_of::<spa::sys::spa_meta_bitmap>()) as i32
        + (w * h * 4) as i32
}

impl Cursor {
    /// Apply one buffer's cursor meta. Returns true if anything visible changed.
    fn update(&mut self, m: &[u8]) -> bool {
        use spa::sys::{spa_meta_bitmap, spa_meta_cursor};
        if m.len() < size_of::<spa_meta_cursor>() {
            return false;
        }
        // SAFETY: length checked; the structs are plain integers.
        let c = unsafe { std::ptr::read_unaligned(m.as_ptr().cast::<spa_meta_cursor>()) };
        if c.id == 0 {
            // Cursor not over the shared area.
            return std::mem::replace(&mut self.visible, false);
        }
        let mut changed = !self.visible || (c.position.x, c.position.y) != (self.x, self.y);
        self.visible = true;
        (self.x, self.y) = (c.position.x, c.position.y);
        let bo = c.bitmap_offset as usize;
        if bo < size_of::<spa_meta_cursor>() || bo + size_of::<spa_meta_bitmap>() > m.len() {
            return changed; // no new bitmap
        }
        let img = &m[bo..];
        // SAFETY: length checked above.
        let b = unsafe { std::ptr::read_unaligned(img.as_ptr().cast::<spa_meta_bitmap>()) };
        if b.format == 0 {
            return changed; // no new bitmap
        }
        changed = true;
        self.scaled_for = None;
        (self.hot_x, self.hot_y) = (c.hotspot.x, c.hotspot.y);
        let (w, h) = (b.size.width as usize, b.size.height as usize);
        let (stride, off) = (b.stride.max(0) as usize, b.offset as usize);
        let rgba = [
            (VideoFormat::RGBA, [0, 1, 2, 3]),
            (VideoFormat::BGRA, [2, 1, 0, 3]),
            (VideoFormat::ARGB, [1, 2, 3, 0]),
            (VideoFormat::ABGR, [3, 2, 1, 0]),
        ]
        .iter()
        .find(|(f, _)| f.as_raw() == b.format)
        .map(|p| p.1);
        let fits = off >= size_of::<spa_meta_bitmap>()
            && w > 0
            && h > 0
            && stride >= w * 4
            && off + stride * (h - 1) + w * 4 <= img.len();
        let (Some([r, g, bl, a]), true) = (rgba, fits) else {
            (self.w, self.h) = (0, 0); // empty / unsupported: draw nothing
            return changed;
        };
        self.pixels.clear();
        for row in img[off..].chunks(stride).take(h) {
            for px in row[..w * 4].as_chunks::<4>().0 {
                self.pixels.extend_from_slice(&[px[bl], px[g], px[r], px[a]]);
            }
        }
        (self.w, self.h) = (w, h);
        changed
    }

    /// Blend the cursor onto a BGRx/BGRA frame of size `fw`x`fh` that shows a source region of
    /// size `src` starting at `origin` in buffer coordinates (position and bitmap are scaled to
    /// match), saving the covered pixels into `under`. Returns the covered rectangle.
    fn draw(
        &mut self,
        frame: &mut [u8],
        (fw, fh): (usize, usize),
        stride: usize,
        src: (usize, usize),
        origin: (i64, i64),
        under: &mut Vec<u8>,
    ) -> Option<(usize, usize, usize, usize)> {
        if !self.visible || self.w == 0 {
            return None;
        }
        let (mut left, mut top) = (
            i64::from(self.x) - i64::from(self.hot_x) - origin.0,
            i64::from(self.y) - i64::from(self.hot_y) - origin.1,
        );
        let (pixels, cw, ch) = if src == (fw, fh) || src.0 == 0 || src.1 == 0 {
            (&self.pixels, self.w, self.h)
        } else {
            left = left * fw as i64 / src.0 as i64;
            top = top * fh as i64 / src.1 as i64;
            let cw = (self.w * fw / src.0).max(1);
            let ch = (self.h * fh / src.1).max(1);
            if self.scaled_for != Some(((fw, fh), src)) {
                // Nearest neighbour, once per bitmap and size.
                self.scaled.clear();
                for y in 0..ch {
                    let row = y * self.h / ch * self.w;
                    for x in 0..cw {
                        let o = (row + x * self.w / cw) * 4;
                        self.scaled.extend_from_slice(&self.pixels[o..o + 4]);
                    }
                }
                self.scaled_for = Some(((fw, fh), src));
            }
            (&self.scaled, cw, ch)
        };
        let x0 = left.clamp(0, fw as i64) as usize;
        let y0 = top.clamp(0, fh as i64) as usize;
        let x1 = (left + cw as i64).clamp(0, fw as i64) as usize;
        let y1 = (top + ch as i64).clamp(0, fh as i64) as usize;
        if x0 >= x1 || y0 >= y1 {
            return None;
        }
        under.clear();
        for y in y0..y1 {
            let o = y * stride;
            let dst = &mut frame[o + x0 * 4..o + x1 * 4];
            under.extend_from_slice(dst);
            let cy = (y as i64 - top) as usize;
            let cx = (x0 as i64 - left) as usize;
            let src = &pixels[(cy * cw + cx) * 4..(cy * cw + cx + (x1 - x0)) * 4];
            for (d, s) in dst
                .as_chunks_mut::<4>()
                .0
                .iter_mut()
                .zip(src.as_chunks::<4>().0)
            {
                let inv = 255 - u16::from(s[3]);
                for k in 0..4 {
                    let v = u16::from(s[k]) + (u16::from(d[k]) * inv + 127) / 255;
                    d[k] = v.min(255) as u8;
                }
            }
        }
        Some((x0, y0, x1, y1))
    }
}

fn run(
    fd: Option<OwnedFd>,
    node_id: u32,
    state: State,
    quit_rx: pw::channel::Receiver<()>,
    ready_tx: &std::sync::mpsc::SyncSender<Result<()>>,
) -> Result<()> {
    pw::init();
    let mainloop = pw::main_loop::MainLoopRc::new(None)?;
    let context = pw::context::ContextRc::new(&mainloop, None)?;
    let core = match fd {
        Some(fd) => context.connect_fd_rc(fd, None)?,
        None => context.connect_rc(None)?,
    };
    let stream = pw::stream::StreamBox::new(
        &core,
        "fluxshare-capture",
        properties! {
            *pw::keys::MEDIA_TYPE => "Video",
            *pw::keys::MEDIA_CATEGORY => "Capture",
            *pw::keys::MEDIA_ROLE => "Screen",
        },
    )?;
    let state = Rc::new(RefCell::new(state));
    let formats = state.borrow().enum_formats();
    let _listener = stream
        .add_local_listener_with_user_data(state.clone())
        .state_changed(|_, st, old, new| {
            tracing::debug!("video stream {old:?} -> {new:?}");
            if matches!(new, pw::stream::StreamState::Error(_) | pw::stream::StreamState::Unconnected) {
                st.borrow().ended.send_replace(true);
            }
        })
        .param_changed(|stream, st, id, param| param_changed(stream, &mut st.borrow_mut(), id, param))
        .process(|stream, st| process(stream, &mut st.borrow_mut()))
        .remove_buffer(|_, st, b| {
            if let Some(e) = &mut st.borrow_mut().egl {
                e.forget(b as usize);
            }
        })
        .register()?;

    let mut params = formats
        .iter()
        .map(|f| Pod::from_bytes(f).ok_or_else(|| anyhow!("bad format pod")))
        .collect::<Result<Vec<_>>>()?;
    stream.connect(
        spa::utils::Direction::Input,
        Some(node_id),
        pw::stream::StreamFlags::AUTOCONNECT | pw::stream::StreamFlags::MAP_BUFFERS,
        &mut params,
    )?;

    let quit = Rc::new(std::cell::Cell::new(false));
    let _quit = quit_rx.attach(mainloop.loop_(), {
        let quit = quit.clone();
        move |()| quit.set(true)
    });
    let _ = ready_tx.send(Ok(()));
    // Like `mainloop.run()`, but it also wakes up to deliver a throttled cursor-only frame
    // once `max_fps` allows it (no periodic timer: no wakeups while nothing is pending).
    while !quit.get() {
        let timeout = state.borrow().timeout();
        mainloop.loop_().iterate(timeout);
        state.borrow_mut().flush_pending();
    }
    let _ = stream.disconnect();
    Ok(())
}

fn param_changed(stream: &pw::stream::Stream, st: &mut State, id: u32, param: Option<&Pod>) {
    let Some(param) = param else { return };
    if id != ParamType::Format.as_raw() {
        return;
    }
    if st.info.parse(param).is_err() {
        return;
    }
    let s = st.info.size();
    st.size.store(pack(s.width, s.height), Ordering::Relaxed);
    if let Some(e) = &mut st.egl {
        e.forget_all(); // new buffers follow
    }
    let flags = st.info.flags();
    st.modifier = None;
    if flags.bits() & spa::sys::SPA_VIDEO_FLAG_MODIFIER != 0 && st.egl.is_some() {
        if flags.bits() & spa::sys::SPA_VIDEO_FLAG_MODIFIER_FIXATION_REQUIRED != 0 {
            // The producer offers several modifiers: pick ours (in our preference order), then
            // renegotiate with that one first.
            let offered = offered_modifiers(param);
            let fmt = st.info.format();
            let Some(m) = st
                .modifiers
                .iter()
                .find(|(f, _)| *f == fmt)
                .and_then(|(_, mods)| mods.iter().copied().find(|m| offered.contains(m)))
            else {
                tracing::warn!("no common DMA-BUF modifier, falling back to SHM");
                st.disable_dmabuf();
                renegotiate(stream, st, None);
                return;
            };
            tracing::debug!("fixating DMA-BUF modifier {m:#x}");
            renegotiate(stream, st, Some((fmt, m)));
            return;
        }
        st.modifier = Some(st.info.modifier());
    } else if st.egl.is_some() {
        // SHM was negotiated: the GL context is dead weight.
        st.disable_dmabuf();
    }
    tracing::debug!(
        "video format {:?} {}x{} modifier {:x?}",
        st.info.format(),
        s.width,
        s.height,
        st.modifier
    );
    let data_types = if st.modifier.is_some() {
        1 << spa::sys::SPA_DATA_DmaBuf
    } else {
        (1 << spa::sys::SPA_DATA_MemFd) | (1 << spa::sys::SPA_DATA_MemPtr)
    };
    let buffers = |explicit_sync: bool| {
        let mut properties = vec![
            Property {
                key: spa::sys::SPA_PARAM_BUFFERS_dataType,
                flags: PropertyFlags::empty(),
                value: Value::Choice(ChoiceValue::Int(Choice(
                    ChoiceFlags::empty(),
                    ChoiceEnum::Flags {
                        default: data_types,
                        flags: vec![data_types],
                    },
                ))),
            },
            // Each buffer is a full-resolution frame. We read every frame back right away and give
            // the buffer back, so 2 are enough (the compositor draws into one while we read the other).
            Property {
                key: spa::sys::SPA_PARAM_BUFFERS_buffers,
                flags: PropertyFlags::empty(),
                value: Value::Choice(ChoiceValue::Int(Choice(
                    ChoiceFlags::empty(),
                    ChoiceEnum::Range { default: 2, min: 2, max: 4 },
                ))),
            },
        ];
        if explicit_sync {
            // Matches the producer's Buffers param that adds the two syncobj data blocks.
            properties.push(Property {
                key: spa::sys::SPA_PARAM_BUFFERS_metaType,
                flags: PropertyFlags::MANDATORY,
                value: Value::Int(1 << spa::sys::SPA_META_SyncTimeline),
            });
        }
        Object {
            type_: SpaTypes::ObjectParamBuffers.as_raw(),
            id: ParamType::Buffers.as_raw(),
            properties,
        }
    };
    // Cursor position/bitmap as metadata (only filled when the portal cursor mode is METADATA).
    let meta = Object {
        type_: SpaTypes::ObjectParamMeta.as_raw(),
        id: ParamType::Meta.as_raw(),
        properties: vec![
            Property {
                key: spa::sys::SPA_PARAM_META_type,
                flags: PropertyFlags::empty(),
                value: Value::Id(Id(spa::sys::SPA_META_Cursor)),
            },
            Property {
                key: spa::sys::SPA_PARAM_META_size,
                flags: PropertyFlags::empty(),
                value: Value::Choice(ChoiceValue::Int(Choice(
                    ChoiceFlags::empty(),
                    ChoiceEnum::Range {
                        default: cursor_meta_size(256, 256),
                        min: cursor_meta_size(1, 1),
                        max: cursor_meta_size(512, 512),
                    },
                ))),
            },
        ],
    };
    let mut objs = Vec::new();
    st.released.clear();
    if st.modifier.is_some() && st.sync.is_some() {
        // Explicit sync first (the producer only uses it if it supports it), plain buffers second.
        objs.push(buffers(true));
        objs.push(Object {
            type_: SpaTypes::ObjectParamMeta.as_raw(),
            id: ParamType::Meta.as_raw(),
            properties: vec![
                Property {
                    key: spa::sys::SPA_PARAM_META_type,
                    flags: PropertyFlags::empty(),
                    value: Value::Id(Id(spa::sys::SPA_META_SyncTimeline)),
                },
                Property {
                    key: spa::sys::SPA_PARAM_META_size,
                    flags: PropertyFlags::empty(),
                    value: Value::Int(size_of::<spa::sys::spa_meta_sync_timeline>() as i32),
                },
            ],
        });
    }
    objs.push(buffers(false));
    if st.cursor_meta {
        objs.push(meta);
    }
    // Region of the buffer with content: window captures can be smaller than the stream (GNOME
    // keeps the stream size and crops when the window is smaller), the rest is black.
    objs.push(Object {
        type_: SpaTypes::ObjectParamMeta.as_raw(),
        id: ParamType::Meta.as_raw(),
        properties: vec![
            Property {
                key: spa::sys::SPA_PARAM_META_type,
                flags: PropertyFlags::empty(),
                value: Value::Id(Id(spa::sys::SPA_META_VideoCrop)),
            },
            Property {
                key: spa::sys::SPA_PARAM_META_size,
                flags: PropertyFlags::empty(),
                value: Value::Int(size_of::<spa::sys::spa_meta_region>() as i32),
            },
        ],
    });
    let Ok(bytes) = objs.into_iter().map(serialize).collect::<Result<Vec<_>>>() else {
        return;
    };
    let mut params: Vec<&Pod> = bytes.iter().filter_map(|b| Pod::from_bytes(b)).collect();
    if let Err(e) = stream.update_params(&mut params) {
        tracing::warn!("update_params failed: {e}");
    }
}

/// Offer the EnumFormats again, optionally led by one fixated DMA-BUF format.
fn renegotiate(stream: &pw::stream::Stream, st: &State, fixed: Option<(VideoFormat, u64)>) {
    let mut bytes = Vec::new();
    if let Some((fmt, m)) = fixed
        && let Ok(p) = serialize(enum_format(st.max_fps, &[fmt], Some((&[m], false))))
    {
        bytes.push(p);
    }
    bytes.extend(st.enum_formats());
    let mut params: Vec<&Pod> = bytes.iter().filter_map(|b| Pod::from_bytes(b)).collect();
    if let Err(e) = stream.update_params(&mut params) {
        tracing::warn!("update_params failed: {e}");
    }
}

/// The modifiers listed in a format's modifier property.
fn offered_modifiers(param: &Pod) -> Vec<u64> {
    let Some(prop) = param
        .as_object()
        .ok()
        .and_then(|o| o.find_prop(Id(FormatProperties::VideoModifier.as_raw())))
    else {
        return Vec::new();
    };
    match spa::pod::deserialize::PodDeserializer::deserialize_any_from(prop.value().as_bytes()) {
        Ok((_, Value::Long(m))) => vec![m as u64],
        Ok((_, Value::Choice(ChoiceValue::Long(Choice(_, choice))))) => match choice {
            ChoiceEnum::Enum { default, alternatives } => {
                std::iter::once(default).chain(alternatives).map(|m| m as u64).collect()
            }
            ChoiceEnum::None(m) => vec![m as u64],
            _ => Vec::new(),
        },
        _ => Vec::new(),
    }
}

/// Fits `w`x`h` into `max` (aspect kept, even sizes, never upscaled). 0 = no limit.
fn fit((w, h): (u32, u32), (mw, mh): (u32, u32)) -> (u32, u32) {
    let (mw, mh) = (if mw == 0 { w } else { mw }, if mh == 0 { h } else { mh });
    if w <= mw && h <= mh {
        return (w, h);
    }
    let scale = (f64::from(mw) / f64::from(w)).min(f64::from(mh) / f64::from(h));
    let even = |v: f64| ((v as u32) & !1).max(2);
    (even(f64::from(w) * scale), even(f64::from(h) * scale))
}

fn drm_fourcc(fmt: VideoFormat) -> u32 {
    if fmt == VideoFormat::BGRA { egl::DRM_ARGB8888 } else { egl::DRM_XRGB8888 }
}

/// Where the newest video frame of a `process` call is.
enum Video<'a> {
    Shm(&'a [u8], u32, u8),
    /// Buffer id (`pw_buffer` address), planes, plane count, explicit-sync acquire (syncobj fd, point).
    Dma(usize, [Plane; 4], usize, Option<(i32, u64)>),
}

fn process(stream: &pw::stream::Stream, st: &mut State) {
    // Drain the queue. Video comes from the newest buffer that has any; cursor metadata is
    // applied from every buffer in order (cursor-only buffers carry no new video).
    st.bufs.clear();
    loop {
        // SAFETY: every dequeued buffer is queued back below.
        let b = unsafe { stream.dequeue_raw_buffer() };
        if b.is_null() {
            break;
        }
        st.bufs.push(b);
    }
    let mut video = None;
    let mut crop = None;
    let mut has_meta = false;
    let mut cursor_changed = false;
    for i in 0..st.bufs.len() {
        // SAFETY: a dequeued pw_buffer points to a valid spa_buffer until it is queued back.
        let sb = unsafe { (*st.bufs[i]).buffer };
        if sb.is_null() {
            continue;
        }
        if st.cursor_meta
            && let Some(m) = unsafe { find_meta(sb, spa::sys::SPA_META_Cursor) }
        {
            has_meta = true;
            cursor_changed |= st.cursor.update(m);
        }
        if let Some(v) = unsafe { video_data(sb, &st.info) } {
            crop = unsafe { crop_of(sb, &st.info) };
            video = Some(match v {
                Video::Dma(_, p, n, a) => Video::Dma(st.bufs[i] as usize, p, n, a),
                v => v,
            });
        }
    }
    // Idle: drop video frames (before any GPU or copy work) except one per IDLE_INTERVAL.
    let idle = st.idle.load(Ordering::Relaxed);
    if video.is_some() {
        if idle && st.last_video.is_some_and(|t| t.elapsed() < crate::IDLE_INTERVAL) {
            video = None;
        } else {
            st.last_video = Some(Instant::now());
        }
    }
    let s = st.info.size();
    let (cx, cy, cw, ch) = crop.unwrap_or((0, 0, s.width, s.height));
    if video.is_some() {
        st.size.store(pack(cw, ch), Ordering::Relaxed);
    }
    let bgra = st.info.format() == VideoFormat::BGRA;
    // DMA-BUF: read back into our own memory, then treat it like a mapped SHM buffer.
    let mut dma_target = None;
    // Explicit sync: wait until the compositor's rendering into the buffer is done. If it
    // isn't in time, drop the frame rather than send a half-drawn one.
    let ready = match (&video, &st.sync) {
        (Some(Video::Dma(_, _, _, Some((fd, point)))), Some(sync)) => sync
            .wait(*fd, *point, Duration::from_millis(100))
            .inspect_err(|e| tracing::warn!("DMA-BUF frame dropped: {e:#}"))
            .is_ok(),
        _ => true,
    };
    if let (Some(Video::Dma(id, planes, n, _)), true) = (&video, ready) {
        let (dw, dh) = fit((cw, ch), st.max_size);
        let stride = dw * 4;
        let buf = if has_meta { &mut st.last } else { &mut st.readback };
        buf.resize(stride as usize * dh as usize, 0);
        let (fourcc, modifier) = (drm_fourcc(st.info.format()), st.modifier.unwrap_or(egl::MOD_INVALID));
        let res = match &mut st.egl {
            Some(e) => {
                let full = (s.width, s.height);
                e.read(*id, &planes[..*n], full, (cx, cy, cw, ch), fourcc, modifier, (dw, dh), buf, stride)
            }
            None => Err(anyhow!("no EGL")),
        };
        match res {
            Ok(()) => dma_target = Some((dw, dh)),
            Err(e) => {
                // Drop this modifier and renegotiate; with none left this ends up on SHM.
                if has_meta {
                    st.last_dims = None; // `last` holds no valid frame now
                }
                tracing::warn!("DMA-BUF import failed (modifier {modifier:#x}): {e:#}");
                let fmt = st.info.format();
                if let Some((_, mods)) = st.modifiers.iter_mut().find(|(f, _)| *f == fmt) {
                    mods.retain(|&m| m != modifier);
                }
                if st.modifiers.iter().all(|(_, m)| m.is_empty()) {
                    st.disable_dmabuf();
                }
                renegotiate(stream, st, None);
            }
        }
    }
    match (video, dma_target) {
        (Some(Video::Shm(data, stride, ty)), _) => {
            st.buffer_type.store(ty, Ordering::Relaxed);
            let start = cy as usize * stride as usize + cx as usize * 4;
            let data = &data[start..start + stride as usize * (ch as usize - 1) + cw as usize * 4];
            if has_meta {
                st.last.clear();
                st.last.extend_from_slice(data);
                st.saved = None;
                st.last_dims = Some((cw, ch, stride, bgra));
                st.last_src = (cw, ch);
                st.last_origin = (cx, cy);
                st.emit(false);
            } else {
                // Cursor embedded by the compositor: hand out the mapped buffer itself.
                (st.on_frame)(&Frame { width: cw, height: ch, stride, data, bgra });
            }
        }
        (Some(Video::Dma(_, _, _, acquire)), Some((dw, dh))) => {
            if st.buffer_type.swap(BUF_DMABUF, Ordering::Relaxed) != BUF_DMABUF {
                tracing::debug!("DMA-BUF frames, explicit sync: {}, {dw}x{dh}", acquire.is_some());
            }
            let stride = dw * 4;
            if has_meta {
                st.saved = None;
                st.last_dims = Some((dw, dh, stride, bgra));
                st.last_src = (cw, ch);
                st.last_origin = (cx, cy);
                st.emit(false);
            } else {
                let data = &st.readback;
                (st.on_frame)(&Frame { width: dw, height: dh, stride, data, bgra });
            }
        }
        _ => {
            if has_meta && cursor_changed && st.last_dims.is_some() && !idle {
                if st.due() {
                    st.emit(true);
                } else {
                    st.pending = true;
                }
            }
        }
    }
    for i in 0..st.bufs.len() {
        let b = st.bufs[i];
        // SAFETY: dequeued above; we are done reading it (glReadPixels is synchronous).
        unsafe { release(st, (*b).buffer) };
        // SAFETY: dequeued from this stream above.
        unsafe { stream.queue_raw_buffer(b) };
    }
    st.bufs.clear();
}

/// Explicit sync: signal the buffer's release point so the compositor may reuse it.
///
/// # Safety
/// `sb` must be null or a valid buffer that is still dequeued.
unsafe fn release(st: &mut State, sb: *const spa::sys::spa_buffer) {
    let Some(sync) = &st.sync else { return };
    if sb.is_null() {
        return;
    }
    let Some(m) = (unsafe { find_meta(sb, spa::sys::SPA_META_SyncTimeline) }) else {
        return;
    };
    let Some(fd) = (unsafe { syncobj_fd(sb, 1) }) else {
        return;
    };
    if m.len() < size_of::<spa::sys::spa_meta_sync_timeline>() {
        return;
    }
    // SAFETY: length checked; plain integers.
    let t = unsafe { std::ptr::read_unaligned(m.as_ptr().cast::<spa::sys::spa_meta_sync_timeline>()) };
    let point = t.release_point;
    let last = st.released.iter_mut().find(|(f, _)| *f == fd);
    if point == 0 || last.as_ref().is_some_and(|(_, p)| *p >= point) {
        return; // nothing new to release (e.g. a cursor-only buffer)
    }
    if let Err(e) = sync.signal(fd, point) {
        tracing::warn!("explicit sync release failed: {e:#}");
        return;
    }
    match last {
        Some(l) => l.1 = point,
        None => st.released.push((fd, point)),
    }
}

/// The syncobj fd `from_end` data blocks from the end (1 = release, 2 = acquire), if the buffer
/// carries explicit-sync blocks.
///
/// # Safety
/// `sb` must be a valid buffer that is still dequeued.
unsafe fn syncobj_fd(sb: *const spa::sys::spa_buffer, from_end: usize) -> Option<i32> {
    let sb = unsafe { &*sb };
    let n = sb.n_datas as usize;
    if sb.datas.is_null() || n < 3 {
        return None;
    }
    let d = unsafe { &*sb.datas.add(n - from_end) };
    (d.type_ == spa::sys::SPA_DATA_SyncObj).then_some(d.fd as i32)
}

/// The bytes of metadata `ty` of a buffer.
///
/// # Safety
/// `sb` must be a valid buffer that stays dequeued while the slice is used.
unsafe fn find_meta<'a>(sb: *const spa::sys::spa_buffer, ty: u32) -> Option<&'a [u8]> {
    let sb = unsafe { &*sb };
    if sb.metas.is_null() {
        return None;
    }
    let metas = unsafe { std::slice::from_raw_parts(sb.metas, sb.n_metas as usize) };
    let m = metas.iter().find(|m| m.type_ == ty && !m.data.is_null())?;
    Some(unsafe { std::slice::from_raw_parts(m.data.cast::<u8>(), m.size as usize) })
}

/// The buffer's `SPA_META_VideoCrop` region (x, y, w, h), if set and inside the frame.
///
/// # Safety
/// `sb` must be a valid buffer that is still dequeued.
unsafe fn crop_of(sb: *const spa::sys::spa_buffer, info: &VideoInfoRaw) -> Option<(u32, u32, u32, u32)> {
    let m = unsafe { find_meta(sb, spa::sys::SPA_META_VideoCrop) }?;
    if m.len() < size_of::<spa::sys::spa_meta_region>() {
        return None;
    }
    // SAFETY: length checked; plain integers.
    let r = unsafe { std::ptr::read_unaligned(m.as_ptr().cast::<spa::sys::spa_meta_region>()) }.region;
    let s = info.size();
    let (x, y, w, h) = (u32::try_from(r.position.x).ok()?, u32::try_from(r.position.y).ok()?, r.size.width, r.size.height);
    (w > 0 && h > 0 && x.checked_add(w)? <= s.width && y.checked_add(h)? <= s.height).then_some((x, y, w, h))
}

/// The frame of a buffer, if it carries a complete new video frame: mapped pixels + stride +
/// buffer type for SHM, the planes for DMA-BUF.
///
/// # Safety
/// `sb` must be a valid, mapped buffer that stays dequeued while the result is used.
unsafe fn video_data<'a>(sb: *const spa::sys::spa_buffer, info: &VideoInfoRaw) -> Option<Video<'a>> {
    let sb = unsafe { &*sb };
    if sb.n_datas == 0 || sb.datas.is_null() {
        return None;
    }
    // SAFETY: `Data` is a transparent wrapper of `spa_data` (pipewire-rs casts the same way).
    let datas = unsafe { std::slice::from_raw_parts_mut(sb.datas.cast::<spa::buffer::Data>(), sb.n_datas as usize) };
    let s = info.size();
    let (w, h) = (s.width, s.height);
    let chunk = datas[0].chunk();
    let (offset, len, stride) = (chunk.offset() as usize, chunk.size() as usize, chunk.stride());
    // Size 0 = metadata-only buffer (cursor moved).
    if len == 0 || stride <= 0 || chunk.flags().contains(spa::buffer::ChunkFlags::CORRUPTED) || w == 0 || h == 0 {
        return None;
    }
    let ty = datas[0].type_();
    if ty == spa::buffer::DataType::DmaBuf {
        let mut planes = [Plane { fd: -1, offset: 0, stride: 0 }; 4];
        // Explicit sync appends two syncobj blocks after the planes.
        let n = datas.iter().take(4).take_while(|d| d.type_() == spa::buffer::DataType::DmaBuf).count();
        for (p, d) in planes.iter_mut().zip(&datas[..n]) {
            let c = d.chunk();
            *p = Plane { fd: d.fd() as _, offset: c.offset(), stride: c.stride().max(0) as u32 };
        }
        let acquire = unsafe { find_meta(sb, spa::sys::SPA_META_SyncTimeline) }
            .filter(|m| m.len() >= size_of::<spa::sys::spa_meta_sync_timeline>())
            .zip(unsafe { syncobj_fd(sb, 2) })
            .map(|(m, fd)| {
                // SAFETY: length checked; plain integers.
                let t = unsafe { std::ptr::read_unaligned(m.as_ptr().cast::<spa::sys::spa_meta_sync_timeline>()) };
                (fd, t.acquire_point)
            });
        return Some(Video::Dma(0, planes, n, acquire));
    }
    let ty = match ty {
        spa::buffer::DataType::MemFd => BUF_MEMFD,
        spa::buffer::DataType::MemPtr => BUF_MEMPTR,
        _ => return None,
    };
    let stride = stride as u32;
    if stride < w * 4 {
        return None;
    }
    let needed = stride as usize * (h as usize - 1) + w as usize * 4;
    let bytes = datas[0].data()?;
    let end = offset.saturating_add(len).min(bytes.len());
    let pixels = bytes.get(offset..end)?;
    if pixels.len() < needed {
        return None;
    }
    // SAFETY: the mapping outlives the dequeued buffer (caller contract).
    Some(Video::Shm(unsafe { std::slice::from_raw_parts(pixels.as_ptr(), needed) }, stride, ty))
}

/// One EnumFormat for `formats`. With `modifiers`, a DMA-BUF format: (list, still to fixate).
fn enum_format(max_fps: u32, formats: &[VideoFormat], modifiers: Option<(&[u64], bool)>) -> Object {
    let id = |v: u32| Value::Id(Id(v));
    let prop = |key: u32, value: Value| Property {
        key,
        flags: PropertyFlags::empty(),
        value,
    };
    let mut obj = Object {
        type_: SpaTypes::ObjectParamFormat.as_raw(),
        id: ParamType::EnumFormat.as_raw(),
        properties: vec![
            prop(
                FormatProperties::MediaType.as_raw(),
                id(MediaType::Video.as_raw()),
            ),
            prop(
                FormatProperties::MediaSubtype.as_raw(),
                id(MediaSubtype::Raw.as_raw()),
            ),
            prop(
                FormatProperties::VideoFormat.as_raw(),
                Value::Choice(ChoiceValue::Id(Choice(
                    ChoiceFlags::empty(),
                    ChoiceEnum::Enum {
                        default: Id(formats[0].as_raw()),
                        alternatives: formats.iter().map(|f| Id(f.as_raw())).collect(),
                    },
                ))),
            ),
            prop(
                FormatProperties::VideoSize.as_raw(),
                Value::Choice(ChoiceValue::Rectangle(Choice(
                    ChoiceFlags::empty(),
                    ChoiceEnum::Range {
                        default: Rectangle {
                            width: 1920,
                            height: 1080,
                        },
                        min: Rectangle {
                            width: 1,
                            height: 1,
                        },
                        max: Rectangle {
                            width: 8192,
                            height: 8192,
                        },
                    },
                ))),
            ),
            // Variable framerate, throttled by the compositor to at most `max_fps`.
            prop(
                FormatProperties::VideoFramerate.as_raw(),
                Value::Fraction(Fraction { num: 0, denom: 1 }),
            ),
            prop(
                FormatProperties::VideoMaxFramerate.as_raw(),
                Value::Choice(ChoiceValue::Fraction(Choice(
                    ChoiceFlags::empty(),
                    ChoiceEnum::Range {
                        default: Fraction { num: max_fps, denom: 1 },
                        min: Fraction { num: 1, denom: 1 },
                        max: Fraction { num: max_fps, denom: 1 },
                    },
                ))),
            ),
        ],
    };
    if let Some((mods, fixate)) = modifiers {
        let mut flags = PropertyFlags::MANDATORY;
        if fixate {
            flags |= PropertyFlags::from_bits_retain(spa::sys::SPA_POD_PROP_FLAG_DONT_FIXATE);
        }
        let mods: Vec<i64> = mods.iter().map(|&m| m as i64).collect();
        obj.properties.push(Property {
            key: FormatProperties::VideoModifier.as_raw(),
            flags,
            value: Value::Choice(ChoiceValue::Long(Choice(
                ChoiceFlags::empty(),
                ChoiceEnum::Enum { default: mods[0], alternatives: mods },
            ))),
        });
    }
    obj
}

fn serialize(obj: Object) -> Result<Vec<u8>> {
    Ok(
        PodSerializer::serialize(std::io::Cursor::new(Vec::new()), &Value::Object(obj))
            .map_err(|e| anyhow!("pod serialize: {e:?}"))?
            .0
            .into_inner(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use spa::sys::{spa_meta_bitmap, spa_meta_cursor};

    /// Cursor meta bytes: a 2x2 opaque red RGBA bitmap (if `bitmap`) at (x, y), hotspot (1, 1).
    fn meta(x: i32, y: i32, bitmap: bool) -> Vec<u8> {
        let (cs, bs) = (size_of::<spa_meta_cursor>(), size_of::<spa_meta_bitmap>());
        let mut m = vec![0u8; cs + bs + 16];
        let c = spa_meta_cursor {
            id: 1,
            flags: 0,
            position: spa::sys::spa_point { x, y },
            hotspot: spa::sys::spa_point { x: 1, y: 1 },
            bitmap_offset: if bitmap { cs as u32 } else { 0 },
        };
        let b = spa_meta_bitmap {
            format: VideoFormat::RGBA.as_raw(),
            size: spa::sys::spa_rectangle { width: 2, height: 2 },
            stride: 8,
            offset: bs as u32,
        };
        unsafe {
            std::ptr::write_unaligned(m.as_mut_ptr().cast(), c);
            std::ptr::write_unaligned(m.as_mut_ptr().add(cs).cast(), b);
        }
        for px in m[cs + bs..].chunks_mut(4) {
            px.copy_from_slice(&[255, 0, 0, 255]);
        }
        m
    }

    #[test]
    fn cursor_drawn_moved_and_restored() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let s = seen.clone();
        let on_frame = Box::new(move |f: &Frame| *s.lock().unwrap() = f.data.to_vec());
        let mut st = State::new(on_frame, 30, Arc::default(), Arc::default(), Arc::default());
        // 4x4 BGRx frame, stride 20, all grey.
        st.last = vec![100; 20 * 3 + 16];
        st.last_dims = Some((4, 4, 20, false));
        st.last_src = (4, 4);
        let px = |d: &[u8], x: usize, y: usize| d[y * 20 + x * 4..y * 20 + x * 4 + 4].to_vec();

        assert!(st.cursor.update(&meta(1, 1, true)));
        st.emit(false);
        let d = seen.lock().unwrap().clone();
        assert_eq!(px(&d, 0, 0), [0, 0, 255, 255]); // red in BGR order
        assert_eq!(px(&d, 1, 1), [0, 0, 255, 255]);
        assert_eq!(px(&d, 2, 2), [100; 4]);

        // Position-only update (bitmap cached): old spot restored, new spot drawn.
        assert!(st.cursor.update(&meta(3, 3, false)));
        assert!(!st.cursor.update(&meta(3, 3, false)));
        st.emit(true);
        let d = seen.lock().unwrap().clone();
        assert_eq!(px(&d, 0, 0), [100; 4]);
        assert_eq!(px(&d, 2, 2), [0, 0, 255, 255]);
        assert_eq!(px(&d, 3, 3), [0, 0, 255, 255]);
        assert_eq!(st.cursor_only.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn cursor_scaled_with_frame() {
        let mut c = Cursor::default();
        assert!(c.update(&meta(5, 5, true))); // 2x2 bitmap, top-left at (4, 4) in the source
        // 4x4 frame showing an 8x8 source: cursor at (2, 2), 1x1.
        let mut frame = vec![100u8; 16 * 4];
        let mut under = Vec::new();
        assert_eq!(c.draw(&mut frame, (4, 4), 16, (8, 8), (0, 0), &mut under), Some((2, 2, 3, 3)));
        assert_eq!(frame[2 * 16 + 2 * 4..2 * 16 + 3 * 4], [0, 0, 255, 255]);
        assert_eq!(frame[3 * 16 + 3 * 4..3 * 16 + 4 * 4], [100; 4]);
    }

    #[test]
    fn fit_keeps_aspect_and_even() {
        assert_eq!(fit((2560, 1440), (1920, 1080)), (1920, 1080));
        assert_eq!(fit((2560, 1440), (1280, 720)), (1280, 720));
        assert_eq!(fit((1000, 1000), (1280, 720)), (720, 720));
        assert_eq!(fit((1281, 721), (1280, 720)), (1278, 720));
        assert_eq!(fit((800, 600), (1280, 720)), (800, 600));
        assert_eq!(fit((800, 600), (0, 0)), (800, 600));
    }
}
