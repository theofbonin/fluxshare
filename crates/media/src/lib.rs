//! LiveKit side of FluxShare: join a Fluxer voice room, publish a screen share, watch others.
//! See ARCHITECTURE.md and docs/protocol-voice-screenshare.md.

mod codec;
mod playback;
pub use playback::NotificationSound;
mod share;
mod watch;
mod yuv;

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, Weak};

use anyhow::{Context, Result, bail};
use livekit::e2ee::key_provider::{KeyProvider, KeyProviderOptions};
use livekit::e2ee::{E2eeOptions, EncryptionType};
use livekit::prelude::*;
use tokio::sync::mpsc;

pub use share::{Encoder, PixelFormat, PreviewHandle, ShareHandle, ShareOptions, VideoFrame, gpu_encoder_available};
pub use watch::{StreamQuality, WatchFrame, WatchHandle};

/// libwebrtc (linked statically by this crate) ships weak `pw_*` stubs that override
/// libpipewire's symbols in the final binary and crash until they are loaded. Call this once
/// at startup, before anything in the process (e.g. the capture crate) uses PipeWire.
/// Idempotent; no-op on other platforms.
pub fn init_pipewire() {
    #[cfg(target_os = "linux")]
    {
        unsafe extern "C" {
            // bool webrtc::InitializePipeWire(): dlopens libpipewire-0.3.so.0 and fills the stubs.
            #[link_name = "_ZN6webrtc18InitializePipeWireEv"]
            fn webrtc_initialize_pipewire() -> bool;
        }
        // SAFETY: no arguments; the function guards itself with a function-local static.
        if !unsafe { webrtc_initialize_pipewire() } {
            tracing::warn!("libpipewire-0.3.so.0 could not be loaded");
        }
    }
}

/// glibc malloc tuning, measured in docs/reviews/perf-media.md #4: at most 2 arenas, and a
/// fixed 256 KiB mmap threshold so big buffers (encoder state, frames) go back to the OS when
/// freed. Viewer peak RSS 47 → 43 MB, no visible CPU cost. Also gives CUDA (NVENC/NVDEC) one
/// hardware work queue and small launch queues: a CUDA context then costs ~60 MB instead of
/// ~145 MB VmRSS (docs/gpu-decoding.md). Call first thing in `main`, before any thread starts.
/// The malloc part is a no-op on other platforms/libcs.
pub fn tune_allocator() {
    for (key, value) in [("CUDA_DEVICE_MAX_CONNECTIONS", "1"), ("CUDA_SCALE_LAUNCH_QUEUES", "0.25x")] {
        if std::env::var_os(key).is_none() {
            // SAFETY: documented to run before any other thread exists.
            unsafe { std::env::set_var(key, value) };
        }
    }
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        unsafe extern "C" {
            fn mallopt(param: i32, value: i32) -> i32;
        }
        const M_MMAP_THRESHOLD: i32 = -3;
        const M_ARENA_MAX: i32 = -8;
        // SAFETY: plain glibc call with valid parameters; returns 0 on error (logged only).
        let ok = unsafe { mallopt(M_ARENA_MAX, 2) != 0 && mallopt(M_MMAP_THRESHOLD, 256 << 10) != 0 };
        if !ok {
            tracing::warn!("mallopt failed");
        }
    }
}

/// Whether the "Hardware video decoding" setting can do anything here: an NVIDIA driver on
/// Linux (NVDEC), any Windows (Media Foundation/DXVA). Nothing is loaded to find out.
pub fn hw_decode_available() -> bool {
    #[cfg(any(target_os = "linux", windows))]
    {
        // SAFETY: no arguments, returns a compile-time constant.
        let compiled = unsafe { hwdec::fluxshare_hwdec_compiled() };
        compiled && (cfg!(windows) || std::path::Path::new("/proc/driver/nvidia/version").exists())
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    false
}

/// "Hardware video decoding": streams watched from now on are decoded on the GPU (Linux:
/// H.264 and VP8 on NVDEC; Windows: H.264 via Media Foundation), each falling back to software
/// decoding by itself if that fails. The GPU driver is loaded only while such a stream is
/// watched (memory cost: docs/gpu-decoding.md). Watches already running keep their decoder.
pub fn set_hw_decode(on: bool) {
    #[cfg(any(target_os = "linux", windows))]
    // SAFETY: stores an atomic flag in our C++ patch.
    unsafe {
        hwdec::fluxshare_hwdec_set(on && hw_decode_available())
    };
    #[cfg(not(any(target_os = "linux", windows)))]
    let _ = on;
}

#[cfg(any(target_os = "linux", windows))]
mod hwdec {
    // Our webrtc-sys patch (vendor/webrtc-sys/src/video_decoder_factory.cpp).
    unsafe extern "C" {
        pub(super) fn fluxshare_hwdec_compiled() -> bool;
        pub(super) fn fluxshare_hwdec_set(on: bool);
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CallEvent {
    ParticipantJoined,
    ParticipantLeft,
    /// A remote participant published a screen share.
    StreamStarted { identity: String },
    /// A remote participant stopped its screen share (or left).
    StreamEnded { identity: String },
    /// The room connection is gone for good.
    Disconnected(String),
}

/// One LiveKit room connection (one Fluxer voice connection).
pub struct Call {
    inner: Arc<Inner>,
}

struct Inner {
    room: Room,
    share: tokio::sync::Mutex<Option<share::Published>>,
    watchers: Mutex<HashMap<String, Arc<watch::Shared>>>,
    negotiation: codec::Negotiation,
}

impl Call {
    /// Connects to the LiveKit room from a VOICE_SERVER_UPDATE grant.
    /// `e2ee_key` is used verbatim (raw UTF-8 bytes into PBKDF2, never base64-decoded).
    pub async fn connect(
        endpoint: &str,
        token: &str,
        e2ee_key: Option<String>,
    ) -> Result<(Call, mpsc::Receiver<CallEvent>)> {
        let mut opts = RoomOptions::default();
        opts.auto_subscribe = false;
        opts.adaptive_stream = false;
        opts.dynacast = true;
        opts.single_peer_connection = true; // SDK appends /rtc/v1, falls back to /rtc
        if let Some(key) = e2ee_key {
            let kp_opts = KeyProviderOptions {
                ratchet_window_size: 0,
                failure_tolerance: -1,
                ..Default::default()
            };
            let key_provider = KeyProvider::with_shared_key(kp_opts, key.into_bytes());
            // Legacy field on purpose: `encryption` would also encrypt the data channel,
            // which official clients do not do.
            #[allow(deprecated)]
            {
                opts.e2ee = Some(E2eeOptions { encryption_type: EncryptionType::Gcm, key_provider });
            }
        }

        // JS normalises a trailing '/', the Rust SDK would produce "//rtc".
        let url = endpoint.trim_end_matches('/');
        let (room, room_events) =
            Room::connect(url, token, opts).await.context("LiveKit connect failed")?;
        if room.e2ee_manager().key_provider().is_some() {
            room.e2ee_manager().set_enabled(true);
        }

        let inner = Arc::new(Inner {
            room,
            share: tokio::sync::Mutex::new(None),
            watchers: Mutex::new(HashMap::new()),
            negotiation: codec::Negotiation::new(),
        });
        let (tx, rx) = mpsc::channel(64);
        tokio::spawn(event_loop(Arc::downgrade(&inner), room_events, tx));
        Ok((Call { inner }, rx))
    }

    /// Our own LiveKit identity.
    pub fn identity(&self) -> String {
        self.inner.room.local_participant().identity().to_string()
    }

    /// Creates and publishes the screen-share track(s). Push frames through the returned handle.
    pub async fn start_share(&self, opts: ShareOptions) -> Result<ShareHandle> {
        let mut share = self.inner.share.lock().await;
        if share.is_some() {
            bail!("already sharing");
        }
        let h264_ok = self.inner.negotiation.everyone_decodes_h264();
        let (failed_tx, failed) = tokio::sync::oneshot::channel();
        let (published, handle) = share::publish(&self.inner.room, opts, h264_ok, failed_tx).await?;
        *share = Some(published);
        tokio::spawn(encoder_fallback(Arc::downgrade(&self.inner), failed));
        Ok(handle)
    }

    /// Unpublishes the screen share. Handles keep working but frames go nowhere.
    pub async fn stop_share(&self) {
        if let Some(published) = self.inner.share.lock().await.take() {
            published.unpublish(&self.inner.room).await;
        }
    }

    /// Subscribes to `identity`'s screen share video and audio. Audio is played automatically.
    /// Publications that appear later (re-publish) are picked up too. Drop the handle to stop.
    pub async fn watch(&self, identity: &str) -> Result<WatchHandle> {
        let participant = self
            .inner
            .room
            .remote_participants()
            .get(&ParticipantIdentity(identity.to_owned()))
            .cloned()
            .with_context(|| format!("participant {identity} is not in the room"))?;
        let shared = watch::Shared::new();
        {
            let mut watchers = self.inner.watchers.lock().unwrap();
            if watchers.contains_key(identity) {
                bail!("already watching {identity}");
            }
            watchers.insert(identity.to_owned(), shared.clone());
        }
        for publication in participant.track_publications().into_values() {
            watch::on_publication(&shared, &publication);
        }
        Ok(WatchHandle::new(shared, Arc::downgrade(&self.inner), identity.to_owned()))
    }

    /// Follows the channel-wide E2EE status. Disabled = plaintext both ways.
    /// No-op when the call was joined without a key.
    pub async fn set_e2ee(&self, enabled: bool) {
        let manager = self.inner.room.e2ee_manager();
        if manager.key_provider().is_none() {
            tracing::warn!("set_e2ee({enabled}) ignored: joined without an e2ee key");
            return;
        }
        manager.set_enabled(enabled);
    }

    /// Leaves the room.
    pub async fn leave(self) {
        self.stop_share().await;
        if let Err(e) = self.inner.room.close().await {
            tracing::debug!("room close: {e}");
        }
    }
}

/// Waits for the share's encoder to fail (the sender is dropped when the share ends first) and
/// then republishes it in VP8, if that share is still the current one.
async fn encoder_fallback(inner: Weak<Inner>, failed: tokio::sync::oneshot::Receiver<TrackSid>) {
    let Ok(sid) = failed.await else { return };
    let Some(inner) = inner.upgrade() else { return };
    let mut share = inner.share.lock().await;
    if let Some(published) = share.as_mut().filter(|p| *p.video_sid() == sid)
        && let Err(e) = published.fallback_to_vp8(&inner.room).await
    {
        tracing::warn!("encoder fallback: {e:#}");
    }
}

fn is_screen_video(publication: &RemoteTrackPublication) -> bool {
    publication.source() == TrackSource::Screenshare
        && publication.kind() == TrackKind::Video
        && !publication.name().contains(".candidate.")
}

fn is_screen_audio(publication: &RemoteTrackPublication) -> bool {
    if publication.kind() != TrackKind::Audio {
        return false;
    }
    let name = publication.name().to_ascii_lowercase();
    publication.source() == TrackSource::ScreenshareAudio
        || ["screenaudio", "screenshareaudio", "systemaudio"].contains(&name.as_str())
}

fn has_screen_share(participant: &RemoteParticipant) -> bool {
    participant.track_publications().values().any(is_screen_video)
}

async fn event_loop(
    inner: Weak<Inner>,
    mut room_events: mpsc::UnboundedReceiver<RoomEvent>,
    tx: mpsc::Sender<CallEvent>,
) {
    let mut streaming: HashSet<String> = HashSet::new();
    let mut participants = HashSet::new();

    // Initial state: announce our codecs and report streams already running.
    if let Some(inner) = inner.upgrade() {
        inner.negotiation.announce(&inner.room).await;
        for (identity, participant) in inner.room.remote_participants() {
            participants.insert(identity.to_string());
            if has_screen_share(&participant) && streaming.insert(identity.to_string()) {
                let _ = tx.send(CallEvent::StreamStarted { identity: identity.to_string() }).await;
            }
        }
    }

    while let Some(event) = room_events.recv().await {
        let Some(inner) = inner.upgrade() else { break };
        match event {
            RoomEvent::ParticipantConnected(participant) => {
                if participants.insert(participant.identity().to_string()) {
                    let _ = tx.send(CallEvent::ParticipantJoined).await;
                }
            }
            RoomEvent::ParticipantActive(_) | RoomEvent::Reconnected => {
                inner.negotiation.announce(&inner.room).await;
            }
            RoomEvent::DataReceived { payload, topic, participant: Some(participant), .. }
                if topic.as_deref() == Some(codec::TOPIC) =>
            {
                inner.negotiation.on_message(&inner.room, participant.identity().as_str(), &payload).await;
            }
            RoomEvent::TrackPublished { publication, participant } => {
                let identity = participant.identity().to_string();
                if let Some(w) = inner.watchers.lock().unwrap().get(&identity) {
                    watch::on_publication(w, &publication);
                }
                if is_screen_video(&publication) && streaming.insert(identity.clone()) {
                    let _ = tx.send(CallEvent::StreamStarted { identity }).await;
                }
            }
            RoomEvent::TrackUnpublished { participant, .. } => {
                let identity = participant.identity().to_string();
                if !has_screen_share(&participant) && streaming.remove(&identity) {
                    let _ = tx.send(CallEvent::StreamEnded { identity }).await;
                }
            }
            RoomEvent::TrackSubscribed { track, publication, participant } => {
                let watcher = inner.watchers.lock().unwrap().get(participant.identity().as_str()).cloned();
                match watcher {
                    Some(w) if is_screen_video(&publication) || is_screen_audio(&publication) => {
                        watch::on_track(&w, &publication, track)
                    }
                    // Not ours to watch (e.g. subscribed by an old watch): drop it.
                    _ => publication.set_subscribed(false),
                }
            }
            RoomEvent::TrackUnsubscribed { track, participant, .. } => {
                if let Some(w) = inner.watchers.lock().unwrap().get(participant.identity().as_str()) {
                    watch::on_track_gone(w, &track);
                }
            }
            RoomEvent::ParticipantDisconnected(participant) => {
                let identity = participant.identity().to_string();
                if participants.remove(&identity) {
                    let _ = tx.send(CallEvent::ParticipantLeft).await;
                }
                inner.negotiation.forget(&identity);
                if let Some(w) = inner.watchers.lock().unwrap().get(&identity) {
                    w.close();
                }
                if streaming.remove(&identity) {
                    let _ = tx.send(CallEvent::StreamEnded { identity }).await;
                }
            }
            RoomEvent::Disconnected { reason } => {
                for w in inner.watchers.lock().unwrap().values() {
                    w.close();
                }
                let _ = tx.send(CallEvent::Disconnected(format!("{reason:?}"))).await;
                break;
            }
            _ => {}
        }
    }
}
