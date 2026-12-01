//! Local playback for remote screen-share audio and notification sounds.
//! Linux uses PipeWire, Windows uses WASAPI, and macOS uses Audio Queue Services.

use std::sync::Arc;
use std::sync::atomic::AtomicU32;

use anyhow::Result;

/// Short, generated cues played only through local output.
#[derive(Clone, Copy, Debug)]
pub enum NotificationSound {
    Joined,
    Left,
    StreamStarted,
    StreamStopped,
    /// Someone started watching our share.
    ViewerJoined,
    /// Someone stopped watching our share.
    ViewerLeft,
    /// The voice connection dropped (not left on purpose).
    Disconnected,
}

static ENABLED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);

impl NotificationSound {
    /// Turns every notification sound on or off (the "Notification sounds" setting).
    pub fn set_enabled(on: bool) {
        ENABLED.store(on, std::sync::atomic::Ordering::Relaxed);
    }

    pub fn play(self) {
        use std::sync::{OnceLock, mpsc::SyncSender};

        if !ENABLED.load(std::sync::atomic::Ordering::Relaxed) {
            return;
        }

        static OUTPUT: OnceLock<Option<SyncSender<NotificationSound>>> = OnceLock::new();
        let output = OUTPUT.get_or_init(|| {
            let (tx, rx) = std::sync::mpsc::sync_channel::<NotificationSound>(8);
            std::thread::Builder::new()
                .name("fluxshare-notifications".into())
                .spawn(move || {
                    let mut player = None;
                    for sound in rx {
                        if player.is_none() {
                            match Player::new(Arc::new(AtomicU32::new(1.0f32.to_bits()))) {
                                Ok(output) => player = Some(output),
                                Err(error) => {
                                    tracing::debug!(%error, "notification audio unavailable");
                                    continue;
                                }
                            }
                        }
                        let notes = match sound {
                            Self::Joined => [440.0, 660.0],
                            Self::Left => [660.0, 440.0],
                            Self::StreamStarted => [680.0, 920.0],
                            Self::StreamStopped => [920.0, 680.0],
                            Self::ViewerJoined => [784.0, 1046.0],
                            Self::ViewerLeft => [1046.0, 784.0],
                            Self::Disconnected => [392.0, 262.0],
                        };
                        if let Some(output) = &player {
                            let mut pcm = Vec::with_capacity(3360 * 4);
                            // Two 70 ms notes at 48 kHz stereo, with fades to avoid clicks.
                            for frequency in notes {
                                for sample in 0..3360 {
                                    let envelope = sample.min(3359 - sample).min(240) as f32 / 240.0;
                                    let phase = std::f32::consts::TAU * frequency * sample as f32 / 48_000.0;
                                    let value = (phase.sin() * envelope * 2300.0) as i16;
                                    pcm.extend([value, value]);
                                }
                            }
                            output.push(&pcm);
                            std::thread::sleep(std::time::Duration::from_millis(180));
                        }
                    }
                })
                .ok()
                .map(|_| tx)
        });
        if let Some(output) = output {
            let _ = output.try_send(self);
        }
    }
}


#[cfg(target_os = "linux")]
pub(crate) use linux::Player;

#[cfg(windows)]
pub(crate) use win::Player;

#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
pub(crate) use macos::Player;

#[cfg(not(any(target_os = "linux", windows, target_os = "macos")))]
pub(crate) struct Player;

#[cfg(not(any(target_os = "linux", windows, target_os = "macos")))]
impl Player {
    pub(crate) fn new(_volume: Arc<AtomicU32>) -> Result<Self> {
        anyhow::bail!("audio playback is unavailable on this platform")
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

#[cfg(windows)]
mod win {
    use std::collections::VecDeque;
    use std::sync::atomic::Ordering;
    use std::sync::{Mutex, mpsc};
    use std::thread::JoinHandle;
    use std::time::{Duration, Instant};

    use anyhow::{Context, anyhow};
    use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
    use windows::Win32::Media::Audio::{
        AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
        AUDCLNT_STREAMFLAGS_EVENTCALLBACK, AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, IAudioClient, IAudioRenderClient,
        IMMDevice, IMMDeviceEnumerator, MMDeviceEnumerator, WAVE_FORMAT_PCM, WAVEFORMATEX, eConsole, eRender,
    };
    use windows::Win32::System::Com::{
        CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize,
    };
    use windows::Win32::System::Threading::{
        AvRevertMmThreadCharacteristics, AvSetMmThreadCharacteristicsW, CreateEventW, SetEvent, WaitForMultipleObjects,
    };
    use windows::core::w;

    use super::*;

    const RATE: u32 = 48_000;
    const CHANNELS: usize = 2;
    /// Drop the oldest audio beyond 200 ms of backlog.
    const MAX_QUEUED: usize = RATE as usize / 5 * CHANNELS;
    /// After an underrun, wait for 40 ms before playing again (avoids crackling).
    const PRIME: usize = RATE as usize / 25 * CHANNELS;
    /// WASAPI buffer: 40 ms (in 100 ns units).
    const BUFFER_HNS: i64 = 400_000;
    /// How often the default output device is checked (Windows sends no error when it changes).
    const DEVICE_CHECK: Duration = Duration::from_secs(1);

    struct Ring {
        queue: VecDeque<i16>,
        priming: bool,
    }

    struct Event(HANDLE);
    // SAFETY: event handles may be signalled from any thread.
    unsafe impl Send for Event {}
    unsafe impl Sync for Event {}
    impl Drop for Event {
        fn drop(&mut self) {
            let _ = unsafe { CloseHandle(self.0) };
        }
    }

    pub(crate) struct Player {
        ring: Arc<Mutex<Ring>>,
        quit: Arc<Event>,
        thread: Option<JoinHandle<()>>,
    }

    impl Player {
        pub(crate) fn new(volume: Arc<AtomicU32>) -> Result<Self> {
            let ring = Arc::new(Mutex::new(Ring { queue: VecDeque::with_capacity(MAX_QUEUED), priming: true }));
            let quit = Arc::new(Event(unsafe { CreateEventW(None, true, false, None) }?));
            let (ready_tx, ready_rx) = mpsc::channel();
            let (r, q) = (ring.clone(), quit.clone());
            let thread = std::thread::Builder::new().name("fluxshare-playback".into()).spawn(move || {
                let _com = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_ok().then_some(Com);
                let mut index = 0u32;
                let mmcss = unsafe { AvSetMmThreadCharacteristicsW(w!("Audio"), &mut index) }.ok();
                let mut ready = Some(ready_tx);
                // Reopen the default device when it changes or disappears.
                loop {
                    let res = run(&r, &volume, &q, &mut ready);
                    match (res, ready.take()) {
                        (Err(e), Some(tx)) => {
                            let _ = tx.send(Err(e));
                            break;
                        }
                        (Err(e), None) => tracing::debug!("audio output lost ({e:#}), reopening"),
                        (Ok(Exit::Quit), _) => break,
                        (Ok(Exit::DeviceChanged), _) => {
                            tracing::debug!("default audio output changed, reopening");
                            continue;
                        }
                    }
                    if unsafe { WaitForMultipleObjects(&[q.0], false, 500) } == WAIT_OBJECT_0 {
                        break;
                    }
                }
                if let Some(h) = mmcss {
                    let _ = unsafe { AvRevertMmThreadCharacteristics(h) };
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
            let _ = unsafe { SetEvent(self.quit.0) };
            if let Some(t) = self.thread.take() {
                let _ = t.join();
            }
        }
    }

    struct Com;
    impl Drop for Com {
        fn drop(&mut self) {
            unsafe { CoUninitialize() };
        }
    }

    enum Exit {
        Quit,
        DeviceChanged,
    }

    fn device_id(device: &IMMDevice) -> Option<String> {
        let id = unsafe { device.GetId() }.ok()?;
        let s = unsafe { id.to_string() }.ok();
        unsafe { CoTaskMemFree(Some(id.0 as *const _)) };
        s
    }

    fn default_id(enumerator: &IMMDeviceEnumerator) -> Option<String> {
        device_id(&unsafe { enumerator.GetDefaultAudioEndpoint(eRender, eConsole) }.ok()?)
    }

    /// Plays until `quit`, the default output changes (Ok) or a device error (Err). Sends `ready`
    /// once the stream runs.
    fn run(
        ring: &Mutex<Ring>,
        volume: &AtomicU32,
        quit: &Event,
        ready: &mut Option<mpsc::Sender<Result<()>>>,
    ) -> Result<Exit> {
        let enumerator: IMMDeviceEnumerator = unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }?;
        let device = unsafe { enumerator.GetDefaultAudioEndpoint(eRender, eConsole) }.context("no audio output")?;
        let id = device_id(&device);
        let client: IAudioClient = unsafe { device.Activate(CLSCTX_ALL, None) }?;
        let format = WAVEFORMATEX {
            wFormatTag: WAVE_FORMAT_PCM as u16,
            nChannels: CHANNELS as u16,
            nSamplesPerSec: RATE,
            nAvgBytesPerSec: RATE * CHANNELS as u32 * 2,
            nBlockAlign: CHANNELS as u16 * 2,
            wBitsPerSample: 16,
            cbSize: 0,
        };
        let flags = AUDCLNT_STREAMFLAGS_EVENTCALLBACK | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
        unsafe { client.Initialize(AUDCLNT_SHAREMODE_SHARED, flags, BUFFER_HNS, 0, &format, None) }
            .context("IAudioClient::Initialize")?;
        let event = Event(unsafe { CreateEventW(None, false, false, None) }?);
        unsafe { client.SetEventHandle(event.0) }?;
        let render: IAudioRenderClient = unsafe { client.GetService() }?;
        let size = unsafe { client.GetBufferSize() }? as usize;
        // Pre-fill with silence (avoids a start-up glitch).
        unsafe { render.GetBuffer(size as u32) }?;
        unsafe { render.ReleaseBuffer(size as u32, AUDCLNT_BUFFERFLAGS_SILENT.0 as u32) }?;
        unsafe { client.Start() }?;
        if let Some(tx) = ready.take() {
            let _ = tx.send(Ok(()));
        }
        let mut checked = Instant::now();
        let result = (|| -> Result<Exit> {
            loop {
                let wait = unsafe { WaitForMultipleObjects(&[event.0, quit.0], false, 2000) };
                if wait.0 == WAIT_OBJECT_0.0 + 1 {
                    return Ok(Exit::Quit);
                }
                if checked.elapsed() >= DEVICE_CHECK {
                    checked = Instant::now();
                    if let Some(new) = default_id(&enumerator)
                        && id.as_ref() != Some(&new)
                    {
                        return Ok(Exit::DeviceChanged);
                    }
                }
                let padding = unsafe { client.GetCurrentPadding() }? as usize;
                let n = size.saturating_sub(padding);
                if n == 0 {
                    continue;
                }
                let buf = unsafe { render.GetBuffer(n as u32) }?;
                // SAFETY: GetBuffer returned room for `n` frames of 2 x i16.
                let out = unsafe { std::slice::from_raw_parts_mut(buf as *mut i16, n * CHANNELS) };
                let gain = f32::from_bits(volume.load(Ordering::Relaxed));
                let mut ring = ring.lock().unwrap();
                if ring.priming && ring.queue.len() >= PRIME {
                    ring.priming = false;
                }
                for s in out.iter_mut() {
                    let v = if ring.priming { None } else { ring.queue.pop_front() };
                    *s = match v {
                        Some(v) => (v as f32 * gain).clamp(-32768.0, 32767.0) as i16,
                        None => {
                            ring.priming = true;
                            0
                        }
                    };
                }
                drop(ring);
                unsafe { render.ReleaseBuffer(n as u32, 0) }?;
            }
        })();
        let _ = unsafe { client.Stop() };
        result
    }
}
