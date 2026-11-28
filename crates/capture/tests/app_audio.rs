//! Real PipeWire test: plays two tones from two processes and checks that capturing one PID
//! gets only its tone. Audible for ~3 s, so it is ignored by default:
//! `cargo test -p capture -- --ignored`
#![cfg(target_os = "linux")]

use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

fn write_tone(path: &std::path::Path, freq: f32) {
    let frames = 48_000 * 10;
    let mut wav = Vec::with_capacity(44 + frames * 4);
    let data_len = (frames * 4) as u32;
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&(36 + data_len).to_le_bytes());
    wav.extend_from_slice(b"WAVEfmt ");
    wav.extend_from_slice(&16u32.to_le_bytes());
    wav.extend_from_slice(&[1, 0, 2, 0]); // PCM, 2 channels
    wav.extend_from_slice(&48_000u32.to_le_bytes());
    wav.extend_from_slice(&(48_000u32 * 4).to_le_bytes());
    wav.extend_from_slice(&[4, 0, 16, 0]); // block align, bits per sample
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&data_len.to_le_bytes());
    for i in 0..frames {
        let s = ((i as f32 * freq * std::f32::consts::TAU / 48_000.0).sin() * 6000.0) as i16;
        wav.extend_from_slice(&s.to_le_bytes());
        wav.extend_from_slice(&s.to_le_bytes());
    }
    std::fs::write(path, wav).unwrap();
}

/// Goertzel power of `freq` in a mono signal.
fn power(samples: &[f32], freq: f32) -> f32 {
    let k = 2.0 * (std::f32::consts::TAU * freq / 48_000.0).cos();
    let (mut s1, mut s2) = (0.0f32, 0.0f32);
    for &x in samples {
        let s = x + k * s1 - s2;
        s2 = s1;
        s1 = s;
    }
    (s1 * s1 + s2 * s2 - k * s1 * s2) / samples.len() as f32
}

#[test]
#[ignore]
fn captures_only_the_chosen_app() {
    let dir = std::env::temp_dir().join(format!("capture-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (a, b) = (dir.join("a440.wav"), dir.join("b1000.wav"));
    write_tone(&a, 440.0);
    write_tone(&b, 1000.0);

    // The 440 Hz player opens its stream only after capture started (exec keeps the PID),
    // which exercises late stream pickup.
    let mut target = Command::new("sh")
        .arg("-c")
        .arg(format!("sleep 1; exec paplay '{}'", a.display()))
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    let mut other = Command::new("pw-play")
        .arg(&b)
        .stdout(Stdio::null())
        .spawn()
        .unwrap();

    let got = Arc::new(Mutex::new(Vec::<i16>::new()));
    let sink = got.clone();
    let cap = capture::capture_app_audio(target.id(), move |pcm| {
        sink.lock().unwrap().extend_from_slice(pcm)
    })
    .unwrap();
    std::thread::sleep(Duration::from_millis(1500));

    let apps = capture::list_audio_apps().unwrap();
    println!("apps: {apps:?}");
    assert!(
        apps.iter().any(|a| a.pid == target.id()),
        "target not listed"
    );
    assert!(apps.iter().any(|a| a.pid == other.id()), "other not listed");

    got.lock().unwrap().clear();
    std::thread::sleep(Duration::from_secs(2));
    drop(cap);
    let _ = target.kill();
    let _ = other.kill();
    let _ = target.wait();
    let _ = other.wait();
    let _ = std::fs::remove_dir_all(&dir);

    let pcm = got.lock().unwrap().clone();
    let mono: Vec<f32> = pcm
        .as_chunks::<2>()
        .0
        .iter()
        .map(|f| f[0] as f32 / 32768.0)
        .collect();
    let secs = mono.len() as f32 / 48_000.0;
    let rms = (mono.iter().map(|x| x * x).sum::<f32>() / mono.len().max(1) as f32).sqrt();
    let (p440, p1000) = (power(&mono, 440.0), power(&mono, 1000.0));
    println!("captured {secs:.2}s rms={rms:.4} p440={p440:.4} p1000={p1000:.6}");
    assert!(secs > 1.5, "too little audio: {secs}s");
    assert!(rms > 0.05, "silent capture");
    assert!(p440 > 100.0 * p1000, "other app's tone leaked in");
}
