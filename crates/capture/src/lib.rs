//! Screen/window capture and per-app audio capture.
//! Linux: xdg-desktop-portal + PipeWire. Windows: Windows.Graphics.Capture + WASAPI process loopback.

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub use linux::{
    AudioCapture, Capture, capture_all_audio_except, capture_app_audio, list_audio_apps, pick,
    playing_audio_apps,
};

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use windows::{
    AudioCapture, Capture, Source, capture_all_audio_except, capture_app_audio, list_audio_apps,
    list_sources, pick, playing_audio_apps, set_streaming_priority,
};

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
}
