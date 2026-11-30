// SPDX-License-Identifier: AGPL-3.0-or-later
//! Per-application audio capture, following Fluxer's `linux-audio-capture` helper:
//! a private `support.null-audio-sink`, links from every playback stream node of the chosen
//! PID into it (additive: the app still plays on the speakers), and a capture stream on the
//! sink's monitor. Everything we create belongs to our PipeWire client, so the server removes
//! it when we disconnect, even after a crash.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::{Rc, Weak};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread::JoinHandle;

use anyhow::{Result, anyhow, bail};
use pipewire as pw;
use pw::link::Link;
use pw::node::{Node, NodeChangeMask, NodeListener, NodeState};
use pw::properties::properties;
use pw::registry::GlobalObject;
use pw::spa;
use pw::spa::utils::dict::DictRef;
use pw::types::ObjectType;
use spa::param::audio::{AudioFormat, AudioInfoRaw};
use spa::pod::{Object, Pod, Value, serialize::PodSerializer};

use crate::AudioApp;

const PLAYBACK_STREAM: &str = "Stream/Output/Audio";
const RATE: u32 = 48_000;

type Props = HashMap<String, String>;
type PcmCallback = Box<dyn FnMut(&[i16]) + Send>;

fn collect(dict: Option<&DictRef>) -> Props {
    dict.map(|d| {
        d.iter()
            .map(|(k, v)| (k.to_owned(), v.to_owned()))
            .collect()
    })
    .unwrap_or_default()
}

type Clients = HashMap<u32, Props>;

/// A node property, falling back to the owning client's registry properties.
fn lookup<'a>(node: &'a Props, clients: &'a Clients, key: &str) -> Option<&'a String> {
    node.get(key).or_else(|| {
        let client = node.get("client.id")?.parse::<u32>().ok()?;
        clients.get(&client)?.get(key)
    })
}

/// PID of a playback node. The registry only exposes a subset of node properties (no
/// `application.process.id` for pipewire-pulse clients), so playback nodes are bound to read
/// their full info props. Native clients only carry it as the client's `pipewire.sec.pid`.
fn stream_pid(node: &Props, clients: &Clients) -> Option<u32> {
    lookup(node, clients, "application.process.id")
        .or_else(|| lookup(node, clients, "pipewire.sec.pid"))?
        .parse()
        .ok()
}

fn connect() -> Result<(
    pw::main_loop::MainLoopRc,
    pw::context::ContextRc,
    pw::core::CoreRc,
)> {
    pw::init();
    let mainloop = pw::main_loop::MainLoopRc::new(None)?;
    let context = pw::context::ContextRc::new(&mainloop, None)?;
    let core = context.connect_rc(None)?;
    Ok((mainloop, context, core))
}

/// Apps that currently have a playback stream open (playing or paused), one entry per PID,
/// excluding this process.
pub fn list_audio_apps() -> Result<Vec<AudioApp>> {
    list_apps(false)
}

/// Like `list_audio_apps`, but only apps with a stream that is actually playing right now
/// (node state RUNNING; paused, corked or idle streams don't count).
pub fn playing_audio_apps() -> Result<Vec<AudioApp>> {
    list_apps(true)
}

fn list_apps(only_running: bool) -> Result<Vec<AudioApp>> {
    let (mainloop, _context, core) = connect()?;
    let registry = core.get_registry_rc()?;
    type Bound = (Node, NodeListener);
    let bound: Rc<RefCell<Vec<Bound>>> = Rc::default();
    // Node id -> (full props, running).
    let infos: Rc<RefCell<HashMap<u32, (Props, bool)>>> = Rc::default();
    let clients: Rc<RefCell<Clients>> = Rc::default();

    let _reg = registry
        .add_listener_local()
        .global({
            let registry = registry.clone();
            let bound = bound.clone();
            let infos = infos.clone();
            let clients = clients.clone();
            move |obj| {
                if obj.type_ == ObjectType::Client {
                    clients.borrow_mut().insert(obj.id, collect(obj.props));
                }
                if !is_playback_node(obj) {
                    return;
                }
                let Ok(node) = registry.bind::<Node, _>(obj) else {
                    return;
                };
                let (infos, id) = (infos.clone(), obj.id);
                let listener = node
                    .add_listener_local()
                    .info(move |info| {
                        let mut infos = infos.borrow_mut();
                        let entry = infos.entry(id).or_default();
                        if info.change_mask().contains(NodeChangeMask::PROPS) {
                            entry.0 = collect(info.props());
                        }
                        if info.change_mask().contains(NodeChangeMask::STATE) {
                            entry.1 = matches!(info.state(), NodeState::Running);
                        }
                    })
                    .register();
                bound.borrow_mut().push((node, listener));
            }
        })
        .register();

    // Two round trips: the first delivers all globals (and sends the binds), the second
    // delivers the info events of the bound nodes.
    let first = core.sync(0)?;
    let second = Rc::new(RefCell::new(None));
    let _core_listener = core
        .add_listener_local()
        .done({
            let core = core.clone();
            let ml = mainloop.downgrade();
            let second = second.clone();
            move |id, seq| {
                if id != pw::core::PW_ID_CORE {
                    return;
                }
                if seq == first {
                    *second.borrow_mut() = core.sync(0).ok();
                } else if Some(seq) == *second.borrow()
                    && let Some(ml) = ml.upgrade()
                {
                    ml.quit();
                }
            }
        })
        .register();
    mainloop.run();

    let me = std::process::id();
    let mut seen = HashSet::new();
    let mut apps = Vec::new();
    let clients = clients.borrow();
    let mut infos: Vec<_> = infos.borrow_mut().drain().collect();
    infos.sort_unstable_by_key(|(id, _)| *id);
    for (_, (props, running)) in &infos {
        if only_running && !running {
            continue;
        }
        let Some(pid) = stream_pid(props, &clients) else {
            continue;
        };
        if pid == me || !seen.insert(pid) {
            continue;
        }
        let name = [
            "application.name",
            "application.process.binary",
            "node.name",
        ]
        .iter()
        .find_map(|k| lookup(props, &clients, k).filter(|v| !v.is_empty()))
        .cloned()
        .unwrap_or_else(|| format!("pid {pid}"));
        // Any of the PID's streams may carry the title (running ones first).
        let mut streams: Vec<&(Props, bool)> = infos
            .iter()
            .map(|(_, s)| s)
            .filter(|(p, _)| stream_pid(p, &clients) == Some(pid))
            .collect();
        streams.sort_by_key(|(_, running)| !running);
        let title = streams.iter().find_map(|(p, _)| media_title(p, &name));
        let launcher = super::apps::launcher_name(pid).filter(|l| !l.eq_ignore_ascii_case(&name));
        apps.push(AudioApp {
            pid,
            icon_name: lookup(props, &clients, "application.icon-name").cloned(),
            name,
            title,
            launcher,
        });
    }
    Ok(apps)
}

/// The stream's `media.title`, else `media.name` unless it is a generic stream name.
fn media_title(props: &Props, app_name: &str) -> Option<String> {
    const GENERIC: &[&str] = &[
        "-",
        "playback",
        "audiostream",
        "audio stream",
        "audio",
        "output",
        "playstream",
        "alsa playback",
        "simple directmedia layer",
        "sdl audio",
        "stream",
        "sound",
    ];
    ["media.title", "media.name"]
        .iter()
        .filter_map(|k| props.get(*k))
        .map(|v| v.trim())
        .find(|v| {
            v.chars().count() > 1
                && !GENERIC.contains(&v.to_lowercase().as_str())
                && !v.eq_ignore_ascii_case(app_name)
        })
        .map(str::to_owned)
}

fn is_playback_node(obj: &GlobalObject<&DictRef>) -> bool {
    obj.type_ == ObjectType::Node
        && obj
            .props
            .and_then(|p| p.get("media.class"))
            .is_some_and(|c| c == PLAYBACK_STREAM)
}

/// Running per-app capture. Dropping it stops the capture and removes the sink and links.
pub struct AudioCapture {
    quit: pw::channel::Sender<()>,
    thread: Option<JoinHandle<()>>,
}

impl Drop for AudioCapture {
    fn drop(&mut self) {
        let _ = self.quit.send(());
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// Capture only the audio of process `pid` (all of its current and future playback streams).
/// `on_pcm` receives 48 kHz stereo interleaved i16 on the capture thread, in chunks of one
/// PipeWire period (whole frames).
pub fn capture_app_audio(
    pid: u32,
    on_pcm: impl FnMut(&[i16]) + Send + 'static,
) -> Result<AudioCapture> {
    start(Filter::Only(vec![pid]), on_pcm)
}

/// Like [`capture_app_audio`] for several processes (e.g. all processes of one app, including
/// ones that have no playback stream yet).
pub fn capture_apps_audio(
    pids: &[u32],
    on_pcm: impl FnMut(&[i16]) + Send + 'static,
) -> Result<AudioCapture> {
    start(Filter::Only(pids.to_vec()), on_pcm)
}

/// Capture every application's playback (current and future streams) except processes in
/// `exclude_pids` (pass our own PID so audio we play isn't echoed back). Same format and
/// cleanup as `capture_app_audio`. Streams whose PID is unknown are included.
pub fn capture_all_audio_except(
    exclude_pids: &[u32],
    on_pcm: impl FnMut(&[i16]) + Send + 'static,
) -> Result<AudioCapture> {
    start(Filter::AllExcept(exclude_pids.to_vec()), on_pcm)
}

/// Which playback streams to capture.
enum Filter {
    Only(Vec<u32>),
    AllExcept(Vec<u32>),
}

impl Filter {
    fn matches(&self, pid: Option<u32>) -> bool {
        match self {
            Filter::Only(ps) => pid.is_some_and(|p| ps.contains(&p)),
            Filter::AllExcept(ex) => pid.is_none_or(|p| !ex.contains(&p)),
        }
    }
}

fn start(filter: Filter, on_pcm: impl FnMut(&[i16]) + Send + 'static) -> Result<AudioCapture> {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let sink_name = format!(
        "fluxshare-app-audio-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    );
    let (quit, quit_rx) = pw::channel::channel();
    let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel(1);
    let on_pcm: PcmCallback = Box::new(on_pcm);
    let thread = std::thread::Builder::new()
        .name("pw-app-audio".into())
        .spawn(move || {
            if let Err(e) = run(filter, sink_name, on_pcm, quit_rx, &ready_tx) {
                let _ = ready_tx.send(Err(e));
            }
        })?;
    match ready_rx.recv() {
        Ok(Ok(())) => Ok(AudioCapture {
            quit,
            thread: Some(thread),
        }),
        Ok(Err(e)) => {
            let _ = thread.join();
            Err(e)
        }
        Err(_) => bail!("pipewire audio thread died"),
    }
}

struct PortInfo {
    node: u32,
    output: bool,
    channel: String,
}

/// (output node, output port, sink input port)
type LinkKey = (u32, u32, u32);

struct Worker {
    core: pw::core::CoreRc,
    filter: Filter,
    sink_name: String,
    sink: Option<Node>,
    sink_id: Option<u32>,
    /// Playback nodes: proxy, info listener, full props once known.
    streams: HashMap<u32, (Node, NodeListener, Option<Props>)>,
    ports: HashMap<u32, PortInfo>,
    clients: Clients,
    links: HashMap<LinkKey, Link>,
    capture: Option<(
        pw::stream::StreamRc,
        pw::stream::StreamListener<PcmCallback>,
    )>,
    on_pcm: Option<PcmCallback>,
}

fn run(
    filter: Filter,
    sink_name: String,
    on_pcm: PcmCallback,
    quit_rx: pw::channel::Receiver<()>,
    ready_tx: &std::sync::mpsc::SyncSender<Result<()>>,
) -> Result<()> {
    let (mainloop, _context, core) = connect()?;
    let registry = core.get_registry_rc()?;

    let sink: Node = core.create_object(
        "adapter",
        &properties! {
            "factory.name" => "support.null-audio-sink",
            "node.name" => sink_name.as_str(),
            "node.description" => "FluxShare app audio",
            "media.class" => "Audio/Sink/Internal",
            "node.virtual" => "true",
            "node.passive" => "true",
            "node.hidden" => "true",
            "node.dont-move" => "true",
            "node.dont-reconnect" => "true",
            "audio.rate" => RATE.to_string(),
            "audio.channels" => "2",
            "audio.position" => "[FL,FR]",
            "monitor.channel-volumes" => "true",
        },
    )?;

    let worker = Rc::new(RefCell::new(Worker {
        core: core.clone(),
        filter,
        sink_name,
        sink: Some(sink),
        sink_id: None,
        streams: HashMap::new(),
        ports: HashMap::new(),
        clients: HashMap::new(),
        links: HashMap::new(),
        capture: None,
        on_pcm: Some(on_pcm),
    }));

    let _reg = registry
        .add_listener_local()
        .global({
            let registry = registry.clone();
            let weak = Rc::downgrade(&worker);
            move |obj| {
                if let Some(w) = weak.upgrade() {
                    Worker::global_added(&w, &weak, &registry, obj);
                }
            }
        })
        .global_remove({
            let weak = Rc::downgrade(&worker);
            move |id| {
                if let Some(w) = weak.upgrade() {
                    w.borrow_mut().global_removed(id);
                }
            }
        })
        .register();

    let ml = mainloop.downgrade();
    let _quit = quit_rx.attach(mainloop.loop_(), move |()| {
        if let Some(ml) = ml.upgrade() {
            ml.quit();
        }
    });
    let _ = ready_tx.send(Ok(()));
    mainloop.run();
    worker.borrow_mut().teardown();
    Ok(())
}

impl Worker {
    fn global_added(
        this: &Rc<RefCell<Self>>,
        weak: &Weak<RefCell<Self>>,
        registry: &pw::registry::RegistryRc,
        obj: &GlobalObject<&DictRef>,
    ) {
        let mut w = this.borrow_mut();
        match obj.type_ {
            ObjectType::Node => {
                let props = collect(obj.props);
                if props.get("node.name") == Some(&w.sink_name) {
                    w.sink_id = Some(obj.id);
                    w.start_capture_stream();
                } else if is_playback_node(obj) {
                    let Ok(node) = registry.bind::<Node, _>(obj) else {
                        return;
                    };
                    let (id, weak) = (obj.id, weak.clone());
                    let listener = node
                        .add_listener_local()
                        .info(move |info| {
                            let Some(w) = weak.upgrade() else { return };
                            let mut w = w.borrow_mut();
                            if !info.change_mask().contains(NodeChangeMask::PROPS) {
                                return;
                            }
                            if let Some(entry) = w.streams.get_mut(&id) {
                                entry.2 = Some(collect(info.props()));
                                w.sync_links();
                            }
                        })
                        .register();
                    w.streams.insert(obj.id, (node, listener, None));
                }
            }
            ObjectType::Client => {
                w.clients.insert(obj.id, collect(obj.props));
                w.sync_links();
            }
            ObjectType::Port => {
                let props = collect(obj.props);
                let Some(node) = props.get("node.id").and_then(|v| v.parse().ok()) else {
                    return;
                };
                w.ports.insert(
                    obj.id,
                    PortInfo {
                        node,
                        output: props.get("port.direction").is_some_and(|d| d == "out"),
                        channel: props.get("audio.channel").cloned().unwrap_or_default(),
                    },
                );
                w.sync_links();
            }
            _ => {}
        }
    }

    fn global_removed(&mut self, id: u32) {
        self.clients.remove(&id);
        if self.streams.remove(&id).is_some() {
            // The server already destroyed links attached to that node.
            self.links.retain(|k, _| k.0 != id);
        }
        if self.ports.remove(&id).is_some() {
            self.links.retain(|k, _| k.1 != id && k.2 != id);
        }
        if self.sink_id == Some(id) {
            tracing::warn!("app audio sink disappeared");
            self.sink_id = None;
            self.links.clear();
        }
    }

    fn start_capture_stream(&mut self) {
        let Some(on_pcm) = self.on_pcm.take() else {
            return;
        };
        match build_capture_stream(&self.core, &self.sink_name, on_pcm) {
            Ok(s) => self.capture = Some(s),
            Err(e) => tracing::error!("app audio capture stream failed: {e:#}"),
        }
    }

    /// Pick (left, right) ports of a node in one direction: FL/FR, else the first two, else mono.
    fn pick_ports(&self, node: u32, output: bool) -> Option<(u32, u32)> {
        let mut ids: Vec<(u32, &str)> = self
            .ports
            .iter()
            .filter(|(_, p)| p.node == node && p.output == output)
            .map(|(id, p)| (*id, p.channel.as_str()))
            .collect();
        ids.sort_unstable();
        let find = |ch: &str| {
            ids.iter()
                .find(|(_, c)| c.eq_ignore_ascii_case(ch))
                .map(|p| p.0)
        };
        match (find("FL"), find("FR")) {
            (Some(l), Some(r)) => Some((l, r)),
            _ if ids.len() >= 2 => Some((ids[0].0, ids[1].0)),
            _ => ids.first().map(|p| (p.0, p.0)),
        }
    }

    fn sync_links(&mut self) {
        let Some(sink_id) = self.sink_id else { return };
        let Some((sink_l, sink_r)) = self.pick_ports(sink_id, false) else {
            return;
        };
        let mut desired = HashSet::new();
        for (&node, (_, _, props)) in &self.streams {
            let Some(props) = props else { continue };
            if !self.filter.matches(stream_pid(props, &self.clients)) {
                continue;
            }
            if let Some((l, r)) = self.pick_ports(node, true) {
                desired.insert((node, l, sink_l));
                desired.insert((node, r, sink_r));
            }
        }
        let stale: Vec<LinkKey> = self
            .links
            .keys()
            .filter(|k| !desired.contains(k))
            .copied()
            .collect();
        for k in stale {
            if let Some(link) = self.links.remove(&k) {
                let _ = self.core.destroy_object(link);
            }
        }
        for k in desired {
            if self.links.contains_key(&k) {
                continue;
            }
            let props = properties! {
                "object.linger" => "false",
                "link.passive" => "true",
                *pw::keys::LINK_OUTPUT_NODE => k.0.to_string(),
                *pw::keys::LINK_OUTPUT_PORT => k.1.to_string(),
                *pw::keys::LINK_INPUT_NODE => sink_id.to_string(),
                *pw::keys::LINK_INPUT_PORT => k.2.to_string(),
            };
            match self.core.create_object::<Link>("link-factory", &props) {
                Ok(link) => {
                    self.links.insert(k, link);
                }
                Err(e) => tracing::warn!("link {k:?} failed: {e}"),
            }
        }
    }

    fn teardown(&mut self) {
        self.capture = None;
        for (_, link) in self.links.drain() {
            let _ = self.core.destroy_object(link);
        }
        self.streams.clear();
        if let Some(sink) = self.sink.take() {
            let _ = self.core.destroy_object(sink);
        }
    }
}

fn build_capture_stream(
    core: &pw::core::CoreRc,
    sink_name: &str,
    on_pcm: PcmCallback,
) -> Result<(
    pw::stream::StreamRc,
    pw::stream::StreamListener<PcmCallback>,
)> {
    let stream = pw::stream::StreamRc::new(
        core.clone(),
        "fluxshare-app-audio",
        properties! {
            *pw::keys::NODE_NAME => format!("{sink_name}-capture"),
            *pw::keys::MEDIA_TYPE => "Audio",
            *pw::keys::MEDIA_CATEGORY => "Capture",
            *pw::keys::MEDIA_ROLE => "Music",
            *pw::keys::STREAM_CAPTURE_SINK => "true",
            "target.object" => sink_name,
            "node.passive" => "true",
            "node.virtual" => "true",
            "node.hidden" => "true",
            "node.dont-fallback" => "true",
            "node.dont-move" => "true",
            "node.dont-reconnect" => "true",
            "stream.dont-remix" => "true",
        },
    )?;
    let listener = stream
        .add_local_listener_with_user_data(on_pcm)
        .process(|stream, on_pcm| {
            let Some(mut buffer) = stream.dequeue_buffer() else {
                return;
            };
            let Some(data) = buffer.datas_mut().first_mut() else {
                return;
            };
            let (offset, size) = (data.chunk().offset() as usize, data.chunk().size() as usize);
            let Some(bytes) = data.data() else { return };
            let end = offset.saturating_add(size).min(bytes.len());
            let Some(bytes) = bytes.get(offset..end) else {
                return;
            };
            let bytes = &bytes[..bytes.len() / 4 * 4]; // whole stereo frames
            if bytes.is_empty() {
                return;
            }
            // SAFETY: i16 has no invalid bit patterns; align_to handles alignment.
            let (head, pcm, _) = unsafe { bytes.align_to::<i16>() };
            if head.is_empty() {
                on_pcm(pcm);
            } else {
                let pcm: Vec<i16> = bytes
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|b| i16::from_ne_bytes(*b))
                    .collect();
                on_pcm(&pcm);
            }
        })
        .register()?;

    let mut info = AudioInfoRaw::new();
    info.set_format(AudioFormat::S16LE);
    info.set_rate(RATE);
    info.set_channels(2);
    let mut position = [0; spa::param::audio::MAX_CHANNELS];
    position[0] = spa::sys::SPA_AUDIO_CHANNEL_FL;
    position[1] = spa::sys::SPA_AUDIO_CHANNEL_FR;
    info.set_position(position);
    let obj = Object {
        type_: spa::utils::SpaTypes::ObjectParamFormat.as_raw(),
        id: spa::param::ParamType::EnumFormat.as_raw(),
        properties: info.into(),
    };
    let bytes = PodSerializer::serialize(std::io::Cursor::new(Vec::new()), &Value::Object(obj))
        .map_err(|e| anyhow!("pod serialize: {e:?}"))?
        .0
        .into_inner();
    let mut params = [Pod::from_bytes(&bytes).ok_or_else(|| anyhow!("bad format pod"))?];
    stream.connect(
        spa::utils::Direction::Input,
        None,
        pw::stream::StreamFlags::AUTOCONNECT | pw::stream::StreamFlags::MAP_BUFFERS,
        &mut params,
    )?;
    Ok((stream, listener))
}
