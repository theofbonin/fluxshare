//! Watching: subscribe to a participant's screen share, decode to I420 scaled to the view
//! size (latest frame only), play its audio.

use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};

use futures_util::StreamExt;
use livekit::prelude::*;
use livekit::track::VideoQuality;
use livekit::webrtc::audio_stream::native::NativeAudioStream;
use livekit::webrtc::native::yuv_helper;
use livekit::webrtc::prelude::{I420Buffer, VideoBuffer};
use livekit::webrtc::video_frame::BoxVideoBuffer;
use livekit::webrtc::video_stream::native::NativeVideoStream;
use tokio::sync::Notify;
use tokio::task::AbortHandle;

use crate::{Inner, is_screen_audio, is_screen_video, playback, yuv};

pub(crate) struct Shared {
    /// Max output size packed as w << 32 | h; 0 = source size.
    target: AtomicU64,
    /// Size of the last decoded frame before scaling, packed like `target`.
    source: AtomicU64,
    /// Frames decoded and shown (not counting paused ones).
    frames: AtomicU64,
    /// f32 bits.
    volume: Arc<AtomicU32>,
    /// Peak |sample| of the last received 10 ms of audio, f32 bits, 0..1.
    peak: AtomicU32,
    /// [`StreamQuality`] as u8.
    quality: AtomicU8,
    slot: Mutex<Option<WatchFrame>>,
    notify: Notify,
    closed: AtomicBool,
    /// Video paused by [`WatchHandle::set_video_paused`]: the SFU stops forwarding, nothing is
    /// decoded or scaled. Audio continues.
    paused: AtomicBool,
    video_task: Mutex<Option<AbortHandle>>,
    audio_task: Mutex<Option<AbortHandle>>,
}

impl Shared {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self {
            target: AtomicU64::new(0),
            source: AtomicU64::new(0),
            frames: AtomicU64::new(0),
            volume: Arc::new(AtomicU32::new(1f32.to_bits())),
            peak: AtomicU32::new(0),
            quality: AtomicU8::new(StreamQuality::Good as u8),
            slot: Mutex::new(None),
            notify: Notify::new(),
            closed: AtomicBool::new(false),
            paused: AtomicBool::new(false),
            video_task: Mutex::new(None),
            audio_task: Mutex::new(None),
        })
    }

    pub(crate) fn close(&self) {
        self.closed.store(true, Ordering::Release);
        self.stop_tasks();
        self.notify.notify_one();
    }

    fn stop_tasks(&self) {
        for task in [&self.video_task, &self.audio_task] {
            if let Some(t) = task.lock().unwrap().take() {
                t.abort();
            }
        }
    }
}

/// Subscribes to a screen-share publication of a watched participant.
pub(crate) fn on_publication(shared: &Arc<Shared>, publication: &RemoteTrackPublication) {
    if is_screen_video(publication) {
        publication.set_subscribed(true);
        publication.set_video_quality(VideoQuality::High);
    } else if is_screen_audio(publication) {
        publication.set_subscribed(true);
    }
    // Already subscribed earlier (watch re-created): the event will not fire again.
    if let Some(track) = publication.track().filter(|_| publication.is_subscribed()) {
        on_track(shared, publication, track);
    }
}

pub(crate) fn on_track(shared: &Arc<Shared>, publication: &RemoteTrackPublication, track: RemoteTrack) {
    if shared.closed.load(Ordering::Acquire) {
        return;
    }
    if matches!(track, RemoteTrack::Video(_)) {
        // Paused before this (re)subscription completed: tell the SFU now.
        publication.set_enabled(!shared.paused.load(Ordering::Relaxed));
    }
    let (slot, task) = match track {
        RemoteTrack::Video(t) => (&shared.video_task, tokio::spawn(video_loop(Arc::downgrade(shared), t))),
        RemoteTrack::Audio(t) => (&shared.audio_task, tokio::spawn(audio_loop(Arc::downgrade(shared), t))),
    };
    if let Some(old) = slot.lock().unwrap().replace(task.abort_handle()) {
        old.abort();
    }
}

pub(crate) fn on_track_gone(shared: &Shared, track: &RemoteTrack) {
    let slot = match track {
        RemoteTrack::Video(_) => &shared.video_task,
        RemoteTrack::Audio(_) => &shared.audio_task,
    };
    if let Some(t) = slot.lock().unwrap().take() {
        t.abort();
    }
}

async fn video_loop(shared: Weak<Shared>, track: RemoteVideoTrack) {
    // Default queue = 1 frame: stale frames are dropped inside the SDK.
    let mut stream = NativeVideoStream::new(track.rtc_track());
    // FLUXSHARE_STATS=1: log receive/decode stats every 2 s (diagnosing lag).
    let counts = Arc::new((AtomicU64::new(0), AtomicU64::new(0)));
    let _stats = std::env::var_os("FLUXSHARE_STATS")
        .map(|_| AbortOnDrop(tokio::spawn(log_stats(track.clone(), counts.clone())).abort_handle()));
    let _quality = AbortOnDrop(tokio::spawn(watch_quality(track.clone(), shared.clone())).abort_handle());
    while let Some(frame) = stream.next().await {
        let Some(shared) = shared.upgrade() else { break };
        counts.0.fetch_add(1, Ordering::Relaxed);
        if shared.paused.load(Ordering::Relaxed) {
            continue; // frames still in flight, or black frames from the disabled track
        }
        let (sw, sh) = (frame.buffer.width(), frame.buffer.height());
        shared.source.store((sw as u64) << 32 | sh as u64, Ordering::Relaxed);
        shared.frames.fetch_add(1, Ordering::Relaxed);
        let target = shared.target.load(Ordering::Relaxed);
        let max = ((target >> 32) as u32, target as u32);
        let Some(frame) = WatchFrame::new(frame.buffer, max) else { continue };
        if shared.slot.lock().unwrap().replace(frame).is_some() {
            counts.1.fetch_add(1, Ordering::Relaxed); // replaced an unconsumed frame: UI too slow
        }
        shared.notify.notify_one();
    }
}

struct AbortOnDrop(AbortHandle);
impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// How a watched stream arrives, judged from the receive stats.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamQuality {
    Good = 0,
    /// The streamer's encoder compresses hard (high quantizer): blocky or blurry picture,
    /// usually too little bandwidth on the streamer's side.
    Low = 1,
    /// Packets get lost: a bad connection somewhere between.
    Unstable = 2,
}

/// Every 2 s, sets `shared.quality` from the receive stats. A state must hold for two samples
/// in a row before it is shown, so single hiccups don't make the badge flicker.
async fn watch_quality(track: RemoteVideoTrack, shared: Weak<Shared>) {
    use livekit::webrtc::stats::RtcStats;
    let mut tick = tokio::time::interval(std::time::Duration::from_secs(2));
    // (qp_sum, frames_decoded, packets_received, packets_lost). Freezes don't count: a still
    // screen legitimately sends few frames.
    let mut prev: Option<(u64, u32, u64, i64)> = None;
    let mut last = StreamQuality::Good;
    loop {
        tick.tick().await;
        let Ok(stats) = track.get_stats().await else { continue };
        let Some(r) = stats.iter().find_map(|s| match s {
            RtcStats::InboundRtp(r) if r.stream.kind == "video" => Some(r),
            _ => None,
        }) else {
            continue;
        };
        let (i, rx) = (&r.inbound, &r.received);
        let now = (i.qp_sum, i.frames_decoded, rx.packets_received, rx.packets_lost);
        let Some(p) = prev.replace(now) else { continue };
        let Some(shared) = shared.upgrade() else { break };
        if shared.paused.load(Ordering::Relaxed) {
            last = StreamQuality::Good;
            shared.quality.store(StreamQuality::Good as u8, Ordering::Relaxed);
            continue;
        }
        let frames = now.1.saturating_sub(p.1);
        // Average quantizer; hardware decoders may not report it (qp_sum stays 0).
        let qp = (frames > 0).then(|| now.0.saturating_sub(p.0) as f64 / frames as f64);
        let h264 = i.decoder_implementation.to_lowercase().contains("264")
            || stats.iter().any(|s| matches!(s, RtcStats::Codec(c) if c.rtc.id == r.stream.codec_id && c.codec.mime_type.to_lowercase().contains("h264")));
        let lost = now.3.saturating_sub(p.3).max(0) as f64;
        let total = now.2.saturating_sub(p.2) as f64 + lost;
        let q = if total > 0.0 && lost / total > MAX_LOSS {
            StreamQuality::Unstable
        } else if qp.is_some_and(|qp| qp > if h264 { H264_HIGH_QP } else { VP8_HIGH_QP }) {
            StreamQuality::Low
        } else {
            StreamQuality::Good
        };
        if q == last {
            shared.quality.store(q as u8, Ordering::Relaxed);
        }
        last = q;
    }
}

/// Average quantizer above which the picture looks blocky: a bit below libwebrtc's quality
/// scaler high marks (VP8 95, H.264 37). `FLUXSHARE_STATS=1` logs the qp for tuning.
const VP8_HIGH_QP: f64 = 85.0;
const H264_HIGH_QP: f64 = 35.0;
/// Packet loss share over 2 s that counts as an unstable connection.
const MAX_LOSS: f64 = 0.03;

/// Logs per-2s deltas: what arrives from the network, what gets decoded, what the UI takes.
async fn log_stats(track: RemoteVideoTrack, counts: Arc<(AtomicU64, AtomicU64)>) {
    use livekit::webrtc::stats::RtcStats;
    let mut tick = tokio::time::interval(std::time::Duration::from_secs(2));
    let start = std::time::Instant::now();
    let mut prev: Option<(f64, u64, i64, u64, u32, u32, u32, u32, u32, f64, u64, u64, u64)> = None;
    loop {
        tick.tick().await;
        let Ok(stats) = track.get_stats().await else { continue };
        let mut rtt = 0.0;
        let mut avail_in = 0.0;
        for s in &stats {
            if let RtcStats::CandidatePair(c) = s
                && c.candidate_pair.nominated
            {
                rtt = c.candidate_pair.current_round_trip_time * 1000.0;
                avail_in = c.candidate_pair.available_incoming_bitrate / 1000.0;
            }
        }
        let Some(r) = stats.iter().find_map(|s| match s {
            RtcStats::InboundRtp(r) if r.stream.kind == "video" => Some(r),
            _ => None,
        }) else {
            continue;
        };
        let i = &r.inbound;
        let now = (
            start.elapsed().as_secs_f64(),
            r.received.packets_received,
            r.received.packets_lost,
            i.frames_received,
            i.frames_decoded,
            i.frames_dropped,
            i.freeze_count,
            i.nack_count,
            i.pli_count,
            i.total_freeze_duration,
            i.bytes_received,
            counts.0.load(Ordering::Relaxed) * 1_000_000 + counts.1.load(Ordering::Relaxed),
            i.qp_sum,
        );
        if let Some(p) = prev {
            let dt = (now.0 - p.0).max(0.001);
            let (got, ovr) = (now.11 / 1_000_000 - p.11 / 1_000_000, now.11 % 1_000_000 - p.11 % 1_000_000);
            tracing::warn!(
                "stats: {}x{} {:.0}fps recv={:.0}fps dec={:.0}fps app={:.0}fps ui_skip={:.0}fps drop={} kbps={:.0} \
                 pkts={} lost={} nack={} pli={} freezes={} freeze_s={:.2} jitter={:.0}ms jb={:.0}ms rtt={:.0}ms avail_in={:.0}kbps qp={:.0} dec={}",
                i.frame_width,
                i.frame_height,
                i.frames_per_second,
                (now.3 - p.3) as f64 / dt,
                (now.4 - p.4) as f64 / dt,
                got as f64 / dt,
                ovr as f64 / dt,
                now.5 - p.5,
                (now.10 - p.10) as f64 * 8.0 / dt / 1000.0,
                now.1 - p.1,
                now.2 - p.2,
                now.7 - p.7,
                now.8 - p.8,
                now.6 - p.6,
                now.9 - p.9,
                r.received.jitter * 1000.0,
                if i.jitter_buffer_emitted_count > 0 { i.jitter_buffer_delay / i.jitter_buffer_emitted_count as f64 * 1000.0 } else { 0.0 },
                rtt,
                avail_in,
                (now.12 - p.12) as f64 / (now.4 - p.4).max(1) as f64,
                i.decoder_implementation,
            );
        }
        prev = Some(now);
    }
}

async fn audio_loop(shared: Weak<Shared>, track: RemoteAudioTrack) {
    let volume = match shared.upgrade() {
        Some(s) => s.volume.clone(),
        None => return,
    };
    let player = playback::Player::new(volume)
        .inspect_err(|e| tracing::warn!("audio playback unavailable: {e:#}"))
        .ok();
    let mut stream = NativeAudioStream::new(track.rtc_track(), 48_000, 2);
    while let Some(frame) = stream.next().await {
        let Some(shared) = shared.upgrade() else { break };
        let peak = frame.data.iter().map(|s| s.unsigned_abs()).max().unwrap_or(0);
        shared.peak.store((peak as f32 / 32768.0).to_bits(), Ordering::Relaxed);
        if let Some(p) = &player {
            p.push(&frame.data);
        }
    }
}

enum Planes {
    /// Decoder output, used as is (no copy).
    Decoded(BoxVideoBuffer),
    /// Non-I420 decoder output converted once.
    Converted(I420Buffer),
    /// Scaled down, tightly packed y | u | v.
    Scaled(Vec<u8>),
}

/// A decoded frame, already at its display size. Convert with [`WatchFrame::write_rgba`].
pub struct WatchFrame {
    width: u32,
    height: u32,
    planes: Planes,
}

impl WatchFrame {
    fn new(buffer: BoxVideoBuffer, max: (u32, u32)) -> Option<Self> {
        let (sw, sh) = (buffer.width(), buffer.height());
        if sw == 0 || sh == 0 {
            return None;
        }
        let src = if buffer.as_i420().is_some() { Planes::Decoded(buffer) } else { Planes::Converted(buffer.to_i420()) };
        let (dw, dh) = yuv::fit((sw, sh), max);
        if (dw, dh) == (sw, sh) {
            return Some(Self { width: sw, height: sh, planes: src });
        }
        let (ylen, clen) = ((dw * dh) as usize, (dw / 2 * dh / 2) as usize);
        let mut data = vec![0u8; ylen + 2 * clen];
        let (y, rest) = data.split_at_mut(ylen);
        let (u, v) = rest.split_at_mut(clen);
        let tmp = Self { width: sw, height: sh, planes: src };
        yuv::scale_i420(&tmp.planes(), sw, sh, (y, u, v), (dw, dw / 2, dw / 2), dw, dh);
        Some(Self { width: dw, height: dh, planes: Planes::Scaled(data) })
    }

    /// A scaled copy of a frame we publish (self-preview). Always copies: the encoder keeps `src`.
    pub(crate) fn from_i420(src: &I420Buffer, max: (u32, u32)) -> Self {
        let (sw, sh) = (src.width(), src.height());
        let (dw, dh) = yuv::fit((sw, sh), max);
        let (dw, dh) = ((dw & !1).max(2), (dh & !1).max(2)); // packed chroma needs even dims
        let (ylen, clen) = ((dw * dh) as usize, (dw / 2 * dh / 2) as usize);
        let mut data = vec![0u8; ylen + 2 * clen];
        let (y, rest) = data.split_at_mut(ylen);
        let (u, v) = rest.split_at_mut(clen);
        let (sy, su, sv) = src.data();
        let (stride_y, stride_u, stride_v) = src.strides();
        let planes = yuv::Planes { y: sy, u: su, v: sv, stride_y, stride_u, stride_v };
        yuv::scale_i420(&planes, sw, sh, (y, u, v), (dw, dw / 2, dw / 2), dw, dh);
        Self { width: dw, height: dh, planes: Planes::Scaled(data) }
    }

    fn planes(&self) -> yuv::Planes<'_> {
        let i420 = match &self.planes {
            Planes::Decoded(b) => b.as_i420().expect("checked in new"),
            Planes::Converted(b) => b,
            Planes::Scaled(data) => {
                let (w, h) = (self.width as usize, self.height as usize);
                let (y, rest) = data.split_at(w * h);
                let (u, v) = rest.split_at(w / 2 * (h / 2));
                let cw = self.width / 2;
                return yuv::Planes { y, u, v, stride_y: self.width, stride_u: cw, stride_v: cw };
            }
        };
        let (y, u, v) = i420.data();
        let (stride_y, stride_u, stride_v) = i420.strides();
        yuv::Planes { y, u, v, stride_y, stride_u, stride_v }
    }

    pub fn width(&self) -> u32 {
        self.width
    }

    pub fn height(&self) -> u32 {
        self.height
    }

    /// Writes RGBA bytes (R, G, B, A order) into `dst` with `stride` bytes per row,
    /// e.g. straight into the GUI's pixel buffer. `dst` must hold `stride * height` bytes.
    pub fn write_rgba(&self, dst: &mut [u8], stride: u32) {
        let p = self.planes();
        // libyuv "ABGR" = bytes R, G, B, A in memory.
        yuv_helper::i420_to_abgr(
            p.y,
            p.stride_y,
            p.u,
            p.stride_u,
            p.v,
            p.stride_v,
            dst,
            stride,
            self.width as i32,
            self.height as i32,
        );
    }
}

/// A subscription to one participant's screen share. Dropping it unsubscribes.
pub struct WatchHandle {
    shared: Arc<Shared>,
    call: Weak<Inner>,
    identity: String,
}

impl WatchHandle {
    pub(crate) fn new(shared: Arc<Shared>, call: Weak<Inner>, identity: String) -> Self {
        Self { shared, call, identity }
    }

    pub fn identity(&self) -> &str {
        &self.identity
    }

    /// Waits for the newest decoded frame. Frames the caller was too slow for are dropped.
    /// Returns `None` once the participant left or the call ended.
    pub async fn next_frame(&mut self) -> Option<WatchFrame> {
        loop {
            if let Some(frame) = self.shared.slot.lock().unwrap().take() {
                return Some(frame);
            }
            if self.shared.closed.load(Ordering::Acquire) {
                return None;
            }
            self.shared.notify.notified().await;
        }
    }

    /// Max output size (aspect kept, never upscaled). 0 x 0 = source size (the default).
    pub fn set_target_size(&self, width: u32, height: u32) {
        self.shared.target.store((width as u64) << 32 | height as u64, Ordering::Relaxed);
    }

    /// Source size of the stream (decoded, before scaling; 0 x 0 = nothing decoded yet) and the
    /// number of frames decoded so far: sample it periodically for the frame rate.
    pub fn source_stats(&self) -> (u32, u32, u64) {
        let s = self.shared.source.load(Ordering::Relaxed);
        ((s >> 32) as u32, s as u32, self.shared.frames.load(Ordering::Relaxed))
    }

    /// Pauses the video while the watch view is hidden: the SFU stops sending it (no download,
    /// no decode, no scaling); audio keeps playing. Resuming gets a keyframe within a moment.
    /// `next_frame` simply waits while paused.
    pub fn set_video_paused(&self, paused: bool) {
        if self.shared.paused.swap(paused, Ordering::Relaxed) == paused {
            return;
        }
        if paused {
            self.shared.slot.lock().unwrap().take();
        }
        let Some(call) = self.call.upgrade() else { return };
        if let Some(p) = call.room.remote_participants().get(&ParticipantIdentity(self.identity.clone())) {
            for publication in p.track_publications().values().filter(|p| is_screen_video(p)) {
                // No-op while not subscribed yet; `on_track` applies it then.
                publication.set_enabled(!paused);
            }
        }
    }

    /// Playback volume, 1.0 = unchanged, 0.0 = muted.
    pub fn set_volume(&self, volume: f32) {
        self.shared.volume.store(volume.max(0.0).to_bits(), Ordering::Relaxed);
    }

    /// How the stream currently arrives (updated every 2 s).
    pub fn quality(&self) -> StreamQuality {
        match self.shared.quality.load(Ordering::Relaxed) {
            1 => StreamQuality::Low,
            2 => StreamQuality::Unstable,
            _ => StreamQuality::Good,
        }
    }

    /// Peak level (0..1) of the last 10 ms of received screen-share audio, before volume.
    pub fn audio_level(&self) -> f32 {
        f32::from_bits(self.shared.peak.load(Ordering::Relaxed))
    }

    /// Name of the video decoder in use (from the WebRTC stats, e.g. "libvpx" or
    /// "FluxShare NVDEC"), once the video is subscribed and decoding.
    pub async fn video_decoder(&self) -> Option<String> {
        let call = self.call.upgrade()?;
        let p = call.room.remote_participants().get(&ParticipantIdentity(self.identity.clone()))?.clone();
        let track = p.track_publications().values().filter(|p| is_screen_video(p)).find_map(|p| p.track())?;
        let RemoteTrack::Video(track) = track else { return None };
        track.get_stats().await.ok()?.into_iter().find_map(|s| match s {
            livekit::webrtc::stats::RtcStats::InboundRtp(s) if !s.inbound.decoder_implementation.is_empty() => {
                Some(s.inbound.decoder_implementation)
            }
            _ => None,
        })
    }
}

impl Drop for WatchHandle {
    fn drop(&mut self) {
        self.shared.close();
        let Some(call) = self.call.upgrade() else { return };
        call.watchers.lock().unwrap().remove(&self.identity);
        if let Some(p) = call.room.remote_participants().get(&ParticipantIdentity(self.identity.clone())) {
            for publication in p.track_publications().values() {
                if is_screen_video(publication) || is_screen_audio(publication) {
                    publication.set_subscribed(false);
                }
            }
        }
    }
}
