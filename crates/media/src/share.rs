//! Publishing: screen-share video (BGRx/BGRA → I420 → VP8/H.264) and optional screen-share audio.

use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use futures_util::FutureExt;
use livekit::options::{TrackPublishOptions, VideoCodec, VideoEncoderBackend, VideoEncoding};
use livekit::prelude::*;
use livekit::webrtc::audio_frame::AudioFrame;
use livekit::webrtc::audio_source::native::NativeAudioSource;
use livekit::webrtc::audio_source::{AudioSourceOptions, RtcAudioSource};
use livekit::webrtc::native::yuv_helper;
use livekit::webrtc::prelude::{I420Buffer, VideoRotation};
use livekit::webrtc::rtp_parameters::DegradationPreference;
use livekit::webrtc::stats::RtcStats;
use livekit::webrtc::video_source::native::NativeVideoSource;
use livekit::webrtc::video_source::{RtcVideoSource, VideoResolution};
use tokio::sync::Notify;

use crate::watch::WatchFrame;
use crate::yuv;

const SAMPLE_RATE: u32 = 48_000;
const CHANNELS: u32 = 2;
/// 10 ms of interleaved stereo samples: the unit the audio source takes.
const CHUNK: usize = (SAMPLE_RATE / 100 * CHANNELS) as usize;
const MAX_BITRATE_CEILING: u64 = 9_000_000;
/// How often the viewer state (dynacast: is our encoder layer active?) is polled.
const VIEWER_POLL: Duration = Duration::from_millis(500);
/// Without viewers, still push one frame this often so a new viewer gets a picture at once.
const IDLE_KEEPALIVE: Duration = Duration::from_secs(1);
/// A new output size is used only once the source size has been stable this long: every size
/// change makes libwebrtc re-create the VP8 encoder (25-55 MB calloc + keyframe).
const RESIZE_DEBOUNCE: Duration = Duration::from_millis(500);
/// A hardware/H.264 encoder that produced no frame in this many consecutive stats samples
/// (2 s apart) while frames were pushed and someone watched is considered broken: the share is
/// republished in VP8 (otherwise viewers just see black).
const FAILED_SAMPLES: u32 = 2;

#[derive(Debug, Clone)]
pub struct ShareOptions {
    /// Maximum published size. Larger frames are scaled down (aspect kept), smaller ones are not upscaled.
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    /// Bits per second; 0 = Fluxer's default for the size/fps (e.g. 720p30 = 3 Mbps, 1080p30 = 4.5 Mbps).
    pub max_bitrate: u64,
    /// Also publish a screen-share audio track fed by [`ShareHandle::push_audio`].
    pub with_audio: bool,
    /// Wanted video encoder. Falls back to VP8 when unavailable; [`ShareHandle::encoder`] tells
    /// which one is really used.
    pub encoder: Encoder,
}

impl Default for ShareOptions {
    /// Fluxer's free tier: 720p30, VP8.
    fn default() -> Self {
        Self { width: 1280, height: 720, fps: 30, max_bitrate: 0, with_audio: false, encoder: Encoder::Vp8 }
    }
}

/// Screen-share video encoder.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Encoder {
    /// libvpx VP8 in software. Every viewer decodes it.
    #[default]
    Vp8,
    /// OpenH264 in software (inside libwebrtc). Constrained Baseline, packetization-mode 1.
    H264,
    /// H.264 on the GPU (see [`gpu_encoder_available`]): NVIDIA NVENC on Linux (the CUDA context
    /// exists only while such a share runs), a hardware Media Foundation encoder (NVIDIA, AMD,
    /// Intel) on Windows, or VideoToolbox on macOS.
    Gpu,
    /// The most stable choice for this system and size: the GPU encoder above 720p when
    /// available, else VP8 (see [`Encoder::resolve`]).
    Auto,
}

impl Encoder {
    pub fn label(self) -> &'static str {
        match self {
            Encoder::Vp8 => "VP8 (software)",
            Encoder::H264 => "H.264 (software)",
            Encoder::Gpu if cfg!(windows) => "H.264 (GPU)",
            Encoder::Gpu if cfg!(target_os = "macos") => "H.264 (VideoToolbox)",
            Encoder::Gpu => "H.264 (NVIDIA)",
            Encoder::Auto => "Auto",
        }
    }

    /// The concrete encoder `Auto` stands for at `width` x `height`: VP8 up to 720p (cheap
    /// enough everywhere, every viewer decodes it), the GPU encoder above that when available.
    /// Others are returned unchanged. The usual fallbacks (viewers without H.264, the GPU
    /// encoder failing) still apply afterwards.
    pub fn resolve(self, width: u32, height: u32) -> Encoder {
        match self {
            Encoder::Auto if (width as u64 * height as u64) > 1280 * 720 && gpu_encoder_available() => {
                Encoder::Gpu
            }
            Encoder::Auto => Encoder::Vp8,
            e => e,
        }
    }

    fn from_u8(v: u8) -> Self {
        match v {
            1 => Encoder::H264,
            2 => Encoder::Gpu,
            _ => Encoder::Vp8,
        }
    }

    /// From libwebrtc's `encoderImplementation` stat (e.g. "libvpx", "OpenH264",
    /// "NVIDIA H264 Encoder", "FluxShare Media Foundation (...)", possibly wrapped as
    /// "SimulcastEncoderAdapter (...)").
    fn from_implementation(name: &str) -> Option<Self> {
        if name.contains("NVIDIA") || name.contains("Media Foundation") || name.contains("VideoToolbox") {
            Some(Encoder::Gpu)
        } else if name.contains("OpenH264") {
            Some(Encoder::H264)
        } else if name.contains("libvpx") {
            Some(Encoder::Vp8)
        } else {
            None
        }
    }
}

/// Whether [`Encoder::Gpu`] can be offered. Cheap: loads no GPU library. Linux: NVENC compiled in
/// (`cuda.h` at build time) and the NVIDIA kernel driver loaded. Windows: always (Media
/// Foundation is part of Windows). The real probe runs when such a share starts (falls back to
/// VP8 if it fails).
pub fn gpu_encoder_available() -> bool {
    #[cfg(target_os = "linux")]
    {
        // SAFETY: no arguments, returns a compile-time constant.
        let compiled = unsafe { gpu::fluxshare_nvenc_compiled() };
        compiled && std::path::Path::new("/proc/driver/nvidia/version").exists()
    }
    #[cfg(any(windows, target_os = "macos"))]
    {
        true
    }
    #[cfg(not(any(target_os = "linux", windows, target_os = "macos")))]
    false
}

#[cfg(any(target_os = "linux", windows))]
mod gpu {
    // Our webrtc-sys patch (vendor/webrtc-sys/src/video_encoder_factory.cpp).
    unsafe extern "C" {
        #[cfg(target_os = "linux")]
        pub(super) fn fluxshare_nvenc_compiled() -> bool;
        #[cfg(target_os = "linux")]
        fn fluxshare_nvenc_probe() -> bool;
        #[cfg(target_os = "linux")]
        fn fluxshare_nvenc_enable(on: bool);
        #[cfg(windows)]
        fn fluxshare_mfenc_probe() -> bool;
        #[cfg(windows)]
        fn fluxshare_mfenc_enable(on: bool);
    }

    /// While alive, libwebrtc's encoder factory offers the GPU encoder (otherwise it never
    /// touches CUDA / Media Foundation for encoding).
    pub(super) struct Guard(());

    impl Guard {
        /// Probes the GPU encoder (once per process) and enables it. Linux: cuInit + a
        /// throwaway NVENC session. Windows: a hardware H.264 encoder MFT is registered.
        pub(super) fn acquire() -> Option<Guard> {
            if !super::gpu_encoder_available() {
                return None;
            }
            // SAFETY: plain calls into our C++ patch; thread-safe (function-local static, atomic).
            unsafe {
                #[cfg(target_os = "linux")]
                let (probe, enable) = (fluxshare_nvenc_probe, fluxshare_nvenc_enable);
                #[cfg(windows)]
                let (probe, enable) = (fluxshare_mfenc_probe, fluxshare_mfenc_enable);
                if !probe() {
                    return None;
                }
                enable(true);
            }
            Some(Guard(()))
        }
    }

    impl Drop for Guard {
        fn drop(&mut self) {
            // SAFETY: balances the enable in `acquire`.
            unsafe {
                #[cfg(target_os = "linux")]
                fluxshare_nvenc_enable(false);
                #[cfg(windows)]
                fluxshare_mfenc_enable(false);
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PixelFormat {
    /// Bytes B, G, R, X (PipeWire BGRx).
    Bgrx,
    /// Bytes B, G, R, A (alpha ignored).
    Bgra,
    /// NV12 (e.g. straight from a GPU video processor): Y plane (`stride` bytes per row,
    /// `height` rows) immediately followed by the interleaved UV plane (same stride, half the
    /// rows). Skips the RGB → YUV conversion.
    Nv12,
}

pub struct VideoFrame<'a> {
    pub width: u32,
    pub height: u32,
    /// Bytes per row.
    pub stride: u32,
    pub data: &'a [u8],
    pub format: PixelFormat,
}

/// Fluxer's screen-share bitrate: max(rung floor, 0.02 bit/px/frame), capped at 9 Mbps.
pub(crate) fn default_bitrate(width: u32, height: u32, fps: u32) -> u64 {
    let px = width as u64 * height as u64;
    let floors_kbps: [u64; 3] = match px {
        p if p <= 854 * 480 => [1200, 2000, 3000],
        p if p <= 1280 * 720 => [2000, 3000, 4500],
        p if p <= 1920 * 1080 => [3000, 4500, 6000],
        p if p <= 2560 * 1440 => [4000, 5500, 6000],
        _ => [4500, 6000, 6000],
    };
    let floor = match fps {
        0..=15 => floors_kbps[0],
        16..=30 => floors_kbps[1],
        _ => floors_kbps[2],
    } * 1000;
    let by_pixels = (0.02 * px as f64 * fps as f64) as u64;
    floor.max(by_pixels).min(MAX_BITRATE_CEILING)
}

pub(crate) struct Published {
    video: TrackSid,
    audio: Option<TrackSid>,
    viewer_poll: tokio::task::AbortHandle,
    /// For the VP8 fallback: the handle's state and the video track's publish options.
    inner: std::sync::Weak<ShareInner>,
    video_opts: TrackPublishOptions,
    /// Dropped after unpublishing: no new GPU encoders after that.
    #[cfg(any(target_os = "linux", windows))]
    _gpu: Option<gpu::Guard>,
}

impl Published {
    pub(crate) async fn unpublish(self, room: &Room) {
        self.viewer_poll.abort();
        let lp = room.local_participant();
        for sid in std::iter::once(self.video).chain(self.audio) {
            if let Err(e) = lp.unpublish_track(&sid).await {
                tracing::warn!("unpublish {sid}: {e}");
            }
        }
    }

    /// The video track whose encoder [`publish`]'s `failed` channel reports.
    pub(crate) fn video_sid(&self) -> &TrackSid {
        &self.video
    }

    /// The encoder stopped producing frames: publish the same source again as VP8, then drop
    /// the broken track (and the GPU encoder guard). The [`ShareHandle`] keeps working unchanged.
    pub(crate) async fn fallback_to_vp8(&mut self, room: &Room) -> Result<()> {
        let Some(inner) = self.inner.upgrade() else { return Ok(()) };
        tracing::warn!("{} produced no frames; republishing the screen share in VP8", inner.encoder().label());
        let opts = TrackPublishOptions {
            video_codec: VideoCodec::VP8,
            video_encoder: VideoEncoderBackend::Auto,
            ..self.video_opts.clone()
        };
        let track = LocalVideoTrack::create_video_track("screen", RtcVideoSource::Native(inner.video.clone()));
        let lp = room.local_participant();
        // New track first, so viewers always see a screen share in the room.
        let published = lp
            .publish_track(LocalTrack::Video(track.clone()), opts.clone())
            .await
            .context("republishing screen share video in VP8")?;
        self.viewer_poll.abort();
        let old = std::mem::replace(&mut self.video, published.sid());
        if let Err(e) = lp.unpublish_track(&old).await {
            tracing::warn!("unpublish {old}: {e}");
        }
        #[cfg(any(target_os = "linux", windows))]
        {
            self._gpu = None;
        }
        inner.encoder.store(Encoder::Vp8 as u8, Ordering::Relaxed);
        self.video_opts = opts;
        self.viewer_poll = tokio::spawn(poll_viewers(self.inner.clone(), track, None)).abort_handle();
        Ok(())
    }
}

/// `h264_ok`: every viewer that advertised its codecs can decode H.264. When a non-VP8 encoder
/// stops producing frames, `failed` gets the video track's sid (see [`Published::fallback_to_vp8`]).
pub(crate) async fn publish(
    room: &Room,
    opts: ShareOptions,
    h264_ok: bool,
    failed: tokio::sync::oneshot::Sender<TrackSid>,
) -> Result<(Published, ShareHandle)> {
    let fps = opts.fps.max(1);
    let mut encoder = opts.encoder.resolve(opts.width, opts.height);
    if encoder != Encoder::Vp8 && !h264_ok {
        tracing::warn!("a participant cannot decode H.264; sharing in VP8");
        encoder = Encoder::Vp8;
    }
    #[cfg(any(target_os = "linux", windows))]
    let gpu_guard = if encoder == Encoder::Gpu { gpu::Guard::acquire() } else { None };
    #[cfg(any(target_os = "linux", windows))]
    let gpu_ok = gpu_guard.is_some();
    #[cfg(not(any(target_os = "linux", windows)))]
    let gpu_ok = cfg!(target_os = "macos");
    if encoder == Encoder::Gpu && !gpu_ok {
        tracing::warn!("GPU encoder unavailable; sharing in VP8");
        encoder = Encoder::Vp8;
    }
    let (video_codec, video_encoder) = match encoder {
        Encoder::Vp8 | Encoder::Auto => (VideoCodec::VP8, VideoEncoderBackend::Auto),
        Encoder::H264 => (VideoCodec::H264, VideoEncoderBackend::Software),
        // Windows: the Media Foundation encoder is registered as the generic hardware backend.
        Encoder::Gpu if cfg!(windows) => (VideoCodec::H264, VideoEncoderBackend::Hardware),
        Encoder::Gpu if cfg!(target_os = "macos") => (VideoCodec::H264, VideoEncoderBackend::VideoToolbox),
        Encoder::Gpu => (VideoCodec::H264, VideoEncoderBackend::Nvenc),
    };
    let max_bitrate =
        if opts.max_bitrate == 0 { default_bitrate(opts.width, opts.height, fps) } else { opts.max_bitrate };
    let lp = room.local_participant();

    let video = NativeVideoSource::new(VideoResolution { width: opts.width, height: opts.height }, true);
    let track = LocalVideoTrack::create_video_track("screen", RtcVideoSource::Native(video.clone()));
    let video_opts = TrackPublishOptions {
        source: TrackSource::Screenshare,
        stream: "screen_share".into(),
        video_codec,
        video_encoder,
        simulcast: false,
        video_encoding: Some(VideoEncoding { max_bitrate, max_framerate: fps as f64 }),
        degradation_preference: Some(DegradationPreference::MaintainResolution),
        dtx: false,
        red: true,
        ..Default::default()
    };
    let video_pub = lp
        .publish_track(LocalTrack::Video(track.clone()), video_opts.clone())
        .await
        .context("publishing screen share video")?;

    let mut audio = None;
    let mut audio_sid = None;
    if opts.with_audio {
        let source = NativeAudioSource::new(
            AudioSourceOptions { echo_cancellation: false, noise_suppression: false, auto_gain_control: false },
            SAMPLE_RATE,
            CHANNELS,
            0, // no internal queue: 10 ms frames go straight to WebRTC
        );
        let track = LocalAudioTrack::create_audio_track("screen-audio", RtcAudioSource::Native(source.clone()));
        let published = lp
            .publish_track(
                LocalTrack::Audio(track),
                TrackPublishOptions {
                    source: TrackSource::ScreenshareAudio,
                    stream: "screen_share".into(),
                    audio_encoding: Some(livekit::options::AudioEncoding { max_bitrate: 128_000 }),
                    dtx: false,
                    red: true,
                    ..Default::default()
                },
            )
            .await;
        match published {
            Ok(p) => {
                audio_sid = Some(p.sid());
                audio = Some(source);
            }
            Err(e) => {
                let _ = lp.unpublish_track(&video_pub.sid()).await;
                return Err(e).context("publishing screen share audio");
            }
        }
    }

    tracing::info!(
        "sharing {}x{} @{fps} fps, {} kbps, {}, audio: {}",
        opts.width,
        opts.height,
        max_bitrate / 1000,
        encoder.label(),
        audio.is_some()
    );
    let handle = ShareHandle {
        inner: Arc::new(ShareInner {
            video,
            audio,
            max_size: (opts.width, opts.height),
            interval: Duration::from_secs(1) / fps,
            start: Instant::now(),
            video_state: Mutex::new(VideoState::default()),
            audio_state: Mutex::new(AudioState { buf: [0; CHUNK], len: 0 }),
            preview: Arc::default(),
            viewers: tokio::sync::watch::Sender::new(true),
            encoder: AtomicU8::new(encoder as u8),
            pushed: AtomicU64::new(0),
        }),
    };
    let failed = (encoder != Encoder::Vp8).then_some(failed);
    let viewer_poll = tokio::spawn(poll_viewers(Arc::downgrade(&handle.inner), track, failed)).abort_handle();
    let published = Published {
        video: video_pub.sid(),
        audio: audio_sid,
        viewer_poll,
        inner: Arc::downgrade(&handle.inner),
        video_opts,
        #[cfg(any(target_os = "linux", windows))]
        _gpu: gpu_guard,
    };
    Ok((published, handle))
}

/// With dynacast the SFU turns our only encoding off while nobody subscribes. Mirror that into
/// `ShareInner::viewers` so `push_video` can skip its work (and the app can pause capture).
/// Also reads the encoder actually in use from the stats (libwebrtc may fall back), every 2 s
/// until known, then every 10 s. With `failed` (non-VP8 encoders), the stats are read every 2 s
/// for the whole share and `failed` fires once the encoder stops producing frames.
async fn poll_viewers(
    inner: std::sync::Weak<ShareInner>,
    track: LocalVideoTrack,
    mut failed: Option<tokio::sync::oneshot::Sender<TrackSid>>,
) {
    let mut tick = tokio::time::interval(VIEWER_POLL);
    let (mut n, mut known) = (0u32, false);
    // Failure check: (frames pushed, frames encoded) at the last sample, and the bad streak.
    let (mut last, mut bad) = (None::<(u64, u32)>, 0u32);
    loop {
        tick.tick().await;
        n += 1;
        let layers = track.publishing_layers();
        // No layers = no sender (yet / any more): unknown, assume watched.
        let watched = layers.is_empty() || layers.iter().any(|l| l.active);
        if n % if known && failed.is_none() { 20 } else { 4 } == 0 {
            let outbound = track.get_stats().await.ok().and_then(|stats| {
                stats.into_iter().find_map(|s| match s {
                    RtcStats::OutboundRtp(o) => Some(o.outbound),
                    _ => None,
                })
            });
            let Some(inner) = inner.upgrade() else { break };
            if let Some(e) = outbound.as_ref().and_then(|o| Encoder::from_implementation(&o.encoder_implementation)) {
                known = true;
                if inner.encoder.swap(e as u8, Ordering::Relaxed) != e as u8 {
                    tracing::info!("screen share encoder: {}", e.label());
                }
            }
            if failed.is_some() {
                let now = (inner.pushed.load(Ordering::Relaxed), outbound.map_or(0, |o| o.frames_encoded));
                // Only judge while the SFU wants our video (else the encoder idles on purpose).
                let stalled = last.is_some_and(|(p, e)| now.0 >= p + 2 && now.1 == e);
                bad = if !layers.is_empty() && watched && stalled { bad + 1 } else { 0 };
                last = Some(now);
                if bad >= FAILED_SAMPLES
                    && let Some(tx) = failed.take()
                {
                    let _ = tx.send(track.sid());
                }
            }
        }
        let Some(inner) = inner.upgrade() else { break };
        inner.viewers.send_if_modified(|v| {
            let changed = *v != watched;
            if changed {
                tracing::debug!("screen share viewers: {watched}");
            }
            *v = watched;
            changed
        });
    }
}

/// Feeds the published tracks. Cheap to clone; usable from any thread.
#[derive(Clone)]
pub struct ShareHandle {
    inner: Arc<ShareInner>,
}

struct ShareInner {
    video: NativeVideoSource,
    audio: Option<NativeAudioSource>,
    max_size: (u32, u32),
    /// 1 / fps.
    interval: Duration,
    start: Instant,
    video_state: Mutex<VideoState>,
    audio_state: Mutex<AudioState>,
    preview: Arc<PreviewShared>,
    /// Whether anyone subscribes to our screen-share video (see `poll_viewers`).
    viewers: tokio::sync::watch::Sender<bool>,
    /// `Encoder` as u8: the one in use (see `poll_viewers`).
    encoder: AtomicU8,
    /// Frames handed to the video source (for the encoder failure check).
    pushed: AtomicU64,
}

impl ShareInner {
    fn encoder(&self) -> Encoder {
        Encoder::from_u8(self.encoder.load(Ordering::Relaxed))
    }
}

/// Self-preview tap. Idle (one atomic load per pushed frame) unless a [`PreviewHandle`] exists.
#[derive(Default)]
struct PreviewShared {
    on: AtomicBool,
    /// Max output size packed as w << 32 | h; 0 = published size.
    target: AtomicU64,
    /// Minimum time between preview frames (set by [`ShareHandle::preview`]).
    min_interval: Mutex<Duration>,
    last: Mutex<Option<Instant>>,
    slot: Mutex<Option<WatchFrame>>,
    notify: Notify,
}

impl PreviewShared {
    /// Called with every published frame while the preview is on.
    fn offer(&self, frame: &I420Buffer) {
        let now = Instant::now();
        {
            let mut last = self.last.lock().unwrap();
            if last.is_some_and(|t| now.duration_since(t) < *self.min_interval.lock().unwrap()) {
                return;
            }
            *last = Some(now);
        }
        let target = self.target.load(Ordering::Relaxed);
        let frame = WatchFrame::from_i420(frame, ((target >> 32) as u32, target as u32));
        *self.slot.lock().unwrap() = Some(frame); // replaces an unconsumed frame
        self.notify.notify_one();
    }
}

/// While it exists, a downscaled copy of the published frames (exactly what viewers get:
/// same size, crop and cursor) is made available at a reduced rate. Drop it to stop.
pub struct PreviewHandle {
    shared: Arc<PreviewShared>,
}

impl PreviewHandle {
    /// Waits for the newest preview frame. Frames the caller was too slow for are dropped.
    pub async fn next_frame(&mut self) -> WatchFrame {
        loop {
            if let Some(frame) = self.shared.slot.lock().unwrap().take() {
                return frame;
            }
            self.shared.notify.notified().await;
        }
    }

    /// Max output size (aspect kept, never upscaled). 0 x 0 = published size.
    pub fn set_target_size(&self, width: u32, height: u32) {
        self.shared.target.store((width as u64) << 32 | height as u64, Ordering::Relaxed);
    }
}

impl Drop for PreviewHandle {
    fn drop(&mut self) {
        self.shared.on.store(false, Ordering::Relaxed);
        self.shared.slot.lock().unwrap().take();
    }
}

#[derive(Default)]
struct VideoState {
    /// Output-size ARGB, only used when the frame must be scaled (reused, sized once).
    scratch: Vec<u8>,
    /// Pacing: earliest time the next frame is due (advances by `interval` per accepted frame).
    next: Option<Instant>,
    /// Last frame actually converted and sent.
    last_sent: Option<Instant>,
    /// Current output size.
    out: Option<(u32, u32)>,
    /// A different output size wanted since this instant (resize debounce).
    pending: Option<((u32, u32), Instant)>,
}

impl VideoState {
    /// Frame pacing tolerant of jitter: frames are accepted on a 1/fps grid, up to 0.45 of an
    /// interval early, so a source already paced to `fps` (e.g. Windows capture, >= 0.97x the
    /// interval apart) never loses frames it has read back. The grid advances one interval per
    /// accepted frame and only resyncs after a gap of more than one interval, so the long-run
    /// rate stays <= fps.
    fn pace(&mut self, now: Instant, interval: Duration) -> bool {
        if self.next.is_some_and(|next| now + interval * 9 / 20 < next) {
            return false;
        }
        self.next = Some(match self.next {
            Some(next) if now < next + interval => next + interval,
            _ => now + interval,
        });
        true
    }

    /// Output size for a source frame of `src`: switches to a new fit only after it has been
    /// wanted for `RESIZE_DEBOUNCE` (meanwhile frames are scaled into the old size).
    fn out_size(&mut self, src: (u32, u32), max: (u32, u32), now: Instant) -> (u32, u32) {
        let want = yuv::fit(src, max);
        match self.out {
            Some(out) if out != want => match self.pending {
                Some((p, since)) if p == want => {
                    if now.duration_since(since) < RESIZE_DEBOUNCE {
                        return out;
                    }
                }
                _ => {
                    self.pending = Some((want, now));
                    return out;
                }
            },
            _ => {}
        }
        self.pending = None;
        self.out = Some(want);
        want
    }
}

struct AudioState {
    buf: [i16; CHUNK],
    len: usize,
}

impl ShareHandle {
    /// The encoder in use: the requested one, or VP8 if it was unavailable. Corrected from the
    /// encoder stats a few seconds into the share if libwebrtc fell back on its own.
    pub fn encoder(&self) -> Encoder {
        self.inner.encoder()
    }

    /// Converts the frame to I420 (scaling down if needed) and hands it to the encoder.
    /// Frames arriving faster than the configured fps are dropped before any work, and while
    /// nobody watches (see [`ShareHandle::has_viewers`]) only one frame per second is sent.
    pub fn push_video(&self, frame: &VideoFrame) {
        let s = &*self.inner;
        let (w, h) = (frame.width, frame.height);
        let nv12 = frame.format == PixelFormat::Nv12;
        let row = if nv12 { w as usize } else { w as usize * 4 };
        if w == 0 || h == 0 || (frame.stride as usize) < row {
            return;
        }
        let stride = frame.stride as usize;
        let min_len = if nv12 {
            stride * (h as usize + h.div_ceil(2) as usize) // full last UV row (libwebrtc asserts it)
        } else {
            stride * (h as usize - 1) + row
        };
        if frame.data.len() < min_len {
            tracing::warn!("short video frame dropped");
            return;
        }
        let mut st = s.video_state.lock().unwrap();
        let now = Instant::now();
        if !st.pace(now, s.interval) {
            return;
        }
        let idle = !*s.viewers.borrow() && !s.preview.on.load(Ordering::Relaxed);
        if idle && st.last_sent.is_some_and(|t| now.duration_since(t) < IDLE_KEEPALIVE) {
            return;
        }
        st.last_sent = Some(now);

        // PixelFormat Bgrx/Bgra are both libyuv "ARGB" (little-endian B,G,R,A bytes).
        let (dw, dh) = st.out_size((w, h), s.max_size, now);
        let mut out = I420Buffer::new(dw, dh);
        if nv12 {
            let (src_y, src_uv) = frame.data.split_at(stride * h as usize);
            let to_i420 = |dst: &mut I420Buffer| {
                let (sy, su, sv) = dst.strides();
                let (y, u, v) = dst.data_mut();
                yuv_helper::nv12_to_i420(src_y, frame.stride, src_uv, frame.stride, y, sy, u, su, v, sv, w as i32, h as i32);
            };
            if (dw, dh) == (w, h) {
                to_i420(&mut out);
            } else {
                let mut full = I420Buffer::new(w, h);
                to_i420(&mut full);
                let (y, u, v) = full.data();
                let (stride_y, stride_u, stride_v) = full.strides();
                let src = yuv::Planes { y, u, v, stride_y, stride_u, stride_v };
                let strides = out.strides();
                yuv::scale_i420(&src, w, h, out.data_mut(), strides, dw, dh);
            }
        } else if (dw, dh) == (w, h) {
            let (sy, su, sv) = out.strides();
            let (y, u, v) = out.data_mut();
            yuv_helper::argb_to_i420(frame.data, frame.stride, y, sy, u, su, v, sv, w as i32, h as i32);
        } else {
            // Scale in ARGB first, then convert only the output-size pixels (Chromium's order).
            st.scratch.resize((dw * dh * 4) as usize, 0);
            yuv::scale_argb(frame.data, frame.stride, w, h, &mut st.scratch, dw, dh);
            let (sy, su, sv) = out.strides();
            let (y, u, v) = out.data_mut();
            yuv_helper::argb_to_i420(&st.scratch, dw * 4, y, sy, u, su, v, sv, dw as i32, dh as i32);
        }
        drop(st);

        if s.preview.on.load(Ordering::Relaxed) {
            s.preview.offer(&out);
        }

        let frame = livekit::webrtc::video_frame::VideoFrame {
            rotation: VideoRotation::VideoRotation0,
            timestamp_us: s.start.elapsed().as_micros() as i64,
            frame_metadata: None,
            buffer: out,
        };
        s.video.capture_frame(&frame);
        s.pushed.fetch_add(1, Ordering::Relaxed);
    }

    /// Whether anyone currently watches the share (dynacast keeps our encoder on), updated
    /// about twice a second. `true` until the SFU has said otherwise. While `false`, the app may
    /// pause capture; `push_video` already skips almost all work.
    pub fn has_viewers(&self) -> bool {
        *self.inner.viewers.borrow()
    }

    /// Receiver for [`ShareHandle::has_viewers`] changes (`changed().await`).
    pub fn viewers(&self) -> tokio::sync::watch::Receiver<bool> {
        self.inner.viewers.subscribe()
    }

    /// Starts the self-preview: at most `max_fps` frames per second of the published video.
    /// Only one preview at a time (a new one replaces the old one's frames).
    pub fn preview(&self, max_fps: u32) -> PreviewHandle {
        let p = &self.inner.preview;
        *p.min_interval.lock().unwrap() = Duration::from_secs_f64(0.95 / max_fps.max(1) as f64);
        *p.last.lock().unwrap() = None;
        p.on.store(true, Ordering::Relaxed);
        PreviewHandle { shared: p.clone() }
    }

    /// 48 kHz stereo interleaved PCM, any chunk size. Ignored when shared without audio.
    pub fn push_audio(&self, mut pcm: &[i16]) {
        let Some(source) = &self.inner.audio else { return };
        let mut st = self.inner.audio_state.lock().unwrap();
        while !pcm.is_empty() {
            let at = st.len;
            let n = (CHUNK - at).min(pcm.len());
            st.buf[at..at + n].copy_from_slice(&pcm[..n]);
            st.len += n;
            pcm = &pcm[n..];
            if st.len == CHUNK {
                st.len = 0;
                let frame = AudioFrame {
                    data: st.buf[..].into(),
                    sample_rate: SAMPLE_RATE,
                    num_channels: CHANNELS,
                    samples_per_channel: SAMPLE_RATE / 100,
                };
                // With queue_size_ms = 0 this future completes synchronously.
                match source.capture_frame(&frame).now_or_never() {
                    Some(Ok(())) => {}
                    Some(Err(e)) => tracing::debug!("audio frame dropped: {}", e.message),
                    None => tracing::debug!("audio frame dropped: source busy"),
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pacing_tolerates_jitter() {
        let iv = Duration::from_secs(1) / 30;
        let t0 = Instant::now();
        let mut st = VideoState::default();
        // 30 fps source, every other frame 10 ms early: all accepted.
        let accepted = (0..60u32)
            .filter(|&i| {
                let t = t0 + iv * i - if i % 2 == 1 { Duration::from_millis(10) } else { Duration::ZERO };
                st.pace(t, iv)
            })
            .count();
        assert_eq!(accepted, 60);
        // 60 fps source into 30 fps: every other frame.
        let mut st = VideoState::default();
        let t1 = t0 + Duration::from_secs(10);
        assert_eq!((0..120u32).filter(|&i| st.pace(t1 + iv * i / 2, iv)).count(), 60);
    }

    #[test]
    fn resize_is_debounced() {
        let t0 = Instant::now();
        let max = (1280, 720);
        let mut st = VideoState::default();
        assert_eq!(st.out_size((1920, 1080), max, t0), (1280, 720));
        // Drag-resize: sizes keep changing, output stays.
        for i in 1..20u32 {
            let t = t0 + Duration::from_millis(50 * i as u64);
            assert_eq!(st.out_size((1000 + i * 10, 700), max, t), (1280, 720));
        }
        let t = t0 + Duration::from_secs(1);
        assert_eq!(st.out_size((800, 600), max, t), (1280, 720));
        assert_eq!(st.out_size((800, 600), max, t + RESIZE_DEBOUNCE), (800, 600));
    }

    #[test]
    fn bitrate_defaults_match_fluxer() {
        assert_eq!(default_bitrate(1280, 720, 30), 3_000_000);
        assert_eq!(default_bitrate(1920, 1080, 30), 4_500_000);
        assert_eq!(default_bitrate(1920, 1080, 60), 6_000_000);
        assert_eq!(default_bitrate(3840, 2160, 120), 9_000_000);
    }

    #[test]
    fn auto_encoder() {
        assert_eq!(Encoder::Auto.resolve(1280, 720), Encoder::Vp8);
        let hd = if gpu_encoder_available() { Encoder::Gpu } else { Encoder::Vp8 };
        assert_eq!(Encoder::Auto.resolve(1920, 1080), hd);
        assert_eq!(Encoder::H264.resolve(1920, 1080), Encoder::H264);
        assert_eq!(Encoder::Vp8.resolve(1920, 1080), Encoder::Vp8);
    }
}
