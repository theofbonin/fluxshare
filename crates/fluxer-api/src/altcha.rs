//! ALTCHA v2 proof-of-work solver, `PBKDF2/SHA-256` (spec §2.4).

use std::num::NonZeroU32;
use std::sync::atomic::{AtomicU32, Ordering};

use anyhow::{Context, Result, bail};
use base64::Engine;
use serde_json::{Value, json};

/// Highest counter we try; the server's `max_counter` is at most 20000.
const COUNTER_LIMIT: u32 = 1_000_000;

/// Solves `altcha_challenge` (the `{parameters, signature}` object) and returns the
/// `X-Captcha-Token` header value. CPU-bound: call from a blocking thread.
pub(crate) fn solve(challenge: &Value) -> Result<String> {
    let p = challenge.get("parameters").context("challenge has no parameters")?;
    let s = |k: &str| p.get(k).and_then(Value::as_str).with_context(|| format!("challenge missing {k}"));
    let n = |k: &str| p.get(k).and_then(Value::as_u64).with_context(|| format!("challenge missing {k}"));

    let algorithm = s("algorithm")?;
    if algorithm != "PBKDF2/SHA-256" {
        bail!("unsupported captcha algorithm {algorithm}");
    }
    let nonce = hex_decode(s("nonce")?)?;
    let salt = hex_decode(s("salt")?)?;
    let prefix = s("keyPrefix")?.to_ascii_lowercase();
    let cost = NonZeroU32::new(u32::try_from(n("cost")?)?).context("cost is 0")?;
    let key_len = usize::try_from(n("keyLength")?)?;
    if key_len == 0 || key_len > 64 {
        bail!("bad keyLength {key_len}");
    }

    let threads = std::thread::available_parallelism().map_or(2, |n| n.get()).min(8) as u32;
    let found = AtomicU32::new(u32::MAX);
    std::thread::scope(|scope| {
        for t in 0..threads {
            let (nonce, salt, prefix, found) = (&nonce, &salt, &prefix, &found);
            scope.spawn(move || {
                let mut password = nonce.clone();
                password.extend_from_slice(&[0; 4]);
                let mut key = vec![0u8; key_len];
                let mut counter = t;
                while counter < COUNTER_LIMIT && counter < found.load(Ordering::Relaxed) {
                    let len = password.len();
                    password[len - 4..].copy_from_slice(&counter.to_be_bytes());
                    derive(cost, salt, &password, &mut key);
                    if hex_encode(&key).starts_with(prefix.as_str()) {
                        found.fetch_min(counter, Ordering::Relaxed);
                        return;
                    }
                    counter += threads;
                }
            });
        }
    });

    let counter = found.into_inner();
    if counter == u32::MAX {
        bail!("captcha challenge could not be solved");
    }
    let mut password = nonce;
    password.extend_from_slice(&counter.to_be_bytes());
    let mut key = vec![0u8; key_len];
    derive(cost, &salt, &password, &mut key);

    let payload = json!({
        "challenge": {"parameters": p, "signature": challenge.get("signature")},
        "solution": {"counter": counter, "derivedKey": hex_encode(&key)},
    });
    Ok(base64::engine::general_purpose::STANDARD.encode(payload.to_string()))
}

fn derive(cost: NonZeroU32, salt: &[u8], password: &[u8], out: &mut [u8]) {
    ring::pbkdf2::derive(ring::pbkdf2::PBKDF2_HMAC_SHA256, cost, salt, password, out);
}

fn hex_decode(s: &str) -> Result<Vec<u8>> {
    if !s.len().is_multiple_of(2) {
        bail!("odd-length hex");
    }
    (0..s.len()).step_by(2).map(|i| Ok(u8::from_str_radix(&s[i..i + 2], 16)?)).collect()
}

fn hex_encode(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Live challenge from the spec; the counter is known to be 722.
    #[test]
    fn solves_spec_challenge() {
        let ch = json!({"parameters": {"algorithm": "PBKDF2/SHA-256", "cost": 5000, "expiresAt": 1795899190,
            "keyLength": 32, "keyPrefix": "28e8609acec881b971070b49eb89ae09", "keySignature": "cf75",
            "nonce": "cf2ffe765089b1ccacd283faa9c6b058", "salt": "683f8b38feb0ffb4b0e89d670b77361e"},
            "signature": "9404"});
        let token = solve(&ch).unwrap();
        let decoded: Value =
            serde_json::from_slice(&base64::engine::general_purpose::STANDARD.decode(token).unwrap()).unwrap();
        assert_eq!(decoded["solution"]["counter"], 722);
        let dk = decoded["solution"]["derivedKey"].as_str().unwrap();
        assert_eq!(dk.len(), 64);
        assert!(dk.starts_with("28e8609acec881b971070b49eb89ae09"));
        assert_eq!(decoded["challenge"]["parameters"], ch["parameters"]);
        assert_eq!(decoded["challenge"]["signature"], "9404");
    }

    #[test]
    fn rejects_unknown_algorithm() {
        let ch = json!({"parameters": {"algorithm": "SHA-1", "cost": 1, "keyLength": 32, "keyPrefix": "00",
            "nonce": "00", "salt": "00"}, "signature": "x"});
        assert!(solve(&ch).is_err());
    }
}
