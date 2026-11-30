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
