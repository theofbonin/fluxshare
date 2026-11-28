//! Screen/window capture with Windows.Graphics.Capture (Windows 10 1903+).
//!
//! Windows has no system picker like the portal, so [`list_sources`] lists monitors/windows for
//! our own UI, and the chosen [`Source::id`] is passed to [`pick`] as the "restore token".
//!
//! Pipeline: WGC frame pool (free-threaded, 2 BGRA buffers) → GPU copy into our own texture →
//! (optional) GPU downscale with the D3D11 video processor to the share size → copy into a
//! staging texture → map → `on_frame`. The frame callback (WGC thread pool) only does the GPU
//! copy; a dedicated thread paces delivery to `max_fps` and always delivers the newest frame,
//! including the last one of a burst (WGC only sends frames when something changed).

use std::mem::ManuallyDrop;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use tokio::sync::watch;
use windows::Foundation::{TimeSpan, TypedEventHandler};
use windows::Graphics::Capture::{Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Graphics::SizeInt32;
use windows::Win32::Foundation::{HMODULE, HWND, LPARAM, RECT};
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_RATIONAL, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::Graphics::Gdi::{EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFOEXW};
use windows::Win32::System::WinRT::Direct3D11::{CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GW_OWNER, GWL_EXSTYLE, GetClassNameW, GetWindow, GetWindowLongW, GetWindowTextLengthW,
    GetWindowTextW, GetWindowThreadProcessId, IsWindow, IsWindowVisible, WS_EX_TOOLWINDOW,
};
use windows::core::{BOOL, IInspectable, Interface};

use super::{ensure_mta, process_name};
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
/// id, `Screen` falls back to the main monitor and `Window` fails.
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
            let (mon, src) = mons
                .iter()
                .find(|(_, s)| s.id == token)
                .or_else(|| mons.first())
                .context("no monitor found")?;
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

    /// Starts capturing; `on_frame` runs on a dedicated thread with BGRA frames, at most
    /// `max_fps` per second, only when the content changed. Can be called once.
    pub fn start(&self, max_fps: u32, on_frame: impl FnMut(&Frame) + Send + 'static) -> Result<()> {
        let mut running = self.running.lock().unwrap();
        if running.is_some() {
            bail!("capture already started");
        }
        let max = *self.max_size.lock().unwrap();
        *running = Some(Running::start(&self.item, max_fps.max(1), max, self.size.clone(), Box::new(on_frame))?);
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

struct Running {
    session: GraphicsCaptureSession,
    pool: Direct3D11CaptureFramePool,
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
}

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.session.Close();
        let _ = self.pool.Close();
        self.shared.state.lock().unwrap().stop = true;
        self.shared.cv.notify_all();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

struct Shared {
    state: Mutex<State>,
    cv: Condvar,
}

/// D3D objects; only touched with the mutex held.
struct State {
    gpu: Gpu,
    /// Newest frame (own copy, so the WGC buffer goes back to the pool at once).
    latest: Option<Tex>,
    pending: bool,
    stop: bool,
    pool_size: SizeInt32,
}

// SAFETY: D3D11 device/context objects are only used with the `Shared::state` mutex held (and
// the device is multithread-protected), never concurrently.
unsafe impl Send for State {}

struct Gpu {
    device: ID3D11Device,
    ctx: ID3D11DeviceContext,
    winrt_device: IDirect3DDevice,
    max: (u32, u32),
    staging: Option<Tex>,
    scaler: Option<Scaler>,
    scaler_failed: bool,
}

struct Tex {
    tex: ID3D11Texture2D,
    w: u32,
    h: u32,
}

const FORMAT: DirectXPixelFormat = DirectXPixelFormat::B8G8R8A8UIntNormalized;

impl Running {
    fn start(
        item: &GraphicsCaptureItem,
        fps: u32,
        max: (u32, u32),
        size: Arc<AtomicU64>,
        on_frame: OnFrame,
    ) -> Result<Self> {
        let (device, ctx) = create_device()?;
        let dxgi: IDXGIDevice = device.cast()?;
        let winrt_device: IDirect3DDevice = unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi) }?.cast()?;
        let pool_size = item.Size()?;
        let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(&winrt_device, FORMAT, 2, pool_size)?;
        let session = pool.CreateCaptureSession(item)?;
        // Optional knobs; older Windows builds lack them.
        let _ = session.SetIsCursorCaptureEnabled(true);
        let _ = session.SetIsBorderRequired(false); // Windows 11: no yellow border
        let _ = session.SetMinUpdateInterval(TimeSpan { Duration: 10_000_000 / fps as i64 }); // Windows 11 24H2

        let gpu = Gpu { device, ctx, winrt_device, max, staging: None, scaler: None, scaler_failed: false };
        let shared = Arc::new(Shared {
            state: Mutex::new(State { gpu, latest: None, pending: false, stop: false, pool_size }),
            cv: Condvar::new(),
        });

        let sh = shared.clone();
        pool.FrameArrived(&TypedEventHandler::<Direct3D11CaptureFramePool, IInspectable>::new(move |pool, _| {
            let Some(pool) = pool.as_ref() else { return Ok(()) };
            let frame = pool.TryGetNextFrame()?;
            let content = frame.ContentSize()?;
            let surface = frame.Surface()?;
            let tex: ID3D11Texture2D = unsafe { surface.cast::<IDirect3DDxgiInterfaceAccess>()?.GetInterface() }?;
            let mut st = sh.state.lock().unwrap();
            if st.stop {
                return Ok(());
            }
            size.store(pack(content), Ordering::Relaxed);
            if let Err(e) = st.store_latest(&tex, content) {
                tracing::warn!("capture frame copy: {e}");
            }
            if content != st.pool_size {
                st.pool_size = content;
                pool.Recreate(&st.gpu.winrt_device, FORMAT, 2, content)?;
            }
            drop(st);
            sh.cv.notify_one();
            Ok(())
        }))?;

        let sh = shared.clone();
        let interval = Duration::from_secs(1) / fps;
        let thread = std::thread::Builder::new()
            .name("fluxshare-capture".into())
            .spawn(move || deliver(&sh, interval, on_frame))?;
        session.StartCapture()?;
        Ok(Self { session, pool, shared, thread: Some(thread) })
    }
}

/// Delivery thread: newest pending frame, at most one per `interval`.
fn deliver(sh: &Shared, interval: Duration, mut on_frame: OnFrame) {
    let mut next = Instant::now();
    let mut st = sh.state.lock().unwrap();
    loop {
        while !st.stop && !st.pending {
            st = sh.cv.wait(st).unwrap();
        }
        if st.stop {
            return;
        }
        let now = Instant::now();
        if now < next {
            st = sh.cv.wait_timeout(st, next - now).unwrap().0;
            continue;
        }
        st.pending = false;
        next = if next + interval < now { now + interval } else { next + interval };
        let State { gpu, latest, .. } = &mut *st;
        if let Some(latest) = latest
            && let Err(e) = gpu.read(latest, &mut on_frame)
        {
            tracing::warn!("capture readback: {e}");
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
    // WGC and our two threads share the device.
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

impl State {
    fn store_latest(&mut self, src: &ID3D11Texture2D, content: SizeInt32) -> Result<()> {
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        unsafe { src.GetDesc(&mut desc) };
        let w = (content.Width.max(1) as u32).min(desc.Width);
        let h = (content.Height.max(1) as u32).min(desc.Height);
        let dst = ensure_tex(&self.gpu.device, &mut self.latest, w, h, false)?;
        let region = D3D11_BOX { left: 0, top: 0, front: 0, right: w, bottom: h, back: 1 };
        unsafe { self.gpu.ctx.CopySubresourceRegion(&dst.tex, 0, 0, 0, 0, src, 0, Some(&region)) };
        self.pending = true;
        Ok(())
    }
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

impl Gpu {
    fn read(&mut self, src: &Tex, on_frame: &mut OnFrame) -> Result<()> {
        let (ow, oh) = fit((src.w, src.h), self.max);
        let mut scaled = false;
        if (ow, oh) != (src.w, src.h) && !self.scaler_failed {
            if !self.scaler.as_ref().is_some_and(|s| s.input == (src.w, src.h) && s.output == (ow, oh)) {
                self.scaler = match Scaler::new(&self.device, &self.ctx, (src.w, src.h), (ow, oh)) {
                    Ok(s) => Some(s),
                    Err(e) => {
                        tracing::warn!("GPU scaler unavailable, sending full-size frames: {e:#}");
                        self.scaler_failed = true;
                        None
                    }
                };
            }
            if let Some(s) = &self.scaler {
                match s.scale(&src.tex) {
                    Ok(()) => scaled = true,
                    Err(e) => {
                        tracing::warn!("GPU scaling failed, sending full-size frames: {e}");
                        self.scaler_failed = true;
                        self.scaler = None;
                    }
                }
            }
        }
        let (source, w, h) = match &self.scaler {
            Some(s) if scaled => (&s.out, ow, oh),
            _ => (&src.tex, src.w, src.h),
        };
        let staging = ensure_tex(&self.device, &mut self.staging, w, h, true)?;
        unsafe { self.ctx.CopyResource(&staging.tex, source) };
        let mut map = D3D11_MAPPED_SUBRESOURCE::default();
        unsafe { self.ctx.Map(&staging.tex, 0, D3D11_MAP_READ, 0, Some(&mut map)) }?;
        let stride = map.RowPitch;
        let len = (stride * (h - 1) + w * 4) as usize;
        // SAFETY: the mapped staging texture has `h` rows of `RowPitch` bytes until Unmap.
        let data = unsafe { std::slice::from_raw_parts(map.pData as *const u8, len) };
        on_frame(&Frame { width: w, height: h, stride, data, bgra: true });
        unsafe { self.ctx.Unmap(&staging.tex, 0) };
        Ok(())
    }
}

/// BGRA → smaller BGRA with the D3D11 video processor (fixed-function, no shaders).
struct Scaler {
    input: (u32, u32),
    output: (u32, u32),
    vctx: ID3D11VideoContext,
    vdev: ID3D11VideoDevice,
    enumerator: ID3D11VideoProcessorEnumerator,
    processor: ID3D11VideoProcessor,
    out: ID3D11Texture2D,
    out_view: ID3D11VideoProcessorOutputView,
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
            Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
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
        let src = RECT { left: 0, top: 0, right: input.0 as i32, bottom: input.1 as i32 };
        let dst = RECT { left: 0, top: 0, right: output.0 as i32, bottom: output.1 as i32 };
        unsafe {
            vctx.VideoProcessorSetStreamFrameFormat(&processor, 0, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE);
            vctx.VideoProcessorSetStreamAutoProcessingMode(&processor, 0, false);
            vctx.VideoProcessorSetStreamSourceRect(&processor, 0, true, Some(&src));
            vctx.VideoProcessorSetStreamDestRect(&processor, 0, true, Some(&dst));
            vctx.VideoProcessorSetOutputTargetRect(&processor, true, Some(&dst));
        }
        Ok(Self { input, output, vctx, vdev, enumerator, processor, out, out_view })
    }

    fn scale(&self, src: &ID3D11Texture2D) -> windows::core::Result<()> {
        let view_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
            FourCC: 0,
            ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_VPIV { MipSlice: 0, ArraySlice: 0 },
            },
        };
        let mut in_view = None;
        unsafe { self.vdev.CreateVideoProcessorInputView(src, &self.enumerator, &view_desc, Some(&mut in_view)) }?;
        let mut stream = D3D11_VIDEO_PROCESSOR_STREAM {
            Enable: true.into(),
            pInputSurface: ManuallyDrop::new(in_view),
            ..Default::default()
        };
        let res = unsafe { self.vctx.VideoProcessorBlt(&self.processor, &self.out_view, 0, std::slice::from_ref(&stream)) };
        unsafe { ManuallyDrop::drop(&mut stream.pInputSurface) };
        res
    }
}
