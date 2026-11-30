//! Lists apps with audio streams as the window-audio picker sees them.
//! `cargo run -p capture --example audio_apps -- [restore_token]`: with a window share's restore
//! token (or `app:<desktop id>`), also prints the shared window and which listed apps belong to it.

#[cfg(target_os = "linux")]
#[tokio::main(flavor = "current_thread")]
async fn main() -> anyhow::Result<()> {
    let mut apps = capture::list_audio_apps()?;
    capture::add_media_titles(&mut apps).await;
    for a in &apps {
        println!(
            "{:>8}  {:<16} title={:?} launcher={:?} icon={:?}",
            a.pid, a.name, a.title, a.launcher, a.icon_name
        );
    }
    if let Some(token) = std::env::args().nth(1) {
        let win = match token.strip_prefix("app:") {
            // Test the matching alone: `app:<desktop id>`.
            Some(id) => Some(capture::SharedWindow {
                app_id: id.into(),
                title: String::new(),
            }),
            None => capture::shared_window(&token).await,
        };
        println!("shared window: {win:?}");
        if let Some(w) = win {
            println!(
                "its audio pids: {:?}",
                capture::window_audio_pids(&w, &apps)
            );
            println!("all its pids: {:?}", capture::window_process_pids(&w));
        }
    }
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn main() {}
