//! UI <-> backend contract. The UI sends [`UiCommand`]s over a channel; the backend answers with
//! [`BackendEvent`]s through [`UiSink`] and pushes watched-stream frames through [`FrameSink`].
//! Everything here is `Send`; slint types are only touched on the UI thread.

use std::future::Future;
use std::sync::{Arc, Mutex};

use slint::{Rgba8Pixel, SharedPixelBuffer};
use tokio::sync::mpsc;

use crate::ui::{self, AppWindow};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Quality {
    /// Default: Fluxer's free tier, and cheap enough not to slow down a game on the same PC.
    #[default]
    P720_30,
    P1080_30,
    P1080_60,
}

impl Quality {
    pub fn from_index(i: i32) -> Self {
        match i {
            1 => Self::P1080_30,
            2 => Self::P1080_60,
            _ => Self::P720_30,
        }
    }

    /// (width, height, fps)
    pub fn params(self) -> (u32, u32, u32) {
        match self {
            Self::P720_30 => (1280, 720, 30),
            Self::P1080_30 => (1920, 1080, 30),
            Self::P1080_60 => (1920, 1080, 60),
        }
    }

    /// Video bits per second for this quality and data use.
    pub fn max_bitrate(self, b: Bitrate) -> u64 {
        let kbps = match (self, b) {
            (Self::P720_30, Bitrate::Low) => 2000,
            (Self::P720_30, Bitrate::Normal) => 3000,
            (Self::P720_30, Bitrate::High) => 5000,
            (Self::P1080_30, Bitrate::Low) => 3000,
            (Self::P1080_30, Bitrate::Normal) => 4500,
            (Self::P1080_30, Bitrate::High) => 7500,
            (Self::P1080_60, Bitrate::Low) => 4000,
            (Self::P1080_60, Bitrate::Normal) => 6000,
            (Self::P1080_60, Bitrate::High) => 9000,
        };
        kbps * 1000
    }
}

/// "Data use" setting: more bits look sharper but need faster internet on both ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Bitrate {
    Low,
    #[default]
    Normal,
    High,
}

impl Bitrate {
    pub fn from_index(i: i32) -> Self {
        match i {
            0 => Self::Low,
            2 => Self::High,
            _ => Self::Normal,
        }
    }
}

/// Settings order of the encoder choices (index in the UI).
pub fn encoder_from_index(i: i32) -> media::Encoder {
    match i {
        0 => media::Encoder::Vp8,
        1 => media::Encoder::H264,
        2 => media::Encoder::Gpu,
        _ => media::Encoder::Auto,
    }
}

pub fn encoder_index(e: media::Encoder) -> i32 {
    match e {
        media::Encoder::Vp8 => 0,
        media::Encoder::H264 => 1,
        media::Encoder::Gpu => 2,
        media::Encoder::Auto => 3,
    }
}

/// Short encoder name for the status line.
pub fn encoder_name(e: media::Encoder) -> &'static str {
    match e {
        media::Encoder::Vp8 => "VP8",
        media::Encoder::H264 => "H.264",
        media::Encoder::Gpu if cfg!(windows) => "GPU H.264",
        media::Encoder::Gpu if cfg!(target_os = "macos") => "VideoToolbox H.264",
        media::Encoder::Gpu => "NVIDIA H.264",
        media::Encoder::Auto => crate::i18n::tr!("Auto"),
    }
}

/// Status-line text for the encoder: "VP8", or "Auto → VP8" / "NVIDIA H.264 → VP8" when the
/// one in use differs from the setting (Auto, or a fallback).
pub fn encoder_status(wanted: media::Encoder, used: media::Encoder) -> String {
    if wanted == used {
        encoder_name(used).to_owned()
    } else {
        format!("{} → {}", encoder_name(wanted), encoder_name(used))
    }
}

#[derive(Debug)]
pub enum UiCommand {
    BrowserLogin,
    /// Cancels browser polling or leaves the MFA step.
    CancelLogin,
    PasswordLogin { email: String, password: String },
    Mfa { code: String },
    SelectGuild(String),
    Join { guild_id: String, channel_id: String },
    /// Create a server with this name.
    CreateGuild(String),
    /// Join a server by invite code or link.
    JoinGuild(String),
    /// Move a server in the list, before server `before` (`None`: to the end).
    MoveGuild { id: String, before: Option<String> },
    Leave,
    ShareScreen,
    /// Backend picks the window (portal), then answers with [`BackendEvent::AudioApps`].
    ShareWindow,
    /// Answer to the audio question. Starts the window share.
    ShareWindowAudio(AudioChoice),
    /// Audio question dismissed: abort the window share.
    CancelShareWindow,
    /// Windows: a source from [`BackendEvent::Sources`] was chosen (its id).
    #[cfg(any(windows, target_os = "macos"))]
    PickSource(String),
    /// Windows: the source picker was dismissed.
    #[cfg(any(windows, target_os = "macos"))]
    CancelSourcePick,
    StopShare,
    /// Adds a stream to the ones watched (no-op if already watched).
    Watch(String),
    /// Stops watching one stream.
    Unwatch(String),
    /// Volume of one stream, 0.0 ..= 1.0; remembered per user.
    SetStreamVolume { id: String, volume: f32 },
    /// Physical pixel size of a stream's tile; scale its decoded frames to fit inside it.
    TileSize { id: String, width: u32, height: u32 },
    /// Saved in settings.
    SetQuality(Quality),
    /// Data use for the next share (saved in settings).
    SetBitrate(Bitrate),
    /// Video encoder for the next share (saved in settings).
    SetEncoder(media::Encoder),
    /// The watch view is visible (false: covered by settings/a picker, or window minimized).
    /// Applies to every watched stream.
    SetWatchVisible(bool),
    /// Self-preview of our own share on/off (saved in settings).
    SetPreview(bool),
    /// Physical pixel size of the self-preview view.
    PreviewSize { width: u32, height: u32 },
    /// Window shares: ask which app's audio to include instead of choosing automatically.
    SetManualWindowAudio(bool),
    Logout,
    /// Window closed or quit signal: leave voice, disconnect, then stop the backend.
    Quit,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AudioChoice {
    None,
    /// Every app except FluxShare.
    AllApps,
    /// Selected rows from [`BackendEvent::AudioApps`].
    Apps(Vec<u32>),
}

#[derive(Debug, Clone)]
pub struct GuildInfo {
    pub id: String,
    pub name: String,
}

#[derive(Debug, Clone)]
pub struct MemberInfo {
    pub id: String,
    pub name: String,
    pub live: bool,
    pub me: bool,
    /// Names of the members watching this member's stream.
    pub viewers: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct ChannelInfo {
    pub id: String,
    pub name: String,
    pub members: Vec<MemberInfo>,
}

#[derive(Debug, Clone)]
pub struct AudioAppInfo {
    pub pid: u32,
    pub name: String,
}

/// A screen or window offered by our own picker (Linux uses the portal).
#[cfg(any(windows, target_os = "macos"))]
#[derive(Debug, Clone)]
pub struct SourceInfo {
    pub id: String,
    pub title: String,
}

#[derive(Debug)]
pub enum BackendEvent {
    /// Browser login started: show `code`, open `url` (if non-empty).
    BrowserLoginCode { code: String, url: String },
    MfaRequired,
    LoginError(String),
    LoggedIn { user_name: String },
    LoggedOut,
    /// In the user's order.
    Guilds(Vec<GuildInfo>),
    /// A server was created or joined; it is selected once it arrives.
    GuildAdded,
    GuildAddFailed(String),
    /// Full voice-channel list (with members) of a guild; the UI shows that guild.
    Channels { guild_id: String, channels: Vec<ChannelInfo> },
    Joined { channel_id: String, channel_name: String },
    Left,
    JoinRejected(String),
    AudioApps(Vec<AudioAppInfo>),
    /// Show our source picker.
    #[cfg(any(windows, target_os = "macos"))]
    Sources { title: String, screens: bool, sources: Vec<SourceInfo> },
    #[cfg(any(windows, target_os = "macos"))]
    SourcePreview { id: String, frame: Option<SharedPixelBuffer<Rgba8Pixel>> },
    ShareStarted { status: String },
    /// New status line for the running share (e.g. the encoder changed).
    ShareStatus(String),
    ShareStopped,
    /// A stream was added; `volume` = its remembered volume (0.0 ..= 1.0).
    WatchStarted { user_id: String, name: String, volume: f32 },
    WatchEnded { user_id: String },
    /// Source size, frame rate and quality of a watched stream (about once a second, when changed).
    WatchStats { user_id: String, width: u32, height: u32, fps: u32, quality: media::StreamQuality },
    Error(String),
}

/// Self-preview rate cap: enough to check what viewers see, a fraction of the publishing cost.
pub const PREVIEW_MAX_FPS: u32 = 12;

/// A backend runs on the tokio thread until the command channel closes.
pub trait Backend: Send + 'static {
    fn run(self, cmds: mpsc::UnboundedReceiver<UiCommand>, ui: UiSink) -> impl Future<Output = ()> + Send;
}

/// Starts `backend` on its own thread with a single-threaded tokio runtime. Ctrl+C, SIGTERM
/// and SIGHUP send [`UiCommand::Quit`] through `quit`. When the backend has finished, the UI event
/// loop is stopped and the returned receiver gets a message. Also returns the runtime's handle.
pub fn spawn<B: Backend>(
    backend: B,
    cmds: mpsc::UnboundedReceiver<UiCommand>,
    quit: mpsc::UnboundedSender<UiCommand>,
    ui: UiSink,
) -> anyhow::Result<(std::sync::mpsc::Receiver<()>, tokio::runtime::Handle)> {
    // One thread is enough: media decode/encode, capture and playback run on their own threads.
    // Nothing here may block it (blocking work goes to spawn_blocking).
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
    let handle = rt.handle().clone();
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    std::thread::Builder::new().name("backend".into()).spawn(move || {
        rt.block_on(async move {
            tokio::spawn(async move {
                quit_signal().await;
                let _ = quit.send(UiCommand::Quit);
            });
            backend.run(cmds, ui).await;
        });
        // Quit by signal: close the window too (no-op when the window was closed already).
        let _ = slint::invoke_from_event_loop(|| {
            let _ = slint::quit_event_loop();
        });
        let _ = done_tx.send(());
    })?;
    Ok((done_rx, handle))
}

async fn quit_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let (Ok(mut int), Ok(mut term), Ok(mut hup)) =
            (signal(SignalKind::interrupt()), signal(SignalKind::terminate()), signal(SignalKind::hangup()))
        else {
            return std::future::pending().await;
        };
        tokio::select! {
            _ = int.recv() => {}
            _ = term.recv() => {}
            _ = hup.recv() => {}
        }
    }
    #[cfg(not(unix))]
    if tokio::signal::ctrl_c().await.is_err() {
        std::future::pending::<()>().await;
    }
}

#[derive(Clone)]
pub struct UiSink {
    app: slint::Weak<AppWindow>,
}

impl UiSink {
    pub fn new(app: slint::Weak<AppWindow>) -> Self {
        Self { app }
    }

    pub fn send(&self, ev: BackendEvent) {
        let _ = self.app.upgrade_in_event_loop(move |app| ui::apply(&app, ev));
    }

    /// One sink per watched stream (`id` = the streamer's user id).
    pub fn frame_sink(&self, id: String) -> FrameSink {
        self.sink(Arc::new(move |app: &AppWindow, buf| ui::show_frame(app, &id, buf)))
    }

    /// Sink for the self-preview of our own share.
    pub fn preview_sink(&self) -> FrameSink {
        self.sink(Arc::new(ui::show_preview))
    }

    fn sink(&self, show: ShowFn) -> FrameSink {
        FrameSink { app: self.app.clone(), show, slot: Arc::default(), bufs: [None, None], next: 0 }
    }
}

type Frame = SharedPixelBuffer<Rgba8Pixel>;
type ShowFn = Arc<dyn Fn(&AppWindow, Frame) + Send + Sync>;

/// Pushes RGBA frames to the video view. Latest frame wins (queue depth 1); two buffers are
/// reused so steady-state playback neither allocates nor copies beyond the caller's own write.
pub struct FrameSink {
    app: slint::Weak<AppWindow>,
    show: ShowFn,
    slot: Arc<Mutex<Option<Frame>>>,
    bufs: [Option<Frame>; 2],
    next: usize,
}

impl FrameSink {
    /// `fill` writes `width * height` tightly packed RGBA pixels (stride = width * 4).
    pub fn push(&mut self, width: u32, height: u32, fill: impl FnOnce(&mut [u8])) {
        // A frame the UI has not picked up yet (the newest one in `bufs`) is overwritten in
        // place: writing the other buffer would copy it while the UI still shows it, so a UI
        // that falls behind would hold a third full-size frame.
        let pending = self.slot.lock().unwrap().take();
        if pending.is_some() {
            self.next ^= 1;
        }
        drop(pending);
        let mut buf = match self.bufs[self.next].take() {
            Some(b) if b.width() == width && b.height() == height => b,
            _ => Frame::new(width, height),
        };
        // Copy-on-write only if the UI still holds this buffer (rare: it shows the other one).
        fill(buf.make_mut_bytes());
        self.bufs[self.next] = Some(buf.clone());
        self.next ^= 1;

        let was_empty = self.slot.lock().unwrap().replace(buf).is_none();
        if was_empty {
            let (slot, show) = (self.slot.clone(), self.show.clone());
            let _ = self.app.upgrade_in_event_loop(move |app| {
                if let Some(buf) = slot.lock().unwrap().take() {
                    show(&app, buf);
                }
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use media::Encoder;

    #[test]
    fn defaults_and_encoder_status() {
        assert_eq!(Quality::default(), Quality::P720_30);
        assert_eq!(Bitrate::default(), Bitrate::from_index(1));
        assert_eq!(Quality::P720_30.max_bitrate(Bitrate::Normal), 3_000_000);
        assert_eq!(encoder_from_index(encoder_index(Encoder::Auto)), Encoder::Auto);
        assert_eq!(encoder_status(Encoder::Vp8, Encoder::Vp8), "VP8");
        assert_eq!(encoder_status(Encoder::Auto, Encoder::Vp8), "Auto → VP8");
        let gpu = if cfg!(windows) {
            "GPU H.264 → VP8"
        } else if cfg!(target_os = "macos") {
            "VideoToolbox H.264 → VP8"
        } else {
            "NVIDIA H.264 → VP8"
        };
        assert_eq!(encoder_status(Encoder::Gpu, Encoder::Vp8), gpu);
    }
}
