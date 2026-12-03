//! Gateway client (spec §3, §4): JSON without compression, heartbeat, IDENTIFY/RESUME,
//! reconnect with backoff, state cache and voice commands.

mod model;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use serde_json::value::RawValue;
use serde_json::{Value, json};
use tokio::net::TcpStream;
use tokio::sync::{mpsc, oneshot};
use tokio::time::{Instant, sleep, timeout};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::protocol::CloseFrame;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

pub use model::{Guild, OwnVoice, Snapshot, User, VoiceChannel, VoiceMember};
use model::Model;

use crate::Instance;

#[derive(Clone, Debug, PartialEq)]
pub enum Event {
    /// A (new) session is ready; the snapshot was rebuilt.
    Ready,
    GuildsChanged,
    /// Voice states changed in this channel (`None`: the change was in an unknown/hidden channel).
    VoiceStatesChanged { guild_id: String, channel_id: Option<String> },
    /// LiveKit grant for our connection. A new one replaces the previous (reconnect LiveKit).
    VoiceServer(VoiceServer),
    /// Join refused or voice connection lost; we are no longer in voice when this is a refusal.
    VoiceError(String),
    /// Fatal: the gateway stopped and will not reconnect (e.g. invalid token).
    Disconnected(String),
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct VoiceServer {
    pub endpoint: String,
    pub token: String,
    pub connection_id: String,
    pub guild_id: Option<String>,
    pub channel_id: Option<String>,
    pub e2ee_key: Option<String>,
}

/// A gateway frame with its payload left unparsed.
#[derive(Deserialize)]
struct Envelope<'a> {
    op: Option<u8>,
    s: Option<u64>,
    #[serde(borrow)]
    t: Option<std::borrow::Cow<'a, str>>,
    #[serde(borrow)]
    d: Option<&'a RawValue>,
}

/// The VOICE_SERVER_UPDATE fields needed before deciding what to do with it.
#[derive(Deserialize)]
struct VoiceServerHead {
    connection_id: Option<String>,
    guild_id: Option<String>,
    channel_id: Option<String>,
    p2p: Option<bool>,
}

#[derive(Deserialize)]
struct GatewayError {
    code: Option<String>,
    message: Option<String>,
}

enum Cmd {
    Join { guild_id: String, channel_id: String },
    Leave,
    Streaming(bool),
    Viewing(Vec<String>),
    Shutdown,
}

/// Cheap to clone. Dropping every handle closes the gateway (and ends voice).
#[derive(Clone)]
pub struct GatewayHandle {
    cmd: mpsc::UnboundedSender<Cmd>,
    model: Arc<Mutex<Model>>,
}

impl GatewayHandle {
    /// Joins a voice channel (leaving the current one first). Expect `Event::VoiceServer` or `Event::VoiceError`.
    pub fn join_voice(&self, guild_id: &str, channel_id: &str) {
        let _ = self.cmd.send(Cmd::Join { guild_id: guild_id.into(), channel_id: channel_id.into() });
    }

    pub fn leave_voice(&self) {
        let _ = self.cmd.send(Cmd::Leave);
    }

    /// Sets `self_stream` on our connection. Call after the screen-share track is published.
    pub fn set_streaming(&self, on: bool) {
        let _ = self.cmd.send(Cmd::Streaming(on));
    }

    /// Sets `viewer_stream_keys` (keys of streams we are watching, see `VoiceMember::stream_key`).
    pub fn set_viewing(&self, stream_keys: Vec<String>) {
        let _ = self.cmd.send(Cmd::Viewing(stream_keys));
    }

    /// Closes the websocket gracefully after every command sent before it (e.g. `leave_voice`)
    /// has been written, and waits until the connection task has ended. Bound it with a timeout:
    /// while reconnecting, commands wait for the next session.
    pub async fn shutdown(self) {
        if self.cmd.send(Cmd::Shutdown).is_ok() {
            self.cmd.closed().await;
        }
    }

    pub fn state(&self) -> Snapshot {
        self.model.lock().unwrap().snap.clone()
    }

    /// Moves a guild in the server list (before guild `before`, `None`: last) and returns the
    /// `guild_folders` to save with [`crate::save_guild_folders`], or `None` if nothing changed.
    pub fn move_guild(&self, id: &str, before: Option<&str>) -> Option<serde_json::Value> {
        self.model.lock().unwrap().move_guild(id, before)
    }

    /// Runs `f` on the current state under the lock, without cloning it. Keep `f` short: the
    /// gateway task waits for the lock.
    pub fn with_state<R>(&self, f: impl FnOnce(&Snapshot) -> R) -> R {
        f(&self.model.lock().unwrap().snap)
    }
}

pub struct Gateway;

impl Gateway {
    /// Connects and waits for READY. Errors if the first connection or IDENTIFY fails
    /// (e.g. invalid token); afterwards reconnects automatically.
    pub async fn connect(inst: &Instance, token: &str) -> Result<(GatewayHandle, mpsc::Receiver<Event>)> {
        let mut url = inst.gateway.clone();
        url.query_pairs_mut().append_pair("v", "1").append_pair("encoding", "json");
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let (ev_tx, ev_rx) = mpsc::channel(256);
        let (ready_tx, ready_rx) = oneshot::channel();
        let model = Arc::new(Mutex::new(Model::default()));
        let conn = Conn {
            url: url.into(),
            token: token.to_owned(),
            model: model.clone(),
            cmd_rx,
            ev_tx,
            ready_tx: Some(ready_tx),
            seq: None,
            p2p_retry: false,
        };
        tokio::spawn(conn.run());
        ready_rx.await.map_err(|_| anyhow!("gateway task ended"))??;
        Ok((GatewayHandle { cmd: cmd_tx, model }, ev_rx))
    }
}

type Ws = WebSocketStream<MaybeTlsStream<TcpStream>>;

enum Exit {
    Shutdown,
    Fatal(String),
    /// Reconnect; resume if we still have a session.
    Reconnect,
}

struct Conn {
    url: String,
    token: String,
    model: Arc<Mutex<Model>>,
    cmd_rx: mpsc::UnboundedReceiver<Cmd>,
    ev_tx: mpsc::Sender<Event>,
    /// Present until the first READY.
    ready_tx: Option<oneshot::Sender<Result<()>>>,
    seq: Option<u64>,
    /// Retrying a join with `p2p:true` to force the channel onto the SFU (spec §4.4).
    p2p_retry: bool,
}

const IGNORED_EVENTS: &[&str] = &[
    "TYPING_START",
    "PRESENCE_UPDATE",
    "MESSAGE_CREATE",
    "MESSAGE_UPDATE",
    "MESSAGE_DELETE",
    "MESSAGE_DELETE_BULK",
    "MESSAGE_REACTION_ADD",
    "MESSAGE_REACTION_REMOVE",
    "MESSAGE_REACTION_REMOVE_ALL",
    "MESSAGE_REACTION_REMOVE_EMOJI",
    "MESSAGE_ACK",
    "GUILD_MEMBER_LIST_UPDATE",
];

impl Conn {
    async fn run(mut self) {
        let mut backoff = Duration::from_secs(1);
        loop {
            if self.cmd_rx.is_closed() {
                return;
            }
            let started = Instant::now();
            let exit = self.connection().await.unwrap_or_else(|e| {
                tracing::warn!("gateway connection failed: {e:#}");
                Exit::Reconnect
            });
            match exit {
                Exit::Shutdown => return,
                Exit::Fatal(msg) => {
                    self.fail(msg).await;
                    return;
                }
                Exit::Reconnect => {
                    if self.ready_tx.is_some() {
                        self.fail("could not connect to the gateway".into()).await;
                        return;
                    }
                }
            }
            if started.elapsed() > Duration::from_secs(60) {
                backoff = Duration::from_secs(1);
            }
            let wait = backoff + Duration::from_millis(jitter_ms(1000));
            tracing::info!("gateway reconnecting in {wait:?}");
            sleep(wait).await;
            backoff = (backoff * 2).min(Duration::from_secs(60));
        }
    }

    async fn fail(&mut self, msg: String) {
        match self.ready_tx.take() {
            Some(tx) => {
                let _ = tx.send(Err(anyhow!(msg)));
            }
            None => {
                let _ = self.ev_tx.send(Event::Disconnected(msg)).await;
            }
        }
    }

    async fn emit(&self, events: Vec<Event>) {
        for e in events {
            let _ = self.ev_tx.send(e).await;
        }
    }

    /// One websocket connection. Returns why it ended.
    async fn connection(&mut self) -> Result<Exit> {
        let (mut ws, _) = timeout(Duration::from_secs(20), tokio_tungstenite::connect_async(&self.url))
            .await
            .context("gateway connect timed out")??;

        let hello = timeout(Duration::from_secs(20), next_json(&mut ws)).await.context("no HELLO")??;
        let Some(hello) = hello else { return Ok(Exit::Reconnect) };
        let interval = hello["d"]["heartbeat_interval"].as_u64().filter(|_| hello["op"] == 10).context("bad HELLO")?;
        let interval = Duration::from_millis(interval);

        let session_id = self.model.lock().unwrap().session_id.clone();
        match (session_id, self.seq) {
            (Some(session_id), Some(seq)) => {
                send(&mut ws, json!({"op": 6, "d": {"token": self.token, "session_id": session_id, "seq": seq}})).await?
            }
            _ => self.identify(&mut ws).await?,
        }

        let mut authed = false;
        let mut acked = true;
        let mut heartbeat = tokio::time::interval_at(
            Instant::now() + interval.mul_f64(jitter_ms(1000) as f64 / 1000.0),
            interval,
        );
        loop {
            tokio::select! {
                _ = heartbeat.tick() => {
                    if !acked {
                        tracing::warn!("gateway heartbeat not acknowledged, reconnecting");
                        close(&mut ws, 4000).await;
                        return Ok(Exit::Reconnect);
                    }
                    acked = false;
                    send(&mut ws, json!({"op": 1, "d": self.seq})).await?;
                }
                cmd = self.cmd_rx.recv(), if authed => {
                    match cmd {
                        None | Some(Cmd::Shutdown) => {
                            close_gracefully(&mut ws).await;
                            return Ok(Exit::Shutdown);
                        }
                        Some(cmd) => self.command(&mut ws, cmd).await?,
                    }
                }
                msg = ws.next() => {
                    let text = match msg {
                        Some(Ok(Message::Text(t))) => t,
                        Some(Ok(Message::Close(frame))) => return Ok(self.on_close(frame)),
                        Some(Ok(_)) => continue,
                        Some(Err(e)) => { tracing::warn!("gateway socket error: {e}"); return Ok(Exit::Reconnect) }
                        None => return Ok(Exit::Reconnect),
                    };
                    // Only the envelope is parsed here; `d` stays raw text until the handler
                    // deserializes it straight into its typed struct (unknown events: never).
                    let p: Envelope = match serde_json::from_str(&text) {
                        Ok(p) => p,
                        Err(e) => { tracing::warn!("bad gateway frame: {e}"); continue }
                    };
                    let d = p.d.map_or("null", RawValue::get);
                    match p.op {
                        Some(0) => {
                            if let Some(s) = p.s { self.seq = Some(s); }
                            let t = p.t.unwrap_or_default();
                            if t == "READY" || t == "RESUMED" { authed = true; }
                            self.dispatch(&mut ws, &t, d).await?;
                        }
                        Some(1) => send(&mut ws, json!({"op": 1, "d": self.seq})).await?,
                        Some(7) => {
                            tracing::info!("gateway asked to reconnect");
                            close(&mut ws, 4000).await;
                            return Ok(Exit::Reconnect);
                        }
                        Some(9) => {
                            tracing::info!("gateway session invalid, identifying again");
                            authed = false;
                            self.session_lost().await;
                            sleep(Duration::from_millis(1000 + jitter_ms(2500))).await;
                            self.identify(&mut ws).await?;
                        }
                        Some(11) => acked = true,
                        Some(12) => self.gateway_error(&mut ws, d).await?,
                        _ => {}
                    }
                }
            }
        }
    }

    async fn identify(&mut self, ws: &mut Ws) -> Result<()> {
        let os = match std::env::consts::OS {
            "linux" => "Linux",
            "windows" => "Windows",
            "macos" => "Mac OS X",
            other => other,
        };
        send(
            ws,
            json!({"op": 2, "d": {
                "token": self.token,
                "properties": {"os": os, "browser": "Fluxer Client", "device": "fluxshare", "e2ee_capable": true},
                "flags": 0,
                "ignored_events": IGNORED_EVENTS,
            }}),
        )
        .await
    }

    fn on_close(&mut self, frame: Option<CloseFrame>) -> Exit {
        let (code, reason) = frame.map(|f| (u16::from(f.code), f.reason.to_string())).unwrap_or((1005, String::new()));
        tracing::info!("gateway closed: {code} {reason}");
        match code {
            4004 => Exit::Fatal("Invalid or revoked token".into()),
            4010..=4012 => Exit::Fatal(format!("Gateway rejected the connection ({code} {reason})")),
            4007 => {
                // Bad sequence: start a fresh session.
                self.model.lock().unwrap().session_id = None;
                Exit::Reconnect
            }
            _ => Exit::Reconnect,
        }
    }

    /// The gateway session ended (op 9 / new READY): the server dropped our voice connection.
    async fn session_lost(&mut self) {
        self.seq = None;
        let had_voice = {
            let mut m = self.model.lock().unwrap();
            m.session_id = None;
            m.snap.voice.take().is_some()
        };
        if had_voice {
            self.emit(vec![Event::VoiceError("Voice disconnected: the gateway session was reset".into())]).await;
        }
    }

    async fn dispatch(&mut self, ws: &mut Ws, t: &str, d: &str) -> Result<()> {
        match t {
            "READY" => {
                // A new session never carries over voice connections.
                let had_voice = self.model.lock().unwrap().snap.voice.take().is_some();
                if had_voice {
                    self.emit(vec![Event::VoiceError("Voice disconnected: the gateway session was reset".into())])
                        .await;
                }
            }
            "RESUMED" => tracing::info!("gateway resumed"),
            "VOICE_SERVER_UPDATE" => return self.voice_server(ws, d).await,
            _ => {}
        }
        let events = self.model.lock().unwrap().apply(t, d);
        if t == "READY"
            && let Some(tx) = self.ready_tx.take()
        {
            let _ = tx.send(Ok(()));
        }
        self.emit(events).await;
        Ok(())
    }

    async fn voice_server(&mut self, ws: &mut Ws, d: &str) -> Result<()> {
        let head: VoiceServerHead = match serde_json::from_str(d) {
            Ok(h) => h,
            Err(e) => {
                tracing::warn!("bad VOICE_SERVER_UPDATE: {e}");
                return Ok(());
            }
        };
        let voice = {
            let mut m = self.model.lock().unwrap();
            let Some(v) = m.snap.voice.as_mut() else { return Ok(()) };
            if let Some(g) = &head.guild_id
                && *g != v.guild_id
            {
                return Ok(());
            }
            v.connection_id = Some(head.connection_id.unwrap_or_default());
            if let Some(c) = head.channel_id {
                v.channel_id = c;
            }
            v.clone()
        };
        if head.p2p == Some(true) {
            if self.p2p_retry {
                // Step 2 of the SFU workaround: convert the channel to LiveKit.
                return send(ws, voice_op(&voice, Some(false))).await;
            }
            send(ws, leave_op(&voice)).await?;
            self.model.lock().unwrap().snap.voice = None;
            self.emit(vec![Event::VoiceError("This voice channel uses peer-to-peer mode, which FluxShare does not support".into())]).await;
            return Ok(());
        }
        self.p2p_retry = false;
        match serde_json::from_str::<VoiceServer>(d) {
            Ok(vs) => self.emit(vec![Event::VoiceServer(vs)]).await,
            Err(e) => tracing::warn!("bad VOICE_SERVER_UPDATE: {e}"),
        }
        Ok(())
    }

    async fn gateway_error(&mut self, ws: &mut Ws, d: &str) -> Result<()> {
        let err = serde_json::from_str(d).unwrap_or(GatewayError { code: None, message: None });
        let code = err.code.as_deref().unwrap_or("UNKNOWN");
        let message = err.message.as_deref().unwrap_or("Voice error");
        tracing::warn!("gateway error {code}: {message}");
        let pending = {
            let m = self.model.lock().unwrap();
            m.snap.voice.clone().filter(|v| v.connection_id.is_none())
        };
        if code == "VOICE_P2P_CONSENT_REQUIRED"
            && let Some(v) = &pending
            && !self.p2p_retry
        {
            if self.model.lock().unwrap().channel_is_p2p_pinned(&v.guild_id, &v.channel_id) {
                self.model.lock().unwrap().snap.voice = None;
                self.emit(vec![Event::VoiceError(
                    "This voice channel is peer-to-peer only, which FluxShare does not support".into(),
                )])
                .await;
                return Ok(());
            }
            // Spec §4.4: join with p2p:true, then switch our connection to p2p:false.
            tracing::info!("channel is in a P2P call, forcing it onto the SFU");
            self.p2p_retry = true;
            return send(ws, voice_op(v, Some(true))).await;
        }
        if pending.is_some() {
            self.model.lock().unwrap().snap.voice = None;
            self.p2p_retry = false;
        }
        if code.starts_with("VOICE_") {
            self.emit(vec![Event::VoiceError(format!("{message} ({code})"))]).await;
        }
        Ok(())
    }

    async fn command(&mut self, ws: &mut Ws, cmd: Cmd) -> Result<()> {
        let current = self.model.lock().unwrap().snap.voice.clone();
        match cmd {
            Cmd::Join { guild_id, channel_id } => {
                if let Some(old) = &current {
                    send(ws, leave_op(old)).await?;
                }
                // Make the guild active so voice state changes arrive live (spec §3.6).
                send(ws, json!({"op": 14, "d": {"subscriptions": {guild_id.as_str(): {"active": true}}}})).await?;
                let v = OwnVoice { guild_id, channel_id, connection_id: None, self_stream: false, viewing: vec![] };
                self.p2p_retry = false;
                send(ws, voice_op(&v, None)).await?;
                self.model.lock().unwrap().snap.voice = Some(v);
            }
            Cmd::Leave => {
                if let Some(old) = &current {
                    send(ws, leave_op(old)).await?;
                }
                self.p2p_retry = false;
                self.model.lock().unwrap().snap.voice = None;
            }
            Cmd::Streaming(on) => self.update_voice(ws, |v| v.self_stream = on).await?,
            Cmd::Viewing(keys) => self.update_voice(ws, |v| v.viewing = keys).await?,
            Cmd::Shutdown => {} // handled by the connection loop
        }
        Ok(())
    }

    async fn update_voice(&mut self, ws: &mut Ws, f: impl FnOnce(&mut OwnVoice)) -> Result<()> {
        let v = {
            let mut m = self.model.lock().unwrap();
            let Some(v) = m.snap.voice.as_mut() else { return Ok(()) };
            f(v);
            v.clone()
        };
        // Before the grant there is no connection to update; the flag is sent with the next update.
        if v.connection_id.is_some() {
            send(ws, voice_op(&v, None)).await?;
        }
        Ok(())
    }
}

/// Full voice state update (op 4). Without `connection_id` this opens a new connection.
fn voice_op(v: &OwnVoice, p2p: Option<bool>) -> Value {
    let mut d = json!({
        "guild_id": v.guild_id,
        "channel_id": v.channel_id,
        "self_mute": true,
        "self_deaf": false,
        "self_video": false,
        "self_stream": v.self_stream,
        "viewer_stream_keys": v.viewing,
    });
    if let Some(c) = &v.connection_id {
        d["connection_id"] = json!(c);
    }
    if let Some(p) = p2p {
        d["p2p"] = json!(p);
    }
    json!({"op": 4, "d": d})
}

/// Leaves our connection, or every connection of this session in the guild if it is still pending.
fn leave_op(v: &OwnVoice) -> Value {
    let mut d = json!({"guild_id": v.guild_id, "channel_id": null, "self_mute": true, "self_deaf": false,
                       "self_video": false, "self_stream": false});
    if let Some(c) = &v.connection_id {
        d["connection_id"] = json!(c);
    }
    json!({"op": 4, "d": d})
}

async fn send(ws: &mut Ws, v: Value) -> Result<()> {
    ws.send(Message::Text(v.to_string().into())).await?;
    Ok(())
}

async fn close(ws: &mut Ws, code: u16) {
    let _ = ws.send(Message::Close(Some(CloseFrame { code: CloseCode::from(code), reason: "".into() }))).await;
}

/// Sends a normal close and waits (briefly) for the server's close reply, so everything sent
/// before has been received.
async fn close_gracefully(ws: &mut Ws) {
    close(ws, 1000).await;
    let _ = timeout(Duration::from_secs(1), async {
        while let Some(Ok(m)) = ws.next().await {
            if m.is_close() {
                break;
            }
        }
    })
    .await;
}

async fn next_json(ws: &mut Ws) -> Result<Option<Value>> {
    while let Some(msg) = ws.next().await {
        match msg? {
            Message::Text(t) => return Ok(Some(serde_json::from_str(&t)?)),
            Message::Close(f) => bail!("gateway closed before HELLO: {f:?}"),
            _ => {}
        }
    }
    Ok(None)
}

fn jitter_ms(max: u64) -> u64 {
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.subsec_nanos());
    u64::from(nanos) % max.max(1)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn voice(conn: Option<&str>) -> OwnVoice {
        OwnVoice {
            guild_id: "g".into(),
            channel_id: "c".into(),
            connection_id: conn.map(Into::into),
            self_stream: true,
            viewing: vec!["g:c:x".into()],
        }
    }

    #[test]
    fn voice_payloads() {
        let join = voice_op(&OwnVoice { self_stream: false, viewing: vec![], ..voice(None) }, None);
        assert_eq!(
            join,
            json!({"op": 4, "d": {"guild_id": "g", "channel_id": "c", "self_mute": true, "self_deaf": false,
                   "self_video": false, "self_stream": false, "viewer_stream_keys": []}})
        );
        let upd = voice_op(&voice(Some("k")), Some(false));
        assert_eq!(upd["d"]["connection_id"], "k");
        assert_eq!(upd["d"]["self_stream"], true);
        assert_eq!(upd["d"]["viewer_stream_keys"], json!(["g:c:x"]));
        assert_eq!(upd["d"]["p2p"], false);
        let leave = leave_op(&voice(Some("k")));
        assert_eq!(leave["d"]["channel_id"], Value::Null);
        assert_eq!(leave["d"]["connection_id"], "k");
        assert!(leave_op(&voice(None))["d"].get("connection_id").is_none());
    }

    /// Leave is written before the close frame, and shutdown returns once the socket is closed.
    #[tokio::test]
    async fn leave_then_shutdown() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
            let text = |v: Value| Message::Text(v.to_string().into());
            ws.send(text(json!({"op": 10, "d": {"heartbeat_interval": 45000}}))).await.unwrap();
            let mut log = vec![];
            while let Some(Ok(m)) = ws.next().await {
                match m {
                    Message::Text(t) => {
                        let v: Value = serde_json::from_str(&t).unwrap();
                        if v["op"] == 2 {
                            let ready = json!({"session_id": "s", "user": {"id": "u", "username": "me"}});
                            ws.send(text(json!({"op": 0, "s": 1, "t": "READY", "d": ready}))).await.unwrap();
                        }
                        log.push(format!("{}:{}", v["op"], v["d"]["channel_id"]));
                    }
                    Message::Close(_) => {
                        log.push("close".into());
                        break;
                    }
                    _ => {}
                }
            }
            log
        });
        let url = |s: &str| reqwest::Url::parse(s).unwrap();
        let inst = Instance {
            api: url("http://127.0.0.1/"),
            gateway: url(&format!("ws://{addr}/")),
            webapp: url("http://127.0.0.1/"),
            captcha: false,
            voice_enabled: true,
            http: reqwest::Client::new(),
        };
        let (gw, _rx) = Gateway::connect(&inst, "t").await.unwrap();
        gw.join_voice("g", "c");
        gw.leave_voice();
        timeout(Duration::from_secs(3), gw.shutdown()).await.expect("shutdown hangs");
        let log = server.await.unwrap();
        assert_eq!(log, ["2:null", "14:null", "4:\"c\"", "4:null", "close"]);
    }

    #[test]
    fn parses_voice_server() {
        let d = json!({"token": "jwt", "endpoint": "wss://xxx.fluxer.media", "connection_id": "b7f3",
                       "channel_id": "2", "guild_id": "1", "e2ee_key": "k"});
        let vs: VoiceServer = serde_json::from_value(d).unwrap();
        assert_eq!(vs.endpoint, "wss://xxx.fluxer.media");
        assert_eq!(vs.e2ee_key.as_deref(), Some("k"));
    }
}
