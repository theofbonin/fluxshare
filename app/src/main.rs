// Windows release builds: no console window (debug builds keep it for FLUXSHARE_DEBUG logs).
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod appearance;
mod backend;
mod i18n;
mod mock;
mod real;
mod ui;
mod update;

use slint::ComponentHandle;

fn main() -> anyhow::Result<()> {
    media::tune_allocator(); // before any thread or big allocation
    // Before anything touches PipeWire: libwebrtc's weak pw_* stubs shadow libpipewire until loaded.
    media::init_pipewire();
    let level = if std::env::var_os("FLUXSHARE_DEBUG").is_some() { tracing::Level::DEBUG } else { tracing::Level::WARN };
    tracing_subscriber::fmt().with_max_level(level).with_writer(std::io::stderr).init();

    let args: Vec<String> = std::env::args().skip(1).collect();
    let has = |flag: &str| args.iter().any(|a| a == flag);
    let demo = has("--mock-demo");
    let mock = has("--mock") || demo;

    let app = ui::AppWindow::new()?;
    // Matches the .desktop file name, so the dock shows the FluxShare name and icon (Wayland/X11).
    #[cfg(target_os = "linux")]
    slint::set_xdg_app_id("io.github.theofbonin.FluxShare")?;
    let language = real::language_setting();
    i18n::apply(language); // after the window exists (slint), before any text is shown
    app.global::<ui::UiState>().set_language(language);
    #[cfg(target_os = "macos")]
    app.global::<ui::UiState>().set_can_pick_share_audio(mock || capture::audio_available());
    app.global::<ui::UiState>().set_guide_open(!real::guide_seen());
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    ui::install(&app, tx.clone());
    app.global::<ui::UiState>().set_manual_window_audio(real::manual_window_audio());
    app.global::<ui::UiState>().set_preview(real::preview_enabled());
    app.global::<ui::UiState>().set_gpu_encoder_available(media::gpu_encoder_available());
    app.global::<ui::UiState>().set_hw_decode_available(media::hw_decode_available());
    app.global::<ui::UiState>().set_hw_decode(real::hw_decode_setting());
    media::set_hw_decode(real::hw_decode_setting());
    app.global::<ui::UiState>().set_gpu_capture_available(cfg!(target_os = "linux"));
    app.global::<ui::UiState>().set_gpu_capture(real::gpu_capture_setting());
    #[cfg(target_os = "linux")]
    capture::set_gpu_capture(real::gpu_capture_setting());
    app.global::<ui::UiState>().set_sounds(real::sounds_setting());
    media::NotificationSound::set_enabled(real::sounds_setting());
    app.global::<ui::UiState>().set_quality(real::quality_setting());
    app.global::<ui::UiState>().set_bitrate(real::bitrate_setting());
    app.global::<ui::UiState>().set_encoder(backend::encoder_index(real::encoder_setting()));
    // Saved session: show "Connecting…" instead of the login form until the gateway is ready.
    app.global::<ui::UiState>().set_connecting(!mock && fluxer_api::load_token().is_some());
    let sink = backend::UiSink::new(app.as_weak());

    let done = if mock {
        backend::spawn(mock::MockBackend::new(demo), rx, tx.clone(), sink)?.0
    } else {
        let (done, rt) = backend::spawn(real::RealBackend, rx, tx.clone(), sink)?;
        update::start(&app, &rt, tx.clone(), update::enabled(&args));
        done
    };

    // Slint's software renderer breaks when the window moves to a monitor with a different scale
    // (known upstream bug). Pin the scale once the window has its initial one; later monitor
    // changes are then handled as plain resizes.
    if std::env::var_os("SLINT_SCALE_FACTOR").is_none() {
        let weak = app.as_weak();
        slint::Timer::single_shot(std::time::Duration::from_millis(1500), move || {
            if let Some(app) = weak.upgrade() {
                let scale = app.window().scale_factor();
                // SAFETY: only the UI thread touches the environment after startup.
                unsafe { std::env::set_var("SLINT_SCALE_FACTOR", scale.to_string()) };
            }
        });
    }

    app.run()?;
    // Window closed (or quit signal): let the backend leave the call. It bounds this itself
    // (~2 s); never hang on exit.
    let _ = tx.send(backend::UiCommand::Quit);
    let _ = done.recv_timeout(std::time::Duration::from_millis(3000));
    update::relaunch_if_requested();
    Ok(())
}

#[cfg(all(test, target_os = "macos"))]
#[test]
fn webrtc_nsstring_category_is_linked() {
    use std::ffi::{c_char, c_void};

    #[link(name = "objc")]
    unsafe extern "C" {
        fn objc_getClass(name: *const c_char) -> *const c_void;
        fn sel_registerName(name: *const c_char) -> *const c_void;
        fn class_getClassMethod(class: *const c_void, selector: *const c_void) -> *const c_void;
    }

    // SAFETY: the names are C strings. The Objective-C runtime owns the class,
    // selector, and method pointers, which are used only to check registration.
    unsafe {
        let class = objc_getClass(c"NSString".as_ptr());
        assert!(!class.is_null(), "NSString is unavailable");
        let selector = sel_registerName(c"stringForStdString:".as_ptr());
        assert!(
            !class_getClassMethod(class, selector).is_null(),
            "WebRTC's NSString category was omitted from the executable"
        );
    }
}
