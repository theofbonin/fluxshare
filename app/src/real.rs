//! Real backend: fluxer-api (login, gateway), media (LiveKit call, share, watch) and capture
//! (portal screencast, per-app audio). Long operations run in tasks that report back through
//! [`Internal`] so the command loop never blocks on the user or the network for long.

use std::collections::HashMap;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use fluxer_api::{BrowserLogin, Event as GwEvent, GatewayHandle, Instance, LoginOutcome, Snapshot};
use media::{Call, CallEvent, Encoder, NotificationSound};
#[cfg(any(target_os = "linux", windows, target_os = "macos"))]
use media::{PixelFormat, ShareHandle, ShareOptions, VideoFrame};
use tokio::sync::{mpsc, watch};
#[cfg(any(target_os = "linux", windows, target_os = "macos"))]
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

use crate::backend::{Backend, BackendEvent as Ev, ChannelInfo, GuildInfo, MemberInfo, UiCommand, UiSink};
#[cfg(any(target_os = "linux", windows, target_os = "macos"))]
use crate::backend::{encoder_status, Bitrate, Quality, PREVIEW_MAX_FPS};
#[cfg(any(target_os = "linux", windows, target_os = "macos"))]
use crate::backend::{AudioAppInfo, AudioChoice};
use crate::i18n::tr;

const INSTANCE: &str = "https://fluxer.com";
const JOIN_TIMEOUT: Duration = Duration::from_secs(30);
/// Leaving the call on exit may take at most this long.
const QUIT_TIMEOUT: Duration = Duration::from_secs(2);

pub struct RealBackend;

/// Results of spawned tasks, tagged with the generation they belong to (stale ones are dropped).
enum Internal {
    Token(String),
    Mfa(String),
    LoginFailed(String),
    CallConnected(u64, anyhow::Result<(Call, mpsc::Receiver<CallEvent>)>),
    JoinTimeout(u64),
    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    Picked(u64, capture::SourceKind, anyhow::Result<capture::Capture>),
    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    CaptureEnded(u64),
    #[cfg(any(windows, target_os = "macos"))]
    SourcesListed(u64, capture::SourceKind, anyhow::Result<Vec<capture::Source>>),
    #[cfg(any(windows, target_os = "macos"))]
    SourcePreview(u64, String, Option<slint::SharedPixelBuffer<slint::Rgba8Pixel>>),
    WatchEnded(u64),
    /// A server was created or joined (its id).
    GuildAdded(anyhow::Result<String>),
    /// Write the stream volumes changed since the last save.
    SaveVolumes,
}

struct Voice {
    guild_id: String,
    channel_id: String,
    channel_name: String,
    epoch: u64,
    /// Our connection id (from the voice grant).
    conn: Option<String>,
    call: Option<Call>,
    connected_once: bool,
    peers: HashMap<String, bool>,
    /// Last E2EE state applied to a call joined with a key; `None` = joined without a key.
    e2ee: Option<bool>,
}

impl Voice {
    fn peer_streams(&self, snap: &Snapshot) -> HashMap<String, bool> {
        snap.guilds.iter().find(|g| g.id == self.guild_id)
            .and_then(|g| g.voice_channels.iter().find(|c| c.id == self.channel_id))
            .into_iter().flat_map(|c| &c.members)
            .filter(|m| Some(m.connection_id.as_str()) != self.conn.as_deref())
            .map(|m| (m.identity(), m.self_stream))
            .collect()
    }
}

/// Audio sent with a window share.
#[cfg(any(target_os = "linux", windows, target_os = "macos"))]
enum AudioSrc {
    None,
    /// Every app except FluxShare.
    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    AllApps,
    /// Every app except FluxShare and these processes (chat apps, for full-screen shares).
    #[cfg(target_os = "linux")]
    AllAppsExcept(Vec<u32>),
    /// All processes named `name`; `others` = pids of the other listed apps.
    #[cfg(any(target_os = "linux", windows))]
    App {
        name: String,
        pids: Vec<u32>,
        #[cfg_attr(windows, allow(dead_code))] // Windows captures by process tree instead
        others: Vec<u32>,
    },
    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    SelectedApps { name: String, pids: Vec<u32> },
    /// Exactly these processes (the shared window's app before it plays anything).
    #[cfg(target_os = "linux")]
    Pids { name: String, pids: Vec<u32> },
}

#[cfg(any(target_os = "linux", windows, target_os = "macos"))]
impl AudioSrc {
    fn selected_apps(apps: &[capture::AudioApp], rows: &[u32]) -> Self {
        let mut names: Vec<&str> = apps.iter().filter(|a| rows.contains(&a.pid))
            .map(|a| a.name.as_str()).collect();
        names.sort_unstable();
        names.dedup();
        if names.is_empty() {
            return Self::None;
        }
        let pids = apps.iter().filter(|a| {
            if cfg!(target_os = "macos") { rows.contains(&a.pid) } else { names.contains(&a.name.as_str()) }
        }).map(|a| a.pid).collect();
        Self::SelectedApps { name: names.join(", "), pids }
    }

    #[cfg(any(target_os = "linux", windows))]
    fn app(apps: &[capture::AudioApp], name: &str) -> Self {
        let (mine, others): (Vec<_>, Vec<_>) = apps.iter().partition(|a| a.name == name);
        Self::App {
            name: name.to_owned(),
            pids: mine.iter().map(|a| a.pid).collect(),
            others: others.iter().map(|a| a.pid).collect(),
        }
    }
}

#[cfg(any(target_os = "linux", windows, target_os = "macos"))]
struct Share {
    epoch: u64,
    /// Dropping it stops the capture task (which owns the capture and app-audio streams).
    _stop: oneshot::Sender<()>,
    handle: ShareHandle,
    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    preview: Option<Preview>,
    /// Self-preview on: capture must not idle even without viewers.
    preview_on: watch::Sender<bool>,
}

/// Self-preview of our share; dropping it stops the preview (no work left in media).
#[cfg(any(target_os = "linux", windows, target_os = "macos"))]
struct Preview {
    task: JoinHandle<()>,
    size: watch::Sender<(u32, u32)>,
}

#[cfg(any(target_os = "linux", windows, target_os = "macos"))]
impl Drop for Preview {
    fn drop(&mut self) {
        self.task.abort(); // drops the PreviewHandle
    }
}

struct Watching {
    epoch: u64,
    task: JoinHandle<()>,
    identity: String,
    /// Account id of the streamer (stream volumes are remembered per account).
    user_id: String,
    stream_key: String,
    size: watch::Sender<(u32, u32)>,
    /// This stream's own volume.
    stream_volume: f32,
    /// Playback volume.
    volume: watch::Sender<f32>,
    /// false = the view is hidden: pause the video (audio keeps playing).
    visible: watch::Sender<bool>,
}

struct State {
    ui: UiSink,
    tx: mpsc::UnboundedSender<Internal>,
    epoch: u64,
    instance: Option<Instance>,
    gw: Option<GatewayHandle>,
    gw_rx: Option<mpsc::Receiver<GwEvent>>,
    call_rx: Option<mpsc::Receiver<CallEvent>>,
    selected: String,
    voice: Option<Voice>,
    login_task: Option<JoinHandle<()>>,
    browser_login: Option<BrowserLogin>,
    mfa_ticket: Option<String>,
    /// Signed-in token, for REST calls.
    token: Option<String>,
    /// Server just created/joined: select it once the gateway has it.
    open_guild: Option<String>,
    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    quality: Quality,
    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    bitrate: Bitrate,
    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    encoder: Encoder,
    /// Picking a source in the portal (generation of the pick).
    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    picking: Option<u64>,
    /// Window picked, waiting for the audio-app answer.
    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    pending_window: Option<capture::Capture>,
    /// Apps offered in the audio picker (one row per name, these are all their processes).
    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    audio_apps: Vec<capture::AudioApp>,
    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    manual_window_audio: bool,
    /// Sources offered in our picker (kind, list), kept until the pick finishes.
    #[cfg(any(windows, target_os = "macos"))]
    sources: Option<(capture::SourceKind, Vec<capture::Source>)>,
    #[cfg(any(windows, target_os = "macos"))]
    source_previews: Option<JoinHandle<()>>,
    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    share: Option<Share>,
    /// Watched streams, in the order they were added.
    watching: Vec<Watching>,
    /// Last tile size reported: the first target size of a new stream.
    view_size: (u32, u32),
    /// The watch view is visible (applies to every stream).
    watch_visible: bool,
    /// Stream volumes changed but not saved yet (user id -> volume); a save is scheduled.
    unsaved_volumes: HashMap<String, f32>,
    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    preview: bool,
    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    preview_size: (u32, u32),
}

async fn recv_opt<T>(rx: &mut Option<mpsc::Receiver<T>>) -> Option<T> {
    match rx {
        Some(r) => r.recv().await,
        None => std::future::pending().await,
    }
}

impl Backend for RealBackend {
    async fn run(self, mut cmds: mpsc::UnboundedReceiver<UiCommand>, ui: UiSink) {
        let (tx, mut int_rx) = mpsc::unbounded_channel();
        let mut st = State {
            ui,
            tx,
            epoch: 0,
            instance: None,
            gw: None,
            gw_rx: None,
            call_rx: None,
            selected: String::new(),
            voice: None,
            login_task: None,
            browser_login: None,
            mfa_ticket: None,
            token: None,
            open_guild: None,
            #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
            quality: Quality::from_index(quality_setting()),
            #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
            bitrate: Bitrate::from_index(bitrate_setting()),
            #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
            encoder: encoder_setting(),
            #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
            picking: None,
            #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
            pending_window: None,
            #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
            audio_apps: Vec::new(),
            #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
            manual_window_audio: manual_window_audio(),
            #[cfg(any(windows, target_os = "macos"))]
            sources: None,
            #[cfg(any(windows, target_os = "macos"))]
            source_previews: None,
            #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
            share: None,
            watching: Vec::new(),
            view_size: (0, 0),
            watch_visible: true,
            unsaved_volumes: HashMap::new(),
            #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
            preview: preview_enabled(),
            #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
            preview_size: (320, 180),
        };
        st.startup().await;
        loop {
            tokio::select! {
                cmd = cmds.recv() => match cmd {
                    Some(UiCommand::Quit) | None => break,
                    Some(c) => st.handle(c).await,
                },
                ev = recv_opt(&mut st.gw_rx) => match ev {
                    Some(e) => st.on_gateway(e).await,
                    None => st.gw_rx = None,
                },
                ev = recv_opt(&mut st.call_rx) => match ev {
                    Some(e) => st.on_call(e).await,
                    None => st.call_rx = None,
                },
                Some(i) = int_rx.recv() => st.on_internal(i).await,
            }
        }
        if tokio::time::timeout(QUIT_TIMEOUT, st.quit()).await.is_err() {
            tracing::warn!("leaving the call on exit timed out");
        }
    }
}

/// Lists to resend after a batch of gateway events.
#[derive(Default)]
struct Refresh {
    guilds: bool,
    channels: bool,
    /// Our voice channel changed: re-check E2EE and the watched stream.
    ours: bool,
}

impl State {
    fn next_epoch(&mut self) -> u64 {
        self.epoch += 1;
        self.epoch
    }

    async fn instance(&mut self) -> anyhow::Result<Instance> {
        if let Some(i) = &self.instance {
            return Ok(i.clone());
        }
        let i = fluxer_api::discover(INSTANCE).await?;
        self.instance = Some(i.clone());
        Ok(i)
    }

    async fn startup(&mut self) {
        let inst = match self.instance().await {
            Ok(i) => i,
            Err(e) => {
                self.ui.send(Ev::LoginError(tr!("Can't reach {}: {}", INSTANCE, format!("{e:#}"))));
                return;
            }
        };
        if let Some(token) = fluxer_api::load_token() {
            self.connect_gateway(&inst, &token).await;
        }
    }

    /// Connects with `token`; on success shows the main screen, on a rejected token clears it.
    async fn connect_gateway(&mut self, inst: &Instance, token: &str) {
        match fluxer_api::Gateway::connect(inst, token).await {
            Ok((gw, rx)) => {
                self.token = Some(token.to_owned());
                self.gw = Some(gw);
                self.gw_rx = Some(rx);
                let snap = self.snapshot();
                let name = snap.user.as_ref().map(user_name).unwrap_or_default();
                self.ui.send(Ev::LoggedIn { user_name: name });
                self.selected = snap.guilds.first().map(|g| g.id.clone()).unwrap_or_default();
                self.send_guilds(&snap);
                self.send_channels(&snap);
            }
            Err(e) => {
                let msg = format!("{e:#}");
                if msg.contains("Invalid or revoked token") {
                    let _ = fluxer_api::clear_token();
                    self.ui.send(Ev::LoginError(tr!("Your session expired. Please log in again.").into()));
                } else {
                    self.ui.send(Ev::LoginError(tr!("Could not connect: {}", msg)));
                }
            }
        }
    }

    fn snapshot(&self) -> Snapshot {
        self.gw.as_ref().map(|g| g.state()).unwrap_or_default()
    }

    // ---- UI commands ----

    async fn handle(&mut self, cmd: UiCommand) {
        match cmd {
            UiCommand::BrowserLogin => self.browser_login().await,
            UiCommand::CancelLogin => self.cancel_login(),
            UiCommand::PasswordLogin { email, password } => self.password_login(email, password).await,
            UiCommand::Mfa { code } => self.mfa(code).await,
            UiCommand::SelectGuild(id) => {
                self.selected = id;
                let snap = self.snapshot();
                self.send_channels(&snap);
            }
            UiCommand::Join { guild_id, channel_id } => self.join(guild_id, channel_id).await,
            UiCommand::CreateGuild(name) => {
                let Some((inst, token)) = self.rest().await else { return };
                self.add_guild(async move { fluxer_api::create_guild(&inst, &token, name.trim()).await });
            }
            UiCommand::JoinGuild(link) => {
                let Some(code) = fluxer_api::invite_code(&link) else {
                    return self.ui.send(Ev::GuildAddFailed(tr!("That doesn't look like an invite link.").into()));
                };
                let Some((inst, token)) = self.rest().await else { return };
                self.add_guild(async move { fluxer_api::accept_invite(&inst, &token, &code).await });
            }
            UiCommand::MoveGuild { id, before } => {
                let Some(folders) = self.gw.as_ref().and_then(|g| g.move_guild(&id, before.as_deref())) else { return };
                self.send_guilds(&self.snapshot());
                let Some((inst, token)) = self.rest().await else { return };
                let ui = self.ui.clone();
                tokio::spawn(async move {
                    if let Err(e) = fluxer_api::save_guild_folders(&inst, &token, &folders).await {
                        ui.send(Ev::Error(tr!("Could not save the server order: {}", format!("{e:#}"))));
                    }
                });
            }
            UiCommand::Leave => {
                self.leave_voice().await;
                self.ui.send(Ev::Left);
            }
            #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
            UiCommand::ShareScreen => self.pick(capture::SourceKind::Screen),
            #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
            UiCommand::ShareWindow => self.pick(capture::SourceKind::Window),
            #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
            UiCommand::ShareWindowAudio(choice) => {
                if let Some(cap) = self.pending_window.take() {
                    let src = match choice {
                        AudioChoice::None => AudioSrc::None,
                        AudioChoice::AllApps => AudioSrc::AllApps,
                        AudioChoice::Apps(rows) => AudioSrc::selected_apps(&self.audio_apps, &rows),
                    };
                    self.start_share(cap, src).await;
                }
            }
            #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
            UiCommand::CancelShareWindow => self.pending_window = None,
            #[cfg(any(windows, target_os = "macos"))]
            UiCommand::PickSource(id) => {
                self.stop_source_previews();
                let (Some(epoch), Some((kind, list))) = (self.picking, &self.sources) else { return };
                if list.iter().any(|s| s.id == id) {
                    self.spawn_pick(epoch, *kind, Some(id));
                } else {
                    self.picking = None;
                }
            }
            #[cfg(any(windows, target_os = "macos"))]
            UiCommand::CancelSourcePick => {
                self.stop_source_previews();
                self.picking = None;
                self.sources = None;
            }
            #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
            UiCommand::StopShare => self.stop_share().await,
            #[cfg(not(any(target_os = "linux", windows, target_os = "macos")))]
            UiCommand::ShareScreen | UiCommand::ShareWindow => {
                self.ui.send(Ev::Error(tr!("Screen sharing is unavailable on this platform.").into()));
            }
            #[cfg(not(any(target_os = "linux", windows, target_os = "macos")))]
            UiCommand::ShareWindowAudio(_) | UiCommand::CancelShareWindow | UiCommand::StopShare
            | UiCommand::SetQuality(_) | UiCommand::SetBitrate(_) | UiCommand::SetEncoder(_) | UiCommand::SetPreview(_)
            | UiCommand::PreviewSize { .. } | UiCommand::SetManualWindowAudio(_) => {}
            UiCommand::Watch(identity) => self.watch(identity).await,
            UiCommand::Unwatch(identity) => self.unwatch(&identity),
            UiCommand::SetStreamVolume { id, volume } => {
                let Some(w) = self.watching.iter_mut().find(|w| w.identity == id) else { return };
                w.stream_volume = volume;
                w.volume.send_replace(volume);
                // Debounced: a slider drag sends many values.
                let schedule = self.unsaved_volumes.is_empty();
                self.unsaved_volumes.insert(w.user_id.clone(), volume);
                if schedule {
                    let tx = self.tx.clone();
                    tokio::spawn(async move {
                        tokio::time::sleep(Duration::from_secs(1)).await;
                        let _ = tx.send(Internal::SaveVolumes);
                    });
                }
            }
            UiCommand::TileSize { id, width, height } => {
                self.view_size = (width, height);
                if let Some(w) = self.watching.iter().find(|w| w.identity == id) {
                    w.size.send_if_modified(|s| std::mem::replace(s, (width, height)) != (width, height));
                }
            }
            #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
            UiCommand::SetQuality(q) => self.quality = q,
            #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
            UiCommand::SetBitrate(b) => self.bitrate = b,
            #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
            UiCommand::SetEncoder(e) => {
                self.encoder = e;
                save_setting_value(ENCODER, encoder_key(e));
            }
            UiCommand::SetWatchVisible(on) => {
                self.watch_visible = on;
                for w in &self.watching {
                    w.visible.send_replace(on);
                }
            }
            #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
            UiCommand::SetPreview(on) => {
                self.preview = on;
                save_setting(PREVIEW, on);
                if let Some(share) = &self.share {
                    share.preview_on.send_replace(on);
                }
                let preview = match &self.share {
                    Some(share) if on => Some(self.start_preview(&share.handle)),
                    _ => None,
                };
                if let Some(share) = &mut self.share {
                    share.preview = preview;
                }
            }
            #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
            UiCommand::PreviewSize { width, height } => {
                self.preview_size = (width, height);
                if let Some(p) = self.share.as_ref().and_then(|s| s.preview.as_ref()) {
                    p.size.send_replace((width, height));
                }
            }
            #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
            UiCommand::SetManualWindowAudio(on) => {
                self.manual_window_audio = on;
                save_manual_window_audio(on);
            }
            UiCommand::Quit => {} // handled by the run loop
            UiCommand::Logout => {
                self.cancel_login();
                self.leave_voice().await;
                self.gw = None; // dropping the last handle closes the gateway
                self.gw_rx = None;
                self.selected.clear();
                self.token = None;
                self.open_guild = None;
                let _ = fluxer_api::clear_token();
                self.ui.send(Ev::LoggedOut);
            }
        }
    }

    async fn rest(&mut self) -> Option<(Instance, String)> {
        let token = self.token.clone()?;
        Some((self.instance().await.ok()?, token))
    }

    /// Runs a create/join request; the result comes back as [`Internal::GuildAdded`].
    fn add_guild(&self, req: impl std::future::Future<Output = anyhow::Result<String>> + Send + 'static) {
        let tx = self.tx.clone();
        tokio::spawn(async move {
            let _ = tx.send(Internal::GuildAdded(req.await));
        });
    }

    // ---- login ----

    async fn browser_login(&mut self) {
        self.cancel_login();
        let inst = match self.instance().await {
            Ok(i) => i,
            Err(e) => return self.ui.send(Ev::LoginError(tr!("Can't reach {}: {}", INSTANCE, format!("{e:#}")))),
        };
        let login = match fluxer_api::browser_login_start(&inst).await {
            Ok(l) => l,
            Err(e) => return self.ui.send(Ev::LoginError(format!("{e:#}"))),
        };
        // The UI opens the URL (xdg-open).
        self.ui.send(Ev::BrowserLoginCode { code: login.code.clone(), url: login.url_to_open.clone() });
        self.browser_login = Some(login.clone());
        let tx = self.tx.clone();
        self.login_task = Some(tokio::spawn(async move {
            let msg = loop {
                tokio::time::sleep(Duration::from_secs(2)).await;
                match fluxer_api::browser_login_poll(&inst, &login).await {
                    Ok(None) => {}
                    Ok(Some(token)) => break Internal::Token(token),
                    Err(e) => break Internal::LoginFailed(format!("{e:#}")),
                }
            };
            let _ = tx.send(msg);
        }));
    }

    fn cancel_login(&mut self) {
        if let Some(t) = self.login_task.take() {
            t.abort();
        }
        self.mfa_ticket = None;
        if let (Some(login), Some(inst)) = (self.browser_login.take(), self.instance.clone()) {
            tokio::spawn(async move {
                let _ = fluxer_api::browser_login_cancel(&inst, &login).await;
            });
        }
    }

    async fn password_login(&mut self, email: String, password: String) {
        self.cancel_login();
        let inst = match self.instance().await {
            Ok(i) => i,
            Err(e) => return self.ui.send(Ev::LoginError(tr!("Can't reach {}: {}", INSTANCE, format!("{e:#}")))),
        };
        let tx = self.tx.clone();
        let ui = self.ui.clone();
        self.login_task = Some(tokio::spawn(async move {
            let msg = match fluxer_api::password_login(&inst, &email, &password).await {
                Ok(LoginOutcome::Token(t)) => Internal::Token(t),
                Ok(LoginOutcome::MfaRequired { ticket, .. }) => Internal::Mfa(ticket),
                Ok(LoginOutcome::IpAuthorizationRequired { ticket, email }) => {
                    ui.send(Ev::LoginError(match email {
                        Some(e) => tr!("New location: open the link we emailed to {} to approve this login. Waiting…", e),
                        None => tr!("New location: open the link we emailed to approve this login. Waiting…").into(),
                    }));
                    loop {
                        tokio::time::sleep(Duration::from_secs(3)).await;
                        match fluxer_api::ip_authorization_poll(&inst, &ticket).await {
                            Ok(None) => {}
                            Ok(Some(t)) => break Internal::Token(t),
                            Err(e) => break Internal::LoginFailed(format!("{e:#}")),
                        }
                    }
                }
                Err(e) => Internal::LoginFailed(api_message(&e)),
            };
            let _ = tx.send(msg);
        }));
    }

    async fn mfa(&mut self, code: String) {
        let Some(ticket) = self.mfa_ticket.clone() else {
            return self.ui.send(Ev::LoginError(tr!("Login expired, start again.").into()));
        };
        let inst = match self.instance().await {
            Ok(i) => i,
            Err(e) => return self.ui.send(Ev::LoginError(format!("{e:#}"))),
        };
        let tx = self.tx.clone();
        self.login_task = Some(tokio::spawn(async move {
            let msg = match fluxer_api::mfa_totp(&inst, &ticket, &code).await {
                Ok(t) => Internal::Token(t),
                Err(e) => Internal::LoginFailed(api_message(&e)),
            };
            let _ = tx.send(msg);
        }));
    }

    async fn on_token(&mut self, token: String) {
        self.login_task = None;
        self.browser_login = None;
        self.mfa_ticket = None;
        if let Err(e) = fluxer_api::save_token(&token) {
            tracing::warn!("could not save token: {e:#}");
        }
        match self.instance().await {
            Ok(inst) => self.connect_gateway(&inst, &token).await,
            Err(e) => self.ui.send(Ev::LoginError(format!("{e:#}"))),
        }
    }

    // ---- gateway ----

    /// Handles `first` and every gateway event already queued behind it; list updates are
    /// merged and sent once (a passive voice state batch is many events at once).
    async fn on_gateway(&mut self, first: GwEvent) {
        let mut pending = Refresh::default();
        let mut next = Some(first);
        while let Some(ev) = next {
            if !matches!(ev, GwEvent::Ready | GwEvent::GuildsChanged | GwEvent::VoiceStatesChanged { .. }) {
                // Keep the order: lists first, then the event that may depend on them.
                self.refresh(std::mem::take(&mut pending)).await;
            }
            match ev {
                GwEvent::Ready | GwEvent::GuildsChanged => pending.guilds = true,
                GwEvent::VoiceStatesChanged { guild_id, channel_id } => {
                    pending.channels |= guild_id == self.selected;
                    pending.ours |= self.voice.as_ref().is_some_and(|v| v.guild_id == guild_id && Some(&v.channel_id) == channel_id.as_ref());
                }
                GwEvent::VoiceServer(vs) => self.on_voice_server(vs).await,
                GwEvent::VoiceError(msg) => {
                    if self.voice.is_some() {
                        self.leave_voice().await;
                        self.ui.send(Ev::Left);
                        self.ui.send(Ev::Error(msg));
                    }
                }
                GwEvent::Disconnected(msg) => {
                    self.leave_voice().await;
                    self.gw = None;
                    self.gw_rx = None;
                    if msg.contains("Invalid or revoked token") {
                        let _ = fluxer_api::clear_token();
                    }
                    self.ui.send(Ev::LoggedOut);
                    self.ui.send(Ev::LoginError(tr!("Disconnected: {}", msg)));
                }
            }
            next = self.gw_rx.as_mut().and_then(|rx| rx.try_recv().ok());
        }
        self.refresh(pending).await;
    }

    async fn refresh(&mut self, r: Refresh) {
        let Some(gw) = self.gw.clone() else { return };
        if r.guilds || r.channels {
            gw.with_state(|snap| {
                if r.guilds {
                    let known = |id: &String| snap.guilds.iter().any(|g| &g.id == id && !g.name.is_empty());
                    if let Some(id) = self.open_guild.take_if(|id| known(id)) {
                        self.selected = id;
                    } else if !snap.guilds.iter().any(|g| g.id == self.selected) {
                        self.selected = snap.guilds.first().map(|g| g.id.clone()).unwrap_or_default();
                    }
                    self.send_guilds(snap);
                }
                self.send_channels(snap);
            });
        }
        if r.ours {
            // Only our guild: all that sync_e2ee / check_watched_still_live look at.
            let gid = self.voice.as_ref().map(|v| v.guild_id.as_str());
            let guilds = gw.with_state(|s| s.guilds.iter().filter(|g| Some(g.id.as_str()) == gid).cloned().collect());
            let snap = Snapshot { guilds, ..Default::default() };
            self.sync_peer_stream_sounds(&snap);
            self.sync_e2ee(&snap).await;
            self.check_watched_still_live(&snap);
        }
    }

    async fn join(&mut self, guild_id: String, channel_id: String) {
        let Some(gw) = self.gw.clone() else {
            return self.ui.send(Ev::JoinRejected(tr!("Voice is unavailable.").into()));
        };
        let snap = self.snapshot();
        let Some(ch) = snap.guilds.iter().find(|g| g.id == guild_id).and_then(|g| g.voice_channels.iter().find(|c| c.id == channel_id))
        else {
            return self.ui.send(Ev::JoinRejected(tr!("Unknown channel.").into()));
        };
        let channel_name = ch.name.clone();
        self.leave_voice().await;
        let epoch = self.next_epoch();
        gw.join_voice(&guild_id, &channel_id);
        self.voice = Some(Voice {
            guild_id,
            channel_id,
            channel_name,
            epoch,
            conn: None,
            call: None,
            connected_once: false,
            peers: HashMap::new(),
            e2ee: None,
        });
        let tx = self.tx.clone();
        tokio::spawn(async move {
            tokio::time::sleep(JOIN_TIMEOUT).await;
            let _ = tx.send(Internal::JoinTimeout(epoch));
        });
    }

    async fn on_voice_server(&mut self, vs: fluxer_api::VoiceServer) {
        if self.voice.is_none() {
            return;
        }
        // A new grant (join, move, region change) replaces the current room.
        let had_call = self.voice.as_ref().is_some_and(|v| v.call.is_some());
        if had_call {
            #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
            self.stop_share().await;
            self.stop_watch();
            self.call_rx = None;
            if let Some(call) = self.voice.as_mut().and_then(|v| v.call.take()) {
                tokio::spawn(call.leave());
            }
        }
        let epoch = self.next_epoch();
        let v = self.voice.as_mut().expect("checked above");
        v.epoch = epoch;
        v.conn = Some(vs.connection_id.clone());
        v.e2ee = vs.e2ee_key.is_some().then_some(true);
        let tx = self.tx.clone();
        tokio::spawn(async move {
            let res = tokio::time::timeout(JOIN_TIMEOUT, Call::connect(&vs.endpoint, &vs.token, vs.e2ee_key))
                .await
                .unwrap_or_else(|_| Err(anyhow::anyhow!("timed out connecting to the voice server")));
            let _ = tx.send(Internal::CallConnected(epoch, res));
        });
    }

    /// Follows the channel-wide E2EE status like official clients (voice spec §2).
    async fn sync_e2ee(&mut self, snap: &Snapshot) {
        let Some(v) = &mut self.voice else { return };
        let (Some(call), Some(current)) = (&v.call, v.e2ee) else { return };
        let Some(g) = snap.guilds.iter().find(|g| g.id == v.guild_id) else { return };
        if !g.voice_e2ee {
            return;
        }
        let Some(ch) = g.voice_channels.iter().find(|c| c.id == v.channel_id) else { return };
        let total = ch.members.len();
        let capable = ch.members.iter().filter(|m| m.e2ee_capable).count();
        if total == 0 || capable == 0 {
            return; // 'none': leave as is
        }
        let want = capable == total;
        if want != current {
            call.set_e2ee(want).await;
            v.e2ee = Some(want);
        }
    }

    /// Spec: when the publisher's `self_stream` goes false, stop watching.
    fn check_watched_still_live(&mut self, snap: &Snapshot) {
        let ended: Vec<String> = self
            .watching
            .iter()
            .filter(|w| !self.find_member(snap, &w.identity).is_some_and(|m| m.self_stream))
            .map(|w| w.identity.clone())
            .collect();
        for identity in ended {
            self.unwatch(&identity);
        }
    }

    fn find_member<'a>(&self, snap: &'a Snapshot, identity: &str) -> Option<&'a fluxer_api::VoiceMember> {
        let v = self.voice.as_ref()?;
        snap.guilds
            .iter()
            .find(|g| g.id == v.guild_id)?
            .voice_channels
            .iter()
            .find(|c| c.id == v.channel_id)?
            .members
            .iter()
            .find(|m| m.identity() == identity)
    }

    fn sync_peer_stream_sounds(&mut self, snap: &Snapshot) {
        let Some(v) = self.voice.as_mut().filter(|v| v.call.is_some()) else { return };
        let peers = v.peer_streams(snap);

        if peers.iter().any(|(id, live)| *live && v.peers.get(id) != Some(&true)) {
            NotificationSound::StreamStarted.play();
        }
        if v.peers.iter().any(|(id, live)| *live && peers.get(id) != Some(&true)) {
            NotificationSound::StreamStopped.play();
        }
        v.peers = peers;
    }

    /// Stops share and watch, leaves the LiveKit room and the voice channel.
    async fn leave_voice(&mut self) {
        #[cfg(any(windows, target_os = "macos"))]
        self.stop_source_previews();
        #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
        {
            self.stop_share().await;
            self.picking = None;
            self.pending_window = None;
        }
        self.stop_watch();
        self.call_rx = None;
        let Some(v) = self.voice.take() else { return };
        if let Some(call) = v.call {
            call.leave().await;
        }
        if let Some(gw) = &self.gw {
            gw.leave_voice();
        }
        if v.connected_once {
            NotificationSound::Left.play();
        }
    }

    /// On exit: stop sharing, leave voice on the gateway (flushed), leave the LiveKit room and
    /// close the gateway gracefully. The caller bounds it with [`QUIT_TIMEOUT`].
    async fn quit(&mut self) {
        self.cancel_login();
        #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
        {
            self.share = None; // stops capture + audio; leaving the room unpublishes
            self.pending_window = None;
        }
        for w in self.watching.drain(..) {
            w.task.abort();
        }
        self.save_volumes();
        self.call_rx = None;
        let call = self.voice.take().and_then(|v| v.call);
        let gw = self.gw.take();
        // Leave before shutdown: commands are written in order, then the socket is closed.
        if let Some(gw) = &gw {
            gw.leave_voice();
        }
        tokio::join!(
            async {
                if let Some(gw) = gw {
                    gw.shutdown().await;
                }
            },
            async {
                if let Some(call) = call {
                    call.leave().await;
                }
            },
        );
    }

    // ---- call ----

    async fn on_call(&mut self, ev: CallEvent) {
        match ev {
            CallEvent::ParticipantJoined => NotificationSound::Joined.play(),
            CallEvent::ParticipantLeft => NotificationSound::Left.play(),
            CallEvent::StreamStarted { .. } => {}
            CallEvent::StreamEnded { identity } => self.unwatch(&identity),
            CallEvent::Disconnected(msg) => {
                // Its own sound instead of the "left" one.
                if let Some(v) = self.voice.as_mut().filter(|v| v.connected_once) {
                    v.connected_once = false;
                    NotificationSound::Disconnected.play();
                }
                self.leave_voice().await;
                self.ui.send(Ev::Left);
                self.ui.send(Ev::Error(tr!("Voice disconnected: {}", msg)));
            }
        }
    }

    async fn on_internal(&mut self, i: Internal) {
        match i {
            Internal::Token(t) => self.on_token(t).await,
            Internal::GuildAdded(Ok(id)) => {
                self.ui.send(Ev::GuildAdded);
                self.open_guild = Some(id);
                // Already known (e.g. joined a server we were in): select it now.
                self.refresh(Refresh { guilds: true, ..Default::default() }).await;
            }
            Internal::GuildAdded(Err(e)) => self.ui.send(Ev::GuildAddFailed(format!("{e:#}"))),
            Internal::Mfa(ticket) => {
                self.login_task = None;
                self.mfa_ticket = Some(ticket);
                self.ui.send(Ev::MfaRequired);
            }
            Internal::LoginFailed(msg) => {
                self.login_task = None;
                self.browser_login = None;
                self.ui.send(Ev::LoginError(msg));
            }
            Internal::CallConnected(epoch, res) => {
                let current = self.voice.as_ref().is_some_and(|v| v.epoch == epoch && v.call.is_none());
                match res {
                    Ok((call, rx)) if current => {
                        let snap = self.snapshot();
                        let v = self.voice.as_mut().expect("checked");
                        v.call = Some(call);
                        v.peers = v.peer_streams(&snap);
                        if !v.connected_once {
                            NotificationSound::Joined.play();
                            v.connected_once = true;
                        }
                        let (channel_id, channel_name) = (v.channel_id.clone(), v.channel_name.clone());
                        self.call_rx = Some(rx);
                        self.ui.send(Ev::Joined { channel_id, channel_name });
                        self.sync_e2ee(&snap).await;
                        self.send_channels(&snap);
                    }
                    Ok((call, _)) => {
                        tokio::spawn(call.leave());
                    }
                    Err(e) if current => {
                        self.leave_voice().await;
                        self.ui.send(Ev::Left);
                        self.ui.send(Ev::Error(tr!("Could not join voice: {}", format!("{e:#}"))));
                    }
                    Err(_) => {}
                }
            }
            Internal::JoinTimeout(epoch) => {
                if self.voice.as_ref().is_some_and(|v| v.epoch == epoch && v.call.is_none()) {
                    self.leave_voice().await;
                    self.ui.send(Ev::Left);
                    self.ui.send(Ev::Error(tr!("Joining the voice channel timed out.").into()));
                }
            }
            #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
            Internal::Picked(epoch, kind, res) => {
                if self.picking != Some(epoch) {
                    return; // left or logged out meanwhile; dropping the capture closes it
                }
                self.picking = None;
                let cap = match res {
                    Ok(c) => c,
                    Err(e) => {
                        let msg = format!("{e:#}");
                        if !msg.to_lowercase().contains("cancel") {
                            self.ui.send(Ev::Error(tr!("Screen share failed: {}", msg)));
                        }
                        return;
                    }
                };
                #[cfg(target_os = "macos")]
                {
                    if self.manual_window_audio && capture::audio_available() {
                        self.offer_audio_picker(cap, kind).await;
                    } else {
                        self.start_share(cap, AudioSrc::None).await;
                    }
                }
                #[cfg(any(target_os = "linux", windows))]
                match kind {
                    // Whole screen, Linux: everything you hear except chat apps (others' voices) and us.
                    #[cfg(target_os = "linux")]
                    capture::SourceKind::Screen if !self.manual_window_audio => {
                        let apps = audio_apps(capture::list_audio_apps).await;
                        let voice: Vec<u32> = apps.iter().filter(|a| is_voice_app(a)).map(|a| a.pid).collect();
                        tracing::info!("screen audio: all apps except {voice:?}");
                        self.start_share(cap, AudioSrc::AllAppsExcept(voice)).await;
                    }
                    // Whole screen, Windows (loopback can only leave out FluxShare itself, not chat
                    // apps): the one app playing besides chat apps, else ask.
                    #[cfg(windows)]
                    capture::SourceKind::Screen if !self.manual_window_audio => {
                        let apps = audio_apps(capture::playing_audio_apps).await;
                        let mut names: Vec<&str> = apps.iter().filter(|a| !is_voice_app(a)).map(|a| a.name.as_str()).collect();
                        names.sort_unstable();
                        names.dedup();
                        match names[..] {
                            [one] => {
                                let src = AudioSrc::app(&apps, one);
                                self.start_share(cap, src).await;
                            }
                            _ => self.offer_audio_picker(cap, kind).await,
                        }
                    }
                    capture::SourceKind::Window if !self.manual_window_audio => {
                        // Windows knows the window's process: capture its process tree.
                        #[cfg(windows)]
                        let src = match cap.pid() {
                            Some(pid) => {
                                let name = self
                                    .sources
                                    .take()
                                    .and_then(|(_, l)| l.into_iter().find(|s| s.pid == pid))
                                    .map_or_else(|| "window".to_owned(), |s| s.app_name);
                                AudioSrc::App { name, pids: vec![pid], others: vec![] }
                            }
                            None => AudioSrc::AllApps,
                        };
                        // The shared window's app if GNOME tells us and it has audio streams.
                        // Else one app playing: just that app. Otherwise: everything except us.
                        #[cfg(target_os = "linux")]
                        let src = {
                            let apps = audio_apps(capture::list_audio_apps).await;
                            match shared_window_pids(&cap, &apps).await {
                                Some((_, mine)) if !mine.is_empty() => {
                                    let a = apps.iter().find(|a| a.pid == mine[0]);
                                    let name = a.map_or_else(String::new, |a| a.launcher.clone().unwrap_or_else(|| a.name.clone()));
                                    let others = apps.iter().map(|a| a.pid).filter(|p| !mine.contains(p)).collect();
                                    AudioSrc::App { name, pids: mine, others }
                                }
                                // Its app isn't playing yet: follow all its processes.
                                Some((win, _)) if !capture::window_process_pids(&win).is_empty() => {
                                    let pids = capture::window_process_pids(&win);
                                    tracing::info!("shared window's app has no audio yet, following pids {pids:?}");
                                    AudioSrc::Pids { name: win.title, pids }
                                }
                                _ => {
                                    let apps = audio_apps(capture::playing_audio_apps).await;
                                    let mut names: Vec<&str> = apps.iter().map(|a| a.name.as_str()).collect();
                                    names.sort_unstable();
                                    names.dedup();
                                    match names[..] {
                                        [one] => AudioSrc::app(&apps, one),
                                        _ => AudioSrc::AllApps,
                                    }
                                }
                            }
                        };
                        self.start_share(cap, src).await;
                    }
                    // Manual audio choice (window or screen).
                    capture::SourceKind::Window | capture::SourceKind::Screen => self.offer_audio_picker(cap, kind).await,
                }
            }
            #[cfg(any(windows, target_os = "macos"))]
            Internal::SourcesListed(epoch, kind, result) => {
                if self.picking == Some(epoch) {
                    self.offer_sources(epoch, kind, result);
                }
            }
            #[cfg(any(windows, target_os = "macos"))]
            Internal::SourcePreview(epoch, id, frame) => {
                if self.picking == Some(epoch) {
                    self.ui.send(Ev::SourcePreview { id, frame });
                }
            }
            #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
            Internal::CaptureEnded(epoch) => {
                if self.share.as_ref().is_some_and(|s| s.epoch == epoch) {
                    self.stop_share().await;
                }
            }
            Internal::WatchEnded(epoch) => {
                if let Some(identity) = self.watching.iter().find(|w| w.epoch == epoch).map(|w| w.identity.clone()) {
                    self.unwatch(&identity);
                }
            }
            Internal::SaveVolumes => self.save_volumes(),
        }
    }

    // ---- share ----

    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    fn pick(&mut self, kind: capture::SourceKind) {
        if self.voice.as_ref().and_then(|v| v.call.as_ref()).is_none() {
            return self.ui.send(Ev::Error(tr!("Join a voice channel first.").into()));
        }
        if self.share.is_some() || self.picking.is_some() {
            return;
        }
        self.pending_window = None;
        let epoch = self.next_epoch();
        self.picking = Some(epoch);
        #[cfg(any(windows, target_os = "macos"))]
        {
            let tx = self.tx.clone();
            tokio::task::spawn_blocking(move || {
                let result = capture::list_sources(kind);
                let _ = tx.send(Internal::SourcesListed(epoch, kind, result));
            });
        }
        #[cfg(target_os = "linux")]
        self.spawn_pick(epoch, kind, None);
    }

    #[cfg(any(windows, target_os = "macos"))]
    fn offer_sources(&mut self, epoch: u64, kind: capture::SourceKind, result: anyhow::Result<Vec<capture::Source>>) {
        let list = match result {
            Ok(l) if !l.is_empty() => l,
            Ok(_) => {
                self.picking = None;
                return self.ui.send(Ev::Error(tr!("Nothing to share was found.").into()));
            }
            Err(e) => {
                self.picking = None;
                return self.ui.send(Ev::Error(tr!("Listing sources failed: {}", format!("{e:#}"))));
            }
        };
        let title = match kind {
            capture::SourceKind::Screen => tr!("Share which screen?"),
            capture::SourceKind::Window => tr!("Share which window?"),
        };
        let sources = list
            .iter()
            .map(|s| {
                // Monitors are titled "Screen 1, main (2560×1440)" by the capture crate.
                let title = if s.app_name.is_empty() {
                    s.title.replacen("Screen", tr!("Screen"), 1).replacen(", main", tr!(", main"), 1)
                } else {
                    format!("{} — {}", s.app_name, s.title)
                };
                crate::backend::SourceInfo { id: s.id.clone(), title }
            })
            .collect();
        let screens = kind == capture::SourceKind::Screen;
        self.ui.send(Ev::Sources { title: title.into(), screens, sources });
        if screens {
            let ids: Vec<_> = list.iter().map(|source| source.id.clone()).collect();
            let tx = self.tx.clone();
            self.source_previews = Some(tokio::spawn(async move {
                for id in ids {
                    let frame = source_preview(&id).await;
                    let _ = tx.send(Internal::SourcePreview(epoch, id, frame));
                }
            }));
        }
        self.sources = Some((kind, list));
    }

    #[cfg(any(windows, target_os = "macos"))]
    fn stop_source_previews(&mut self) {
        if let Some(task) = self.source_previews.take() {
            task.abort();
        }
    }

    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    fn spawn_pick(&self, epoch: u64, kind: capture::SourceKind, token: Option<String>) {
        let tx = self.tx.clone();
        tokio::spawn(async move {
            let res = capture::pick(kind, token).await;
            let _ = tx.send(Internal::Picked(epoch, kind, res));
        });
    }

    /// Shows the audio picker for a share that is ready to start (`cap` waits meanwhile).
    #[cfg_attr(not(target_os = "linux"), allow(unused_variables))]
    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    async fn offer_audio_picker(&mut self, cap: capture::Capture, kind: capture::SourceKind) {
        #[cfg_attr(not(target_os = "linux"), allow(unused_mut))]
        let mut apps = audio_apps(capture::list_audio_apps).await;
        // Rows say what each app plays; the shared window's app comes first,
        // titled with the window title.
        #[cfg(target_os = "linux")]
        {
            capture::add_media_titles(&mut apps).await;
            if kind == capture::SourceKind::Window
                && let Some((win, mine)) = shared_window_pids(&cap, &apps).await
            {
                for a in apps.iter_mut().filter(|a| mine.contains(&a.pid) && !win.title.is_empty()) {
                    a.title = Some(win.title.clone());
                }
                apps.sort_by_key(|a| !mine.contains(&a.pid));
            }
        }
        self.pending_window = Some(cap);
        self.audio_apps = apps;
        #[cfg(any(target_os = "linux", windows))]
        let rows = {
            let mut rows = Vec::new();
            let mut seen = std::collections::HashSet::new();
            for a in &self.audio_apps {
                if seen.insert(a.name.as_str()) {
                    rows.push(AudioAppInfo { pid: a.pid, name: audio_row_label(&self.audio_apps, &a.name) });
                }
            }
            rows
        };
        #[cfg(target_os = "macos")]
        let rows = self.audio_apps.iter().map(|app| {
            let name = if self.audio_apps.iter().filter(|other| other.name == app.name).count() > 1 {
                format!("{} ({})", app.name, app.pid)
            } else {
                app.name.clone()
            };
            AudioAppInfo { pid: app.pid, name }
        }).collect();
        self.ui.send(Ev::AudioApps(rows));
    }

    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    async fn start_share(&mut self, cap: capture::Capture, audio_src: AudioSrc) {
        let Some(call) = self.voice.as_ref().and_then(|v| v.call.as_ref()) else { return };
        let (width, height, fps) = self.quality.params();
        let max_bitrate = self.quality.max_bitrate(self.bitrate);
        let with_audio = !matches!(audio_src, AudioSrc::None);
        let opts = ShareOptions { width, height, fps, max_bitrate, with_audio, encoder: self.encoder };
        let handle = match call.start_share(opts).await {
            Ok(h) => h,
            Err(e) => return self.ui.send(Ev::Error(tr!("Could not publish the stream: {}", format!("{e:#}")))),
        };
        // Downscale on the GPU before the frame is read back.
        cap.set_max_size(width, height);
        // Windows: boost priority before the capture threads start.
        #[cfg(windows)]
        capture::set_streaming_priority(true);
        let video = handle.clone();
        let start = move || {
            cap.start(fps, move |f| {
                let format = if f.bgra { PixelFormat::Bgra } else { PixelFormat::Bgrx };
                video.push_video(&VideoFrame { width: f.width, height: f.height, stride: f.stride, data: f.data, format });
            })?;
            Ok::<_, anyhow::Error>(cap)
        };
        // ScreenCaptureKit waits synchronously for startCapture, and the backend runtime
        // has only one async thread.
        #[cfg(target_os = "macos")]
        let started = tokio::task::spawn_blocking(start).await
            .map_err(anyhow::Error::from).and_then(|result| result);
        #[cfg(not(target_os = "macos"))]
        let started = start();
        let cap = match started {
            Ok(cap) => cap,
            Err(e) => {
                #[cfg(windows)]
                capture::set_streaming_priority(false);
                call.stop_share().await;
                return self.ui.send(Ev::Error(tr!("Capture failed: {}", format!("{e:#}"))));
            }
        };
        #[cfg(any(target_os = "linux", windows))]
        let audio_result = start_audio(&audio_src, handle.clone());
        #[cfg(target_os = "macos")]
        let audio_result = match &audio_src {
            AudioSrc::None => None,
            AudioSrc::AllApps | AudioSrc::SelectedApps { .. } => {
                let pids = match &audio_src {
                    AudioSrc::SelectedApps { pids, .. } => Some(pids.clone()),
                    _ => None,
                };
                let share = handle.clone();
                Some(tokio::task::spawn_blocking(move || {
                    capture::capture_apps_audio(pids.as_deref(), move |pcm| share.push_audio(pcm))
                }).await.map_err(anyhow::Error::from).and_then(|result| result))
            }
        };
        let audio = match audio_result {
            Some(Ok(a)) => Some(a),
            Some(Err(e)) => {
                self.ui.send(Ev::Error(tr!("App audio capture failed: {}", format!("{e:#}"))));
                None
            }
            None => None,
        };
        let has_audio = audio.is_some();
        if let Some(gw) = &self.gw {
            gw.set_streaming(true);
        }

        let status = format!("{width}×{height} · {fps} fps");
        let mut status = status;
        match (has_audio, &audio_src) {
            #[cfg(any(target_os = "linux", windows))]
            (true, AudioSrc::App { name, .. }) => status += &format!(" · {}", tr!("Audio: {}", name)),
            (true, AudioSrc::SelectedApps { name, .. }) => status += &format!(" · {}", tr!("Audio: {}", name)),
            #[cfg(target_os = "linux")]
            (true, AudioSrc::Pids { name, .. }) => status += &format!(" · {}", tr!("Audio: {}", name)),
            (true, _) => status += &format!(" · {}", tr!("Audio: all apps")),
            (false, _) => {}
        }
        let wanted = self.encoder;
        let status_line = move |e: Encoder| format!("{status} · {}", encoder_status(wanted, e));

        let epoch = self.next_epoch();
        let (stop, mut stop_rx) = oneshot::channel::<()>();
        let tx = self.tx.clone();
        let (preview_on, mut preview_rx) = watch::channel(self.preview);
        let mut viewers = handle.viewers();
        let share = handle.clone();
        let ui = self.ui.clone();
        let mut shown = handle.encoder();
        self.ui.send(Ev::ShareStarted { status: status_line(shown) });
        tokio::spawn(async move {
            // The encoder in use is only known from libwebrtc's stats a moment after start.
            let mut tick = tokio::time::interval(Duration::from_secs(2));
            loop {
                tokio::select! {
                    () = cap.ended() => {
                        let _ = tx.send(Internal::CaptureEnded(epoch));
                        break;
                    }
                    _ = &mut stop_rx => break,
                    Ok(()) = viewers.changed() => {}
                    Ok(()) = preview_rx.changed() => {}
                    _ = tick.tick() => {
                        let e = share.encoder();
                        if e != shown {
                            shown = e;
                            ui.send(Ev::ShareStatus(status_line(e)));
                        }
                        continue;
                    }
                }
                // Nobody watching and no self-preview: capture only ~1 frame/s (media sends
                // that as keep-alive), full rate again as soon as a viewer subscribes.
                cap.set_idle(!*viewers.borrow_and_update() && !*preview_rx.borrow_and_update());
            }
            // Stopping joins the capture threads: keep it off the async runtime.
            tokio::task::spawn_blocking(move || {
                drop(audio);
                drop(cap);
            });
        });
        let preview = self.preview.then(|| self.start_preview(&handle));
        self.share = Some(Share { epoch, _stop: stop, handle, preview, preview_on });
    }

    /// Shows a reduced-rate copy of the published frames (no SFU round trip).
    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    fn start_preview(&self, handle: &ShareHandle) -> Preview {
        let mut p = handle.preview(PREVIEW_MAX_FPS);
        p.set_target_size(self.preview_size.0, self.preview_size.1);
        let (size, mut size_rx) = watch::channel(self.preview_size);
        let mut sink = self.ui.preview_sink();
        let task = tokio::spawn(async move {
            loop {
                tokio::select! {
                    f = p.next_frame() => {
                        let (w, h) = (f.width(), f.height());
                        sink.push(w, h, |px| f.write_rgba(px, w * 4));
                    }
                    Ok(()) = size_rx.changed() => {
                        let (w, h) = *size_rx.borrow_and_update();
                        p.set_target_size(w, h);
                    }
                }
            }
        });
        Preview { task, size }
    }

    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    async fn stop_share(&mut self) {
        let Some(share) = self.share.take() else { return };
        drop(share); // stops capture + audio
        #[cfg(windows)]
        capture::set_streaming_priority(false);
        if let Some(call) = self.voice.as_ref().and_then(|v| v.call.as_ref()) {
            call.stop_share().await;
        }
        if let Some(gw) = &self.gw {
            gw.set_streaming(false);
        }
        self.ui.send(Ev::ShareStopped);
    }

    // ---- watch ----

    async fn watch(&mut self, identity: String) {
        if self.watching.iter().any(|w| w.identity == identity) {
            return;
        }
        let snap = self.snapshot();
        let Some(m) = self.find_member(&snap, &identity) else {
            return self.ui.send(Ev::Error(tr!("Join this voice channel to watch.").into()));
        };
        let (Some(key), true) = (m.stream_key.clone(), m.self_stream) else {
            return self.ui.send(Ev::Error(tr!("That user is not streaming.").into()));
        };
        let (name, user_id) = (m.display_name.clone(), m.user_id.clone());
        let Some(call) = self.voice.as_ref().and_then(|v| v.call.as_ref()) else {
            return self.ui.send(Ev::Error(tr!("Still connecting to voice.").into()));
        };
        let call_handle = call.watch(&identity).await;
        let mut handle = match call_handle {
            Ok(h) => h,
            Err(e) => return self.ui.send(Ev::Error(tr!("Could not watch: {}", format!("{e:#}")))),
        };
        let stream_volume = self.unsaved_volumes.get(&user_id).copied().or_else(|| stream_volume(&user_id)).unwrap_or(1.0);
        handle.set_target_size(self.view_size.0, self.view_size.1);
        handle.set_volume(stream_volume);
        handle.set_video_paused(!self.watch_visible);
        let (size, mut size_rx) = watch::channel(self.view_size);
        let (volume, mut vol_rx) = watch::channel(stream_volume);
        let (visible, mut vis_rx) = watch::channel(self.watch_visible);
        let epoch = self.next_epoch();
        let tx = self.tx.clone();
        let ui = self.ui.clone();
        let mut sink = self.ui.frame_sink(identity.clone());
        let id = identity.clone();
        let task = tokio::spawn(async move {
            // Source size and frame rate for the overlay, sent when they change.
            let mut stats = tokio::time::interval(Duration::from_secs(1));
            stats.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            let (mut last_at, mut last_frames) = (Instant::now(), 0u64);
            let mut shown = (0, 0, 0, media::StreamQuality::Good);
            loop {
                tokio::select! {
                    f = handle.next_frame() => match f {
                        Some(f) => {
                            let (w, h) = (f.width(), f.height());
                            sink.push(w, h, |px| f.write_rgba(px, w * 4));
                        }
                        None => break,
                    },
                    Ok(()) = size_rx.changed() => {
                        let (w, h) = *size_rx.borrow_and_update();
                        handle.set_target_size(w, h);
                    }
                    Ok(()) = vol_rx.changed() => handle.set_volume(*vol_rx.borrow_and_update()),
                    Ok(()) = vis_rx.changed() => handle.set_video_paused(!*vis_rx.borrow_and_update()),
                    _ = stats.tick() => {
                        let (w, h, frames) = handle.source_stats();
                        let secs = last_at.elapsed().as_secs_f64().max(0.001);
                        let fps = ((frames - last_frames) as f64 / secs).round() as u32;
                        (last_at, last_frames) = (Instant::now(), frames);
                        let quality = handle.quality();
                        if (w, h, fps, quality) != shown && w > 0 {
                            shown = (w, h, fps, quality);
                            ui.send(Ev::WatchStats { user_id: id.clone(), width: w, height: h, fps, quality });
                        }
                    }
                }
            }
            let _ = tx.send(Internal::WatchEnded(epoch));
        });
        self.watching.push(Watching {
            epoch,
            task,
            identity: identity.clone(),
            user_id,
            stream_key: key,
            size,
            stream_volume,
            volume,
            visible,
        });
        self.send_viewing();
        self.ui.send(Ev::WatchStarted { user_id: identity, name, volume: stream_volume });
    }

    /// Stops watching every stream.
    fn stop_watch(&mut self) {
        let ids: Vec<String> = self.watching.iter().map(|w| w.identity.clone()).collect();
        for identity in ids {
            self.unwatch(&identity);
        }
    }

    fn unwatch(&mut self, identity: &str) {
        let Some(i) = self.watching.iter().position(|w| w.identity == identity) else { return };
        let w = self.watching.remove(i);
        w.task.abort(); // drops the WatchHandle: unsubscribes
        self.send_viewing();
        if self.watching.is_empty() {
            self.watch_visible = true; // the UI's visibility polling restarts with the next stream
        }
        self.ui.send(Ev::WatchEnded { user_id: w.identity });
    }

    /// Tells the gateway which streams we watch.
    fn send_viewing(&self) {
        if let Some(gw) = &self.gw {
            gw.set_viewing(self.watching.iter().map(|w| w.stream_key.clone()).collect());
        }
    }

    fn save_volumes(&mut self) {
        for (user_id, v) in self.unsaved_volumes.drain() {
            save_setting_value(&format!("{STREAM_VOLUME}{user_id}"), &format!("{v:.2}"));
        }
    }

    // ---- UI lists ----

    fn send_guilds(&self, snap: &Snapshot) {
        let guilds = snap
            .guilds
            .iter()
            .filter(|g| !g.unavailable || !g.name.is_empty())
            .map(|g| GuildInfo { id: g.id.clone(), name: g.name.clone() })
            .collect();
        self.ui.send(Ev::Guilds(guilds));
    }

    fn send_channels(&self, snap: &Snapshot) {
        let Some(g) = snap.guilds.iter().find(|g| g.id == self.selected) else { return };
        let me = snap.user.as_ref().map(|u| u.id.as_str());
        let my_conn = self.voice.as_ref().and_then(|v| v.conn.as_deref());
        let channels = g
            .voice_channels
            .iter()
            .map(|c| ChannelInfo {
                id: c.id.clone(),
                name: if c.rtc_p2p { tr!("{} (P2P, unsupported)", c.name) } else { c.name.clone() },
                members: c
                    .members
                    .iter()
                    .map(|m| MemberInfo {
                        id: m.identity(),
                        name: m.display_name.clone(),
                        live: m.self_stream,
                        me: Some(m.user_id.as_str()) == me && Some(m.connection_id.as_str()) == my_conn,
                        viewers: viewers(&c.members, m),
                    })
                    .collect(),
            })
            .collect();
        self.ui.send(Ev::Channels { guild_id: g.id.clone(), channels });
    }
}

/// Names of the members watching `m`'s stream (each person once).
fn viewers(members: &[fluxer_api::VoiceMember], m: &fluxer_api::VoiceMember) -> Vec<String> {
    let Some(key) = &m.stream_key else { return Vec::new() };
    let mut names: Vec<String> = Vec::new();
    for v in members.iter().filter(|v| v.user_id != m.user_id && v.viewer_stream_keys.contains(key)) {
        if !names.contains(&v.display_name) {
            names.push(v.display_name.clone());
        }
    }
    names
}

/// Audio apps from `list`, without FluxShare itself.
#[cfg(any(target_os = "linux", windows, target_os = "macos"))]
async fn audio_apps(list: fn() -> anyhow::Result<Vec<capture::AudioApp>>) -> Vec<capture::AudioApp> {
    let me = std::process::id();
    match tokio::task::spawn_blocking(list).await {
        Ok(Ok(apps)) => apps.into_iter().filter(|a| a.pid != me).collect(),
        Ok(Err(e)) => {
            tracing::warn!("listing audio apps: {e:#}");
            vec![]
        }
        Err(_) => vec![],
    }
}

/// Voice/chat apps: their audio is other people talking, which shouldn't go into a screen share.
#[cfg(any(target_os = "linux", windows))]
fn is_voice_app(a: &capture::AudioApp) -> bool {
    const NAMES: &[&str] = &[
        "discord", "vesktop", "legcord", "armcord", "webcord", "equibop", "fluxer", "webrtc voiceengine",
        "teamspeak", "ts3client", "mumble", "signal", "telegram", "slack", "zoom", "skype", "teams", "element",
    ];
    #[cfg(target_os = "linux")]
    let comm = std::fs::read_to_string(format!("/proc/{}/comm", a.pid)).unwrap_or_default();
    #[cfg(windows)]
    let comm = String::new();
    [a.name.as_str(), a.launcher.as_deref().unwrap_or(""), comm.trim()]
        .iter()
        .any(|n| NAMES.iter().any(|v| n.to_lowercase().contains(v)))
}

/// The window shared in `cap` (GNOME) and the PIDs in `apps` that belong to its app.
#[cfg(target_os = "linux")]
async fn shared_window_pids(cap: &capture::Capture, apps: &[capture::AudioApp]) -> Option<(capture::SharedWindow, Vec<u32>)> {
    let win = capture::shared_window(&cap.restore_token()?).await?;
    let mut pids = capture::window_audio_pids(&win, apps);
    // The window's app is unknown (no running process matches it): compare titles instead.
    if pids.is_empty() && capture::window_process_pids(&win).is_empty() {
        let mut apps = apps.to_vec();
        capture::add_media_titles(&mut apps).await;
        pids = capture::title_match_pids(&win, &apps);
    }
    tracing::info!("shared window {:?} ({}): audio pids {pids:?}", win.title, win.app_id);
    Some((win, pids))
}

/// Picker row text for the apps named `name`: "name (launcher) — what it plays".
#[cfg(any(target_os = "linux", windows))]
fn audio_row_label(apps: &[capture::AudioApp], name: &str) -> String {
    let group = || apps.iter().filter(|a| a.name == name);
    let mut label = name.to_owned();
    if let Some(l) = group().find_map(|a| a.launcher.as_deref()) {
        label += &format!(" ({l})");
    }
    if let Some(t) = group().find_map(|a| a.title.as_deref()) {
        label += &format!(" — {t}");
    }
    label
}

/// Starts the audio capture for `src` feeding `share`; `None` for no audio.
/// Take a single local frame using the same monitor and scaling as the actual share.
#[cfg(any(windows, target_os = "macos"))]
async fn source_preview(id: &str) -> Option<slint::SharedPixelBuffer<slint::Rgba8Pixel>> {
    let capture = capture::pick(capture::SourceKind::Screen, Some(id.to_owned())).await.ok()?;
    tokio::task::spawn_blocking(move || {
        capture.set_max_size(320, 180);
        let (tx, rx) = std::sync::mpsc::channel();
        let mut tx = Some(tx);
        capture.start(5, move |frame| {
            if tx.is_none() { return; }
            let (width, height, stride) = (frame.width as usize, frame.height as usize, frame.stride as usize);
            if width == 0 || height == 0 || stride < width * 4 || frame.data.len() < stride * (height - 1) + width * 4 {
                return;
            }
            // Windows can fall back to full-size frames if GPU scaling fails.
            let scale = (320.0 / width as f64).min(180.0 / height as f64).min(1.0);
            let thumb_width = ((width as f64 * scale) as usize).max(1);
            let thumb_height = ((height as f64 * scale) as usize).max(1);
            let mut pixels = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::new(thumb_width as u32, thumb_height as u32);
            for (y, dst) in pixels.make_mut_bytes().chunks_exact_mut(thumb_width * 4).enumerate() {
                let offset = (y * height / thumb_height) * stride;
                for (x, dst) in dst.chunks_exact_mut(4).enumerate() {
                    let src = offset + (x * width / thumb_width) * 4;
                    dst.copy_from_slice(&[frame.data[src + 2], frame.data[src + 1], frame.data[src], 255]);
                }
            }
            if let Some(tx) = tx.take() {
                let _ = tx.send(pixels);
            }
        }).ok()?;
        rx.recv_timeout(Duration::from_millis(1500)).ok()
    }).await.ok().flatten()
}

#[cfg(any(target_os = "linux", windows))]
fn start_audio(src: &AudioSrc, share: ShareHandle) -> Option<anyhow::Result<capture::AudioCapture>> {
    // push_audio re-chunks to 10 ms itself.
    let push = move |pcm: &[i16]| share.push_audio(pcm);
    let me = std::process::id();
    Some(match src {
        AudioSrc::None => return None,
        AudioSrc::App { pids, .. } if pids.len() == 1 => capture::capture_app_audio(pids[0], push),
        // Windows captures whole process trees (browsers included), so one PID is enough.
        #[cfg(windows)]
        AudioSrc::App { pids, .. } => capture::capture_app_audio(pids[0], push),
        // Several processes with that name (e.g. one per sound): everything but the other apps.
        #[cfg(target_os = "linux")]
        AudioSrc::App { others, .. } => {
            let exclude: Vec<u32> = others.iter().copied().chain([me]).collect();
            capture::capture_all_audio_except(&exclude, push)
        }
        AudioSrc::AllApps => capture::capture_all_audio_except(&[me], push),
        AudioSrc::SelectedApps { pids, .. } => capture::capture_apps_audio(pids, push),
        #[cfg(target_os = "linux")]
        AudioSrc::AllAppsExcept(skip) => {
            let exclude: Vec<u32> = skip.iter().copied().chain([me]).collect();
            capture::capture_all_audio_except(&exclude, push)
        }
        #[cfg(target_os = "linux")]
        AudioSrc::Pids { pids, .. } => capture::capture_apps_audio(pids, push),
    })
}

fn user_name(u: &fluxer_api::User) -> String {
    if u.display_name.is_empty() { u.username.clone() } else { u.display_name.clone() }
}

/// User-facing text for login errors (API message when there is one).
fn api_message(e: &anyhow::Error) -> String {
    match e.downcast_ref::<fluxer_api::ApiError>() {
        Some(api) if api.code == "INVALID_CODE" => tr!("Invalid code.").into(),
        Some(api) if !api.message.is_empty() => api.message.clone(),
        _ => format!("{e:#}"),
    }
}

// ---- settings directory ----

#[cfg(windows)]
pub(crate) fn config_dir() -> Option<PathBuf> {
    Some(PathBuf::from(std::env::var_os("APPDATA").filter(|v| !v.is_empty())?).join("fluxshare"))
}

#[cfg(not(windows))]
pub(crate) fn config_dir() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))?;
    Some(base.join("fluxshare"))
}

// ---- settings: ~/.config/fluxshare/settings ----

const MANUAL_WINDOW_AUDIO: &str = "manual_window_audio";
const HW_DECODE: &str = "hw_decode";
const GPU_CAPTURE: &str = "gpu_capture";
const PREVIEW: &str = "preview";
/// `volume.<user id>=0.75`: remembered volume of a streamer.
const STREAM_VOLUME: &str = "volume.";
const ENCODER: &str = "encoder";
const LANGUAGE: &str = "language";
const GUIDE_SEEN: &str = "guide_seen";
const LANGUAGES: [&str; 3] = ["system", "en", "pt"];
const SOUNDS: &str = "sounds";
const QUALITY: &str = "quality";
const QUALITIES: [&str; 3] = ["720p30", "1080p30", "1080p60"];
const BITRATE: &str = "bitrate";
const BITRATES: [&str; 3] = ["low", "normal", "high"];

/// "Notification sounds" setting (default: on).
pub fn sounds_setting() -> bool {
    setting_value(SOUNDS).as_deref() != Some("false")
}

pub fn save_sounds(on: bool) {
    save_setting(SOUNDS, on);
}

/// Stream quality setting: index in [`QUALITIES`] (default: 720p30).
pub fn quality_setting() -> i32 {
    setting_value(QUALITY).and_then(|v| QUALITIES.iter().position(|q| *q == v)).unwrap_or(0) as i32
}

pub fn save_quality(i: i32) {
    save_setting_value(QUALITY, QUALITIES.get(i as usize).unwrap_or(&QUALITIES[0]));
}

/// Data use setting: index in [`BITRATES`] (default: normal).
pub fn bitrate_setting() -> i32 {
    setting_value(BITRATE).and_then(|v| BITRATES.iter().position(|b| *b == v)).unwrap_or(1) as i32
}

pub fn save_bitrate(i: i32) {
    save_setting_value(BITRATE, BITRATES.get(i as usize).unwrap_or(&BITRATES[1]));
}

/// UI language setting: index in [`LANGUAGES`] (default: system).
pub fn language_setting() -> i32 {
    setting_value(LANGUAGE).and_then(|v| LANGUAGES.iter().position(|l| *l == v)).unwrap_or(0) as i32
}

pub fn save_language(i: i32) {
    save_setting_value(LANGUAGE, LANGUAGES.get(i as usize).unwrap_or(&LANGUAGES[0]));
}

/// Whether the "How it works" guide on the login screen was dismissed (it opens by itself until then).
pub fn guide_seen() -> bool {
    setting(GUIDE_SEEN)
}

pub fn save_guide_seen() {
    save_setting(GUIDE_SEEN, true);
}

#[cfg(any(target_os = "linux", windows, target_os = "macos"))]
fn encoder_key(e: Encoder) -> &'static str {
    match e {
        Encoder::Vp8 => "vp8",
        Encoder::H264 => "h264",
        Encoder::Gpu => "nvenc", // GPU H.264 (key kept from when it was NVIDIA-only)
        Encoder::Auto => "auto",
    }
}

/// Video encoder setting (default Auto; GPU only where available, else Auto).
pub fn encoder_setting() -> Encoder {
    match setting_value(ENCODER).as_deref() {
        Some("vp8") => Encoder::Vp8,
        Some("h264") => Encoder::H264,
        Some("nvenc") if media::gpu_encoder_available() => Encoder::Gpu,
        _ => Encoder::Auto,
    }
}

/// "Choose window audio manually" setting (default: off, audio is picked automatically).
pub fn manual_window_audio() -> bool {
    setting(MANUAL_WINDOW_AUDIO)
}

#[cfg(any(target_os = "linux", windows, target_os = "macos"))]
fn save_manual_window_audio(on: bool) {
    save_setting(MANUAL_WINDOW_AUDIO, on);
}

/// "Hardware video decoding" setting (default: off).
pub fn hw_decode_setting() -> bool {
    setting(HW_DECODE)
}

pub fn save_hw_decode(on: bool) {
    save_setting(HW_DECODE, on);
}

/// "GPU screen capture" setting (Linux; default: on).
pub fn gpu_capture_setting() -> bool {
    setting_value(GPU_CAPTURE).as_deref() != Some("false")
}

pub fn save_gpu_capture(on: bool) {
    save_setting(GPU_CAPTURE, on);
}

/// Remembered volume of a streamer (0.0 ..= 1.0), if any.
fn stream_volume(user_id: &str) -> Option<f32> {
    setting_value(&format!("{STREAM_VOLUME}{user_id}"))?.parse().ok().map(|v: f32| v.clamp(0.0, 1.0))
}

/// "Preview" of our own share (default: off).
pub fn preview_enabled() -> bool {
    setting(PREVIEW)
}

/// `key=true` lines of the settings file; anything else (or no file) is false.
fn setting(key: &str) -> bool {
    setting_value(key).as_deref() == Some("true")
}

/// Value of the `key=value` line of the settings file.
fn setting_value(key: &str) -> Option<String> {
    let text = std::fs::read_to_string(config_dir()?.join("settings")).ok()?;
    text.lines().find_map(|l| {
        let (k, v) = l.split_once('=')?;
        (k.trim() == key).then(|| v.trim().to_owned())
    })
}

fn save_setting(key: &str, on: bool) {
    save_setting_value(key, if on { "true" } else { "false" });
}

/// Rewrites `key=…` in the settings file, keeping the other lines.
fn save_setting_value(key: &str, value: &str) {
    let Some(dir) = config_dir() else { return };
    let path = dir.join("settings");
    let old = std::fs::read_to_string(&path).unwrap_or_default();
    let mut text: String = old
        .lines()
        .filter(|l| l.split('=').next().map(str::trim) != Some(key))
        .flat_map(|l| [l, "\n"])
        .collect();
    text += &format!("{key}={value}\n");
    if let Err(e) = std::fs::create_dir_all(&dir).and_then(|()| std::fs::write(&path, text)) {
        tracing::warn!("saving settings: {e}");
    }
}
