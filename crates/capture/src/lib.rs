//! Screen/window capture and per-app audio capture.
//! Linux uses the desktop portal and PipeWire, Windows uses Graphics Capture and WASAPI,
//! and macOS uses ScreenCaptureKit for video.

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub use linux::{
    AudioCapture, Capture, SharedWindow, add_media_titles, capture_all_audio_except,
    capture_app_audio, capture_apps_audio, list_audio_apps, pick, playing_audio_apps,
    set_gpu_capture, shared_window, title_match_pids, window_audio_pids, window_process_pids,
};

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use windows::{
    AudioCapture, Capture, Source, capture_all_audio_except, capture_app_audio, capture_apps_audio, list_audio_apps,
    list_sources, pick, playing_audio_apps, set_streaming_priority,
};

#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
pub use macos::{
    AudioCapture, Capture, Source, audio_available, capture_apps_audio, list_audio_apps,
    list_sources, pick,
};

/// While a capture is idle (`Capture::set_idle`), at most one frame per this interval is
/// processed and delivered.
pub const IDLE_INTERVAL: std::time::Duration = std::time::Duration::from_secs(1);

/// What the portal picker offers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceKind {
    Screen,
    Window,
}

/// One captured video frame, valid only during the callback.
/// Pixels are BGRA (`bgra == true`) or BGRx (alpha byte undefined), rows `stride` bytes apart.
#[derive(Debug)]
pub struct Frame<'a> {
    pub width: u32,
    pub height: u32,
    pub stride: u32,
    pub data: &'a [u8],
    pub bgra: bool,
}

/// An application that currently has an audio playback stream open.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioApp {
    pub pid: u32,
    pub name: String,
    pub icon_name: Option<String>,
    /// What it is playing (MPRIS title, else the stream's media title), if known.
    pub title: Option<String>,
    /// Desktop app that launched it, when that differs from `name` (e.g. a terminal).
    pub launcher: Option<String>,
}
