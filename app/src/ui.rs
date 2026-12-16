//! Binds the slint UI to the backend: callbacks -> [`UiCommand`], [`BackendEvent`] -> properties.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::Duration;

use slint::{ComponentHandle, Image, Model, ModelRc, Rgba8Pixel, SharedPixelBuffer, SharedString, Timer, TimerMode, VecModel};
use tokio::sync::mpsc::UnboundedSender;

use crate::backend::{AudioChoice, BackendEvent, Bitrate, ChannelInfo, Quality, UiCommand, encoder_from_index};
use crate::i18n::tr;

slint::include_modules!();

pub fn install(app: &AppWindow, tx: UnboundedSender<UiCommand>) {
    let s = app.global::<UiState>();
    s.set_app_version(env!("CARGO_PKG_VERSION").into());
    s.on_open_patch_release(|| open_url(&crate::update::installed_release_url()));
    crate::appearance::install(&s, app.as_weak());
    let send = move |c: UiCommand| {
        let _ = tx.send(c);
    };

    // on!(setter, (callback args), |app, state| -> Option<UiCommand>)
    macro_rules! on {
        ($setter:ident, ($($arg:ident),*), |$app:ident, $st:ident| $body:expr) => {{
            let send = send.clone();
            let weak = app.as_weak();
            s.$setter(move |$($arg),*| {
                #[allow(unused_variables)]
                let Some($app) = weak.upgrade() else { return };
                #[allow(unused_variables)]
                let $st = $app.global::<UiState>();
                if let Some(cmd) = $body {
                    send(cmd);
                }
            });
        }};
    }

    on!(on_browser_login, (), |app, s| {
        s.set_login_error(SharedString::new());
        s.set_login_busy(true);
        Some(UiCommand::BrowserLogin)
    });
    on!(on_create_account, (), |_app, _s| {
        open_url("https://fluxer.com/register");
        None
    });
    on!(on_guide_seen, (), |_app, _s| {
        crate::real::save_guide_seen();
        None
    });
    on!(on_cancel_login, (), |app, s| {
        s.set_login_stage(LoginStage::Start);
        s.set_login_busy(false);
        Some(UiCommand::CancelLogin)
    });
    on!(on_password_login, (email, password), |app, s| {
        s.set_login_error(SharedString::new());
        s.set_login_busy(true);
        Some(UiCommand::PasswordLogin { email: email.to_string(), password: password.to_string() })
    });
    on!(on_submit_mfa, (code), |app, s| {
        s.set_login_error(SharedString::new());
        s.set_login_busy(true);
        Some(UiCommand::Mfa { code: code.trim().to_string() })
    });
    on!(on_select_guild, (id), |app, s| Some(UiCommand::SelectGuild(id.to_string())));
    on!(on_create_server, (name), |app, s| {
        (!name.trim().is_empty()).then(|| {
            s.set_add_server_error(SharedString::new());
            s.set_add_server_busy(true);
            UiCommand::CreateGuild(name.to_string())
        })
    });
    on!(on_join_server, (link), |app, s| {
        (!link.trim().is_empty()).then(|| {
            s.set_add_server_error(SharedString::new());
            s.set_add_server_busy(true);
            UiCommand::JoinGuild(link.to_string())
        })
    });
    on!(on_move_guild, (id, to), |app, s| {
        let guilds = s.get_guilds();
        let from = guilds.iter().position(|g| g.id == id);
        // Dropping right before or after itself changes nothing.
        match (from, usize::try_from(to)) {
            (Some(from), Ok(to)) if to != from && to != from + 1 => Some(UiCommand::MoveGuild {
                id: id.to_string(),
                before: guilds.row_data(to).map(|g| g.id.to_string()),
            }),
            _ => None,
        }
    });
    on!(on_join_channel, (id), |app, s| {
        if !s.get_joining().is_empty() {
            return;
        }
        s.set_error_text(SharedString::new());
        // Show ourselves in the channel right away, greyed out until connected.
        s.set_joining(id.clone());
        mark_joining(&s);
        Some(UiCommand::Join { guild_id: s.get_selected_guild().to_string(), channel_id: id.to_string() })
    });
    on!(on_leave, (), |app, s| {
        s.set_watch_after_join(SharedString::new());
        Some(UiCommand::Leave)
    });
    on!(on_share_screen, (), |app, s| Some(UiCommand::ShareScreen));
    on!(on_share_window, (), |app, s| Some(UiCommand::ShareWindow));
    on!(on_toggle_audio_app, (row, selected), |app, s| {
        let apps = s.get_audio_apps();
        if let Ok(row) = usize::try_from(row)
            && let Some(mut item) = apps.row_data(row)
            && item.selected != selected
        {
            item.selected = selected;
            apps.set_row_data(row, item);
            s.set_selected_audio_count(s.get_selected_audio_count() + if selected { 1 } else { -1 });
        }
        None
    });
    on!(on_pick_audio, (mode), |app, s| {
        let choice = match mode {
            -2 => AudioChoice::AllApps,
            -1 => AudioChoice::None,
            _ => {
                let pids: Vec<_> = s.get_audio_apps().iter()
                    .filter(|app| app.selected).map(|app| app.pid as u32).collect();
                if pids.is_empty() { return; }
                AudioChoice::Apps(pids)
            }
        };
        s.set_picking_audio(false);
        Some(UiCommand::ShareWindowAudio(choice))
    });
    on!(on_cancel_audio_pick, (), |app, s| {
        s.set_picking_audio(false);
        Some(UiCommand::CancelShareWindow)
    });
    #[cfg(any(windows, target_os = "macos"))]
    on!(on_pick_source, (id), |app, s| {
        // The list appears where the "Share window" button was: the second click of a
        // double-click must not pick whatever window lands under the mouse.
        if SOURCES_SHOWN.with(|t| t.get()).is_some_and(|t| t.elapsed() < PICK_GUARD) {
            return;
        }
        s.set_picking_source(false);
        s.set_sources(ModelRc::default());
        Some(UiCommand::PickSource(id.to_string()))
    });
    #[cfg(any(windows, target_os = "macos"))]
    on!(on_cancel_source_pick, (), |app, s| {
        s.set_picking_source(false);
        s.set_sources(ModelRc::default());
        Some(UiCommand::CancelSourcePick)
    });
    on!(on_stop_share, (), |app, s| Some(UiCommand::StopShare));
    on!(on_watch, (channel, id), |app, s| {
        // A live member is also a shortcut back to the video view.
        s.set_add_server_open(false);
        s.set_settings_open(false);
        if s.get_picking_audio() {
            s.invoke_cancel_audio_pick();
        }
        #[cfg(any(windows, target_os = "macos"))]
        if s.get_picking_source() {
            s.invoke_cancel_source_pick();
        }
        if !s.get_joining().is_empty() {
            if s.get_joining() == channel {
                s.set_watch_after_join(id);
            }
            return;
        }
        if s.get_current_channel() != channel {
            s.set_watch_after_join(id);
            s.invoke_join_channel(channel);
            return;
        }
        // Already watched: focus it (with several streams) instead.
        match stream_index(&s, &id) {
            None => Some(UiCommand::Watch(id.to_string())),
            Some(i) => {
                if s.get_streams().row_count() > 1 {
                    s.set_focused(i as i32);
                }
                None
            }
        }
    });
    on!(on_stop_stream, (id), |app, s| {
        remove_stream(&app, &id);
        Some(UiCommand::Unwatch(id.to_string()))
    });
    on!(on_stream_volume_changed, (id, v), |app, s| {
        let streams = s.get_streams();
        if let Some(i) = stream_index(&s, &id)
            && let Some(mut row) = streams.row_data(i)
        {
            row.volume = v;
            streams.set_row_data(i, row);
        }
        Some(UiCommand::SetStreamVolume { id: id.to_string(), volume: v / 100.0 })
    });
    on!(on_toggle_fullscreen, (), |app, s| {
        set_fullscreen(&app, !s.get_fullscreen());
        None
    });
    on!(on_set_quality, (i), |app, s| {
        crate::real::save_quality(i);
        Some(UiCommand::SetQuality(Quality::from_index(i)))
    });
    on!(on_set_sounds, (on), |app, s| {
        media::NotificationSound::set_enabled(on);
        crate::real::save_sounds(on);
        None
    });
    on!(on_set_bitrate, (i), |app, s| {
        crate::real::save_bitrate(i);
        Some(UiCommand::SetBitrate(Bitrate::from_index(i)))
    });
    on!(on_set_manual_window_audio, (on), |app, s| Some(UiCommand::SetManualWindowAudio(on)));
    on!(on_set_encoder, (i), |app, s| Some(UiCommand::SetEncoder(encoder_from_index(i))));
    on!(on_set_hw_decode, (on), |app, s| {
        media::set_hw_decode(on);
        crate::real::save_hw_decode(on);
        None
    });
    on!(on_set_gpu_capture, (on), |app, s| {
        #[cfg(target_os = "linux")]
        capture::set_gpu_capture(on);
        crate::real::save_gpu_capture(on);
        None
    });
    on!(on_set_language, (i), |app, s| {
        crate::i18n::apply(i);
        crate::real::save_language(i);
        None
    });
    on!(on_watch_visibility, (v), |app, s| Some(UiCommand::SetWatchVisible(v)));
    on!(on_set_preview, (on), |app, s| {
        if !on {
            s.set_preview_frame(Image::default());
        }
        Some(UiCommand::SetPreview(on))
    });
    on!(on_logout, (), |app, s| {
        s.set_watch_after_join(SharedString::new());
        Some(UiCommand::Logout)
    });

    // Tile sizes: the backend ignores repeated ones.
    on!(on_tile_resized, (id, w, h), |app, s| {
        let size = (w.round().max(0.0) as u32, h.round().max(0.0) as u32);
        (size.0 > 0 && size.1 > 0).then(|| UiCommand::TileSize { id: id.to_string(), width: size.0, height: size.1 })
    });
    // Deduplicate preview-size reports (layout can fire width and height changes separately).
    let last = Rc::new(Cell::new((0u32, 0u32)));
    on!(on_preview_resized, (w, h), |app, s| {
        let size = (w.round().max(0.0) as u32, h.round().max(0.0) as u32);
        (size.0 > 0 && size.1 > 0 && last.replace(size) != size)
            .then_some(UiCommand::PreviewSize { width: size.0, height: size.1 })
    });
}

pub fn apply(app: &AppWindow, ev: BackendEvent) {
    let s = app.global::<UiState>();
    match ev {
        BackendEvent::BrowserLoginCode { code, url } => {
            s.set_login_busy(false);
            s.set_login_code(code.into());
            s.set_login_stage(LoginStage::Browser);
            if !url.is_empty() {
                open_url(&url);
            }
        }
        BackendEvent::MfaRequired => {
            s.set_login_busy(false);
            s.set_login_stage(LoginStage::Mfa);
        }
        BackendEvent::LoginError(e) => {
            s.set_login_busy(false);
            s.set_connecting(false);
            if s.get_login_stage() == LoginStage::Browser {
                s.set_login_stage(LoginStage::Start);
            }
            s.set_login_error(e.into());
        }
        BackendEvent::LoggedIn { user_name } => {
            s.set_login_busy(false);
            s.set_login_error(SharedString::new());
            s.set_login_stage(LoginStage::Start);
            s.set_user_name(user_name.into());
            s.set_logged_in(true);
            s.set_connecting(false);
        }
        BackendEvent::LoggedOut => {
            end_watch(app);
            s.set_logged_in(false);
            s.set_appearance_open(false);
            s.set_patch_notes_open(false);
            s.set_settings_open(false);
            s.set_picking_audio(false);
            s.set_picking_source(false);
            s.set_sources(ModelRc::default());
            s.set_sharing(false);
            s.set_preview_frame(Image::default());
            s.set_current_channel(SharedString::new());
            finish_join(&s);
            s.set_selected_guild(SharedString::new());
            s.set_selected_guild_name(SharedString::new());
            s.set_guilds(ModelRc::default());
            s.set_add_server_open(false);
            s.set_add_server_busy(false);
            s.set_add_server_error(SharedString::new());
            s.set_channels(ModelRc::default());
            s.set_error_text(SharedString::new());
        }
        BackendEvent::Guilds(guilds) => {
            let items: Vec<GuildItem> = guilds
                .into_iter()
                .map(|g| GuildItem { initials: initials(&g.name).into(), id: g.id.into(), name: g.name.into() })
                .collect();
            s.set_guilds(ModelRc::new(VecModel::from(items)));
            refresh_guild_name(&s);
        }
        BackendEvent::GuildAdded => {
            s.set_add_server_busy(false);
            s.set_add_server_error(SharedString::new());
            s.set_add_server_open(false);
        }
        BackendEvent::GuildAddFailed(e) => {
            s.set_add_server_busy(false);
            s.set_add_server_error(e.into());
        }
        BackendEvent::Channels { guild_id, channels } => {
            set_viewers(&s, &channels);
            // Unchanged lists are common (voice state refreshes): keep the rows instead of
            // rebuilding and repainting the whole panel.
            if s.get_selected_guild() != guild_id.as_str() || !same_channels(&s.get_channels(), &channels) {
                s.set_selected_guild(guild_id.into());
                s.set_channels(channel_model(channels));
                mark_watched(&s);
                mark_joining(&s);
            }
            refresh_guild_name(&s);
        }
        BackendEvent::Joined { channel_id, channel_name } => {
            let pending = s.get_watch_after_join();
            let requested = s.get_joining() == channel_id.as_str();
            s.set_current_channel(channel_id.into());
            s.set_current_channel_name(channel_name.into());
            finish_join(&s);
            if requested && !pending.is_empty() {
                s.invoke_watch(s.get_current_channel(), pending);
            }
        }
        BackendEvent::Left => {
            end_watch(app);
            finish_join(&s);
            s.set_current_channel(SharedString::new());
            s.set_sharing(false);
            s.set_preview_frame(Image::default());
            s.set_picking_audio(false);
            s.set_picking_source(false);
            s.set_sources(ModelRc::default());
        }
        BackendEvent::JoinRejected(error) => {
            finish_join(&s);
            s.set_error_text(error.into());
        }
        BackendEvent::AudioApps(apps) => {
            let items: Vec<AudioAppItem> =
                apps.into_iter().map(|a| AudioAppItem { pid: a.pid as i32, name: a.name.into(), selected: false }).collect();
            s.set_selected_audio_count(0);
            s.set_audio_apps(ModelRc::new(VecModel::from(items)));
            s.set_settings_open(false);
            s.set_picking_audio(true);
        }
        #[cfg(any(windows, target_os = "macos"))]
        BackendEvent::Sources { title, screens, sources } => {
            let items: Vec<SourceItem> =
                sources.into_iter().map(|x| SourceItem { id: x.id.into(), title: x.title.into(), preview_pending: screens, ..Default::default() }).collect();
            s.set_screen_sources(screens);
            s.set_sources(ModelRc::new(VecModel::from(items)));
            s.set_source_title(title.into());
            s.set_settings_open(false);
            s.set_picking_source(true);
            SOURCES_SHOWN.with(|t| t.set(Some(std::time::Instant::now())));
        }
        #[cfg(any(windows, target_os = "macos"))]
        BackendEvent::SourcePreview { id, frame } => {
            if s.get_picking_source() {
                let sources = s.get_sources();
                if let Some((row, mut source)) = sources.iter().enumerate().find(|(_, source)| source.id == id.as_str()) {
                    source.preview_pending = false;
                    if let Some(frame) = frame {
                        source.preview = Image::from_rgba8(frame);
                        source.has_preview = true;
                    }
                    sources.set_row_data(row, source);
                }
            }
        }
        BackendEvent::ShareStarted { status } => {
            if !s.get_sharing() {
                media::NotificationSound::StreamStarted.play();
            }
            s.set_share_status(status.into());
            s.set_sharing(true);
        }
        BackendEvent::ShareStatus(status) => s.set_share_status(status.into()),
        BackendEvent::ShareStopped => {
            if s.get_sharing() {
                media::NotificationSound::StreamStopped.play();
            }
            s.set_sharing(false);
            s.set_share_viewers(SharedString::new());
            SHARE_VIEWERS.with_borrow_mut(Vec::clear);
            s.set_preview_frame(Image::default());
        }
        BackendEvent::WatchStarted { user_id, name, volume } => {
            if stream_index(&s, &user_id).is_some() {
                return;
            }
            if s.get_streams().row_count() == 0 {
                s.set_streams(ModelRc::new(VecModel::<StreamItem>::default()));
                start_visibility_timer(app);
            }
            let streams = s.get_streams();
            let Some(model) = streams.as_any().downcast_ref::<VecModel<StreamItem>>() else { return };
            model.push(StreamItem {
                id: user_id.into(),
                name: name.into(),
                frame: Image::default(),
                info: SharedString::new(),
                warning: SharedString::new(),
                viewers: SharedString::new(),
                volume: volume * 100.0,
            });
            s.set_settings_open(false);
            mark_watched(&s);
        }
        BackendEvent::WatchEnded { user_id } => remove_stream(app, &user_id),
        BackendEvent::WatchStats { user_id, width, height, fps, quality } => {
            let streams = s.get_streams();
            let Some(i) = stream_index(&s, &user_id) else { return };
            let Some(mut row) = streams.row_data(i) else { return };
            row.info = format!("{width}×{height} · {fps} fps").into();
            row.warning = match quality {
                media::StreamQuality::Good => SharedString::new(),
                media::StreamQuality::Low => tr!("Low quality from the streamer").into(),
                media::StreamQuality::Unstable => tr!("Unstable connection").into(),
            };
            streams.set_row_data(i, row);
        }
        BackendEvent::Error(e) => {
            s.set_login_busy(false);
            if !s.get_joining().is_empty() {
                finish_join(&s);
            }
            s.set_error_text(e.into());
        }
    }
}

/// Called on the UI thread with the latest decoded frame of stream `id`; the buffer is moved, not copied.
pub fn show_frame(app: &AppWindow, id: &str, buf: SharedPixelBuffer<Rgba8Pixel>) {
    let s = app.global::<UiState>();
    let streams = s.get_streams();
    let Some(i) = stream_index(&s, id) else { return };
    if let Some(mut row) = streams.row_data(i) {
        row.frame = Image::from_rgba8(buf);
        streams.set_row_data(i, row);
    }
}

fn stream_index(s: &UiState, id: &str) -> Option<usize> {
    s.get_streams().iter().position(|t| t.id == id)
}

/// Removes a stream's tile; the last one closes the watch view.
fn remove_stream(app: &AppWindow, id: &str) {
    let s = app.global::<UiState>();
    let Some(i) = stream_index(&s, id) else { return };
    let streams = s.get_streams();
    if streams.row_count() == 1 {
        return end_watch(app);
    }
    if let Some(model) = streams.as_any().downcast_ref::<VecModel<StreamItem>>() {
        model.remove(i);
    }
    let f = s.get_focused();
    if f == i as i32 || streams.row_count() < 2 {
        s.set_focused(-1);
    } else if f > i as i32 {
        s.set_focused(f - 1);
    }
    mark_watched(&s);
}

fn finish_join(s: &UiState) {
    s.set_joining(SharedString::new());
    s.set_watch_after_join(SharedString::new());
    mark_joining(s);
}

/// Our own row in the channel being joined: greyed out, added if the server has not reported
/// it yet; removed (placeholder) or back to normal elsewhere.
fn mark_joining(s: &UiState) {
    let joining = s.get_joining();
    for ch in s.get_channels().iter() {
        let here = !joining.is_empty() && ch.id == joining;
        let Some(members) = ch.members.as_any().downcast_ref::<VecModel<MemberItem>>() else { continue };
        let mut has_me = false;
        let mut i = 0;
        while i < members.row_count() {
            let mut m = members.row_data(i).expect("in range");
            if m.me && m.id.is_empty() && !here {
                members.remove(i); // placeholder
                continue;
            }
            has_me |= m.me;
            if m.me && m.connecting != here {
                m.connecting = here;
                members.set_row_data(i, m);
            }
            i += 1;
        }
        if here && !has_me {
            let name = s.get_user_name();
            members.push(MemberItem { id: SharedString::new(), name, live: false, me: true, watched: false, connecting: true });
        }
    }
}

/// Who watches each watched stream and our own share. Members of other guilds keep their
/// last value.
fn set_viewers(s: &UiState, channels: &[ChannelInfo]) {
    let streams = s.get_streams();
    for m in channels.iter().flat_map(|c| &c.members) {
        let names = SharedString::from(m.viewers.join(", "));
        if m.me && m.live {
            viewer_sounds(&m.viewers);
            if s.get_share_viewers() != names {
                s.set_share_viewers(names.clone());
            }
        }
        if let Some(i) = stream_index(s, &m.id)
            && let Some(mut row) = streams.row_data(i)
            && row.viewers != names
        {
            row.viewers = names;
            streams.set_row_data(i, row);
        }
    }
}

thread_local! {
    /// Who watched our share at the last update (for the viewer joined/left sounds).
    static SHARE_VIEWERS: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
}

/// Plays the viewer joined/left sound when someone starts or stops watching our share.
fn viewer_sounds(now: &[String]) {
    SHARE_VIEWERS.with_borrow_mut(|before| {
        if now.iter().any(|v| !before.contains(v)) {
            media::NotificationSound::ViewerJoined.play();
        } else if before.iter().any(|v| !now.contains(v)) {
            media::NotificationSound::ViewerLeft.play();
        }
        *before = now.to_vec();
    });
}

/// Highlights the watched members in the channel list.
fn mark_watched(s: &UiState) {
    let streams = s.get_streams();
    for ch in s.get_channels().iter() {
        for (i, mut m) in ch.members.iter().enumerate() {
            let watched = streams.iter().any(|t| t.id == m.id);
            if m.watched != watched {
                m.watched = watched;
                ch.members.set_row_data(i, m);
            }
        }
    }
}

/// Like [`show_frame`], for the self-preview of our own share.
pub fn show_preview(app: &AppWindow, buf: SharedPixelBuffer<Rgba8Pixel>) {
    let s = app.global::<UiState>();
    if s.get_sharing() && s.get_preview() {
        s.set_preview_frame(Image::from_rgba8(buf));
    }
}

/// Clicks on the source picker this soon after it appeared are ignored (see `on_pick_source`).
#[cfg(any(windows, target_os = "macos"))]
const PICK_GUARD: Duration = Duration::from_millis(500);

#[cfg(any(windows, target_os = "macos"))]
thread_local! {
    /// When the source picker was last shown.
    static SOURCES_SHOWN: Cell<Option<std::time::Instant>> = const { Cell::new(None) };
}

thread_local! {
    /// Runs while watching: reports whether the video view can be seen.
    static VISIBILITY_TIMER: RefCell<Option<Timer>> = const { RefCell::new(None) };
}

/// Polls (2 Hz, only while watching) whether the watch view is covered by settings or a
/// picker, or the window is minimized (where the platform reports it), and tells the backend
/// on changes so it can pause the video.
fn start_visibility_timer(app: &AppWindow) {
    let weak = app.as_weak();
    let last = Cell::new(true);
    let timer = Timer::default();
    timer.start(TimerMode::Repeated, Duration::from_millis(500), move || {
        let Some(app) = weak.upgrade() else { return };
        let s = app.global::<UiState>();
        let covered = s.get_settings_open() || s.get_picking_audio() || s.get_picking_source();
        let visible = !covered && !app.window().is_minimized();
        if last.replace(visible) != visible {
            s.invoke_watch_visibility(visible);
        }
    });
    VISIBILITY_TIMER.with(|t| *t.borrow_mut() = Some(timer));
}

fn end_watch(app: &AppWindow) {
    VISIBILITY_TIMER.with(|t| t.borrow_mut().take());
    let s = app.global::<UiState>();
    s.set_streams(ModelRc::new(VecModel::<StreamItem>::default()));
    s.set_focused(-1);
    mark_watched(&s);
    set_fullscreen(app, false);
}

fn set_fullscreen(app: &AppWindow, on: bool) {
    app.global::<UiState>().set_fullscreen(on);
    app.window().set_fullscreen(on);
}

fn same_channels(old: &ModelRc<ChannelItem>, new: &[ChannelInfo]) -> bool {
    old.row_count() == new.len()
        && old.iter().zip(new).all(|(o, n)| {
            o.id == n.id.as_str()
                && o.name == n.name.as_str()
                && o.members.row_count() == n.members.len()
                && o.members.iter().zip(&n.members).all(|(a, b)| {
                    a.id == b.id.as_str() && a.name == b.name.as_str() && a.live == b.live && a.me == b.me
                })
        })
}

fn channel_model(channels: Vec<ChannelInfo>) -> ModelRc<ChannelItem> {
    let items: Vec<ChannelItem> = channels
        .into_iter()
        .map(|c| {
            let members: Vec<MemberItem> = c
                .members
                .into_iter()
                .map(|m| MemberItem { id: m.id.into(), name: m.name.into(), live: m.live, me: m.me, watched: false, connecting: false })
                .collect();
            ChannelItem { id: c.id.into(), name: c.name.into(), members: ModelRc::new(VecModel::from(members)) }
        })
        .collect();
    ModelRc::new(VecModel::from(items))
}

fn refresh_guild_name(s: &UiState) {
    let id = s.get_selected_guild();
    let name = s.get_guilds().iter().find(|g| g.id == id).map(|g| g.name).unwrap_or_default();
    s.set_selected_guild_name(name);
}

fn initials(name: &str) -> String {
    name.split_whitespace().filter_map(|w| w.chars().next()).take(2).flat_map(char::to_uppercase).collect()
}

#[cfg(windows)]
pub fn open_url(url: &str) {
    // ShellExecute hands the URL to the default browser. (`explorer <url>` opens File Explorer
    // instead on some systems, e.g. when the URL has a query string.)
    use windows::Win32::UI::Shell::ShellExecuteW;
    use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
    use windows::core::{HSTRING, PCWSTR, w};
    // SAFETY: all string arguments are valid NUL-terminated wide strings for the call's duration.
    let r = unsafe { ShellExecuteW(None, w!("open"), &HSTRING::from(url), PCWSTR::null(), PCWSTR::null(), SW_SHOWNORMAL) };
    if r.0 as isize <= 32 {
        eprintln!("could not open browser (ShellExecute error {}); open {url} manually", r.0 as isize);
    }
}

#[cfg(not(windows))]
pub fn open_url(url: &str) {
    let command = if cfg!(target_os = "macos") { "open" } else { "xdg-open" };
    match std::process::Command::new(command).arg(url).spawn() {
        // Reap the child so it does not linger as a zombie.
        Ok(mut child) => drop(std::thread::spawn(move || child.wait())),
        Err(e) => eprintln!("could not open browser: {e}; open {url} manually"),
    }
}

#[cfg(test)]
mod tests {
    use std::rc::Rc;

    use slint::platform::software_renderer::{MinimalSoftwareWindow, RepaintBufferType};
    use slint::platform::{Platform, WindowAdapter};
    use slint::{PhysicalSize, Rgb8Pixel};

    use super::*;
    use crate::backend::{GuildInfo, MemberInfo};
    use crate::mock::{fit_16_9, test_pattern};

    struct Offscreen(Rc<MinimalSoftwareWindow>);
    impl Platform for Offscreen {
        fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, slint::PlatformError> {
            Ok(self.0.clone())
        }
    }

    #[test]
    fn live_row_joins_then_watches_once_and_preserves_same_channel_focus() {
        use slint::platform::{PointerEventButton, WindowEvent};
        let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
        window.set_size(PhysicalSize::new(960, 600));
        slint::platform::set_platform(Box::new(Offscreen(window.clone()))).unwrap();
        let app = AppWindow::new().unwrap();
        let (tx, mut commands) = tokio::sync::mpsc::unbounded_channel();
        install(&app, tx);
        let s = app.global::<UiState>();
        apply(&app, BackendEvent::LoggedIn { user_name: "Bob".into() });
        apply(&app, BackendEvent::Channels {
            guild_id: "g".into(),
            channels: vec![ChannelInfo {
                id: "c".into(), name: "General".into(),
                members: vec![MemberInfo {
                    id: "alice".into(), name: "Alice".into(), live: true, me: false, viewers: vec![],
                }],
            }],
        });
        app.show().unwrap();
        slint::platform::update_timers_and_animations();
        window.draw_if_needed(|r| { r.render(&mut vec![Rgb8Pixel::default(); 960 * 600], 960); });
        let position = slint::LogicalPosition::new(120.0, 147.0);
        window.dispatch_event(WindowEvent::PointerMoved { position });
        window.dispatch_event(WindowEvent::PointerPressed { position, button: PointerEventButton::Left });
        window.dispatch_event(WindowEvent::PointerReleased { position, button: PointerEventButton::Left });
        slint::platform::update_timers_and_animations();
        assert!(matches!(commands.try_recv(), Ok(UiCommand::Join { guild_id, channel_id }) if guild_id == "g" && channel_id == "c"));
        s.invoke_watch("c".into(), "alice".into());
        assert!(commands.try_recv().is_err());
        let joined = || apply(&app, BackendEvent::Joined { channel_id: "c".into(), channel_name: "General".into() });
        joined();
        assert!(matches!(commands.try_recv(), Ok(UiCommand::Watch(id)) if id == "alice"));
        joined();
        assert!(commands.try_recv().is_err());
        s.invoke_watch("c".into(), "carol".into());
        assert!(matches!(commands.try_recv(), Ok(UiCommand::Watch(id)) if id == "carol"));
        for id in ["alice", "carol"] {
            apply(&app, BackendEvent::WatchStarted { user_id: id.into(), name: id.into(), volume: 1.0 });
        }
        s.invoke_watch("c".into(), "carol".into());
        assert_eq!(s.get_focused(), 1);
        assert!(commands.try_recv().is_err());
    }

    #[test]
    fn failed_or_unrelated_join_never_replays_a_live_click() {
        let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
        slint::platform::set_platform(Box::new(Offscreen(window))).unwrap();
        let app = AppWindow::new().unwrap();
        let (tx, mut commands) = tokio::sync::mpsc::unbounded_channel();
        install(&app, tx);
        let s = app.global::<UiState>();
        s.set_selected_guild("g".into());
        for event in [
            BackendEvent::JoinRejected("denied".into()),
            BackendEvent::Left,
            BackendEvent::Error("timeout".into()),
            BackendEvent::Joined { channel_id: "other".into(), channel_name: "Other".into() },
            BackendEvent::LoggedOut,
        ] {
            s.set_current_channel("old".into());
            s.invoke_watch("new".into(), "alice".into());
            assert!(matches!(commands.try_recv(), Ok(UiCommand::Join { channel_id, .. }) if channel_id == "new"));
            apply(&app, event);
            assert!(s.get_watch_after_join().is_empty());
            s.invoke_join_channel("new".into());
            assert!(matches!(commands.try_recv(), Ok(UiCommand::Join { .. })));
            apply(&app, BackendEvent::Joined { channel_id: "new".into(), channel_name: "New".into() });
            assert!(commands.try_recv().is_err());
        }
    }

    #[test]
    fn display_scale_changes_resize_video_and_preview_at_constant_logical_size() {
        let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
        slint::platform::set_platform(Box::new(Offscreen(window.clone()))).unwrap();
        let app = AppWindow::new().unwrap();
        let (tx, mut commands) = tokio::sync::mpsc::unbounded_channel();
        install(&app, tx);
        apply(&app, BackendEvent::LoggedIn { user_name: "Bob".into() });
        apply(&app, BackendEvent::WatchStarted { user_id: "a".into(), name: "Alice".into(), volume: 1.0 });
        app.global::<UiState>().set_preview(true);
        app.global::<UiState>().set_sharing(true);
        app.show().unwrap();
        for scale in [2, 1, 2] {
            window.dispatch_event(slint::platform::WindowEvent::ScaleFactorChanged { scale_factor: scale as f32 });
            let (w, h) = (960 * scale, 600 * scale);
            window.set_size(PhysicalSize::new(w, h));
            slint::platform::update_timers_and_animations();
            let mut buf = vec![Rgb8Pixel::default(); (w * h) as usize];
            window.draw_if_needed(|r| { r.render(&mut buf, w as usize); });
            slint::platform::update_timers_and_animations();
            let (mut tile, mut preview) = (None, None);
            while let Ok(cmd) = commands.try_recv() {
                match cmd {
                    UiCommand::TileSize { width, height, .. } => tile = Some((width, height)),
                    UiCommand::PreviewSize { width, height } => preview = Some((width, height)),
                    _ => {}
                }
            }
            assert_eq!(tile, Some(((960 - 64 - 232) * scale, h)));
            assert_eq!(preview, Some((240 * scale, 135 * scale)));
        }
    }

    #[test]
    fn audio_picker_sends_only_checked_apps_on_confirmation() {
        let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
        slint::platform::set_platform(Box::new(Offscreen(window))).unwrap();
        let app = AppWindow::new().unwrap();
        let (tx, mut commands) = tokio::sync::mpsc::unbounded_channel();
        install(&app, tx);
        let show_audio_choices = || {
            apply(&app, BackendEvent::AudioApps(
                [10, 20, 30].into_iter().map(|pid| crate::backend::AudioAppInfo {
                    pid, name: format!("App {pid}"),
                }).collect(),
            ));
        };
        let state = app.global::<UiState>();
        show_audio_choices();
        state.invoke_toggle_audio_app(0, true);
        state.invoke_toggle_audio_app(1, true);
        state.invoke_toggle_audio_app(0, false);
        state.invoke_toggle_audio_app(2, true);
        assert_eq!(state.get_selected_audio_count(), 2);
        assert!(commands.try_recv().is_err());

        state.invoke_pick_audio(0);
        assert!(matches!(commands.try_recv(), Ok(UiCommand::ShareWindowAudio(
            AudioChoice::Apps(pids)
        )) if pids == [20, 30]));
        assert!(!state.get_picking_audio());

        show_audio_choices();
        assert_eq!(state.get_selected_audio_count(), 0);
        assert!(state.get_audio_apps().iter().all(|app| !app.selected));
    }

    #[cfg(any(windows, target_os = "macos"))]
    #[test]
    fn source_picker_matches_previews_to_monitors_and_clears_them_on_cancel() {
        let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
        slint::platform::set_platform(Box::new(Offscreen(window))).unwrap();
        let app = AppWindow::new().unwrap();
        let (tx, mut commands) = tokio::sync::mpsc::unbounded_channel();
        install(&app, tx);
        let state = app.global::<UiState>();
        apply(&app, BackendEvent::Sources {
            title: "Select a screen".into(),
            screens: true,
            sources: ["one", "two"].into_iter().map(|id| crate::backend::SourceInfo {
                id: id.into(), title: format!("Screen {id}"),
            }).collect(),
        });
        apply(&app, BackendEvent::SourcePreview {
            id: "two".into(),
            frame: Some(SharedPixelBuffer::new(16, 9)),
        });
        let sources = state.get_sources();
        assert!(sources.row_data(0).unwrap().preview_pending);
        assert!(sources.row_data(1).unwrap().has_preview);
        assert!(!sources.row_data(1).unwrap().preview_pending);

        state.invoke_cancel_source_pick();
        assert!(matches!(commands.try_recv(), Ok(UiCommand::CancelSourcePick)));
        assert_eq!(state.get_sources().row_count(), 0);
    }

    /// Renders the "watching" state offscreen: `cargo test -p fluxshare -- --ignored screenshot`.
    /// `SCREENSHOT_LANG=pt` renders it in Portuguese to target/ui-pt.png instead of docs/ui.png.
    #[test]
    #[ignore]
    fn screenshot() {
        let (w, h) = (960u32, 600u32);
        let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
        window.set_size(PhysicalSize::new(w, h));
        slint::platform::set_platform(Box::new(Offscreen(window.clone()))).unwrap();

        let app = AppWindow::new().unwrap();
        let (tx, mut cmds) = tokio::sync::mpsc::unbounded_channel();
        install(&app, tx);
        let pt = std::env::var("SCREENSHOT_LANG").is_ok_and(|l| l == "pt");
        crate::i18n::apply(if pt { 2 } else { 1 });
        let m = |id: &str, name: &str, live, me| MemberInfo { id: id.into(), name: name.into(), live, me, viewers: vec!["Bob".into()] };
        let ch = |id: &str, name: &str, members| ChannelInfo { id: id.into(), name: name.into(), members };
        apply(&app, BackendEvent::LoggedIn { user_name: "theo".into() });
        apply(
            &app,
            BackendEvent::Guilds(
                ["Rust Gamers", "Fluxer HQ", "Movie Night"]
                    .iter()
                    .enumerate()
                    .map(|(i, n)| GuildInfo { id: format!("g{i}"), name: n.to_string() })
                    .collect(),
            ),
        );
        let channels = vec![
            ch("c1", "General", vec![m("u1", "Alice", true, false), m("u2", "Bob", false, false), m("u6", "Frank", true, false), m("me", "theo", true, true)]),
            ch("c2", "Gaming", vec![m("u3", "Carol", true, false)]),
            ch("c3", "AFK", vec![]),
        ];
        let send_channels = || apply(&app, BackendEvent::Channels { guild_id: "g0".into(), channels: channels.clone() });
        send_channels();
        apply(&app, BackendEvent::Joined { channel_id: "c1".into(), channel_name: "General".into() });
        apply(&app, BackendEvent::ShareStarted { status: "1920×1080 · 30 fps".into() });
        apply(&app, BackendEvent::WatchStarted { user_id: "u1".into(), name: "Alice".into(), volume: 1.0 });
        send_channels();
        let frame = |t| {
            let (fw, fh) = fit_16_9((w - 64 - 240, h));
            let mut frame = SharedPixelBuffer::<Rgba8Pixel>::new(fw, fh);
            test_pattern(frame.make_mut_bytes(), fw, fh, t);
            frame
        };
        show_frame(&app, "u1", frame(40));
        app.show().unwrap();

        let render = |path: &str| {
            let mut buf = vec![Rgb8Pixel::default(); (w * h) as usize];
            slint::platform::update_timers_and_animations();
            window.request_redraw();
            window.draw_if_needed(|r| {
                r.render(&mut buf, w as usize);
            });
            let mut enc = png::Encoder::new(std::fs::File::create(path).unwrap(), w, h);
            enc.set_color(png::ColorType::Rgb);
            let bytes: Vec<u8> = buf.iter().flat_map(|p| [p.r, p.g, p.b]).collect();
            enc.write_header().unwrap().write_image_data(&bytes).unwrap();
        };
        let target = concat!(env!("CARGO_MANIFEST_DIR"), "/../target");
        render(&if pt { format!("{target}/ui-pt.png") } else { concat!(env!("CARGO_MANIFEST_DIR"), "/../docs/ui.png").into() });

        // Several streams (target/ui-grid.png, ui-focused.png, ui-overlay.png; -pt suffix in Portuguese).
        let sfx = if pt { "-pt" } else { "" };
        for (id, name, t) in [("u6", "Frank", 90), ("u3", "Carol", 140)] {
            apply(&app, BackendEvent::WatchStarted { user_id: id.into(), name: name.into(), volume: 0.6 });
            show_frame(&app, id, frame(t));
        }
        send_channels();
        for id in ["u1", "u6", "u3"] {
            let quality = if id == "u6" { media::StreamQuality::Low } else { media::StreamQuality::Good };
            apply(&app, BackendEvent::WatchStats { user_id: id.into(), width: 1920, height: 1080, fps: 30, quality });
        }
        render(&format!("{target}/ui-grid{sfx}.png"));
        app.global::<UiState>().set_focused(1);
        render(&format!("{target}/ui-focused{sfx}.png"));
        // Hover the large tile.
        let at = slint::LogicalPosition::new(500.0, 150.0);
        window.dispatch_event(slint::platform::WindowEvent::PointerMoved { position: at });
        render(&format!("{target}/ui-overlay{sfx}.png"));
        assert_eq!(app.global::<UiState>().get_share_viewers(), "Bob");
        assert!(app.global::<UiState>().get_streams().iter().all(|t| t.viewers == "Bob"));
        // Clicking the volume slider must not change the focus; "Stop watching" removes that tile only.
        let click = |x: f32, y: f32| {
            use slint::platform::{PointerEventButton, WindowEvent};
            let position = slint::LogicalPosition::new(x, y);
            window.dispatch_event(WindowEvent::PointerMoved { position });
            window.dispatch_event(WindowEvent::PointerPressed { position, button: PointerEventButton::Left });
            window.dispatch_event(WindowEvent::PointerReleased { position, button: PointerEventButton::Left });
            slint::platform::update_timers_and_animations();
        };
        let s = app.global::<UiState>();
        while cmds.try_recv().is_ok() {}
        click(440.0, 456.0);
        assert_eq!(s.get_focused(), 1);
        assert!(matches!(cmds.try_recv(), Ok(UiCommand::SetStreamVolume { id, volume }) if id == "u6" && volume > 0.7));
        click(938.0, 22.0);
        assert!(matches!(cmds.try_recv(), Ok(UiCommand::Unwatch(id)) if id == "u6"));
        assert_eq!(s.get_streams().row_count(), 2);
        assert_eq!(s.get_focused(), -1);
        assert!(s.get_streams().iter().all(|t| t.id != "u6"));

        // Dragging the first server one slot down moves it before the third
        // (target/ui-drag.png mid-drag); a plain click still selects.
        {
            use slint::platform::{PointerEventButton, WindowEvent};
            let at = |y: f32| slint::LogicalPosition::new(32.0, y);
            while cmds.try_recv().is_ok() {}
            window.dispatch_event(WindowEvent::PointerMoved { position: at(32.0) });
            window.dispatch_event(WindowEvent::PointerPressed { position: at(32.0), button: PointerEventButton::Left });
            for y in [50.0, 80.0, 94.0] {
                window.dispatch_event(WindowEvent::PointerMoved { position: at(y) });
            }
            render(&format!("{target}/ui-drag{sfx}.png"));
            window.dispatch_event(WindowEvent::PointerReleased { position: at(94.0), button: PointerEventButton::Left });
            let cmd = cmds.try_recv();
            assert!(matches!(&cmd, Ok(UiCommand::MoveGuild { id, before: Some(b) }) if id == "g0" && b == "g2"), "{cmd:?}");
            assert!(cmds.try_recv().is_err(), "a drag is not a click");
            click(32.0, 84.0);
            assert!(matches!(cmds.try_recv(), Ok(UiCommand::SelectGuild(id)) if id == "g1"));
        }
        // "+" panel (target/ui-add-server.png, ui-add-server-error.png).
        s.set_add_server_open(true);
        render(&format!("{target}/ui-add-server{sfx}.png"));
        s.set_add_server_error("Unknown invite (UNKNOWN_INVITE)".into());
        render(&format!("{target}/ui-add-server-error{sfx}.png"));
        s.set_add_server_open(false);

        // Joining another channel: ourselves listed there at once, greyed out (target/ui-joining.png).
        while cmds.try_recv().is_ok() {}
        s.invoke_join_channel("c2".into());
        assert!(matches!(cmds.try_recv(), Ok(UiCommand::Join { channel_id, .. }) if channel_id == "c2"));
        render(&format!("{target}/ui-joining{sfx}.png"));
        apply(&app, BackendEvent::Left);
        let gaming = s.get_channels().row_data(1).unwrap();
        assert!(gaming.members.iter().all(|m| !m.me), "placeholder removed when the join fails");

        // Startup with a saved token (target/ui-connecting.png).
        s.set_logged_in(false);
        s.set_connecting(true);
        render(&format!("{target}/ui-connecting{sfx}.png"));

        // Login screen and its "How it works" guide (target/ui-login.png, ui-guide.png).
        s.set_connecting(false);
        render(&format!("{target}/ui-login{sfx}.png"));
        s.set_guide_open(true);
        render(&format!("{target}/ui-guide{sfx}.png"));
    }
}
