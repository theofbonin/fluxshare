//! Remote screen-share audio output with per-stream volume.
//! Linux: one PipeWire playback stream per watched stream. Elsewhere: not yet (silent).

use std::sync::Arc;
use std::sync::atomic::AtomicU32;

use anyhow::Result;

#[cfg(target_os = "linux")]
pub(crate) use linux::Player;

#[cfg(not(target_os = "linux"))]
pub(crate) struct Player;

#[cfg(not(target_os = "linux"))]
impl Player {
    pub(crate) fn new(_volume: Arc<AtomicU32>) -> Result<Self> {
        anyhow::bail!("audio playback is only implemented on Linux")
    }
    pub(crate) fn push(&self, _pcm: &[i16]) {}
}

#[cfg(target_os = "linux")]
mod linux {
    use std::collections::VecDeque;
    use std::sync::atomic::Ordering;
    use std::sync::{Mutex, mpsc};
    use std::thread::JoinHandle;

    use anyhow::{Context, anyhow};
    use pipewire as pw;
    use pw::spa;
    use pw::spa::pod::Pod;

    use super::*;

    const RATE: u32 = 48_000;
    const CHANNELS: usize = 2;
    /// Drop the oldest audio beyond 200 ms of backlog.
    const MAX_QUEUED: usize = RATE as usize / 5 * CHANNELS;
    /// After an underrun, wait for 40 ms before playing again (avoids crackling).
    const PRIME: usize = RATE as usize / 25 * CHANNELS;

    struct Ring {
        queue: VecDeque<i16>,
        priming: bool,
    }

    pub(crate) struct Player {
        ring: Arc<Mutex<Ring>>,
        quit: pw::channel::Sender<()>,
        thread: Option<JoinHandle<()>>,
    }

    impl Player {
        pub(crate) fn new(volume: Arc<AtomicU32>) -> Result<Self> {
            let ring = Arc::new(Mutex::new(Ring { queue: VecDeque::with_capacity(MAX_QUEUED), priming: true }));
            let (quit, quit_rx) = pw::channel::channel::<()>();
            let (ready_tx, ready_rx) = mpsc::channel();
            let r = ring.clone();
            let thread = std::thread::Builder::new()
                .name("fluxshare-playback".into())
                .spawn(move || {
                    if let Err(e) = run(r, volume, quit_rx, &ready_tx) {
                        let _ = ready_tx.send(Err(e));
                    }
                })?;
            match ready_rx.recv() {
                Ok(Ok(())) => Ok(Self { ring, quit, thread: Some(thread) }),
                Ok(Err(e)) => Err(e),
                Err(_) => Err(anyhow!("playback thread died")),
            }
        }

        pub(crate) fn push(&self, pcm: &[i16]) {
            let mut ring = self.ring.lock().unwrap();
            ring.queue.extend(pcm);
            let excess = ring.queue.len().saturating_sub(MAX_QUEUED);
            ring.queue.drain(..excess);
        }
    }

    impl Drop for Player {
        fn drop(&mut self) {
            let _ = self.quit.send(());
            if let Some(t) = self.thread.take() {
                let _ = t.join();
            }
        }
    }

    fn run(
        ring: Arc<Mutex<Ring>>,
        volume: Arc<AtomicU32>,
        quit: pw::channel::Receiver<()>,
        ready: &mpsc::Sender<Result<()>>,
    ) -> Result<()> {
        crate::init_pipewire();
        pw::init();
        let mainloop = pw::main_loop::MainLoopRc::new(None).context("pipewire main loop")?;
        let context = pw::context::ContextRc::new(&mainloop, None).context("pipewire context")?;
        let core = context.connect_rc(None).context("connecting to pipewire")?;
        let stream = pw::stream::StreamBox::new(
            &core,
            "FluxShare stream audio",
            pw::properties::properties! {
                *pw::keys::MEDIA_TYPE => "Audio",
                *pw::keys::MEDIA_CATEGORY => "Playback",
                *pw::keys::MEDIA_ROLE => "Movie",
                *pw::keys::NODE_LATENCY => "480/48000",
                *pw::keys::APP_NAME => "FluxShare",
            },
        )?;

        let _listener = stream
            .add_local_listener_with_user_data(())
            .process(move |stream, _| {
                let Some(mut buffer) = stream.dequeue_buffer() else { return };
                let requested = buffer.requested() as usize;
                let data = &mut buffer.datas_mut()[0];
                let stride = CHANNELS * 2;
                let n_frames = {
                    let Some(out) = data.data() else { return };
                    let mut n = out.len() / stride;
                    if requested > 0 {
                        n = n.min(requested);
                    }
                    let gain = f32::from_bits(volume.load(Ordering::Relaxed));
                    let mut ring = ring.lock().unwrap();
                    if ring.priming && ring.queue.len() >= PRIME {
                        ring.priming = false;
                    }
                    for chunk in out[..n * stride].as_chunks_mut::<2>().0 {
                        let s = if ring.priming { None } else { ring.queue.pop_front() };
                        let s = match s {
                            Some(s) => (s as f32 * gain).clamp(-32768.0, 32767.0) as i16,
                            None => {
                                ring.priming = true;
                                0
                            }
                        };
                        chunk.copy_from_slice(&s.to_le_bytes());
                    }
                    n
                };
                let chunk = data.chunk_mut();
                *chunk.offset_mut() = 0;
                *chunk.stride_mut() = stride as i32;
                *chunk.size_mut() = (stride * n_frames) as u32;
            })
            .register()?;

        let mut info = spa::param::audio::AudioInfoRaw::new();
        info.set_format(spa::param::audio::AudioFormat::S16LE);
        info.set_rate(RATE);
        info.set_channels(CHANNELS as u32);
        let mut position = [0; spa::param::audio::MAX_CHANNELS];
        position[0] = spa::sys::SPA_AUDIO_CHANNEL_FL;
        position[1] = spa::sys::SPA_AUDIO_CHANNEL_FR;
        info.set_position(position);
        let format: Vec<u8> = spa::pod::serialize::PodSerializer::serialize(
            std::io::Cursor::new(Vec::new()),
            &spa::pod::Value::Object(spa::pod::Object {
                type_: spa::sys::SPA_TYPE_OBJECT_Format,
                id: spa::sys::SPA_PARAM_EnumFormat,
                properties: info.into(),
            }),
        )
        .map_err(|e| anyhow!("audio format pod: {e:?}"))?
        .0
        .into_inner();
        let mut params = [Pod::from_bytes(&format).context("audio format pod")?];
        stream.connect(
            spa::utils::Direction::Output,
            None,
            pw::stream::StreamFlags::AUTOCONNECT | pw::stream::StreamFlags::MAP_BUFFERS,
            &mut params,
        )?;

        let ml = mainloop.clone();
        let _quit = quit.attach(mainloop.loop_(), move |()| ml.quit());
        let _ = ready.send(Ok(()));
        mainloop.run();
        Ok(())
    }
}
