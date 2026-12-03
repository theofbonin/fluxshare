//! Windows: Windows.Graphics.Capture (D3D11, optional GPU downscale) for video, WASAPI process
//! loopback for per-app audio, and the streaming priority tweaks of the official desktop app.

mod audio;
mod priority;
mod video;

pub use audio::{
    AudioCapture, capture_all_audio_except, capture_app_audio, capture_apps_audio, list_audio_apps, playing_audio_apps,
};
pub use priority::set_streaming_priority;
pub use video::{Capture, Source, list_sources, pick};

use std::sync::Once;

use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::System::Threading::{
    OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
};
use windows::core::PWSTR;

/// Keeps the process-wide COM multithreaded apartment alive, so any thread (tokio workers,
/// WinRT callbacks) can use COM/WinRT without its own `CoInitializeEx`.
fn ensure_mta() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        if let Err(e) = unsafe { windows::Win32::System::Com::CoIncrementMTAUsage() } {
            tracing::warn!("CoIncrementMTAUsage: {e}");
        }
    });
}

struct OwnedHandle(HANDLE);

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            let _ = unsafe { CloseHandle(self.0) };
        }
    }
}

// SAFETY: kernel handles may be used from any thread.
unsafe impl Send for OwnedHandle {}
unsafe impl Sync for OwnedHandle {}

/// Executable file name without directory and `.exe` (e.g. "firefox"), if the process is visible.
fn process_name(pid: u32) -> Option<String> {
    let handle = OwnedHandle(unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }.ok()?);
    let mut buf = [0u16; 1024];
    let mut len = buf.len() as u32;
    unsafe { QueryFullProcessImageNameW(handle.0, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut len) }.ok()?;
    let path = String::from_utf16_lossy(&buf[..len as usize]);
    let file = path.rsplit(['\\', '/']).next().unwrap_or(&path);
    let stem = file.strip_suffix(".exe").or_else(|| file.strip_suffix(".EXE")).unwrap_or(file);
    Some(stem.to_owned())
}

const _: () = {
    const fn send<T: Send>() {}
    send::<Capture>();
    send::<AudioCapture>();
};
