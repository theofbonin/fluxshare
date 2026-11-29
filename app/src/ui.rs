//! Binds the slint UI to the backend: callbacks -> [`UiCommand`], [`BackendEvent`] -> properties.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::Duration;

use slint::{ComponentHandle, Image, Model, ModelRc, Rgba8Pixel, SharedPixelBuffer, SharedString, Timer, TimerMode, VecModel};
use tokio::sync::mpsc::UnboundedSender;

use crate::backend::{AudioChoice, BackendEvent, ChannelInfo, Quality, UiCommand, encoder_from_index};

slint::include_modules!();

pub fn install(app: &AppWindow, tx: UnboundedSender<UiCommand>) {
    let s = app.global::<UiState>();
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
    on!(on_open_web_app, (), |_app, _s| {
        open_url("https://fluxer.com/app");
        None
    });
    on!(on_create_account, (), |_app, _s| {
        open_url("https://fluxer.com/register");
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
    on!(on_join_channel, (id), |app, s| {
        Some(UiCommand::Join { guild_id: s.get_selected_guild().to_string(), channel_id: id.to_string() })
    });
    on!(on_leave, (), |app, s| Some(UiCommand::Leave));
    on!(on_share_screen, (), |app, s| Some(UiCommand::ShareScreen));
    on!(on_share_window, (), |app, s| Some(UiCommand::ShareWindow));
    on!(on_pick_audio, (pid), |app, s| {
        s.set_picking_audio(false);
        let choice = match pid {
            -2 => AudioChoice::AllApps,
            p => u32::try_from(p).map_or(AudioChoice::None, AudioChoice::App),
        };
        Some(UiCommand::ShareWindowAudio(choice))
    });
    on!(on_cancel_audio_pick, (), |app, s| {
        s.set_picking_audio(false);
        Some(UiCommand::CancelShareWindow)
    });
    #[cfg(windows)]
    on!(on_pick_source, (id), |app, s| {
        // The list appears where the "Share window" button was: the second click of a
        // double-click must not pick whatever window lands under the mouse.
        if SOURCES_SHOWN.with(|t| t.get()).is_some_and(|t| t.elapsed() < PICK_GUARD) {
            return;
        }
        s.set_picking_source(false);
        Some(UiCommand::PickSource(id.to_string()))
    });
    #[cfg(windows)]
    on!(on_cancel_source_pick, (), |app, s| {
        s.set_picking_source(false);
        Some(UiCommand::CancelSourcePick)
    });
    on!(on_stop_share, (), |app, s| Some(UiCommand::StopShare));
    on!(on_watch, (id), |app, s| {
        (s.get_watching() != id).then(|| UiCommand::Watch(id.to_string()))
    });
    on!(on_close_watch, (), |app, s| {
        end_watch(&app);
        Some(UiCommand::StopWatch)
    });
    on!(on_volume_changed, (v), |app, s| Some(UiCommand::SetVolume(v / 100.0)));
    on!(on_toggle_fullscreen, (), |app, s| {
        set_fullscreen(&app, !s.get_fullscreen());
        None
    });
    on!(on_set_quality, (i), |app, s| Some(UiCommand::SetQuality(Quality::from_index(i))));
    on!(on_set_manual_window_audio, (on), |app, s| Some(UiCommand::SetManualWindowAudio(on)));
    on!(on_set_encoder, (i), |app, s| Some(UiCommand::SetEncoder(encoder_from_index(i))));
    on!(on_set_hw_decode, (on), |app, s| {
        media::set_hw_decode(on);
        crate::real::save_hw_decode(on);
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
    on!(on_logout, (), |app, s| Some(UiCommand::Logout));

    // Deduplicate view-size reports (layout can fire width and height changes separately).
    let last = Rc::new(Cell::new((0u32, 0u32)));
    on!(on_view_resized, (w, h), |app, s| {
        let size = (w.round().max(0.0) as u32, h.round().max(0.0) as u32);
        (size.0 > 0 && size.1 > 0 && last.replace(size) != size)
            .then_some(UiCommand::ViewSize { width: size.0, height: size.1 })
    });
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
        }
        BackendEvent::LoggedOut => {
            end_watch(app);
            s.set_logged_in(false);
            s.set_settings_open(false);
            s.set_picking_audio(false);
            s.set_picking_source(false);
            s.set_sharing(false);
            s.set_preview_frame(Image::default());
            s.set_current_channel(SharedString::new());
            s.set_selected_guild(SharedString::new());
            s.set_selected_guild_name(SharedString::new());
            s.set_guilds(ModelRc::default());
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
        BackendEvent::Channels { guild_id, channels } => {
            // Unchanged lists are common (voice state refreshes): keep the rows instead of
            // rebuilding and repainting the whole panel.
            if s.get_selected_guild() != guild_id.as_str() || !same_channels(&s.get_channels(), &channels) {
                s.set_selected_guild(guild_id.into());
                s.set_channels(channel_model(channels));
            }
            refresh_guild_name(&s);
        }
        BackendEvent::Joined { channel_id, channel_name } => {
            s.set_current_channel(channel_id.into());
            s.set_current_channel_name(channel_name.into());
        }
        BackendEvent::Left => {
            end_watch(app);
            s.set_current_channel(SharedString::new());
            s.set_sharing(false);
            s.set_preview_frame(Image::default());
            s.set_picking_audio(false);
            s.set_picking_source(false);
        }
        BackendEvent::AudioApps(apps) => {
            let items: Vec<AudioAppItem> =
                apps.into_iter().map(|a| AudioAppItem { pid: a.pid as i32, name: a.name.into() }).collect();
            s.set_audio_apps(ModelRc::new(VecModel::from(items)));
            s.set_settings_open(false);
            s.set_picking_audio(true);
        }
        #[cfg(windows)]
        BackendEvent::Sources { title, sources } => {
            let items: Vec<SourceItem> =
                sources.into_iter().map(|x| SourceItem { id: x.id.into(), title: x.title.into() }).collect();
            s.set_sources(ModelRc::new(VecModel::from(items)));
            s.set_source_title(title.into());
            s.set_settings_open(false);
            s.set_picking_source(true);
            SOURCES_SHOWN.with(|t| t.set(Some(std::time::Instant::now())));
        }
        BackendEvent::ShareStarted { status } => {
            s.set_share_status(status.into());
            s.set_sharing(true);
        }
        BackendEvent::ShareStatus(status) => s.set_share_status(status.into()),
        BackendEvent::ShareStopped => {
            s.set_sharing(false);
            s.set_preview_frame(Image::default());
        }
        BackendEvent::WatchStarted { user_id, name } => {
            s.set_frame(Image::default());
            s.set_watching_name(name.into());
            s.set_watching(user_id.into());
            s.set_settings_open(false);
            start_visibility_timer(app);
        }
        BackendEvent::WatchEnded => end_watch(app),
        BackendEvent::Error(e) => {
            s.set_login_busy(false);
            s.set_error_text(e.into());
        }
    }
}

/// Called on the UI thread with the latest decoded frame; the buffer is moved, not copied.
pub fn show_frame(app: &AppWindow, buf: SharedPixelBuffer<Rgba8Pixel>) {
    let s = app.global::<UiState>();
    if !s.get_watching().is_empty() {
        s.set_frame(Image::from_rgba8(buf));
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
#[cfg(windows)]
const PICK_GUARD: Duration = Duration::from_millis(500);

#[cfg(windows)]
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
    s.set_watching(SharedString::new());
    s.set_frame(Image::default());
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
                .map(|m| MemberItem { id: m.id.into(), name: m.name.into(), live: m.live, me: m.me })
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
    match std::process::Command::new("xdg-open").arg(url).spawn() {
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
        let pt = std::env::var("SCREENSHOT_LANG").is_ok_and(|l| l == "pt");
        crate::i18n::apply(if pt { 2 } else { 1 });
        let m = |id: &str, name: &str, live, me| MemberInfo { id: id.into(), name: name.into(), live, me };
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
        apply(
            &app,
            BackendEvent::Channels {
                guild_id: "g0".into(),
                channels: vec![
                    ch("c1", "General", vec![m("u1", "Alice", true, false), m("u2", "Bob", false, false), m("me", "theo", true, true)]),
                    ch("c2", "Gaming", vec![m("u3", "Carol", true, false)]),
                    ch("c3", "AFK", vec![]),
                ],
            },
        );
        apply(&app, BackendEvent::Joined { channel_id: "c1".into(), channel_name: "General".into() });
        apply(&app, BackendEvent::ShareStarted { status: "1920×1080 · 30 fps".into() });
        apply(&app, BackendEvent::WatchStarted { user_id: "u1".into(), name: "Alice".into() });
        let (fw, fh) = fit_16_9((w - 64 - 240, h - 44));
        let mut frame = SharedPixelBuffer::<Rgba8Pixel>::new(fw, fh);
        test_pattern(frame.make_mut_bytes(), fw, fh, 40);
        show_frame(&app, frame);
        app.show().unwrap();

        let mut buf = vec![Rgb8Pixel::default(); (w * h) as usize];
        slint::platform::update_timers_and_animations();
        window.draw_if_needed(|r| {
            r.render(&mut buf, w as usize);
        });

        let path = if pt {
            concat!(env!("CARGO_MANIFEST_DIR"), "/../target/ui-pt.png")
        } else {
            concat!(env!("CARGO_MANIFEST_DIR"), "/../docs/ui.png")
        };
        let mut enc = png::Encoder::new(std::fs::File::create(path).unwrap(), w, h);
        enc.set_color(png::ColorType::Rgb);
        let bytes: Vec<u8> = buf.iter().flat_map(|p| [p.r, p.g, p.b]).collect();
        enc.write_header().unwrap().write_image_data(&bytes).unwrap();
    }
}
