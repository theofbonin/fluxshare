//! Manual screen-capture check (needs a click in the portal picker on the first run).
//!
//! cargo run -p capture --example capture_test -- <screen|window> [out_dir]
//!
//! Captures ~5 s, prints frame count/size/fps and how many frames only moved the cursor, writes `<out_dir>/frame.ppm` and saves the
//! restore token to `<out_dir>/restore_token_<kind>`. Run it again: the token is reused and
//! the picker should not appear.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use capture::SourceKind;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let mut args = std::env::args().skip(1);
    let kind = match args.next().as_deref() {
        Some("screen") => SourceKind::Screen,
        Some("window") => SourceKind::Window,
        _ => anyhow::bail!("usage: capture_test <screen|window> [out_dir]"),
    };
    let out = args
        .next()
        .map(PathBuf::from)
        .unwrap_or_else(|| std::env::temp_dir().join("fluxshare-capture-test"));
    std::fs::create_dir_all(&out)?;
    let token_file = out.join(format!("restore_token_{kind:?}").to_lowercase());
    let token = std::fs::read_to_string(&token_file).ok();
    println!("restore token in: {token:?}");

    let started = Instant::now();
    let cap = capture::pick(kind, token).await?;
    println!(
        "picked in {:.1}s, portal size {:?}",
        started.elapsed().as_secs_f32(),
        cap.size()
    );
    let new_token = cap.restore_token();
    println!("restore token out: {new_token:?}");
    if let Some(t) = &new_token {
        std::fs::write(&token_file, t)?;
    }

    struct Stats {
        frames: u32,
        sizes: Vec<(u32, u32, u32, bool)>,
        ppm: Option<Vec<u8>>,
    }
    let stats = Arc::new(Mutex::new(Stats {
        frames: 0,
        sizes: Vec::new(),
        ppm: None,
    }));
    let s = stats.clone();
    cap.start(30, move |f| {
        let mut s = s.lock().unwrap();
        s.frames += 1;
        let key = (f.width, f.height, f.stride, f.bgra);
        if s.sizes.last() != Some(&key) {
            s.sizes.push(key);
        }
        if s.ppm.is_none() {
            let mut ppm = format!("P6\n{} {}\n255\n", f.width, f.height).into_bytes();
            for row in f.data.chunks(f.stride as usize).take(f.height as usize) {
                for px in row[..f.width as usize * 4].as_chunks::<4>().0 {
                    ppm.extend_from_slice(&[px[2], px[1], px[0]]);
                }
            }
            s.ppm = Some(ppm);
        }
    })?;
    let t0 = Instant::now();
    tokio::time::sleep(Duration::from_secs(5)).await;
    let secs = t0.elapsed().as_secs_f32();
    let size = cap.size();
    let cursor_only = cap.cursor_only_frames();
    cap.stop();

    let s = stats.lock().unwrap();
    println!(
        "{} frames in {secs:.1}s = {:.1} fps, final size {size:?}",
        s.frames,
        s.frames as f32 / secs
    );
    println!("{cursor_only} cursor-only frames (move the mouse: should be > 0 with cursor metadata)");
    for (w, h, stride, bgra) in &s.sizes {
        println!(
            "  format: {w}x{h} stride {stride} {}",
            if *bgra { "BGRA" } else { "BGRx" }
        );
    }
    if let Some(ppm) = &s.ppm {
        let path = out.join("frame.ppm");
        std::fs::write(&path, ppm)?;
        println!("saved {}", path.display());
    }
    Ok(())
}
