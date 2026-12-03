use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use anyhow::{Context, Result, anyhow, ensure};
use screencapturekit::cm::SCFrameStatus;
use screencapturekit::prelude::*;

use crate::{Frame, IDLE_INTERVAL, SourceKind};

pub struct Source {
    pub id: String,
    pub title: String,
    pub app_name: String,
}

fn shareable_content() -> Result<SCShareableContent> {
    SCShareableContent::get().context(
        "Could not list shareable content. Check Screen & System Audio Recording permission in System Settings",
    )
}

fn windows(content: &SCShareableContent) -> impl Iterator<Item = (SCWindow, SCRunningApplication)> {
    content.windows().into_iter().filter_map(|window| {
        let app = window.owning_application()?;
        (window.is_on_screen() && window.window_layer() == 0
            && app.process_id() as u32 != std::process::id())
            .then_some((window, app))
    })
}

pub fn list_sources(kind: SourceKind) -> Result<Vec<Source>> {
    let content = shareable_content()?;
    Ok(match kind {
        SourceKind::Screen => content.displays().iter().enumerate().map(|(index, display)| Source {
            id: display.display_id().to_string(),
            title: format!("Screen {} ({}×{})", index + 1, display.width(), display.height()),
            app_name: String::new(),
        }).collect(),
        SourceKind::Window => windows(&content).map(|(window, app)| {
            let app_name = app.application_name();
            let title = window.title().filter(|title| !title.trim().is_empty())
                .unwrap_or_else(|| app_name.clone());
            Source { id: window.window_id().to_string(), title, app_name }
        }).collect(),
    })
}

pub async fn pick(kind: SourceKind, id: Option<String>) -> Result<Capture> {
    let id: u32 = id.context("choose a screen or window first")?.parse()?;
    tokio::task::spawn_blocking(move || {
        let content = shareable_content()?;
        let (filter, width, height) = match kind {
            SourceKind::Screen => {
                let displays = content.displays();
                let display = displays.iter().find(|display| display.display_id() == id)
                    .context("the selected screen is no longer available")?;
                let filter = SCContentFilter::create().with_display(display).with_excluding_windows(&[]).build()?;
                (filter, display.width(), display.height())
            }
            SourceKind::Window => {
                let (window, _) = windows(&content).find(|(window, _)| window.window_id() == id)
                    .context("the selected window is no longer available")?;
                let frame = window.frame().size;
                let filter = SCContentFilter::create().with_window(&window).build()?;
                (filter, frame.width.round() as u32, frame.height.round() as u32)
            }
        };
        ensure!(width > 0 && height > 0, "the selected source has no visible area");
        Ok(Capture {
            filter,
            size: (width, height),
            max_size: Mutex::new((width, height)),
            stream: Mutex::new(None),
            idle: Arc::new(AtomicBool::new(false)),
            ended: Arc::new(tokio::sync::Notify::new()),
        })
    }).await?
}

pub struct Capture {
    filter: SCContentFilter,
    size: (u32, u32),
    max_size: Mutex<(u32, u32)>,
    stream: Mutex<Option<SCStream>>,
    idle: Arc<AtomicBool>,
    ended: Arc<tokio::sync::Notify>,
}

impl Capture {
    pub fn set_max_size(&self, width: u32, height: u32) {
        *self.max_size.lock().unwrap() = (width, height);
    }

    pub fn set_idle(&self, idle: bool) {
        self.idle.store(idle, Ordering::Relaxed);
    }

    pub fn start(&self, max_fps: u32, on_frame: impl FnMut(&Frame) + Send + 'static) -> Result<()> {
        let mut active = self.stream.lock().unwrap();
        ensure!(active.is_none(), "capture is already running");
        let (max_width, max_height) = *self.max_size.lock().unwrap();
        let (width, height) = self.size;
        let scale = (f64::from(max_width) / f64::from(width))
            .min(f64::from(max_height) / f64::from(height)).min(1.0);
        let even = |value: u32| ((f64::from(value) * scale) as u32 & !1).max(2);
        let config = SCStreamConfiguration::new()
            .with_width(even(width))
            .with_height(even(height))
            .with_pixel_format(PixelFormat::BGRA)
            .with_shows_cursor(true)
            .with_queue_depth(3)
            .with_minimum_frame_interval(&CMTime::new(1, max_fps.clamp(1, 60) as i32));
        let mut stream = SCStream::new_with_delegate(&self.filter, &config, Ended(self.ended.clone()))?;
        let idle = self.idle.clone();
        let handler = Mutex::new((None::<Instant>, on_frame));
        stream.add_output_handler(move |sample: CMSampleBuffer, _| {
            let mut handler = handler.lock().unwrap();
            if idle.load(Ordering::Relaxed)
                && handler.0.is_some_and(|last| last.elapsed() < IDLE_INTERVAL)
            {
                return;
            }
            if !matches!(sample.frame_status(), None | Some(SCFrameStatus::Complete | SCFrameStatus::Started)) {
                return;
            }
            let Some(buffer) = sample.pixel_buffer() else { return };
            let Ok(locked) = buffer.lock_read_only() else { return };
            // SAFETY: ScreenCaptureKit has delivered a completed frame. The pixel buffer is
            // retained and locked for reads for the duration of this synchronous callback.
            let Some(data) = (unsafe { locked.as_slice() }) else { return };
            let (Ok(width), Ok(height), Ok(stride)) = (
                u32::try_from(locked.width()),
                u32::try_from(locked.height()),
                u32::try_from(locked.bytes_per_row()),
            ) else { return };
            handler.0 = Some(Instant::now());
            handler.1(&Frame { width, height, stride, data, bgra: true });
        }, SCStreamOutputType::Screen)?;
        stream.start_capture().map_err(|error| anyhow!("ScreenCaptureKit could not start: {error}"))?;
        *active = Some(stream);
        Ok(())
    }

    pub async fn ended(&self) {
        self.ended.notified().await;
    }
}

struct Ended(Arc<tokio::sync::Notify>);

impl SCStreamDelegateTrait for Ended {
    fn did_stop_with_error(&self, error: SCError) {
        tracing::debug!(%error, "ScreenCaptureKit stream ended");
        self.0.notify_one();
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        if let Some(stream) = self.stream.get_mut().unwrap().take() {
            let _ = stream.stop_capture();
        }
    }
}

/// ScreenCaptureKit audio is available from macOS 13. The bridge's getter
/// returns false on older systems even after requesting audio.
pub fn audio_available() -> bool {
    SCStreamConfiguration::new().with_captures_audio(true).captures_audio()
}

pub fn list_audio_apps() -> Result<Vec<crate::AudioApp>> {
    let me = std::process::id();
    let mut apps: Vec<_> = shareable_content()?.applications().into_iter().filter_map(|app| {
        let pid = u32::try_from(app.process_id()).ok()?;
        let name = app.application_name();
        (pid != 0 && pid != me && !name.is_empty()).then_some(crate::AudioApp {
            pid, name, icon_name: None, title: None, launcher: None,
        })
    }).collect();
    apps.sort_by(|a, b| a.name.cmp(&b.name).then(a.pid.cmp(&b.pid)));
    Ok(apps)
}

pub struct AudioCapture(SCStream);

impl Drop for AudioCapture {
    fn drop(&mut self) {
        let _ = self.0.stop_capture();
    }
}

/// The audio-only stream has its own content filter so selecting audio apps
/// cannot change what is visible in the video share.
pub fn capture_apps_audio(
    pids: Option<&[u32]>,
    on_pcm: impl FnMut(&[i16]) + Send + 'static,
) -> Result<AudioCapture> {
    ensure!(audio_available(), "ScreenCaptureKit audio requires macOS 13 or later");
    let content = shareable_content()?;
    let displays = content.displays();
    let display = displays.first().context("no display for audio capture")?;
    let builder = SCContentFilter::create().with_display(display);
    let filter = if let Some(pids) = pids {
        let apps = content.applications();
        let me = std::process::id();
        let selected: Vec<_> = apps.iter().filter(|app| {
            let pid = app.process_id() as u32;
            pid != me && pids.contains(&pid)
        }).collect();
        ensure!(!selected.is_empty(), "the selected audio apps are no longer running");
        builder.with_including_applications(&selected, &[]).build()?
    } else {
        builder.with_excluding_windows(&[]).build()?
    };
    let config = SCStreamConfiguration::new()
        .with_captures_audio(true)
        .with_excludes_current_process_audio(true)
        .with_sample_rate(48_000)
        .with_channel_count(2)
        .with_width(16)
        .with_height(16);
    let mut stream = SCStream::new(&filter, &config)?;
    let state = Mutex::new((Vec::new(), on_pcm));
    stream.add_output_handler(move |sample: CMSampleBuffer, _| {
        let Some(format) = sample.format_description() else { return };
        if format.audio_sample_rate() != Some(48_000.0)
            || format.audio_channel_count() != Some(2)
            || format.audio_bits_per_channel() != Some(32)
            || !format.audio_is_float()
            || format.audio_is_big_endian()
        {
            return;
        }
        let Ok(buffers) = sample.audio_buffer_list() else { return };
        let Some(left) = buffers.buffer(0) else { return };
        let Ok(mut state) = state.lock() else { return };
        let (pcm, on_pcm) = &mut *state;
        pcm.clear();
        match buffers.num_buffers() {
            1 if format.audio_bytes_per_frame() == Some(8) => {
                let bytes = left.data();
                pcm.extend(pcm_samples(&bytes[..bytes.len() / 8 * 8]));
            }
            2 if format.audio_bytes_per_frame() == Some(4) => {
                let Some(right) = buffers.buffer(1) else { return };
                for (left, right) in pcm_samples(left.data()).zip(pcm_samples(right.data())) {
                    pcm.extend([left, right]);
                }
            }
            _ => return,
        }
        if !pcm.is_empty() {
            on_pcm(pcm);
        }
    }, SCStreamOutputType::Audio)?;
    stream.start_capture().map_err(|error| anyhow!("ScreenCaptureKit audio could not start: {error}"))?;
    Ok(AudioCapture(stream))
}

fn pcm_samples(bytes: &[u8]) -> impl Iterator<Item = i16> + '_ {
    bytes.chunks_exact(4).map(|bytes| {
        let sample = f32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
        (sample * 32768.0).clamp(-32768.0, 32767.0) as i16
    })
}
