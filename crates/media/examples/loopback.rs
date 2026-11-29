//! Loopback test against a local `livekit-server --dev` (tools/livekit-server):
//! "pub" shares a moving 1920x1080 test pattern (published at 1280x720) plus a stereo sine
//! (440 Hz left, 660 Hz right) with E2EE; "sub" watches it via `Call::watch` at 960x540 and
//! checks frame size, colours and audio level.
//!
//!   cargo run -p media --example loopback -- [both|pub|sub] [--wrong-key] [--disable-e2ee] [--preview] [--secs N] [--url ws://..]
//!
//! --preview: "pub" also runs the self-preview (15 fps, 320x180, converted to RGBA).
//!
//! Exit code 0 = expectations met. With --wrong-key nothing decodable may arrive, unless
//! --disable-e2ee is also given (both sides then call `set_e2ee(false)` and send plaintext).

use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use livekit_api::access_token::{AccessToken, VideoGrants};
use media::{Call, CallEvent, PixelFormat, ShareOptions, VideoFrame};

const KEY: &str = "Zm9vYmFyYmF6cXV4LXRlc3Qta2V5LTQzLWNoYXJzLWxvbmc"; // 43-char base64url-like string
const SRC: (u32, u32) = (1920, 1080);
const VIEW: (u32, u32) = (960, 540);
/// Colour bars (B, G, R) left to right.
const BARS: [[u8; 3]; 4] = [[0, 0, 255], [0, 255, 0], [255, 0, 0], [0, 255, 255]];

struct Args {
    role: String,
    wrong_key: bool,
    disable_e2ee: bool,
    preview: bool,
    secs: u64,
    url: String,
}

fn args() -> Args {
    let mut a = Args { role: "both".into(), wrong_key: false, disable_e2ee: false, preview: false, secs: 10, url: "ws://127.0.0.1:7880/".into() };
    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--wrong-key" => a.wrong_key = true,
            "--disable-e2ee" => a.disable_e2ee = true,
            "--preview" => a.preview = true,
            "--secs" => a.secs = it.next().and_then(|s| s.parse().ok()).unwrap_or(10),
            "--url" => a.url = it.next().unwrap_or(a.url),
            role => a.role = role.to_owned(),
        }
    }
    a
}

fn token(identity: &str) -> String {
    AccessToken::with_api_key("devkey", "secret")
        .with_identity(identity)
        .with_grants(VideoGrants { room_join: true, room: "loopback".into(), ..Default::default() })
        .to_jwt()
        .unwrap()
}

fn rss_kb() -> u64 {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| s.lines().find(|l| l.starts_with("VmRSS:")).map(|l| l.to_owned()))
        .and_then(|l| l.split_whitespace().nth(1).and_then(|v| v.parse().ok()))
        .unwrap_or(0)
}

async fn publisher(url: String, secs: u64, disable_e2ee: bool, preview: bool) -> Result<()> {
    let (call, _events) = Call::connect(&url, &token("pub"), Some(KEY.into())).await?;
    if disable_e2ee {
        call.set_e2ee(false).await;
    }
    let share = call.start_share(ShareOptions { with_audio: true, ..Default::default() }).await?;

    let preview = preview.then(|| {
        let mut p = share.preview(15);
        p.set_target_size(320, 180);
        tokio::spawn(async move {
            let (mut n, mut red) = (0u32, true);
            let mut buf = Vec::new();
            loop {
                let f = p.next_frame().await;
                let (w, h) = (f.width(), f.height());
                buf.resize((w * h * 4) as usize, 0);
                f.write_rgba(&mut buf, w * 4);
                red &= buf[0] > 200 && buf[1] < 60 && buf[2] < 60; // top-left bar is red
                n += 1;
                if n % 15 == 0 {
                    println!("pub: preview {n} frames, {w}x{h}, colours ok: {red}");
                }
            }
        })
    });
    let video = share.clone();
    let stop = Instant::now() + Duration::from_secs(secs);
    let vthread = std::thread::spawn(move || {
        let (w, h) = SRC;
        let stride = w * 4;
        let mut base = vec![0u8; (stride * h) as usize];
        for (x, px) in base.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            let bar = BARS[(x as u32 % w * BARS.len() as u32 / w) as usize];
            px.copy_from_slice(&[bar[0], bar[1], bar[2], 255]);
        }
        let mut frame = base.clone();
        let mut n = 0u32;
        let start = Instant::now();
        while Instant::now() < stop {
            // Moving white bar, 64 px wide, in the lower half only (top half stays pure bars).
            frame.copy_from_slice(&base);
            let x0 = (n * 16) % (w - 64);
            for y in h / 2..h {
                let row = (y * stride + x0 * 4) as usize;
                frame[row..row + 64 * 4].fill(255);
            }
            video.push_video(&VideoFrame { width: w, height: h, stride, data: &frame, format: PixelFormat::Bgrx });
            n += 1;
            let next = start + Duration::from_secs_f64(n as f64 / 30.0);
            std::thread::sleep(next.saturating_duration_since(Instant::now()));
        }
        n
    });
    let audio = share.clone();
    let athread = std::thread::spawn(move || {
        let mut chunk = [0i16; 960];
        let mut t = 0u64;
        let start = Instant::now();
        let mut n = 0u32;
        while Instant::now() < stop {
            for f in 0..480 {
                let s = (t + f) as f64 / 48_000.0;
                chunk[f as usize * 2] = ((s * 440.0 * std::f64::consts::TAU).sin() * 16000.0) as i16;
                chunk[f as usize * 2 + 1] = ((s * 660.0 * std::f64::consts::TAU).sin() * 16000.0) as i16;
            }
            t += 480;
            audio.push_audio(&chunk);
            n += 1;
            let next = start + Duration::from_millis(10 * n as u64);
            std::thread::sleep(next.saturating_duration_since(Instant::now()));
        }
    });
    let rss = tokio::task::spawn_blocking(move || {
        let mut peak = 0;
        while Instant::now() < stop {
            std::thread::sleep(Duration::from_secs(1));
            peak = peak.max(rss_kb());
        }
        peak
    });
    let frames = tokio::task::spawn_blocking(move || vthread.join().unwrap()).await?;
    athread.join().unwrap();
    println!("pub: pushed {frames} frames, peak VmRSS {} MB", rss.await? / 1024);
    if let Some(p) = preview {
        p.abort();
    }
    call.leave().await;
    Ok(())
}

async fn subscriber(url: String, secs: u64, wrong_key: bool, disable_e2ee: bool) -> Result<()> {
    let key = if wrong_key { "this-is-not-the-key" } else { KEY };
    let (call, mut events) = Call::connect(&url, &token("sub"), Some(key.into())).await?;
    if disable_e2ee {
        call.set_e2ee(false).await;
    }
    let deadline = Instant::now() + Duration::from_secs(secs);
    loop {
        match tokio::time::timeout_at(deadline.into(), events.recv()).await {
            Ok(Some(CallEvent::StreamStarted { identity })) if identity == "pub" => break,
            Ok(Some(_)) => {}
            _ => bail!("no stream from 'pub'"),
        }
    }
    let mut watch = call.watch("pub").await?;
    watch.set_target_size(VIEW.0, VIEW.1);
    watch.set_volume(0.0); // don't beep at the user; level is measured before volume

    let (mut frames, mut good, mut bad_size, mut max_level, mut levels) = (0u32, 0u32, 0u32, 0f32, 0u32);
    let mut first: Option<Instant> = None;
    let mut rgba = vec![0u8; (VIEW.0 * VIEW.1 * 4) as usize];
    let mut peak_rss = 0;
    let mut last_bar_x = None;
    let mut moves = 0;
    while let Ok(frame) = tokio::time::timeout_at(deadline.into(), watch.next_frame()).await {
        let Some(frame) = frame else { break };
        frames += 1;
        first.get_or_insert_with(Instant::now);
        if (frame.width(), frame.height()) != VIEW {
            bad_size += 1;
            continue;
        }
        frame.write_rgba(&mut rgba, VIEW.0 * 4);
        // Top half: the 4 bars (R, G, B, yellow) as RGBA.
        let px = |x: u32, y: u32| {
            let i = ((y * VIEW.0 + x) * 4) as usize;
            [rgba[i], rgba[i + 1], rgba[i + 2]]
        };
        let expect = [[255, 0, 0], [0, 255, 0], [0, 0, 255], [255, 255, 0]];
        let ok = (0..4).all(|i| {
            let p = px(VIEW.0 / 8 + i * VIEW.0 / 4, VIEW.1 / 4);
            p.iter().zip(expect[i as usize]).all(|(&a, b)| (a as i32 - b).abs() < 60)
        });
        if ok {
            good += 1;
        }
        // Lower half: find the white bar.
        let y = VIEW.1 * 3 / 4;
        let bar_x = (0..VIEW.0).find(|&x| px(x, y).iter().all(|&c| c > 200) && px(x, VIEW.1 / 4) != px(x, y));
        if bar_x.is_some() && bar_x != last_bar_x {
            moves += 1;
        }
        last_bar_x = bar_x;
        let level = watch.audio_level();
        max_level = max_level.max(level);
        if level > 0.1 {
            levels += 1;
        }
        if frames % 30 == 0 {
            peak_rss = peak_rss.max(rss_kb());
        }
    }
    let fps = first.map(|t| frames as f64 / t.elapsed().as_secs_f64()).unwrap_or(0.0);
    println!(
        "sub: {frames} frames ({fps:.1} fps), {good} with correct colours, {bad_size} wrong size, \
         bar moved {moves}x, audio peak {max_level:.2} (>0.1 in {levels} frames), peak VmRSS {} MB",
        peak_rss / 1024
    );
    // The publisher stops shortly after our deadline.
    let ended = tokio::time::timeout(Duration::from_secs(8), async {
        while let Some(e) = events.recv().await {
            if e == (CallEvent::StreamEnded { identity: "pub".into() }) {
                return true;
            }
        }
        false
    })
    .await
    .unwrap_or(false);
    println!("sub: StreamEnded received: {ended}");
    drop(watch);
    call.leave().await;
    if wrong_key && !disable_e2ee {
        if good > 0 || max_level > 0.05 {
            bail!("wrong key but media was decodable");
        }
        println!("sub: OK (wrong key: nothing decodable)");
    } else {
        if good < 60 || bad_size > 0 || moves < 30 || max_level < 0.3 || !ended {
            bail!("expectations not met");
        }
        println!("sub: OK");
    }
    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    let a = args();
    match a.role.as_str() {
        "pub" => publisher(a.url, a.secs, a.disable_e2ee, a.preview).await,
        "sub" => subscriber(a.url, a.secs, a.wrong_key, a.disable_e2ee).await,
        _ => {
            let p = tokio::spawn(publisher(a.url.clone(), a.secs + 2, a.disable_e2ee, a.preview));
            tokio::time::sleep(Duration::from_millis(500)).await;
            let s = subscriber(a.url, a.secs, a.wrong_key, a.disable_e2ee).await;
            p.await??;
            s
        }
    }
}
