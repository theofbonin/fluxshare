//! `fluxer.rtc.codec-negotiation.v1`: advertise which codecs we can encode/decode so official
//! publishers pick one we can decode and decrypt (VP8/H.264 only, never AV1/H.265/VP9).

use std::collections::HashSet;
use std::hash::{BuildHasher, RandomState};
use std::sync::Mutex;

use livekit::prelude::*;
use serde_json::{Value, json};

pub(crate) const TOPIC: &str = "fluxer.rtc.codec-negotiation.v1";
const SELECT_PROTOCOL: u64 = 1;

pub(crate) struct Negotiation {
    message: Vec<u8>,
    answered: Mutex<HashSet<String>>,
    /// Identities whose op 1 says they cannot decode H.264.
    no_h264: Mutex<HashSet<String>>,
}

impl Negotiation {
    pub(crate) fn new() -> Self {
        Self {
            message: select_protocol(&format!("rtc_{}", uuid_v4())),
            answered: Mutex::default(),
            no_h264: Mutex::default(),
        }
    }

    /// Sends our op 1 (on connect, participant-active, reconnected).
    pub(crate) async fn announce(&self, room: &Room) {
        let packet = DataPacket {
            payload: self.message.clone(),
            topic: Some(TOPIC.to_owned()),
            reliable: true,
            ..Default::default()
        };
        if let Err(e) = room.local_participant().publish_data(packet).await {
            tracing::debug!("codec negotiation publish failed: {e}");
        }
    }

    /// Replies once to an op 1 from an identity we have not answered yet.
    pub(crate) async fn on_message(&self, room: &Room, identity: &str, payload: &[u8]) {
        if payload.len() > 16 * 1024 {
            return;
        }
        let Ok(msg) = serde_json::from_slice::<Value>(payload) else { return };
        if msg["op"].as_u64() != Some(SELECT_PROTOCOL) {
            return;
        }
        if decodes_h264(&msg) {
            self.no_h264.lock().unwrap().remove(identity);
        } else {
            self.no_h264.lock().unwrap().insert(identity.to_owned());
        }
        if self.answered.lock().unwrap().insert(identity.to_owned()) {
            self.announce(room).await;
        }
    }

    pub(crate) fn forget(&self, identity: &str) {
        self.answered.lock().unwrap().remove(identity);
        self.no_h264.lock().unwrap().remove(identity);
    }

    /// Whether every participant that advertised its codecs can decode H.264 (silent ones are
    /// assumed to: Fluxer itself treats them as h264/vp9/vp8-capable).
    pub(crate) fn everyone_decodes_h264(&self) -> bool {
        self.no_h264.lock().unwrap().is_empty()
    }
}

/// Whether an op 1 advertises H.264 decoding (no codec list at all: assume yes).
fn decodes_h264(msg: &Value) -> bool {
    msg["d"]["codecs"].as_array().is_none_or(|codecs| {
        codecs.iter().any(|c| c["name"].as_str().is_some_and(|n| n.eq_ignore_ascii_case("h264")) && c["decode"] == true)
    })
}

fn select_protocol(rtc_connection_id: &str) -> Vec<u8> {
    // (name, payload type, rtx payload type, priority, encode, decode), in Fluxer's preference order.
    const VIDEO: [(&str, u8, u8, u32, bool, bool); 5] = [
        ("AV1", 101, 102, 5000, false, false),
        ("H265", 105, 106, 4000, false, false),
        ("H264", 103, 104, 3000, true, true),
        ("VP9", 109, 110, 2000, false, false),
        ("VP8", 107, 108, 1000, true, true),
    ];
    let mut codecs = vec![json!({
        "name": "opus", "type": "audio", "payload_type": 120, "priority": 1000,
        "encode": true, "decode": true,
    })];
    codecs.extend(VIDEO.iter().map(|&(name, pt, rtx, priority, encode, decode)| {
        json!({
            "name": name, "type": "video", "payload_type": pt, "rtx_payload_type": rtx,
            "priority": priority, "encode": encode, "decode": decode,
        })
    }));
    let msg = json!({
        "op": SELECT_PROTOCOL,
        "d": {
            "protocol": "livekit",
            "data": { "mode": "livekit-sfu" },
            "codecs": codecs,
            "rtc_connection_id": rtc_connection_id,
            "experiments": [],
        }
    });
    serde_json::to_vec(&msg).expect("static json")
}

/// Random v4-style UUID string (only used as an opaque id).
fn uuid_v4() -> String {
    let a = RandomState::new().hash_one(std::time::SystemTime::now());
    let b = RandomState::new().hash_one(std::process::id());
    let x = ((a as u128) << 64 | b as u128) & !(0xf << 76) & !(0x3 << 62) | (0x4 << 76) | (0x2 << 62);
    let h = format!("{x:032x}");
    format!("{}-{}-{}-{}-{}", &h[0..8], &h[8..12], &h[12..16], &h[16..20], &h[20..32])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn select_protocol_shape() {
        let v: Value = serde_json::from_slice(&select_protocol("rtc_x")).unwrap();
        assert_eq!(v["op"], 1);
        assert_eq!(v["d"]["data"]["mode"], "livekit-sfu");
        let codecs = v["d"]["codecs"].as_array().unwrap();
        assert_eq!(codecs.len(), 6);
        let decodable: Vec<_> =
            codecs.iter().filter(|c| c["type"] == "video" && c["decode"] == true).map(|c| &c["name"]).collect();
        assert_eq!(decodable, ["H264", "VP8"]);
        assert!(decodes_h264(&v));
        assert!(!decodes_h264(&json!({"op": 1, "d": {"codecs": [{"name": "VP8", "decode": true}]}})));
        assert!(!decodes_h264(&json!({"op": 1, "d": {"codecs": [{"name": "H264", "decode": false}]}})));
        assert!(decodes_h264(&json!({"op": 1, "d": {}})));
        let id = uuid_v4();
        assert_eq!(id.len(), 36);
        assert_eq!(&id[14..15], "4");
    }
}
