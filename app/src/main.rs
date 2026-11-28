mod backend;
mod mock;
mod real;
mod ui;

use slint::ComponentHandle;

fn main() -> anyhow::Result<()> {
    // Before anything touches PipeWire: libwebrtc's weak pw_* stubs shadow libpipewire until loaded.
    media::init_pipewire();
    let level = if std::env::var_os("FLUXSHARE_DEBUG").is_some() { tracing::Level::DEBUG } else { tracing::Level::WARN };
    tracing_subscriber::fmt().with_max_level(level).with_writer(std::io::stderr).init();

    let args: Vec<String> = std::env::args().skip(1).collect();
    let has = |flag: &str| args.iter().any(|a| a == flag);
    let demo = has("--mock-demo");

    let app = ui::AppWindow::new()?;
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    ui::install(&app, tx);
    let sink = backend::UiSink::new(app.as_weak());

    if has("--mock") || demo {
        backend::spawn(mock::MockBackend::new(demo), rx, sink)?;
    } else {
        backend::spawn(real::RealBackend, rx, sink)?;
    }

    app.run()?;
    Ok(())
}
