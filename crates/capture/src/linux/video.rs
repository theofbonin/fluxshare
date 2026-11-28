//! Screen/window capture: xdg-desktop-portal ScreenCast (ashpd) + a PipeWire video stream
//! on its own thread, SHM (MemFd/MemPtr) buffers, BGRx/BGRA.

use std::os::fd::OwnedFd;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use anyhow::{Context, Result, anyhow, bail};
use ashpd::desktop::screencast::{CursorMode, Screencast, SelectSourcesOptions, SourceType};
use ashpd::desktop::{PersistMode, Session};
use pipewire as pw;
use pw::properties::properties;
use pw::spa;
use spa::param::ParamType;
use spa::param::format::{FormatProperties, MediaSubtype, MediaType};
use spa::param::video::{VideoFormat, VideoInfoRaw};
use spa::pod::{
    ChoiceValue, Object, Pod, Property, PropertyFlags, Value, serialize::PodSerializer,
};
use spa::utils::{Choice, ChoiceEnum, ChoiceFlags, Fraction, Id, Rectangle, SpaTypes};

use crate::{Frame, SourceKind};

/// A screen or window chosen in the portal picker. Dropping it (or `stop`) ends the cast.
pub struct Capture {
    session: Option<Session<Screencast>>,
    restore_token: Option<String>,
    node_id: u32,
    fd: Mutex<Option<OwnedFd>>,
    size: Arc<AtomicU64>,
    worker: Mutex<Option<Worker>>,
    ended: Arc<tokio::sync::watch::Sender<bool>>,
}

struct Worker {
    quit: pw::channel::Sender<()>,
    thread: JoinHandle<()>,
}

/// Show the portal picker (or silently reuse `restore_token`) and open the PipeWire remote.
pub async fn pick(kind: SourceKind, restore_token: Option<String>) -> Result<Capture> {
    let proxy = Screencast::new()
        .await
        .context("screencast portal unavailable")?;
    let session = proxy.create_session(Default::default()).await?;
    let sources = match kind {
        SourceKind::Screen => SourceType::MONITOR,
        SourceKind::Window => SourceType::WINDOW,
    };
    proxy
        .select_sources(
            &session,
            SelectSourcesOptions::default()
                .set_sources(sources)
                .set_cursor_mode(CursorMode::EMBEDDED)
                .set_persist_mode(PersistMode::ExplicitlyRevoked)
                .set_restore_token(restore_token.as_deref()),
        )
        .await?
        .response()?;
    let streams = proxy
        .start(&session, None, Default::default())
        .await?
        .response()
        .context("screen share was cancelled or refused")?;
    let stream = streams
        .streams()
        .first()
        .ok_or_else(|| anyhow!("portal returned no stream"))?;
    let (w, h) = stream.size().unwrap_or((0, 0));
    let node_id = stream.pipe_wire_node_id();
    let restore_token = streams.restore_token().map(str::to_owned);
    let fd = proxy
        .open_pipe_wire_remote(&session, Default::default())
        .await?;
    Ok(Capture {
        session: Some(session),
        restore_token,
        node_id,
        fd: Mutex::new(Some(fd)),
        size: Arc::new(AtomicU64::new(pack(w.max(0) as u32, h.max(0) as u32))),
        worker: Mutex::new(None),
        ended: Arc::new(tokio::sync::watch::channel(false).0),
    })
}

impl Capture {
    /// Token to pass to the next `pick` to skip the picker (single use; save it every time).
    pub fn restore_token(&self) -> Option<String> {
        self.restore_token.clone()
    }

    /// Start the PipeWire stream. `on_frame` runs on the capture thread for every new frame.
    /// Can only be called once per `Capture`.
    /// `max_fps` caps how often the compositor copies a frame for us (it does that work on its own
    /// main thread, so uncapped capture of a high-refresh monitor makes the whole desktop stutter).
    pub fn start(&self, max_fps: u32, on_frame: impl FnMut(&Frame) + Send + 'static) -> Result<()> {
        let fd = self
            .fd
            .lock()
            .unwrap()
            .take()
            .ok_or_else(|| anyhow!("capture already started"))?;
        let (quit, quit_rx) = pw::channel::channel();
        let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel(1);
        let node_id = self.node_id;
        let size = self.size.clone();
        let ended = self.ended.clone();
        let on_frame: Box<dyn FnMut(&Frame) + Send> = Box::new(on_frame);
        let thread = std::thread::Builder::new()
            .name("pw-video".into())
            .spawn(move || {
                if let Err(e) = run(fd, node_id, max_fps.max(1), size, ended, on_frame, quit_rx, &ready_tx) {
                    let _ = ready_tx.send(Err(e));
                }
            })?;
        match ready_rx.recv() {
            Ok(Ok(())) => {
                *self.worker.lock().unwrap() = Some(Worker { quit, thread });
                Ok(())
            }
            Ok(Err(e)) => {
                let _ = thread.join();
                Err(e)
            }
            Err(_) => bail!("pipewire video thread died"),
        }
    }

    /// Resolves when the cast ends on the system side: the portal session was closed (e.g.
    /// GNOME's "stop sharing" button) or the PipeWire stream errored / disconnected.
    pub async fn ended(&self) {
        use futures_util::StreamExt;
        let mut rx = self.ended.subscribe();
        let stream_ended = async move {
            let _ = rx.wait_for(|e| *e).await;
        };
        let portal_closed = async {
            match &self.session {
                Some(s) => match s.receive_closed().await {
                    Ok(mut closed) => {
                        closed.next().await;
                    }
                    Err(_) => std::future::pending().await,
                },
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            () = stream_ended => {}
            () = portal_closed => {}
        }
    }

    /// Stop capturing and close the portal session.
    pub fn stop(self) {}

    /// Current frame size (portal hint until the stream negotiates, then the real size).
    pub fn size(&self) -> (u32, u32) {
        let v = self.size.load(Ordering::Relaxed);
        ((v >> 32) as u32, v as u32)
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        if let Some(w) = self.worker.lock().unwrap().take() {
            let _ = w.quit.send(());
            let _ = w.thread.join();
        }
        if let Some(session) = self.session.take() {
            let close = async move {
                let _ = session.close().await;
            };
            match tokio::runtime::Handle::try_current() {
                Ok(h) => {
                    h.spawn(close);
                }
                Err(_) => {
                    if let Ok(rt) = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                    {
                        rt.block_on(close);
                    }
                }
            }
        }
    }
}

fn pack(w: u32, h: u32) -> u64 {
    (u64::from(w) << 32) | u64::from(h)
}

struct State {
    on_frame: Box<dyn FnMut(&Frame) + Send>,
    info: VideoInfoRaw,
    size: Arc<AtomicU64>,
    ended: Arc<tokio::sync::watch::Sender<bool>>,
}

fn run(
    fd: OwnedFd,
    node_id: u32,
    max_fps: u32,
    size: Arc<AtomicU64>,
    ended: Arc<tokio::sync::watch::Sender<bool>>,
    on_frame: Box<dyn FnMut(&Frame) + Send>,
    quit_rx: pw::channel::Receiver<()>,
    ready_tx: &std::sync::mpsc::SyncSender<Result<()>>,
) -> Result<()> {
    pw::init();
    let mainloop = pw::main_loop::MainLoopRc::new(None)?;
    let context = pw::context::ContextRc::new(&mainloop, None)?;
    let core = context.connect_fd_rc(fd, None)?;
    let stream = pw::stream::StreamBox::new(
        &core,
        "fluxshare-capture",
        properties! {
            *pw::keys::MEDIA_TYPE => "Video",
            *pw::keys::MEDIA_CATEGORY => "Capture",
            *pw::keys::MEDIA_ROLE => "Screen",
        },
    )?;
    let state = State {
        on_frame,
        info: VideoInfoRaw::default(),
        size,
        ended,
    };
    let _listener = stream
        .add_local_listener_with_user_data(state)
        .state_changed(|_, st, old, new| {
            tracing::debug!("video stream {old:?} -> {new:?}");
            if matches!(new, pw::stream::StreamState::Error(_) | pw::stream::StreamState::Unconnected) {
                st.ended.send_replace(true);
            }
        })
        .param_changed(param_changed)
        .process(process)
        .register()?;

    let format = serialize(enum_format(max_fps))?;
    let mut params = [Pod::from_bytes(&format).ok_or_else(|| anyhow!("bad format pod"))?];
    stream.connect(
        spa::utils::Direction::Input,
        Some(node_id),
        pw::stream::StreamFlags::AUTOCONNECT | pw::stream::StreamFlags::MAP_BUFFERS,
        &mut params,
    )?;

    let ml = mainloop.downgrade();
    let _quit = quit_rx.attach(mainloop.loop_(), move |()| {
        if let Some(ml) = ml.upgrade() {
            ml.quit();
        }
    });
    let _ = ready_tx.send(Ok(()));
    mainloop.run();
    let _ = stream.disconnect();
    Ok(())
}

fn param_changed(stream: &pw::stream::Stream, st: &mut State, id: u32, param: Option<&Pod>) {
    let Some(param) = param else { return };
    if id != ParamType::Format.as_raw() {
        return;
    }
    if st.info.parse(param).is_err() {
        return;
    }
    let s = st.info.size();
    st.size.store(pack(s.width, s.height), Ordering::Relaxed);
    tracing::debug!(
        "video format {:?} {}x{}",
        st.info.format(),
        s.width,
        s.height
    );
    // Ask for CPU-mappable buffers only (no DMA-BUF).
    let data_types = (1 << spa::sys::SPA_DATA_MemFd) | (1 << spa::sys::SPA_DATA_MemPtr);
    let buffers = Object {
        type_: SpaTypes::ObjectParamBuffers.as_raw(),
        id: ParamType::Buffers.as_raw(),
        properties: vec![
            Property {
                key: spa::sys::SPA_PARAM_BUFFERS_dataType,
                flags: PropertyFlags::empty(),
                value: Value::Choice(ChoiceValue::Int(Choice(
                    ChoiceFlags::empty(),
                    ChoiceEnum::Flags {
                        default: data_types,
                        flags: vec![data_types],
                    },
                ))),
            },
            // Each buffer is a full-resolution frame; a few are enough since we only keep the newest.
            Property {
                key: spa::sys::SPA_PARAM_BUFFERS_buffers,
                flags: PropertyFlags::empty(),
                value: Value::Choice(ChoiceValue::Int(Choice(
                    ChoiceFlags::empty(),
                    ChoiceEnum::Range { default: 3, min: 2, max: 4 },
                ))),
            },
        ],
    };
    if let Ok(bytes) = serialize(buffers)
        && let Some(pod) = Pod::from_bytes(&bytes)
        && let Err(e) = stream.update_params(&mut [pod])
    {
        tracing::warn!("update_params failed: {e}");
    }
}

fn process(stream: &pw::stream::Stream, st: &mut State) {
    // Drain the queue and keep only the newest buffer.
    let mut newest = None;
    while let Some(b) = stream.dequeue_buffer() {
        newest = Some(b);
    }
    let Some(mut buffer) = newest else { return };
    let Some(data) = buffer.datas_mut().first_mut() else {
        return;
    };
    let chunk = data.chunk();
    let (offset, len, stride) = (
        chunk.offset() as usize,
        chunk.size() as usize,
        chunk.stride(),
    );
    if len == 0 || stride <= 0 || chunk.flags().contains(spa::buffer::ChunkFlags::CORRUPTED) {
        return;
    }
    let s = st.info.size();
    let (w, h, stride) = (s.width, s.height, stride as u32);
    let needed = stride as usize * (h as usize).saturating_sub(1) + w as usize * 4;
    if w == 0 || h == 0 || stride < w * 4 {
        return;
    }
    let Some(bytes) = data.data() else { return };
    let end = offset.saturating_add(len).min(bytes.len());
    let Some(pixels) = bytes.get(offset..end) else {
        return;
    };
    if pixels.len() < needed {
        return;
    }
    let frame = Frame {
        width: w,
        height: h,
        stride,
        data: pixels,
        bgra: st.info.format() == VideoFormat::BGRA,
    };
    (st.on_frame)(&frame);
}

fn enum_format(max_fps: u32) -> Object {
    let id = |v: u32| Value::Id(Id(v));
    let prop = |key: u32, value: Value| Property {
        key,
        flags: PropertyFlags::empty(),
        value,
    };
    Object {
        type_: SpaTypes::ObjectParamFormat.as_raw(),
        id: ParamType::EnumFormat.as_raw(),
        properties: vec![
            prop(
                FormatProperties::MediaType.as_raw(),
                id(MediaType::Video.as_raw()),
            ),
            prop(
                FormatProperties::MediaSubtype.as_raw(),
                id(MediaSubtype::Raw.as_raw()),
            ),
            prop(
                FormatProperties::VideoFormat.as_raw(),
                Value::Choice(ChoiceValue::Id(Choice(
                    ChoiceFlags::empty(),
                    ChoiceEnum::Enum {
                        default: Id(VideoFormat::BGRx.as_raw()),
                        alternatives: vec![
                            Id(VideoFormat::BGRx.as_raw()),
                            Id(VideoFormat::BGRA.as_raw()),
                        ],
                    },
                ))),
            ),
            prop(
                FormatProperties::VideoSize.as_raw(),
                Value::Choice(ChoiceValue::Rectangle(Choice(
                    ChoiceFlags::empty(),
                    ChoiceEnum::Range {
                        default: Rectangle {
                            width: 1920,
                            height: 1080,
                        },
                        min: Rectangle {
                            width: 1,
                            height: 1,
                        },
                        max: Rectangle {
                            width: 8192,
                            height: 8192,
                        },
                    },
                ))),
            ),
            // Variable framerate, throttled by the compositor to at most `max_fps`.
            prop(
                FormatProperties::VideoFramerate.as_raw(),
                Value::Fraction(Fraction { num: 0, denom: 1 }),
            ),
            prop(
                FormatProperties::VideoMaxFramerate.as_raw(),
                Value::Choice(ChoiceValue::Fraction(Choice(
                    ChoiceFlags::empty(),
                    ChoiceEnum::Range {
                        default: Fraction { num: max_fps, denom: 1 },
                        min: Fraction { num: 1, denom: 1 },
                        max: Fraction { num: max_fps, denom: 1 },
                    },
                ))),
            ),
        ],
    }
}

fn serialize(obj: Object) -> Result<Vec<u8>> {
    Ok(
        PodSerializer::serialize(std::io::Cursor::new(Vec::new()), &Value::Object(obj))
            .map_err(|e| anyhow!("pod serialize: {e:?}"))?
            .0
            .into_inner(),
    )
}
