//! Screen/window capture with Windows.Graphics.Capture (Windows 10 1903+).
//!
//! Windows has no system picker like the portal, so [`list_sources`] lists monitors/windows for
//! our own UI, and the chosen [`Source::id`] is passed to [`pick`] as the "restore token".
//!
//! Pipeline: WGC frame pool (free-threaded, 3 BGRA buffers) → the callback only keeps the newest
//! frame (no GPU work, older frames go back to the pool) → a dedicated thread paces delivery to
//! `max_fps` (newest frame, including the last one of a burst: WGC only sends frames when
//! something changed) → (optional) scale/letterbox with the D3D11 video processor to a fixed
//! output size → copy into one of two staging textures → fence wait → map → `on_frame`.

use std::mem::ManuallyDrop;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use tokio::sync::watch;
use windows::Foundation::{TimeSpan, TypedEventHandler};
use windows::Graphics::Capture::{
    Direct3D11CaptureFrame, Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession,
};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Graphics::SizeInt32;
use windows::Win32::Foundation::{HMODULE, HWND, LPARAM, RECT, WAIT_OBJECT_0};
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_RATIONAL, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::{DXGI_ERROR_WAS_STILL_DRAWING, IDXGIDevice};
use windows::Win32::Graphics::Gdi::{EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFOEXW};
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
use windows::Win32::System::WinRT::Direct3D11::{CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GW_OWNER, GWL_EXSTYLE, GetClassNameW, GetWindow, GetWindowLongW, GetWindowTextLengthW,
    GetWindowTextW, GetWindowThreadProcessId, IsWindow, IsWindowVisible, WS_EX_TOOLWINDOW,
};
use windows::core::{BOOL, IInspectable, Interface};

use super::{OwnedHandle, ensure_mta, process_name};
use crate::{Frame, SourceKind};

/// A capturable monitor or window, for the app's own picker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Source {
    /// Pass to [`pick`] as `restore_token`. Only valid while the monitor/window exists.
    pub id: String,
    /// Window title, or "Screen 1 (2560×1440)" for monitors.
    pub title: String,
    /// Executable name of the window's process ("" for monitors).
    pub app_name: String,
    /// Window's process (0 for monitors).
    pub pid: u32,
}

/// Lists monitors (primary first) or top-level windows that can be captured.
pub fn list_sources(kind: SourceKind) -> Result<Vec<Source>> {
    Ok(match kind {
        SourceKind::Screen => monitors().into_iter().map(|(_, s)| s).collect(),
        SourceKind::Window => windows(),
    })
}

fn monitors() -> Vec<(HMONITOR, Source)> {
    unsafe extern "system" fn cb(mon: HMONITOR, _: HDC, _: *mut RECT, data: LPARAM) -> BOOL {
        unsafe { (*(data.0 as *mut Vec<HMONITOR>)).push(mon) };
        true.into()
    }
    let mut handles: Vec<HMONITOR> = Vec::new();
    let _ = unsafe { EnumDisplayMonitors(None, None, Some(cb), LPARAM(&mut handles as *mut _ as isize)) };
    let mut out: Vec<(bool, HMONITOR, Source)> = Vec::new();
    for (i, mon) in handles.into_iter().enumerate() {
        let mut info = MONITORINFOEXW::default();
        info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
        let ok = unsafe { GetMonitorInfoW(mon, &mut info.monitorInfo) }.as_bool();
        let r = info.monitorInfo.rcMonitor;
        let primary = ok && info.monitorInfo.dwFlags & 1 != 0; // MONITORINFOF_PRIMARY
        let title = format!(
            "Screen {}{} ({}×{})",
            i + 1,
            if primary { ", main" } else { "" },
            r.right - r.left,
            r.bottom - r.top
        );
        let src = Source { id: format!("m:{}", mon.0 as isize), title, app_name: String::new(), pid: 0 };
        out.push((primary, mon, src));
    }
    out.sort_by_key(|(primary, ..)| !primary);
    out.into_iter().map(|(_, m, s)| (m, s)).collect()
}

fn windows() -> Vec<Source> {
    unsafe extern "system" fn cb(hwnd: HWND, data: LPARAM) -> BOOL {
        unsafe { (*(data.0 as *mut Vec<HWND>)).push(hwnd) };
        true.into()
    }
    let mut handles: Vec<HWND> = Vec::new();
    let _ = unsafe { EnumWindows(Some(cb), LPARAM(&mut handles as *mut _ as isize)) };
    let me = std::process::id();
    let mut out = Vec::new();
    for hwnd in handles {
        if !capturable_window(hwnd) {
            continue;
        }
        let mut pid = 0u32;
        unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
        if pid == me {
            continue;
        }
        let mut buf = [0u16; 512];
        let n = unsafe { GetWindowTextW(hwnd, &mut buf) }.max(0) as usize;
        let title = String::from_utf16_lossy(&buf[..n]);
        let app_name = process_name(pid).unwrap_or_default();
        out.push(Source { id: format!("w:{}", hwnd.0 as isize), title, app_name, pid });
    }
    out
}

/// Visible, titled, un-owned, not a tool window, not cloaked (other virtual desktop / UWP
/// placeholder), not the desktop.
fn capturable_window(hwnd: HWND) -> bool {
    unsafe {
        if !IsWindowVisible(hwnd).as_bool() || GetWindowTextLengthW(hwnd) == 0 {
            return false;
        }
        if GetWindow(hwnd, GW_OWNER).is_ok_and(|o| !o.is_invalid()) {
            return false;
        }
        if GetWindowLongW(hwnd, GWL_EXSTYLE) as u32 & WS_EX_TOOLWINDOW.0 != 0 {
            return false;
        }
        let mut cloaked = 0u32;
        if DwmGetWindowAttribute(hwnd, DWMWA_CLOAKED, &mut cloaked as *mut _ as *mut _, 4).is_ok() && cloaked != 0 {
            return false;
        }
        let mut class = [0u16; 64];
        let n = GetClassNameW(hwnd, &mut class).max(0) as usize;
        let class = String::from_utf16_lossy(&class[..n]);
        !matches!(class.as_str(), "Progman" | "WorkerW" | "Shell_TrayWnd")
    }
}

/// Opens the source `restore_token` (a [`Source::id`] from [`list_sources`]). Without a valid
/// id, `Screen` defaults to the main monitor when no id was supplied.
pub async fn pick(kind: SourceKind, restore_token: Option<String>) -> Result<Capture> {
    ensure_mta();
    if !GraphicsCaptureSession::IsSupported().unwrap_or(false) {
        bail!("screen capture needs Windows 10 version 1903 or newer");
    }
    let interop = windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()?;
    let token = restore_token.unwrap_or_default();
    let (item, id, pid): (GraphicsCaptureItem, String, u32) = match kind {
        SourceKind::Screen => {
            let mons = monitors();
            let (mon, src) = if token.is_empty() {
                mons.first()
            } else {
                mons.iter().find(|(_, s)| s.id == token)
            }.context("the chosen monitor is gone")?;
            (unsafe { interop.CreateForMonitor(*mon) }?, src.id.clone(), 0)
        }
        SourceKind::Window => {
            let hwnd = token
                .strip_prefix("w:")
                .and_then(|n| n.parse::<isize>().ok())
                .map(|n| HWND(n as *mut _))
                .filter(|&h| unsafe { IsWindow(Some(h)) }.as_bool())
                .context("the chosen window is gone")?;
            let mut pid = 0u32;
            unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
            (unsafe { interop.CreateForWindow(hwnd) }.context("this window cannot be captured")?, token, pid)
        }
    };
    let size = item.Size()?;
    let (ended_tx, ended_rx) = watch::channel(false);
    let ended_tx = Arc::new(ended_tx);
    let tx = ended_tx.clone();
    let closed_token = item.Closed(&TypedEventHandler::<GraphicsCaptureItem, IInspectable>::new(move |_, _| {
        tracing::debug!("capture item closed");
        tx.send_replace(true);
        Ok(())
    }))?;
    Ok(Capture {
        item,
        closed_token,
        id,
        pid,
        size: Arc::new(AtomicU64::new(pack(size))),
        max_size: Mutex::new((0, 0)),
        ended_tx,
        ended_rx,
        running: Mutex::new(None),
        idle: Arc::default(),
    })
}

fn pack(s: SizeInt32) -> u64 {
    ((s.Width.max(0) as u64) << 32) | s.Height.max(0) as u64
}

/// A picked monitor or window. Dropping it stops the capture.
pub struct Capture {
    item: GraphicsCaptureItem,
    closed_token: i64,
    id: String,
    pid: u32,
    size: Arc<AtomicU64>,
    max_size: Mutex<(u32, u32)>,
    ended_tx: Arc<watch::Sender<bool>>,
    ended_rx: watch::Receiver<bool>,
    running: Mutex<Option<Running>>,
    idle: Arc<AtomicBool>,
}

impl Capture {
    /// The source id (pass it to [`pick`] again to reopen the same source).
    pub fn restore_token(&self) -> Option<String> {
        Some(self.id.clone())
    }

    /// The captured window's process (Windows only; `None` for screens). Its process tree is
    /// what [`crate::capture_app_audio`] should capture for a window share.
    pub fn pid(&self) -> Option<u32> {
        (self.pid != 0).then_some(self.pid)
    }

    /// Windows only: frames larger than `width`×`height` are scaled down on the GPU (aspect
    /// kept) before they are read back. 0×0 = never scale. Call before [`Capture::start`].
    pub fn set_max_size(&self, width: u32, height: u32) {
        *self.max_size.lock().unwrap() = (width, height);
    }

    /// While idle (e.g. nobody watches), at most one frame per [`crate::IDLE_INTERVAL`] is
    /// copied and delivered; the newest one waits (no GPU work) and goes out at once when idle
    /// ends. Can be called any time, also before [`Capture::start`].
    pub fn set_idle(&self, idle: bool) {
        self.idle.store(idle, Ordering::Relaxed);
        if let Some(r) = &*self.running.lock().unwrap() {
            r.shared.cv.notify_all();
        }
    }

    /// Starts capturing; `on_frame` runs on a dedicated thread with BGRA frames, at most
    /// `max_fps` per second, only when the content changed. Can be called once.
    pub fn start(&self, max_fps: u32, on_frame: impl FnMut(&Frame) + Send + 'static) -> Result<()> {
        let mut running = self.running.lock().unwrap();
        if running.is_some() {
            bail!("capture already started");
        }
        let max = *self.max_size.lock().unwrap();
        *running = Some(Running::start(&self.item, max_fps.max(1), max, self.size.clone(), self.idle.clone(), Box::new(on_frame))?);
        Ok(())
    }

    /// Resolves when the source goes away (window closed, monitor unplugged).
    pub async fn ended(&self) {
        let mut rx = self.ended_rx.clone();
        let _ = rx.wait_for(|e| *e).await;
    }

    pub fn stop(self) {}

    /// Source size in pixels (live: follows window resizes).
    pub fn size(&self) -> (u32, u32) {
        let s = self.size.load(Ordering::Relaxed);
        ((s >> 32) as u32, s as u32)
    }

    /// Always 0 on Windows (the cursor is drawn into the frames by WGC).
    pub fn cursor_only_frames(&self) -> u64 {
        0
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        self.running.lock().unwrap().take();
        let _ = self.item.RemoveClosed(self.closed_token);
        self.ended_tx.send_replace(true);
    }
}

type OnFrame = Box<dyn FnMut(&Frame) + Send>;

/// WGC pool buffers: one kept for delivery, one being written, one spare.
const BUFFERS: i32 = 3;

struct Running {
    session: GraphicsCaptureSession,
    pool: Direct3D11CaptureFramePool,
    frame_token: i64,
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
}

impl Drop for Running {
    fn drop(&mut self) {
        // `stop` first, so a callback that is already running does not touch the pool any more.
        self.shared.state.lock().unwrap().stop = true;
        self.shared.cv.notify_all();
        let _ = self.pool.RemoveFrameArrived(self.frame_token);
        let _ = self.session.Close();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        if let Some(f) = self.shared.state.lock().unwrap().latest.take() {
            let _ = f.Close();
        }
        let _ = self.pool.Close();
    }
}

struct Shared {
    state: Mutex<State>,
    cv: Condvar,
}

/// Only held for a few pointer swaps (no GPU work under this lock).
struct State {
    /// Newest WGC frame not delivered yet. Holding it keeps its pool buffer; replacing it
    /// returns the older one at once, so frames the pacer skips cost no GPU work.
    latest: Option<Direct3D11CaptureFrame>,
    stop: bool,
    pool_size: SizeInt32,
    winrt_device: IDirect3DDevice,
}

// SAFETY: the WinRT device wrapper is agile (only passed to `Recreate`); frames are Send.
unsafe impl Send for State {}

const FORMAT: DirectXPixelFormat = DirectXPixelFormat::B8G8R8A8UIntNormalized;

impl Running {
    fn start(
        item: &GraphicsCaptureItem,
        fps: u32,
        max: (u32, u32),
        size: Arc<AtomicU64>,
        idle: Arc<AtomicBool>,
        on_frame: OnFrame,
    ) -> Result<Self> {
        let (device, ctx) = create_device()?;
        let dxgi: IDXGIDevice = device.cast()?;
        let winrt_device: IDirect3DDevice = unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi) }?.cast()?;
        let pool_size = item.Size()?;
        let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(&winrt_device, FORMAT, BUFFERS, pool_size)?;
        let session = pool.CreateCaptureSession(item)?;
        // Optional knobs; older Windows builds lack them.
        let _ = session.SetIsCursorCaptureEnabled(true);
        let _ = session.SetIsBorderRequired(false); // Windows 11: no yellow border
        let _ = session.SetIncludeSecondaryWindows(true); // Windows 11 24H2: menus/popups/dialogs
        // Windows 11 24H2. ~0.9 × the interval: exactly 1/fps aliases with vsync (a frame one tick
        // early waits for the next vsync); our pacer does the exact cap.
        let _ = session.SetMinUpdateInterval(TimeSpan { Duration: 9_000_000 / fps as i64 });

        let gpu = Gpu::new(device, ctx, max);
        let shared = Arc::new(Shared {
            state: Mutex::new(State { latest: None, stop: false, pool_size, winrt_device }),
            cv: Condvar::new(),
        });

        let sh = shared.clone();
        let frame_token =
            pool.FrameArrived(&TypedEventHandler::<Direct3D11CaptureFramePool, IInspectable>::new(move |pool, _| {
                let Some(pool) = pool.as_ref() else { return Ok(()) };
                // After a stall several frames can be queued: keep only the newest.
                let mut frame = None;
                while let Ok(f) = pool.TryGetNextFrame() {
                    if let Some(old) = frame.replace(f) {
                        let _ = old.Close();
                    }
                }
                let Some(frame) = frame else { return Ok(()) };
                let content = frame.ContentSize()?;
                let mut st = sh.state.lock().unwrap();
                if st.stop {
                    let _ = frame.Close();
                    return Ok(());
                }
                size.store(pack(content), Ordering::Relaxed);
                if let Some(old) = st.latest.replace(frame) {
                    let _ = old.Close();
                }
                // Recreate the pool only when the content outgrows it or uses less than half of
                // it (frames are cropped to `ContentSize`), not on every drag-resize step.
                let (cw, ch) = (content.Width as i64, content.Height as i64);
                let (pw, ph) = (st.pool_size.Width as i64, st.pool_size.Height as i64);
                if cw > 0 && ch > 0 && (cw > pw || ch > ph || cw * ch * 2 < pw * ph) {
                    st.pool_size = content;
                    pool.Recreate(&st.winrt_device, FORMAT, BUFFERS, content)?;
                }
                drop(st);
                sh.cv.notify_one();
                Ok(())
            }))?;

        let sh = shared.clone();
        let interval = Duration::from_secs(1) / fps;
        let thread = std::thread::Builder::new()
            .name("fluxshare-capture".into())
            .spawn(move || deliver(&sh, gpu, interval, &idle, on_frame))?;
        session.StartCapture()?;
        Ok(Self { session, pool, frame_token, shared, thread: Some(thread) })
    }
}

/// Delivery thread: newest pending frame, at most about one per `interval`.
///
/// Tolerant pacing: a frame up to `interval / 4` early is taken (condvar timeouts on Windows
/// can oversleep a whole timer tick), the next slot is never closer than `3/4 × interval`, and
/// `on_frame` calls are never closer than `0.97 × interval` (precise `thread::sleep`), so a
/// consumer that drops frames arriving faster than `0.95 × interval` never drops ours.
/// While `idle`, frames also wait until `IDLE_INTERVAL` after the last delivery.
fn deliver(sh: &Shared, mut gpu: Gpu, interval: Duration, idle: &AtomicBool, mut on_frame: OnFrame) {
    let slack = interval / 4;
    let min_gap = interval.mul_f64(0.97);
    let mut next = Instant::now();
    let mut last: Option<Instant> = None;
    loop {
        let frame = {
            let mut st = sh.state.lock().unwrap();
            loop {
                if st.stop {
                    return;
                }
                let now = Instant::now();
                if st.latest.is_none() {
                    st = sh.cv.wait(st).unwrap();
                } else if now + slack < next {
                    st = sh.cv.wait_timeout(st, next - slack - now).unwrap().0;
                } else if let Some(wait) = last
                    .map(|t| (t + crate::IDLE_INTERVAL).saturating_duration_since(now))
                    .filter(|w| !w.is_zero() && idle.load(Ordering::Relaxed))
                {
                    st = sh.cv.wait_timeout(st, wait).unwrap().0;
                } else {
                    break;
                }
            }
            st.latest.take().unwrap()
        };
        let now = Instant::now();
        next = (next + interval).max(now + interval * 3 / 4);

        // GPU copy/scale into a staging texture, then give the buffer back to WGC right away.
        let submitted = gpu.submit(&frame);
        let _ = frame.Close();
        let slot = match submitted {
            Ok(slot) => slot,
            Err(e) => {
                tracing::warn!("capture frame copy: {e:#}");
                continue;
            }
        };
        if let Err(e) = gpu.wait() {
            tracing::warn!("capture GPU wait: {e:#}");
        }
        if sh.state.lock().unwrap().stop {
            return;
        }
        if let Some(gap) = last.map(|t| t.elapsed()).filter(|g| *g < min_gap) {
            std::thread::sleep(min_gap - gap);
        }
        last = Some(Instant::now());
        if let Err(e) = gpu.map(slot, &mut on_frame) {
            tracing::warn!("capture readback: {e:#}");
        }
    }
}

fn create_device() -> Result<(ID3D11Device, ID3D11DeviceContext)> {
    let mut device = None;
    let mut ctx = None;
    let base = D3D11_CREATE_DEVICE_BGRA_SUPPORT;
    let mut res = Err(windows::core::Error::empty());
    for flags in [base | D3D11_CREATE_DEVICE_VIDEO_SUPPORT, base] {
        res = unsafe {
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                HMODULE::default(),
                flags,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut ctx),
            )
        };
        if res.is_ok() {
            break;
        }
    }
    res.context("D3D11CreateDevice")?;
    let (device, ctx) = (device.context("no D3D11 device")?, ctx.context("no D3D11 context")?);
    // WGC and our delivery thread share the device.
    if let Ok(mt) = ctx.cast::<ID3D11Multithread>() {
        let _ = unsafe { mt.SetMultithreadProtected(true) };
    }
    Ok((device, ctx))
}

fn texture(device: &ID3D11Device, w: u32, h: u32, staging: bool) -> Result<ID3D11Texture2D> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: w,
        Height: h,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Usage: if staging { D3D11_USAGE_STAGING } else { D3D11_USAGE_DEFAULT },
        BindFlags: if staging { 0 } else { (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32 },
        CPUAccessFlags: if staging { D3D11_CPU_ACCESS_READ.0 as u32 } else { 0 },
        MiscFlags: 0,
    };
    let mut tex = None;
    unsafe { device.CreateTexture2D(&desc, None, Some(&mut tex)) }?;
    tex.context("CreateTexture2D returned nothing")
}

/// Reuses `slot` if it has the right size, else creates a new texture.
fn ensure_tex<'a>(device: &ID3D11Device, slot: &'a mut Option<Tex>, w: u32, h: u32, staging: bool) -> Result<&'a Tex> {
    if !slot.as_ref().is_some_and(|t| t.w == w && t.h == h) {
        *slot = Some(Tex { tex: texture(device, w, h, staging)?, w, h });
    }
    Ok(slot.as_ref().unwrap())
}

/// Fits `w`×`h` into `max` (aspect kept, even sizes, never upscaled). 0×0 = unlimited.
fn fit((w, h): (u32, u32), (mw, mh): (u32, u32)) -> (u32, u32) {
    if mw == 0 || mh == 0 || (w <= mw && h <= mh) {
        return (w, h);
    }
    let scale = (mw as f64 / w as f64).min(mh as f64 / h as f64);
    let even = |v: f64| ((v as u32) & !1).max(2);
    (even(w as f64 * scale), even(h as f64 * scale))
}

/// `src` scaled to fit inside `out` (aspect kept, may upscale), centred: the letterbox rect.
fn letterbox((sw, sh): (u32, u32), (ow, oh): (u32, u32)) -> RECT {
    let scale = (ow as f64 / sw as f64).min(oh as f64 / sh as f64);
    let w = ((sw as f64 * scale).round() as u32).clamp(1, ow);
    let h = ((sh as f64 * scale).round() as u32).clamp(1, oh);
    let (x, y) = ((ow - w) / 2, (oh - h) / 2);
    RECT { left: x as i32, top: y as i32, right: (x + w) as i32, bottom: (y + h) as i32 }
}

struct Tex {
    tex: ID3D11Texture2D,
    w: u32,
    h: u32,
}

/// Output size, fixed for the share so a window resize does not reset the encoder every frame
/// (resized content is letterboxed). Refitted once a new source size has been stable for 500 ms.
struct OutSize {
    size: (u32, u32),
    src: (u32, u32),
    changed: Option<((u32, u32), Instant)>,
}

const REFIT_AFTER: Duration = Duration::from_millis(500);

/// GPU objects, owned by the delivery thread (the device is multithread-protected for WGC).
struct Gpu {
    device: ID3D11Device,
    ctx: ID3D11DeviceContext,
    max: (u32, u32),
    out: Option<OutSize>,
    /// Two staging textures, used alternately.
    staging: [Option<Tex>; 2],
    next_slot: usize,
    scaler: Option<Scaler>,
    scaler_failed: bool,
    fence: Option<Fence>,
}

// SAFETY: only the delivery thread uses these objects after `Gpu::new`.
unsafe impl Send for Gpu {}

/// Waits for the GPU copy without holding the D3D11 context lock (Windows 10 1703+).
struct Fence {
    fence: ID3D11Fence,
    ctx4: ID3D11DeviceContext4,
    event: OwnedHandle,
    value: u64,
}

impl Fence {
    fn new(device: &ID3D11Device, ctx: &ID3D11DeviceContext) -> Result<Self> {
        let device5: ID3D11Device5 = device.cast()?;
        let ctx4: ID3D11DeviceContext4 = ctx.cast()?;
        let mut fence: Option<ID3D11Fence> = None;
        unsafe { device5.CreateFence(0, D3D11_FENCE_FLAG_NONE, &mut fence) }?;
        let event = OwnedHandle(unsafe { CreateEventW(None, false, false, None) }?);
        Ok(Self { fence: fence.context("no fence")?, ctx4, event, value: 0 })
    }
}

impl Gpu {
    fn new(device: ID3D11Device, ctx: ID3D11DeviceContext, max: (u32, u32)) -> Self {
        let fence = Fence::new(&device, &ctx)
            .inspect_err(|e| tracing::debug!("no D3D11 fence, polling the readback: {e:#}"))
            .ok();
        Self { device, ctx, max, out: None, staging: [None, None], next_slot: 0, scaler: None, scaler_failed: false, fence }
    }

    /// Output size for a source of `src` pixels.
    fn out_size(&mut self, src: (u32, u32)) -> (u32, u32) {
        if self.max.0 == 0 || self.max.1 == 0 || self.scaler_failed {
            return src; // no GPU scaling: frames keep the source size
        }
        let now = Instant::now();
        let fresh = OutSize { size: fit(src, self.max), src, changed: None };
        match &mut self.out {
            None => self.out = Some(fresh),
            Some(o) if o.src == src => o.changed = None,
            Some(o) => match o.changed {
                Some((s, since)) if s == src => {
                    if now - since >= REFIT_AFTER {
                        *o = fresh;
                    }
                }
                _ => o.changed = Some((src, now)),
            },
        }
        self.out.as_ref().unwrap().size
    }

    /// Queues the copy (and scale) of `frame` into a staging texture and flushes. Returns the slot.
    fn submit(&mut self, frame: &Direct3D11CaptureFrame) -> Result<usize> {
        let content = frame.ContentSize()?;
        let surface = frame.Surface()?;
        let tex: ID3D11Texture2D = unsafe { surface.cast::<IDirect3DDxgiInterfaceAccess>()?.GetInterface() }?;
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        unsafe { tex.GetDesc(&mut desc) };
        let src = ((content.Width.max(1) as u32).min(desc.Width), (content.Height.max(1) as u32).min(desc.Height));
        let slot = self.next_slot;
        self.next_slot ^= 1;

        let mut out = self.out_size(src);
        if out != src && !self.scale(&tex, (desc.Width, desc.Height), src, out) {
            out = src;
        }
        let staging = ensure_tex(&self.device, &mut self.staging[slot], out.0, out.1, true)?;
        match &self.scaler {
            Some(s) if out != src => unsafe { self.ctx.CopyResource(&staging.tex, &s.out) },
            _ => {
                let region = D3D11_BOX { left: 0, top: 0, front: 0, right: src.0, bottom: src.1, back: 1 };
                unsafe { self.ctx.CopySubresourceRegion(&staging.tex, 0, 0, 0, 0, &tex, 0, Some(&region)) };
            }
        }
        if let Some(f) = &mut self.fence {
            f.value += 1;
            if let Err(e) = unsafe { f.ctx4.Signal(&f.fence, f.value) } {
                tracing::debug!("fence signal failed, polling instead: {e}");
                self.fence = None;
            }
        }
        unsafe { self.ctx.Flush() };
        Ok(slot)
    }

    /// Scales/letterboxes `src` of `tex` into the scaler output. False = GPU scaling unavailable.
    fn scale(&mut self, tex: &ID3D11Texture2D, tex_size: (u32, u32), src: (u32, u32), out: (u32, u32)) -> bool {
        // Rebuild only when the output size changes or the input outgrows the declared size.
        let fits = |s: &Scaler| s.output == out && tex_size.0 <= s.input.0 && tex_size.1 <= s.input.1;
        if !self.scaler.as_ref().is_some_and(fits) {
            let input = (tex_size.0.max(src.0), tex_size.1.max(src.1));
            match Scaler::new(&self.device, &self.ctx, input, out) {
                Ok(s) => self.scaler = Some(s),
                Err(e) => {
                    tracing::warn!("GPU scaler unavailable, sending full-size frames: {e:#}");
                    self.scaler_failed = true;
                    self.scaler = None;
                    return false;
                }
            }
        }
        if let Err(e) = self.scaler.as_mut().unwrap().blit(tex, src) {
            tracing::warn!("GPU scaling failed, sending full-size frames: {e}");
            self.scaler_failed = true;
            self.scaler = None;
            return false;
        }
        true
    }

    /// Waits until the last submitted copy is done (fence event; else `map` polls).
    fn wait(&self) -> Result<()> {
        if let Some(f) = &self.fence {
            unsafe { f.fence.SetEventOnCompletion(f.value, f.event.0) }?;
            if unsafe { WaitForSingleObject(f.event.0, 1000) } != WAIT_OBJECT_0 {
                bail!("GPU copy took more than 1 s");
            }
        }
        Ok(())
    }

    /// Maps staging `slot` without blocking the context, calls `on_frame`, unmaps.
    fn map(&self, slot: usize, on_frame: &mut OnFrame) -> Result<()> {
        let staging = self.staging[slot].as_ref().context("no staging texture")?;
        let (w, h) = (staging.w, staging.h);
        let mut map = D3D11_MAPPED_SUBRESOURCE::default();
        let mut tries = 0;
        loop {
            let flags = D3D11_MAP_FLAG_DO_NOT_WAIT.0 as u32;
            match unsafe { self.ctx.Map(&staging.tex, 0, D3D11_MAP_READ, flags, Some(&mut map)) } {
                Ok(()) => break,
                Err(e) if e.code() == DXGI_ERROR_WAS_STILL_DRAWING && tries < 1000 => {
                    tries += 1;
                    std::thread::sleep(Duration::from_millis(1));
                }
                Err(e) => return Err(e.into()),
            }
        }
        let stride = map.RowPitch;
        let len = (stride * (h - 1) + w * 4) as usize;
        // SAFETY: the mapped staging texture has `h` rows of `RowPitch` bytes until Unmap.
        let data = unsafe { std::slice::from_raw_parts(map.pData as *const u8, len) };
        on_frame(&Frame { width: w, height: h, stride, data, bgra: true });
        unsafe { self.ctx.Unmap(&staging.tex, 0) };
        Ok(())
    }
}

/// BGRA → BGRA of the output size with the D3D11 video processor (fixed-function, no shaders):
/// scales and letterboxes (black bars) when the source aspect differs.
struct Scaler {
    /// Largest input texture the processor was created for.
    input: (u32, u32),
    output: (u32, u32),
    vctx: ID3D11VideoContext,
    vdev: ID3D11VideoDevice,
    enumerator: ID3D11VideoProcessorEnumerator,
    processor: ID3D11VideoProcessor,
    out: ID3D11Texture2D,
    out_view: ID3D11VideoProcessorOutputView,
    /// Source size the rects are set for.
    src: (u32, u32),
    /// Input views of the (few) WGC pool surfaces, newest last.
    views: Vec<(usize, ID3D11VideoProcessorInputView)>,
}

impl Scaler {
    fn new(device: &ID3D11Device, ctx: &ID3D11DeviceContext, input: (u32, u32), output: (u32, u32)) -> Result<Self> {
        let vdev: ID3D11VideoDevice = device.cast().context("no video device")?;
        let vctx: ID3D11VideoContext = ctx.cast().context("no video context")?;
        let desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
            InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            InputFrameRate: DXGI_RATIONAL { Numerator: 60, Denominator: 1 },
            InputWidth: input.0,
            InputHeight: input.1,
            OutputFrameRate: DXGI_RATIONAL { Numerator: 60, Denominator: 1 },
            OutputWidth: output.0,
            OutputHeight: output.1,
            Usage: D3D11_VIDEO_USAGE_OPTIMAL_QUALITY, // text legibility
        };
        let enumerator = unsafe { vdev.CreateVideoProcessorEnumerator(&desc) }?;
        let support = unsafe { enumerator.CheckVideoProcessorFormat(DXGI_FORMAT_B8G8R8A8_UNORM) }?;
        let both = (D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_INPUT.0 | D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_OUTPUT.0) as u32;
        if support & both != both {
            bail!("video processor does not support BGRA");
        }
        let processor = unsafe { vdev.CreateVideoProcessor(&enumerator, 0) }?;
        let out = texture(device, output.0, output.1, false)?;
        let view_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
            ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 { Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 } },
        };
        let mut out_view = None;
        unsafe { vdev.CreateVideoProcessorOutputView(&out, &enumerator, &view_desc, Some(&mut out_view)) }?;
        let out_view = out_view.context("no output view")?;
        let target = RECT { left: 0, top: 0, right: output.0 as i32, bottom: output.1 as i32 };
        let black = D3D11_VIDEO_COLOR {
            Anonymous: D3D11_VIDEO_COLOR_0 { RGBA: D3D11_VIDEO_COLOR_RGBA { R: 0.0, G: 0.0, B: 0.0, A: 1.0 } },
        };
        unsafe {
            vctx.VideoProcessorSetStreamFrameFormat(&processor, 0, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE);
            vctx.VideoProcessorSetStreamAutoProcessingMode(&processor, 0, false);
            vctx.VideoProcessorSetOutputTargetRect(&processor, true, Some(&target));
            vctx.VideoProcessorSetOutputBackgroundColor(&processor, false, &black);
        }
        Ok(Self { input, output, vctx, vdev, enumerator, processor, out, out_view, src: (0, 0), views: Vec::new() })
    }

    /// Scales the top-left `src` region of `tex` into `out` (letterboxed).
    fn blit(&mut self, tex: &ID3D11Texture2D, src: (u32, u32)) -> windows::core::Result<()> {
        if self.src != src {
            let rect = RECT { left: 0, top: 0, right: src.0 as i32, bottom: src.1 as i32 };
            let dst = letterbox(src, self.output);
            unsafe {
                self.vctx.VideoProcessorSetStreamSourceRect(&self.processor, 0, true, Some(&rect));
                self.vctx.VideoProcessorSetStreamDestRect(&self.processor, 0, true, Some(&dst));
            }
            self.src = src;
        }
        // A cached view keeps its texture alive, so the pointer cannot be reused meanwhile.
        let key = tex.as_raw() as usize;
        if !self.views.iter().any(|(k, _)| *k == key) {
            let view_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
                FourCC: 0,
                ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                    Texture2D: D3D11_TEX2D_VPIV { MipSlice: 0, ArraySlice: 0 },
                },
            };
            let mut view = None;
            unsafe { self.vdev.CreateVideoProcessorInputView(tex, &self.enumerator, &view_desc, Some(&mut view)) }?;
            if self.views.len() >= BUFFERS as usize {
                self.views.remove(0); // surface of a recreated pool
            }
            self.views.push((key, view.ok_or_else(windows::core::Error::empty)?));
        }
        let view = &self.views.iter().find(|(k, _)| *k == key).unwrap().1;
        let mut stream = D3D11_VIDEO_PROCESSOR_STREAM {
            Enable: true.into(),
            pInputSurface: ManuallyDrop::new(Some(view.clone())),
            ..Default::default()
        };
        let res = unsafe { self.vctx.VideoProcessorBlt(&self.processor, &self.out_view, 0, std::slice::from_ref(&stream)) };
        unsafe { ManuallyDrop::drop(&mut stream.pInputSurface) };
        res
    }
}
