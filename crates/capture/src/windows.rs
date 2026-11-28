//! Windows capture is not implemented yet; every entry point returns an error.

use anyhow::{Result, bail};

use crate::{AudioApp, Frame, SourceKind};

pub struct Capture(());

pub async fn pick(_kind: SourceKind, _restore_token: Option<String>) -> Result<Capture> {
    bail!("screen capture is not implemented on Windows yet")
}

impl Capture {
    pub fn restore_token(&self) -> Option<String> {
        None
    }

    pub fn start(&self, _max_fps: u32, _on_frame: impl FnMut(&Frame) + Send + 'static) -> Result<()> {
        bail!("screen capture is not implemented on Windows yet")
    }

    pub async fn ended(&self) {
        std::future::pending().await
    }

    pub fn stop(self) {}

    pub fn size(&self) -> (u32, u32) {
        (0, 0)
    }

    pub fn cursor_only_frames(&self) -> u64 {
        0
    }
}

pub struct AudioCapture(());

pub fn list_audio_apps() -> Result<Vec<AudioApp>> {
    bail!("per-app audio capture is not implemented on Windows yet")
}

pub fn playing_audio_apps() -> Result<Vec<AudioApp>> {
    bail!("per-app audio capture is not implemented on Windows yet")
}

pub fn capture_all_audio_except(
    _exclude_pids: &[u32],
    _on_pcm: impl FnMut(&[i16]) + Send + 'static,
) -> Result<AudioCapture> {
    bail!("audio capture is not implemented on Windows yet")
}

pub fn capture_app_audio(
    _pid: u32,
    _on_pcm: impl FnMut(&[i16]) + Send + 'static,
) -> Result<AudioCapture> {
    bail!("per-app audio capture is not implemented on Windows yet")
}
