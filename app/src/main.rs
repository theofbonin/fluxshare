mod backend;
mod mock;
mod ui;

use slint::ComponentHandle;

fn main() -> anyhow::Result<()> {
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
        // Real backend (fluxer-api + media + capture) plugs in here once those crates are ready.
        anyhow::bail!("real backend not wired yet; run with --mock (or --mock-demo)");
    }

    app.run()?;
    Ok(())
}
