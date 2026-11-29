//! Publishing: screen-share video (BGRx/BGRA → I420 → VP8) and optional screen-share audio.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use futures_util::FutureExt;
use livekit::options::{TrackPublishOptions, VideoCodec, VideoEncoding};
use livekit::prelude::*;
use livekit::webrtc::audio_frame::AudioFrame;
use livekit::webrtc::audio_source::native::NativeAudioSource;
use livekit::webrtc::audio_source::{AudioSourceOptions, RtcAudioSource};
use livekit::webrtc::native::yuv_helper;
use livekit::webrtc::prelude::{I420Buffer, VideoRotation};
use livekit::webrtc::rtp_parameters::DegradationPreference;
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
}

impl Default for ShareOptions {
    /// Fluxer's free tier: 720p30.
    fn default() -> Self {
        Self { width: 1280, height: 720, fps: 30, max_bitrate: 0, with_audio: false }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PixelFormat {
    /// Bytes B, G, R, X (PipeWire BGRx).
    Bgrx,
    /// Bytes B, G, R, A (alpha ignored).
    Bgra,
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
}

impl Published {
    pub(crate) async fn unpublish(self, room: &Room) {
        let lp = room.local_participant();
        for sid in std::iter::once(self.video).chain(self.audio) {
            if let Err(e) = lp.unpublish_track(&sid).await {
                tracing::warn!("unpublish {sid}: {e}");
            }
        }
    }
}

pub(crate) async fn publish(room: &Room, opts: ShareOptions) -> Result<(Published, ShareHandle)> {
    let fps = opts.fps.max(1);
    let max_bitrate =
        if opts.max_bitrate == 0 { default_bitrate(opts.width, opts.height, fps) } else { opts.max_bitrate };
    let lp = room.local_participant();

    let video = NativeVideoSource::new(VideoResolution { width: opts.width, height: opts.height }, true);
    let track = LocalVideoTrack::create_video_track("screen", RtcVideoSource::Native(video.clone()));
    let video_pub = lp
        .publish_track(
            LocalTrack::Video(track),
            TrackPublishOptions {
                source: TrackSource::Screenshare,
                stream: "screen_share".into(),
                video_codec: VideoCodec::VP8,
                simulcast: false,
                video_encoding: Some(VideoEncoding { max_bitrate, max_framerate: fps as f64 }),
                degradation_preference: Some(DegradationPreference::MaintainResolution),
                dtx: false,
                red: true,
                ..Default::default()
            },
        )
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
        "sharing {}x{} @{fps} fps, {} kbps, audio: {}",
        opts.width,
        opts.height,
        max_bitrate / 1000,
        audio.is_some()
    );
    let handle = ShareHandle {
        inner: Arc::new(ShareInner {
            video,
            audio,
            max_size: (opts.width, opts.height),
            min_interval: Duration::from_secs_f64(0.95 / fps as f64),
            start: Instant::now(),
            video_state: Mutex::new(VideoState { scratch: Vec::new(), last: None }),
            audio_state: Mutex::new(AudioState { buf: [0; CHUNK], len: 0 }),
            preview: Arc::default(),
        }),
    };
    Ok((Published { video: video_pub.sid(), audio: audio_sid }, handle))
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
    min_interval: Duration,
    start: Instant,
    video_state: Mutex<VideoState>,
    audio_state: Mutex<AudioState>,
    preview: Arc<PreviewShared>,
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

struct VideoState {
    /// Output-size ARGB, only used when the frame must be scaled down (reused, sized once).
    scratch: Vec<u8>,
    last: Option<Instant>,
}

struct AudioState {
    buf: [i16; CHUNK],
    len: usize,
}

impl ShareHandle {
    /// Converts the frame to I420 (scaling down if needed) and hands it to the encoder.
    /// Frames arriving faster than the configured fps are dropped before any work.
    pub fn push_video(&self, frame: &VideoFrame) {
        let s = &*self.inner;
        let (w, h) = (frame.width, frame.height);
        if w == 0 || h == 0 || (frame.stride as usize) < w as usize * 4 {
            return;
        }
        if frame.data.len() < frame.stride as usize * (h as usize - 1) + w as usize * 4 {
            tracing::warn!("short video frame dropped");
            return;
        }
        let mut st = s.video_state.lock().unwrap();
        let now = Instant::now();
        if st.last.is_some_and(|t| now.duration_since(t) < s.min_interval) {
            return;
        }
        st.last = Some(now);

        // PixelFormat Bgrx/Bgra are both libyuv "ARGB" (little-endian B,G,R,A bytes).
        let (dw, dh) = yuv::fit((w, h), s.max_size);
        let mut out = I420Buffer::new(dw, dh);
        if (dw, dh) == (w, h) {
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
    use super::default_bitrate;

    #[test]
    fn bitrate_defaults_match_fluxer() {
        assert_eq!(default_bitrate(1280, 720, 30), 3_000_000);
        assert_eq!(default_bitrate(1920, 1080, 30), 4_500_000);
        assert_eq!(default_bitrate(1920, 1080, 60), 6_000_000);
        assert_eq!(default_bitrate(3840, 2160, 120), 9_000_000);
    }
}
