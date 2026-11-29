//! Streaming priority. While sharing, the display is kept awake. The official desktop app's
//! boost (`StreamingPriority.ts` + `win-game-capture/gpu_priority.rs`, AGPL: process
//! ABOVE_NORMAL and GPU scheduling priority HIGH) is opt-in with `FLUXSHARE_PRIORITY=1`:
//! ABOVE_NORMAL lets the software encoder threads (VP8 at 1080p: about two cores) preempt a
//! game's threads, and HIGH GPU priority puts our copies ahead of the game's frames, so the
//! rest of the PC stutters. Everything is restored when sharing stops. Plus MMCSS ("Audio")
//! for our audio threads (a few hundred µs of work every 10 ms), like Fluxer's `rt-thread`.

use std::sync::Mutex;

use windows::Win32::Foundation::HANDLE;
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
use windows::Win32::System::Power::{
    PowerClearRequest, PowerCreateRequest, PowerRequestDisplayRequired, PowerSetRequest,
};
use windows::Win32::System::Threading::{
    ABOVE_NORMAL_PRIORITY_CLASS, AvRevertMmThreadCharacteristics, AvSetMmThreadCharacteristicsW,
    GetCurrentProcess, GetPriorityClass, HIGH_PRIORITY_CLASS, POWER_REQUEST_CONTEXT_SIMPLE_STRING,
    PROCESS_CREATION_FLAGS, REALTIME_PRIORITY_CLASS, REASON_CONTEXT, REASON_CONTEXT_0,
    SetPriorityClass,
};
use windows::core::{PWSTR, s, w};

use super::OwnedHandle;

const D3DKMT_SCHEDULINGPRIORITYCLASS_HIGH: u32 = 4;
type SetGpuPriorityFn = unsafe extern "system" fn(HANDLE, u32) -> i32;
type GetGpuPriorityFn = unsafe extern "system" fn(HANDLE, *mut u32) -> i32;

#[derive(Default)]
struct Saved {
    process_class: Option<u32>,
    gpu_class: Option<u32>,
    power: Option<OwnedHandle>,
}

static SAVED: Mutex<Option<Saved>> = Mutex::new(None);

/// Turns the streaming tweaks on (share started) or off (share stopped): display kept awake,
/// plus the process/GPU priority boost with `FLUXSHARE_PRIORITY=1`. Best effort: failures are
/// only logged. `FLUXSHARE_NO_PRIORITY=1` disables everything.
pub fn set_streaming_priority(on: bool) {
    if std::env::var_os("FLUXSHARE_NO_PRIORITY").is_some() {
        return;
    }
    let mut saved = SAVED.lock().unwrap();
    match (on, saved.take()) {
        (true, None) => *saved = Some(elevate(std::env::var_os("FLUXSHARE_PRIORITY").is_some_and(|v| v == "1"))),
        (true, Some(s)) => *saved = Some(s),
        (false, Some(s)) => restore(s),
        (false, None) => {}
    }
}

fn gpu_fns() -> Option<(SetGpuPriorityFn, GetGpuPriorityFn)> {
    unsafe {
        let gdi32 = LoadLibraryW(w!("gdi32.dll")).ok()?;
        let set = GetProcAddress(gdi32, s!("D3DKMTSetProcessSchedulingPriorityClass"))?;
        let get = GetProcAddress(gdi32, s!("D3DKMTGetProcessSchedulingPriorityClass"))?;
        type Proc = unsafe extern "system" fn() -> isize;
        Some((std::mem::transmute::<Proc, SetGpuPriorityFn>(set), std::mem::transmute::<Proc, GetGpuPriorityFn>(get)))
    }
}

/// `boost`: also raise the process and GPU priority (opt-in, see the module docs).
fn elevate(boost: bool) -> Saved {
    let mut saved = Saved::default();
    let me = unsafe { GetCurrentProcess() };

    // Process priority: only raise (never lower a HIGH/REALTIME set by the user).
    let current = if boost { unsafe { GetPriorityClass(me) } } else { 0 };
    let already_high = [ABOVE_NORMAL_PRIORITY_CLASS, HIGH_PRIORITY_CLASS, REALTIME_PRIORITY_CLASS]
        .iter()
        .any(|c| c.0 == current);
    if current != 0 && !already_high {
        match unsafe { SetPriorityClass(me, ABOVE_NORMAL_PRIORITY_CLASS) } {
            Ok(()) => saved.process_class = Some(current),
            Err(e) => tracing::debug!("SetPriorityClass: {e}"),
        }
    }

    // GPU scheduling priority (what the official app does through win-game-capture).
    if let Some((set, get)) = gpu_fns().filter(|_| boost) {
        let mut current = 2; // NORMAL
        let got = unsafe { get(me, &mut current) } == 0;
        let status = unsafe { set(me, D3DKMT_SCHEDULINGPRIORITYCLASS_HIGH) };
        if status == 0 {
            saved.gpu_class = Some(if got { current } else { 2 });
        } else {
            tracing::debug!("D3DKMTSetProcessSchedulingPriorityClass: NTSTATUS 0x{:08X}", status as u32);
        }
    }

    // Keep the display on while sharing (Electron's powerSaveBlocker 'prevent-display-sleep').
    let mut reason: Vec<u16> = "FluxShare is sharing your screen\0".encode_utf16().collect();
    let ctx = REASON_CONTEXT {
        Version: 0, // POWER_REQUEST_CONTEXT_VERSION
        Flags: POWER_REQUEST_CONTEXT_SIMPLE_STRING,
        Reason: REASON_CONTEXT_0 { SimpleReasonString: PWSTR(reason.as_mut_ptr()) },
    };
    match unsafe { PowerCreateRequest(&ctx) } {
        Ok(h) => {
            let h = OwnedHandle(h);
            if unsafe { PowerSetRequest(h.0, PowerRequestDisplayRequired) }.is_ok() {
                saved.power = Some(h);
            }
        }
        Err(e) => tracing::debug!("PowerCreateRequest: {e}"),
    }
    tracing::debug!(
        "streaming priority on (process: {}, gpu: {}, display: {})",
        saved.process_class.is_some(),
        saved.gpu_class.is_some(),
        saved.power.is_some()
    );
    saved
}

fn restore(saved: Saved) {
    let me = unsafe { GetCurrentProcess() };
    // Only undo what is still ours: keep a priority the user changed during the share.
    if let Some(class) = saved.process_class
        && unsafe { GetPriorityClass(me) } == ABOVE_NORMAL_PRIORITY_CLASS.0
    {
        let _ = unsafe { SetPriorityClass(me, PROCESS_CREATION_FLAGS(class)) };
    }
    if let (Some(class), Some((set, get))) = (saved.gpu_class, gpu_fns()) {
        let mut current = 0;
        if unsafe { get(me, &mut current) } != 0 || current == D3DKMT_SCHEDULINGPRIORITYCLASS_HIGH {
            unsafe { set(me, class) };
        }
    }
    if let Some(h) = saved.power {
        let _ = unsafe { PowerClearRequest(h.0, PowerRequestDisplayRequired) };
    }
    tracing::debug!("streaming priority off");
}

/// MMCSS registration of the current thread; reverted on drop.
pub(crate) struct Mmcss(HANDLE);

impl Drop for Mmcss {
    fn drop(&mut self) {
        let _ = unsafe { AvRevertMmThreadCharacteristics(self.0) };
    }
}

/// Registers the current thread with MMCSS task "Audio" (best effort).
pub(crate) fn mmcss_audio() -> Option<Mmcss> {
    let mut index = 0u32;
    match unsafe { AvSetMmThreadCharacteristicsW(w!("Audio"), &mut index) } {
        Ok(h) if !h.is_invalid() => Some(Mmcss(h)),
        _ => None,
    }
}
