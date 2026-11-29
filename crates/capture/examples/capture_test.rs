//! Manual screen-capture check (needs a click in the portal picker on the first run).
//!
//! cargo run -p capture --example capture_test -- <screen|window|node:ID> [out_dir] [secs] [fps] [WxH]
//!
//! Captures `secs` (default 5) s at up to `fps` (default 30), optionally scaled to fit `WxH`, prints frame count/size/fps, the buffer type (DmaBuf = no
//! readback in the compositor, MemFd/MemPtr = SHM), how many frames only moved the cursor, our
//! CPU time and memory; writes `<out_dir>/frame.ppm` and saves the restore token to
//! `<out_dir>/restore_token_<kind>`. Run it again: the token is reused and the picker should not
//! appear. `node:ID` skips the portal and captures an existing PipeWire node (tests).
//! `FLUXSHARE_NO_DMABUF=1` forces SHM for comparison.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use capture::SourceKind;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let level = if std::env::var_os("RUST_LOG").is_some() { tracing::Level::DEBUG } else { tracing::Level::INFO };
    tracing_subscriber::fmt().with_max_level(level).with_writer(std::io::stderr).init();
    let mut args = std::env::args().skip(1);
    let arg = args.next().unwrap_or_default();
    let node = arg.strip_prefix("node:").map(str::parse::<u32>).transpose()?;
    let kind = match arg.as_str() {
        "screen" => SourceKind::Screen,
        "window" => SourceKind::Window,
        _ if node.is_some() => SourceKind::Screen,
        _ => anyhow::bail!("usage: capture_test <screen|window|node:ID> [out_dir] [secs] [fps] [WxH]"),
    };
    let out = args
        .next()
        .map(PathBuf::from)
        .unwrap_or_else(|| std::env::temp_dir().join("fluxshare-capture-test"));
    let secs: u64 = args.next().map(|s| s.parse()).transpose()?.unwrap_or(5);
    let fps: u32 = args.next().map(|s| s.parse()).transpose()?.unwrap_or(30);
    let max_size = match args.next() {
        Some(s) => {
            let (w, h) = s.split_once('x').ok_or_else(|| anyhow::anyhow!("size must be WxH"))?;
            (w.parse()?, h.parse()?)
        }
        None => (0, 0),
    };
    std::fs::create_dir_all(&out)?;
    let token_file = out.join(format!("restore_token_{kind:?}").to_lowercase());
    let token = std::fs::read_to_string(&token_file).ok();
    if node.is_none() {
        println!("restore token in: {token:?}");
    }

    let started = Instant::now();
    let cap = match node {
        Some(id) => capture::Capture::from_node(id),
        None => capture::pick(kind, token).await?,
    };
    println!(
        "picked in {:.1}s, portal size {:?}",
        started.elapsed().as_secs_f32(),
        cap.size()
    );
    let new_token = cap.restore_token();
    println!("restore token out: {new_token:?}");
    if let Some(t) = &new_token
        && node.is_none()
    {
        std::fs::write(&token_file, t)?;
    }

    struct Stats {
        frames: u32,
        /// Frames whose content differs from the previous one (sampled rows).
        changed: u32,
        hash: u64,
        sizes: Vec<(u32, u32, u32, bool)>,
        ppm: Option<Vec<u8>>,
    }
    let stats = Arc::new(Mutex::new(Stats {
        frames: 0,
        changed: 0,
        hash: 0,
        sizes: Vec::new(),
        ppm: None,
    }));
    let s = stats.clone();
    cap.set_max_size(max_size.0, max_size.1);
    cap.start(fps, move |f| {
        let mut s = s.lock().unwrap();
        s.frames += 1;
        let mut hash = std::hash::DefaultHasher::new();
        for row in f.data.chunks(f.stride as usize).step_by(16) {
            std::hash::Hash::hash(&row[..(f.width as usize * 4).min(row.len())], &mut hash);
        }
        let hash = std::hash::Hasher::finish(&hash);
        if hash != s.hash {
            s.changed += 1;
            s.hash = hash;
        }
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
    let cpu0 = cpu_secs();
    tokio::time::sleep(Duration::from_secs(secs)).await;
    let cpu = cpu_secs() - cpu0;
    let secs = t0.elapsed().as_secs_f32();
    let buffer_type = cap.buffer_type();
    let (rss, hwm) = (status_kb("VmRSS:"), status_kb("VmHWM:"));
    let size = cap.size();
    let cursor_only = cap.cursor_only_frames();
    cap.stop();

    let s = stats.lock().unwrap();
    println!(
        "{} frames in {secs:.1}s = {:.1} fps, final size {size:?}",
        s.frames,
        s.frames as f32 / secs
    );
    println!("{} frames with new content (sampled rows)", s.changed);
    println!("buffer type: {buffer_type}");
    println!(
        "our CPU {:.0} % of one core, VmRSS {} MB (peak {} MB)",
        cpu / secs as f64 * 100.0,
        rss / 1024,
        hwm / 1024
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

/// User + system CPU time of this process, in seconds.
fn cpu_secs() -> f64 {
    let stat = std::fs::read_to_string("/proc/self/stat").unwrap_or_default();
    let after = stat.rsplit(')').next().unwrap_or("");
    let f: Vec<f64> = after.split_whitespace().map(|v| v.parse().unwrap_or(0.0)).collect();
    // Fields 14 and 15 (utime, stime) are at 11 and 12 after the ")"; clock ticks are 100/s.
    (f.get(11).unwrap_or(&0.0) + f.get(12).unwrap_or(&0.0)) / 100.0
}

fn status_kb(key: &str) -> u64 {
    std::fs::read_to_string("/proc/self/status")
        .unwrap_or_default()
        .lines()
        .find_map(|l| l.strip_prefix(key)?.trim().strip_suffix("kB")?.trim().parse().ok())
        .unwrap_or(0)
}
