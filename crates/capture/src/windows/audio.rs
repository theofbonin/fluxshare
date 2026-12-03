//! Per-app audio via WASAPI process loopback (Windows 10 2004+ / build 19041+), adapted from
//! Fluxer's `win-process-loopback` (AGPL; napi, session-mixer fallback and sample pool dropped).
//!
//! `capture_app_audio(pid)` captures the process tree of `pid` (INCLUDE mode). For browser
//! child processes the tree root is moved up to the browser's main process, as Fluxer does,
//! because tabs play audio from a separate audio-service process.
//! `capture_all_audio_except` uses EXCLUDE mode on our own process tree: everything except
//! FluxShare (so watched streams never echo back).

use std::collections::VecDeque;
use std::mem::{ManuallyDrop, size_of};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use windows::Win32::Foundation::WAIT_OBJECT_0;
use windows::Win32::Media::Audio::{
    AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
    AUDCLNT_STREAMFLAGS_EVENTCALLBACK, AUDCLNT_STREAMFLAGS_LOOPBACK, AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
    AUDIOCLIENT_ACTIVATION_PARAMS, AUDIOCLIENT_ACTIVATION_PARAMS_0, AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
    AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS, ActivateAudioInterfaceAsync, AudioSessionStateActive,
    AudioSessionStateExpired, DEVICE_STATE_ACTIVE, IActivateAudioInterfaceAsyncOperation,
    IActivateAudioInterfaceCompletionHandler, IActivateAudioInterfaceCompletionHandler_Impl, IAudioCaptureClient,
    IAudioClient, IAudioSessionControl2, IAudioSessionManager2, IMMDeviceEnumerator, MMDeviceEnumerator,
    PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE, PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE,
    WAVE_FORMAT_PCM, WAVEFORMATEX, WAVEFORMATEXTENSIBLE, WAVEFORMATEXTENSIBLE_0, eRender,
};
use windows::Win32::Media::KernelStreaming::WAVE_FORMAT_EXTENSIBLE;
use windows::Win32::Media::Multimedia::KSDATAFORMAT_SUBTYPE_IEEE_FLOAT;
use windows::Win32::System::Com::StructuredStorage::{
    PROPVARIANT, PROPVARIANT_0, PROPVARIANT_0_0, PROPVARIANT_0_0_0,
};
use windows::Win32::System::Com::{
    BLOB, CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize, IAgileObject,
    IAgileObject_Impl,
};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows::Win32::System::Threading::{CreateEventW, INFINITE, SetEvent, WaitForMultipleObjects};
use windows::Win32::System::Variant::VT_BLOB;
use windows::core::{Interface, implement, w};

use super::{OwnedHandle, ensure_mta, process_name};
use crate::AudioApp;

const RATE: u32 = 48_000;
const CHANNELS: u16 = 2;
/// Loopback buffer: 20 ms, as in Microsoft's ApplicationLoopback sample (0 lets some drivers pick
/// a larger buffer = more latency).
const BUFFER_HNS: i64 = 200_000;

/// One or more loopback streams and their optional output mixer.
pub struct AudioCapture {
    _mixer: Option<Mixer>,
    _streams: Vec<Loopback>,
}

impl AudioCapture {
    fn single(stream: Loopback) -> Self {
        Self { _mixer: None, _streams: vec![stream] }
    }
}

struct Loopback {
    stop: Arc<OwnedHandle>,
    thread: Option<JoinHandle<()>>,
}

impl Drop for Loopback {
    fn drop(&mut self) {
        let _ = unsafe { SetEvent(self.stop.0) };
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// Every process with an audio session on an active output device (paused ones included),
/// one entry per PID, without FluxShare.
pub fn list_audio_apps() -> Result<Vec<AudioApp>> {
    sessions(false)
}

/// Like [`list_audio_apps`], but only apps whose session is active (actually playing).
pub fn playing_audio_apps() -> Result<Vec<AudioApp>> {
    sessions(true)
}

fn sessions(active_only: bool) -> Result<Vec<AudioApp>> {
    ensure_mta();
    let me = std::process::id();
    let enumerator: IMMDeviceEnumerator =
        unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }.context("MMDeviceEnumerator")?;
    let devices = unsafe { enumerator.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE) }?;
    let mut apps: Vec<AudioApp> = Vec::new();
    for i in 0..unsafe { devices.GetCount() }? {
        let Ok(device) = (unsafe { devices.Item(i) }) else { continue };
        let Ok(manager) = (unsafe { device.Activate::<IAudioSessionManager2>(CLSCTX_ALL, None) }) else { continue };
        let Ok(list) = (unsafe { manager.GetSessionEnumerator() }) else { continue };
        for j in 0..unsafe { list.GetCount() }.unwrap_or(0) {
            let Ok(session) = (unsafe { list.GetSession(j) }) else { continue };
            let state = unsafe { session.GetState() }.unwrap_or(AudioSessionStateExpired);
            if state == AudioSessionStateExpired || (active_only && state != AudioSessionStateActive) {
                continue;
            }
            let Ok(session) = session.cast::<IAudioSessionControl2>() else { continue };
            // S_OK (0) = the system sounds session.
            if unsafe { session.IsSystemSoundsSession() }.0 == 0 {
                continue;
            }
            let Ok(pid) = (unsafe { session.GetProcessId() }) else { continue };
            if pid == 0 || pid == me || apps.iter().any(|a| a.pid == pid) {
                continue;
            }
            let name = process_name(pid).unwrap_or_else(|| format!("PID {pid}"));
            apps.push(AudioApp { pid, name, icon_name: None, title: None, launcher: None });
        }
    }
    Ok(apps)
}

/// Captures the audio of `pid` and its child processes (48 kHz stereo i16, chunks of one
/// WASAPI packet, usually 10 ms). Dropping the returned value stops it.
pub fn capture_app_audio(pid: u32, on_pcm: impl FnMut(&[i16]) + Send + 'static) -> Result<AudioCapture> {
    let me = std::process::id();
    let procs = snapshot_processes();
    if pid == me || is_descendant(&procs, pid, me) {
        bail!("refusing to capture FluxShare's own audio");
    }
    let root = resolve_audio_root_pid(&procs, pid, me);
    if root != pid {
        tracing::debug!("audio root of {pid} is {root}");
    }
    start(root, true, Box::new(on_pcm)).map(AudioCapture::single)
}

/// Captures everything except FluxShare's own process tree. Windows can exclude only one
/// process tree, so other entries of `exclude_pids` are ignored (with a warning).
pub fn capture_all_audio_except(
    exclude_pids: &[u32],
    on_pcm: impl FnMut(&[i16]) + Send + 'static,
) -> Result<AudioCapture> {
    let me = std::process::id();
    if exclude_pids.iter().any(|&p| p != me) {
        tracing::warn!("Windows loopback can only exclude FluxShare itself; ignoring {exclude_pids:?}");
    }
    start(me, false, Box::new(on_pcm)).map(AudioCapture::single)
}

/// Capture only the selected process trees. WASAPI exposes one include tree per client,
/// so combine the streams before calling the consumer.
pub fn capture_apps_audio(
    pids: &[u32],
    on_pcm: impl FnMut(&[i16]) + Send + 'static,
) -> Result<AudioCapture> {
    let me = std::process::id();
    let procs = snapshot_processes();
    let mut roots: Vec<_> = pids.iter().copied()
        .map(|pid| resolve_audio_root_pid(&procs, pid, me))
        .filter(|&root| root != me && !is_descendant(&procs, me, root) && !is_descendant(&procs, root, me))
        .collect();
    roots.sort_unstable();
    roots.dedup();
    let roots: Vec<_> = roots.iter().copied()
        .filter(|&root| !roots.iter().any(|&other| root != other && is_descendant(&procs, root, other)))
        .collect();
    match roots.as_slice() {
        [] => bail!("no audio processes to capture"),
        &[root] => return start(root, true, Box::new(on_pcm)).map(AudioCapture::single),
        _ => {}
    }

    let mut streams = Vec::with_capacity(roots.len());
    let mut inputs = Vec::with_capacity(roots.len());
    for root in roots {
        let input = Arc::new(Mutex::new(VecDeque::with_capacity(MAX_BUFFERED_SAMPLES)));
        let queue = input.clone();
        let stream = start(root, true, Box::new(move |pcm| {
            let mut queue = queue.lock().unwrap();
            let tail = &pcm[pcm.len().saturating_sub(MAX_BUFFERED_SAMPLES)..];
            let excess = (queue.len() + tail.len()).saturating_sub(MAX_BUFFERED_SAMPLES);
            queue.drain(..excess);
            queue.extend(tail.iter().copied());
        }))?;
        streams.push(stream);
        inputs.push(input);
    }
    let mixer = Mixer::start(inputs, on_pcm)?;
    Ok(AudioCapture { _mixer: Some(mixer), _streams: streams })
}

const MIX_PERIOD: Duration = Duration::from_millis(10);
const MIX_SAMPLES: usize = RATE as usize / 100 * CHANNELS as usize;
const MAX_BUFFERED_SAMPLES: usize = 6 * MIX_SAMPLES;

struct Mixer {
    stop: mpsc::Sender<()>,
    thread: Option<JoinHandle<()>>,
}

impl Mixer {
    fn start(
        inputs: Vec<Arc<Mutex<VecDeque<i16>>>>,
        mut on_pcm: impl FnMut(&[i16]) + Send + 'static,
    ) -> Result<Self> {
        let (stop, stopped) = mpsc::channel();
        let thread = std::thread::Builder::new().name("fluxshare-loopback-mix".into()).spawn(move || {
            let _mmcss = super::priority::mmcss_audio();
            let mut next = Instant::now() + 2 * MIX_PERIOD;
            let mut pcm = [0i16; MIX_SAMPLES];
            while stopped.recv_timeout(next.saturating_duration_since(Instant::now())) == Err(mpsc::RecvTimeoutError::Timeout) {
                let mut sum = [0i32; MIX_SAMPLES];
                for input in &inputs {
                    let mut input = input.lock().unwrap();
                    let available = input.len().min(MIX_SAMPLES);
                    for (sample, value) in sum.iter_mut().zip(input.drain(..available)) {
                        *sample = sample.saturating_add(i32::from(value));
                    }
                }
                for (sample, value) in pcm.iter_mut().zip(sum) {
                    *sample = value.clamp(i16::MIN.into(), i16::MAX.into()) as i16;
                }
                on_pcm(&pcm);
                next += MIX_PERIOD;
                if next <= Instant::now() {
                    next = Instant::now() + MIX_PERIOD;
                }
            }
        })?;
        Ok(Self { stop, thread: Some(thread) })
    }
}

impl Drop for Mixer {
    fn drop(&mut self) {
        let _ = self.stop.send(());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

type OnPcm = Box<dyn FnMut(&[i16]) + Send>;

fn start(pid: u32, include_tree: bool, on_pcm: OnPcm) -> Result<Loopback> {
    let stop = Arc::new(OwnedHandle(unsafe { CreateEventW(None, true, false, None) }?));
    let (ready_tx, ready_rx) = mpsc::channel();
    let stop2 = stop.clone();
    let thread = std::thread::Builder::new().name("fluxshare-loopback".into()).spawn(move || {
        if let Err(e) = run(pid, include_tree, on_pcm, &stop2, &ready_tx) {
            // Before "ready" this reaches the caller; afterwards only the log.
            tracing::warn!("audio loopback: {e:#}");
            let _ = ready_tx.send(Err(e));
        }
    })?;
    match ready_rx.recv() {
        Ok(Ok(())) => Ok(Loopback { stop, thread: Some(thread) }),
        Ok(Err(e)) => {
            let _ = thread.join();
            Err(e)
        }
        Err(_) => Err(anyhow!("audio loopback thread died")),
    }
}

struct Com;
impl Drop for Com {
    fn drop(&mut self) {
        unsafe { CoUninitialize() };
    }
}

fn run(
    pid: u32,
    include_tree: bool,
    mut on_pcm: OnPcm,
    stop: &OwnedHandle,
    ready: &mpsc::Sender<Result<()>>,
) -> Result<()> {
    let _com = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_ok().then_some(Com);
    let _mmcss = super::priority::mmcss_audio();
    let client = activate(pid, include_tree, stop)?;
    let float = init_client(&client)?;
    let event = OwnedHandle(unsafe { CreateEventW(None, false, false, None) }?);
    unsafe { client.SetEventHandle(event.0) }?;
    let capture: IAudioCaptureClient = unsafe { client.GetService() }?;
    unsafe { client.Start() }?;
    let _ = ready.send(Ok(()));

    let mut pcm: Vec<i16> = Vec::with_capacity(RATE as usize / 50 * CHANNELS as usize);
    let result = (|| -> Result<()> {
        loop {
            let wait = unsafe { WaitForMultipleObjects(&[event.0, stop.0], false, INFINITE) };
            if wait != WAIT_OBJECT_0 {
                return Ok(()); // stop event (or a failed wait)
            }
            while unsafe { capture.GetNextPacketSize() }? > 0 {
                let mut data = std::ptr::null_mut();
                let mut frames = 0u32;
                let mut flags = 0u32;
                unsafe { capture.GetBuffer(&mut data, &mut frames, &mut flags, None, None) }?;
                let n = frames as usize * CHANNELS as usize;
                pcm.clear();
                if flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 || data.is_null() {
                    pcm.resize(n, 0);
                } else if float {
                    let src = unsafe { std::slice::from_raw_parts(data as *const f32, n) };
                    pcm.extend(src.iter().map(|&s| (s * 32768.0).clamp(-32768.0, 32767.0) as i16));
                } else {
                    pcm.extend_from_slice(unsafe { std::slice::from_raw_parts(data as *const i16, n) });
                }
                unsafe { capture.ReleaseBuffer(frames) }?;
                if !pcm.is_empty() {
                    on_pcm(&pcm);
                }
            }
        }
    })();
    let _ = unsafe { client.Stop() };
    result
}

/// Initializes the loopback client for 48 kHz stereo; float32 first (as Fluxer does), then
/// i16. AUTOCONVERTPCM makes the process-loopback device resample/convert for us.
/// Returns whether the format is float.
fn init_client(client: &IAudioClient) -> Result<bool> {
    let flags = AUDCLNT_STREAMFLAGS_LOOPBACK
        | AUDCLNT_STREAMFLAGS_EVENTCALLBACK
        | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
        | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
    let float = WAVEFORMATEXTENSIBLE {
        Format: WAVEFORMATEX {
            wFormatTag: WAVE_FORMAT_EXTENSIBLE as u16,
            nChannels: CHANNELS,
            nSamplesPerSec: RATE,
            nAvgBytesPerSec: RATE * CHANNELS as u32 * 4,
            nBlockAlign: CHANNELS * 4,
            wBitsPerSample: 32,
            cbSize: (size_of::<WAVEFORMATEXTENSIBLE>() - size_of::<WAVEFORMATEX>()) as u16,
        },
        Samples: WAVEFORMATEXTENSIBLE_0 { wValidBitsPerSample: 32 },
        dwChannelMask: 0x3,
        SubFormat: KSDATAFORMAT_SUBTYPE_IEEE_FLOAT,
    };
    let float_err = match unsafe { client.Initialize(AUDCLNT_SHAREMODE_SHARED, flags, BUFFER_HNS, 0, &float.Format, None) } {
        Ok(()) => return Ok(true),
        Err(e) => e,
    };
    let pcm = WAVEFORMATEX {
        wFormatTag: WAVE_FORMAT_PCM as u16,
        nChannels: CHANNELS,
        nSamplesPerSec: RATE,
        nAvgBytesPerSec: RATE * CHANNELS as u32 * 2,
        nBlockAlign: CHANNELS * 2,
        wBitsPerSample: 16,
        cbSize: 0,
    };
    unsafe { client.Initialize(AUDCLNT_SHAREMODE_SHARED, flags, BUFFER_HNS, 0, &pcm, None) }
        .map_err(|e| anyhow!("IAudioClient::Initialize failed (float: {float_err}, s16: {e})"))?;
    Ok(false)
}

// ---- activation (ActivateAudioInterfaceAsync with a completion handler) ----

/// Activation result, written by the completion handler (an MTA thread).
struct Activation(Mutex<Option<windows::core::Result<IAudioClient>>>);
// SAFETY: the client is created for the MTA and handed over exactly once.
unsafe impl Send for Activation {}
unsafe impl Sync for Activation {}

#[implement(IActivateAudioInterfaceCompletionHandler, IAgileObject)]
struct Completion {
    done: Arc<OwnedHandle>,
    result: Arc<Activation>,
}

impl IAgileObject_Impl for Completion_Impl {}

impl IActivateAudioInterfaceCompletionHandler_Impl for Completion_Impl {
    fn ActivateCompleted(
        &self,
        op: windows::core::Ref<IActivateAudioInterfaceAsyncOperation>,
    ) -> windows::core::Result<()> {
        let outcome = (|| {
            let op = op.ok()?;
            let mut hr = windows::core::HRESULT(0);
            let mut unknown = None;
            unsafe { op.GetActivateResult(&mut hr, &mut unknown) }?;
            hr.ok()?;
            unknown.ok_or_else(|| windows::core::Error::from_hresult(windows::core::HRESULT(-1)))?.cast::<IAudioClient>()
        })();
        *self.result.0.lock().unwrap() = Some(outcome);
        let _ = unsafe { SetEvent(self.done.0) };
        Ok(())
    }
}

fn activate(pid: u32, include_tree: bool, stop: &OwnedHandle) -> Result<IAudioClient> {
    let done = Arc::new(OwnedHandle(unsafe { CreateEventW(None, true, false, None) }?));
    let result = Arc::new(Activation(Mutex::new(None)));
    let handler: IActivateAudioInterfaceCompletionHandler =
        Completion { done: done.clone(), result: result.clone() }.into();
    let mut params = AUDIOCLIENT_ACTIVATION_PARAMS {
        ActivationType: AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
        Anonymous: AUDIOCLIENT_ACTIVATION_PARAMS_0 {
            ProcessLoopbackParams: AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS {
                TargetProcessId: pid,
                ProcessLoopbackMode: if include_tree {
                    PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE
                } else {
                    PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE
                },
            },
        },
    };
    // The PROPVARIANT only borrows `params` (VT_BLOB); never PropVariantClear it.
    let prop = ManuallyDrop::new(PROPVARIANT {
        Anonymous: PROPVARIANT_0 {
            Anonymous: ManuallyDrop::new(PROPVARIANT_0_0 {
                vt: VT_BLOB,
                wReserved1: 0,
                wReserved2: 0,
                wReserved3: 0,
                Anonymous: PROPVARIANT_0_0_0 {
                    blob: BLOB {
                        cbSize: size_of::<AUDIOCLIENT_ACTIVATION_PARAMS>() as u32,
                        pBlobData: &mut params as *mut _ as *mut u8,
                    },
                },
            }),
        },
    });
    let _op = unsafe {
        ActivateAudioInterfaceAsync(w!("VAD\\Process_Loopback"), &IAudioClient::IID, Some(&*prop), &handler)
    }
    .context("ActivateAudioInterfaceAsync (process loopback needs Windows 10 2004 or newer)")?;
    let wait = unsafe { WaitForMultipleObjects(&[done.0, stop.0], false, 10_000) };
    if wait != WAIT_OBJECT_0 {
        bail!("process loopback activation cancelled or timed out");
    }
    let outcome = result.0.lock().unwrap().take().context("activation finished without a result")?;
    outcome.context("process loopback activation failed")
}

// ---- process tree (from Fluxer's process_tree.rs / resolve_audio_root_pid) ----

struct Proc {
    pid: u32,
    parent: u32,
    exe: String,
}

fn snapshot_processes() -> Vec<Proc> {
    let mut out = Vec::new();
    let Ok(snap) = (unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) }) else { return out };
    let snap = OwnedHandle(snap);
    let mut pe = PROCESSENTRY32W { dwSize: size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
    let mut ok = unsafe { Process32FirstW(snap.0, &mut pe) }.is_ok();
    while ok {
        let len = pe.szExeFile.iter().position(|&c| c == 0).unwrap_or(pe.szExeFile.len());
        out.push(Proc {
            pid: pe.th32ProcessID,
            parent: pe.th32ParentProcessID,
            exe: String::from_utf16_lossy(&pe.szExeFile[..len]).to_ascii_lowercase(),
        });
        ok = unsafe { Process32NextW(snap.0, &mut pe) }.is_ok();
    }
    out
}

fn parent_of(procs: &[Proc], pid: u32) -> Option<u32> {
    procs.iter().find(|p| p.pid == pid).map(|p| p.parent).filter(|&p| p != 0 && p != pid)
}

/// Whether `pid` is a (grand)child of `ancestor`.
fn is_descendant(procs: &[Proc], pid: u32, ancestor: u32) -> bool {
    let mut cur = pid;
    for _ in 0..64 {
        match parent_of(procs, cur) {
            Some(p) if p == ancestor => return true,
            Some(p) => cur = p,
            None => return false,
        }
    }
    false
}

/// Browser tabs play audio from a child process; capture the topmost browser process instead
/// (unless that would include FluxShare itself).
fn resolve_audio_root_pid(procs: &[Proc], pid: u32, me: u32) -> u32 {
    const BROWSERS: [&str; 5] = ["chrome.exe", "msedge.exe", "firefox.exe", "brave.exe", "electron.exe"];
    let mut cur = pid;
    let mut root = pid;
    for _ in 0..16 {
        let Some(p) = procs.iter().find(|p| p.pid == cur) else { break };
        if BROWSERS.contains(&p.exe.as_str()) {
            root = cur;
        }
        if p.exe == "explorer.exe" {
            break;
        }
        match parent_of(procs, cur) {
            Some(parent) => cur = parent,
            None => break,
        }
    }
    if root == me || is_descendant(procs, me, root) { pid } else { root }
}
