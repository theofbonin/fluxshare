//! Fake backend: canned guilds/channels/members, fake login and an animated test pattern.

use std::collections::HashMap;
use std::time::Duration;

use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;

use crate::backend::{encoder_status, AudioAppInfo, AudioChoice, Backend, BackendEvent as Ev, ChannelInfo, GuildInfo, MemberInfo, Quality, UiCommand, UiSink, PREVIEW_MAX_FPS};
use crate::i18n::tr;

const ME: &str = "me";

pub struct MockBackend {
    /// Log in, join the first channel, share and watch a streamer right away (for testing/screenshots).
    demo: bool,
}

impl MockBackend {
    pub fn new(demo: bool) -> Self {
        Self { demo }
    }
}

struct Channel {
    id: &'static str,
    name: &'static str,
    members: Vec<MemberInfo>,
}

struct Guild {
    id: String,
    name: String,
    channels: Vec<Channel>,
}

fn member(id: &str, name: &str, live: bool) -> MemberInfo {
    MemberInfo { id: id.into(), name: name.into(), live, me: false, viewers: Vec::new() }
}

fn world() -> Vec<Guild> {
    vec![
        Guild {
            id: "g1".into(),
            name: "Rust Gamers".into(),
            channels: vec![
                Channel {
                    id: "c1",
                    name: "General",
                    members: vec![member("u1", "Alice", true), member("u2", "Bob", false), member("u6", "Frank", true)],
                },
                Channel { id: "c2", name: "Gaming", members: vec![member("u3", "Carol", true)] },
                Channel { id: "c3", name: "AFK", members: vec![] },
            ],
        },
        Guild {
            id: "g2".into(),
            name: "Fluxer HQ".into(),
            channels: vec![
                Channel { id: "c4", name: "Lounge", members: vec![member("u4", "Dave", false), member("u5", "Erin", true)] },
                Channel { id: "c5", name: "Meetings", members: vec![] },
            ],
        },
        Guild { id: "g3".into(), name: "Movie Night".into(), channels: vec![Channel { id: "c6", name: "Theater", members: vec![] }] },
    ]
}

/// A fake watched stream.
struct MockWatch {
    id: String,
    task: JoinHandle<()>,
    size: watch::Sender<(u32, u32)>,
}

struct State {
    ui: UiSink,
    guilds: Vec<Guild>,
    user: String,
    selected: String,
    joined: Option<String>,
    quality: Quality,
    encoder: media::Encoder,
    manual_window_audio: bool,
    login_task: Option<JoinHandle<()>>,
    /// Reports the pending join as connected after `join_delay`.
    join_task: Option<JoinHandle<()>>,
    join_delay: Duration,
    /// Watched streams, in the order they were added.
    watches: Vec<MockWatch>,
    /// Remembered stream volumes (in memory only).
    volumes: HashMap<String, f32>,
    /// Watch view visible (hidden: the fake stream pauses like the real one).
    watch_visible: watch::Sender<bool>,
    sharing: bool,
    preview: bool,
    preview_task: Option<JoinHandle<()>>,
    preview_size: watch::Sender<(u32, u32)>,
}

impl Backend for MockBackend {
    async fn run(self, mut cmds: mpsc::UnboundedReceiver<UiCommand>, ui: UiSink) {
        let mut st = State {
            ui,
            guilds: world(),
            user: String::new(),
            selected: String::new(),
            joined: None,
            quality: Quality::from_index(crate::real::quality_setting()),
            encoder: crate::real::encoder_setting(),
            manual_window_audio: crate::real::manual_window_audio(),
            login_task: None,
            join_task: None,
            join_delay: if self.demo { Duration::ZERO } else { Duration::from_millis(1500) },
            watches: Vec::new(),
            volumes: HashMap::new(),
            watch_visible: watch::channel(true).0,
            sharing: false,
            preview: crate::real::preview_enabled(),
            preview_task: None,
            preview_size: watch::channel((320, 180)).0,
        };
        if self.demo {
            st.handle(UiCommand::PasswordLogin { email: "demo@example.com".into(), password: "x".into() });
            st.handle(UiCommand::Join { guild_id: "g1".into(), channel_id: "c1".into() });
            st.handle(UiCommand::ShareScreen);
            st.handle(UiCommand::Watch("u1".into()));
            st.handle(UiCommand::Watch("u6".into()));
        }
        while let Some(cmd) = cmds.recv().await {
            if matches!(cmd, UiCommand::Quit) {
                break;
            }
            st.handle(cmd);
        }
    }
}

impl State {
    fn handle(&mut self, cmd: UiCommand) {
        match cmd {
            UiCommand::BrowserLogin => {
                // Real backend: open the URL; mock leaves it empty so no browser pops up.
                self.ui.send(Ev::BrowserLoginCode { code: "FLX-4821".into(), url: String::new() });
                let ui = self.ui.clone();
                self.login_task = Some(tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_secs(3)).await;
                    logged_in(&ui, "browser-user");
                }));
            }
            UiCommand::CancelLogin => {
                if let Some(t) = self.login_task.take() {
                    t.abort();
                }
            }
            UiCommand::PasswordLogin { email, password } => {
                if password == "wrong" {
                    self.ui.send(Ev::LoginError(tr!("Invalid email or password.").into()));
                } else if email.contains("mfa") {
                    self.user = email;
                    self.ui.send(Ev::MfaRequired);
                } else {
                    self.user = email.split('@').next().unwrap_or("you").to_string();
                    self.login();
                }
            }
            UiCommand::Mfa { code } => {
                let digits = code.len() == 6 && code.bytes().all(|b| b.is_ascii_digit());
                if digits || code.len() == 9 && code.contains('-') {
                    self.user = self.user.split('@').next().unwrap_or("you").to_string();
                    self.login();
                } else {
                    self.ui.send(Ev::LoginError(tr!("Invalid code.").into()));
                }
            }
            UiCommand::SelectGuild(id) => {
                self.selected = id;
                self.send_channels();
            }
            UiCommand::CreateGuild(name) => self.add_guild(name.trim()),
            UiCommand::JoinGuild(link) => match fluxer_api::invite_code(&link) {
                Some(code) => self.add_guild(&tr!("Server {}", code)),
                None => self.ui.send(Ev::GuildAddFailed(tr!("That doesn't look like an invite link.").into())),
            },
            UiCommand::MoveGuild { id, before } => {
                let Some(from) = self.guilds.iter().position(|g| g.id == id) else { return };
                let g = self.guilds.remove(from);
                let to = before.and_then(|b| self.guilds.iter().position(|g| g.id == b)).unwrap_or(self.guilds.len());
                self.guilds.insert(to, g);
                self.send_guilds();
            }
            UiCommand::Join { guild_id, channel_id } => {
                let Some(channel_name) = self.guilds.iter().find(|g| g.id == guild_id)
                    .and_then(|g| g.channels.iter().find(|c| c.id == channel_id))
                    .map(|c| c.name.to_string())
                else {
                    self.ui.send(Ev::JoinRejected(tr!("Unknown channel.").into()));
                    return;
                };
                self.join_task.take().inspect(JoinHandle::abort);
                self.remove_me();
                self.sharing = false;
                self.update_preview();
                let me = MemberInfo { id: ME.into(), name: self.user.clone(), live: false, me: true, viewers: Vec::new() };
                if let Some(channel) = self.channel_mut(&channel_id) {
                    channel.members.push(me);
                }
                self.stop_watch();
                self.selected = guild_id;
                if self.joined.replace(channel_id.clone()).is_some() {
                    media::NotificationSound::Left.play();
                }
                self.send_channels();
                // Like a real join: listed at once, connected a moment later (instant in the demo).
                let (ui, delay) = (self.ui.clone(), self.join_delay);
                self.join_task = Some(tokio::spawn(async move {
                    tokio::time::sleep(delay).await;
                    media::NotificationSound::Joined.play();
                    ui.send(Ev::Joined { channel_id, channel_name });
                }));
            }
            UiCommand::Leave => {
                self.join_task.take().inspect(JoinHandle::abort);
                self.sharing = false;
                self.update_preview();
                self.stop_watch();
                self.remove_me();
                if self.joined.take().is_some() {
                    media::NotificationSound::Left.play();
                }
                self.ui.send(Ev::Left);
                self.send_channels();
            }
            UiCommand::ShareScreen if !self.manual_window_audio => self.start_share(Some("all apps")),
            UiCommand::ShareWindow if !self.manual_window_audio => self.start_share(Some("Firefox")),
            UiCommand::ShareScreen | UiCommand::ShareWindow => self.ui.send(Ev::AudioApps(vec![
                AudioAppInfo { pid: 4242, name: "Firefox".into() },
                AudioAppInfo { pid: 5151, name: "Spotify".into() },
                AudioAppInfo { pid: 6060, name: "mpv".into() },
            ])),
            UiCommand::ShareWindowAudio(choice) => {
                let app = match choice {
                    AudioChoice::Apps(pids) => match pids.as_slice() {
                        [4242] => Some("Firefox"),
                        [5151] => Some("Spotify"),
                        [6060] => Some("mpv"),
                        _ => Some("selected apps"),
                    },
                    AudioChoice::AllApps => Some("all apps"),
                    AudioChoice::None => None,
                };
                self.start_share(app);
            }
            UiCommand::CancelShareWindow => {}
            #[cfg(any(windows, target_os = "macos"))]
            UiCommand::PickSource(_) | UiCommand::CancelSourcePick => {}
            UiCommand::StopShare => {
                self.sharing = false;
                self.update_preview();
                self.set_me_live(false);
                self.ui.send(Ev::ShareStopped);
                self.send_channels();
            }
            UiCommand::Watch(user_id) => {
                let name = self
                    .guilds
                    .iter()
                    .flat_map(|g| &g.channels)
                    .flat_map(|c| &c.members)
                    .find(|m| m.id == user_id && m.live)
                    .map(|m| m.name.clone());
                let Some(name) = name else {
                    self.ui.send(Ev::Error(tr!("That user is not streaming.").into()));
                    return;
                };
                if self.watches.iter().any(|w| w.id == user_id) {
                    return;
                }
                if self.watches.is_empty() {
                    self.watch_visible.send_replace(true);
                }
                let volume = self.volumes.get(&user_id).copied().unwrap_or(1.0);
                self.ui.send(Ev::WatchStarted { user_id: user_id.clone(), name, volume });
                let mut sink = self.ui.frame_sink(user_id.clone());
                let (size_tx, mut size) = watch::channel((1280, 720));
                let mut visible = self.watch_visible.subscribe();
                let (ui, id) = (self.ui.clone(), user_id.clone());
                let task = tokio::spawn(async move {
                    let mut tick = tokio::time::interval(Duration::from_millis(33));
                    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                    let mut t = 0u32;
                    loop {
                        tick.tick().await;
                        if !*visible.borrow() {
                            let _ = visible.wait_for(|v| *v).await;
                        }
                        let (w, h) = fit_16_9(*size.borrow_and_update());
                        sink.push(w, h, |px| test_pattern(px, w, h, t));
                        if t.is_multiple_of(30) {
                            let quality = if id == "u6" { media::StreamQuality::Low } else { media::StreamQuality::Good };
                            ui.send(Ev::WatchStats { user_id: id.clone(), width: 1920, height: 1080, fps: 30, quality });
                        }
                        t = t.wrapping_add(1);
                    }
                });
                self.watches.push(MockWatch { id: user_id, task, size: size_tx });
                self.send_channels();
            }
            UiCommand::Unwatch(id) => {
                if let Some(i) = self.watches.iter().position(|w| w.id == id) {
                    let w = self.watches.remove(i);
                    w.task.abort();
                    self.ui.send(Ev::WatchEnded { user_id: w.id });
                    self.send_channels();
                }
            }
            UiCommand::SetStreamVolume { id, volume } => {
                debug_assert!((0.0..=1.0).contains(&volume));
                self.volumes.insert(id, volume);
            }
            UiCommand::TileSize { id, width, height } => {
                if let Some(w) = self.watches.iter().find(|w| w.id == id) {
                    w.size.send_replace((width, height));
                }
            }
            UiCommand::SetQuality(q) => self.quality = q,
            UiCommand::SetBitrate(b) => tracing::debug!("mock: data use: {b:?}"),
            UiCommand::SetEncoder(e) => self.encoder = e,
            UiCommand::SetWatchVisible(v) => {
                tracing::debug!("mock: watch view visible: {v}");
                self.watch_visible.send_replace(v);
            }
            UiCommand::SetPreview(on) => {
                self.preview = on;
                self.update_preview();
            }
            UiCommand::PreviewSize { width, height } => {
                self.preview_size.send_replace((width, height));
            }
            UiCommand::SetManualWindowAudio(on) => self.manual_window_audio = on,
            UiCommand::Quit => {}
            UiCommand::Logout => {
                self.join_task.take().inspect(JoinHandle::abort);
                self.sharing = false;
                self.update_preview();
                self.stop_watch();
                self.remove_me();
                if self.joined.take().is_some() {
                    media::NotificationSound::Left.play();
                }
                self.selected.clear();
                self.ui.send(Ev::LoggedOut);
            }
        }
    }

    /// New server at the top of the list (like Fluxer), then selected.
    fn add_guild(&mut self, name: &str) {
        let id = format!("new{}", self.guilds.len());
        let channels = vec![Channel { id: "general", name: "General", members: vec![] }];
        self.guilds.insert(0, Guild { id: id.clone(), name: name.into(), channels });
        self.send_guilds();
        self.ui.send(Ev::GuildAdded);
        self.selected = id;
        self.send_channels();
    }

    fn send_guilds(&self) {
        let guilds = self.guilds.iter().map(|g| GuildInfo { id: g.id.clone(), name: g.name.clone() }).collect();
        self.ui.send(Ev::Guilds(guilds));
    }

    fn login(&mut self) {
        logged_in(&self.ui, &self.user);
        self.selected = "g1".into();
        self.send_channels();
    }

    fn start_share(&mut self, audio: Option<&str>) {
        let (w, h, fps) = self.quality.params();
        let mut status = format!("{w}×{h} · {fps} fps");
        if let Some(a) = audio {
            status += &format!(" · {}", tr!("Audio: {}", a));
        }
        let used = self.encoder.resolve(w, h);
        status += &format!(" · {}", encoder_status(self.encoder, used));
        self.set_me_live(true);
        self.ui.send(Ev::ShareStarted { status });
        self.sharing = true;
        self.update_preview();
        self.send_channels();
    }

    /// Runs the fake self-preview (the shared test pattern) while sharing with preview on.
    fn update_preview(&mut self) {
        let want = self.sharing && self.preview;
        if !want {
            if let Some(t) = self.preview_task.take() {
                t.abort();
            }
            return;
        }
        if self.preview_task.is_some() {
            return;
        }
        let mut sink = self.ui.preview_sink();
        let mut size = self.preview_size.subscribe();
        self.preview_task = Some(tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_secs(1) / PREVIEW_MAX_FPS);
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            let mut t = 0u32;
            loop {
                tick.tick().await;
                let (w, h) = fit_16_9(*size.borrow_and_update());
                sink.push(w, h, |px| test_pattern(px, w, h, t));
                t = t.wrapping_add(3);
            }
        }));
    }

    fn stop_watch(&mut self) {
        for w in self.watches.drain(..) {
            w.task.abort();
            self.ui.send(Ev::WatchEnded { user_id: w.id });
        }
    }

    fn channel_mut(&mut self, id: &str) -> Option<&mut Channel> {
        self.guilds.iter_mut().flat_map(|g| &mut g.channels).find(|c| c.id == id)
    }

    fn remove_me(&mut self) {
        let was_live = self.guilds.iter().flat_map(|g| &g.channels)
            .flat_map(|c| &c.members).any(|m| m.me && m.live);
        for c in self.guilds.iter_mut().flat_map(|g| &mut g.channels) {
            c.members.retain(|m| !m.me);
        }
        if was_live {
            self.ui.send(Ev::ShareStopped);
        }
    }

    fn set_me_live(&mut self, live: bool) {
        for m in self.guilds.iter_mut().flat_map(|g| &mut g.channels).flat_map(|c| &mut c.members) {
            if m.me {
                m.live = live;
            }
        }
    }

    fn send_channels(&self) {
        let Some(g) = self.guilds.iter().find(|g| g.id == self.selected) else { return };
        let channels = g
            .channels
            .iter()
            .map(|c| {
                // Fake viewers: Bob watches every stream, and we show up on the ones we watch.
                let members = c
                    .members
                    .iter()
                    .map(|m| {
                        let mut m = m.clone();
                        if m.live {
                            m.viewers.push("Bob".into());
                            if self.watches.iter().any(|w| w.id == m.id) {
                                m.viewers.push(self.user.clone());
                            }
                        }
                        m
                    })
                    .collect();
                ChannelInfo { id: c.id.into(), name: c.name.into(), members }
            })
            .collect();
        self.ui.send(Ev::Channels { guild_id: g.id.clone(), channels });
    }
}

fn logged_in(ui: &UiSink, user: &str) {
    ui.send(Ev::LoggedIn { user_name: user.into() });
    ui.send(Ev::Guilds(
        world().into_iter().map(|g| GuildInfo { id: g.id, name: g.name }).collect(),
    ));
}

/// Largest 16:9 size fitting in the view (what a real decoder would scale to).
pub(crate) fn fit_16_9((w, h): (u32, u32)) -> (u32, u32) {
    let (w, h) = (w.max(16), h.max(9));
    if w * 9 > h * 16 { (h * 16 / 9, h) } else { (w, w * 9 / 16) }
}

/// Scrolling colour bars with a bouncing white square. One row is computed, then memcpy'd.
pub(crate) fn test_pattern(px: &mut [u8], w: u32, h: u32, t: u32) {
    const BARS: [[u8; 3]; 7] =
        [[192, 192, 192], [192, 192, 0], [0, 192, 192], [0, 192, 0], [192, 0, 192], [192, 0, 0], [0, 0, 192]];
    let (w, h) = (w as usize, h as usize);
    let stride = w * 4;
    let (first, rest) = px.split_at_mut(stride);
    let bar_w = w.div_ceil(7).max(1);
    let shift = (t as usize * 4) % w.max(1);
    for (x, p) in first.as_chunks_mut::<4>().0.iter_mut().enumerate() {
        let c = BARS[((x + shift) % w / bar_w).min(6)];
        p.copy_from_slice(&[c[0], c[1], c[2], 255]);
    }
    for row in rest.chunks_exact_mut(stride) {
        row.copy_from_slice(first);
    }
    let side = (h / 6).max(1);
    let bounce = |range: usize, speed: usize| {
        let p = (t as usize * speed) % (2 * range.max(1));
        if p < range { p } else { 2 * range - p }
    };
    let (sx, sy) = (bounce(w - side, 7), bounce(h - side, 5));
    for y in sy..sy + side {
        px[y * stride + sx * 4..y * stride + (sx + side) * 4].fill(255);
    }
}
