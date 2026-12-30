use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::io::Read;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub const DEFAULT_POW_TARGET: &str =
    "00000fffffffffffffffffffffffffffffffffffffffffffffffffffffffffff";
const CHALLENGE_TTL: Duration = Duration::from_secs(300);
const MAX_CHALLENGES: usize = 50_000;

#[derive(Clone)]
pub struct PowManager {
    target_hex: Arc<String>,
    target_bytes: Arc<[u8; 32]>,
    pending: Arc<Mutex<HashMap<String, Instant>>>,
}

impl PowManager {
    pub fn new(target_hex: &str) -> Self {
        let cleaned = target_hex.trim().to_ascii_lowercase();
        let (hex, bytes) = parse_target(&cleaned)
            .map(|b| (cleaned, b))
            .unwrap_or_else(|| {
                (
                    DEFAULT_POW_TARGET.to_owned(),
                    parse_target(DEFAULT_POW_TARGET).expect("valid default pow target"),
                )
            });
        Self {
            target_hex: Arc::new(hex),
            target_bytes: Arc::new(bytes),
            pending: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    pub fn issue(&self) -> (String, String) {
        let mut raw = [0u8; 16];
        if let Ok(mut f) = std::fs::File::open("/dev/urandom") {
            let _ = f.read_exact(&mut raw);
        } else {
            let mut h = Sha256::new();
            h.update(format!("{:?}", Instant::now()).as_bytes());
            raw.copy_from_slice(&h.finalize()[..16]);
        }
        let prefix: String = raw.iter().map(|b| format!("{b:02x}")).collect();
        let now = Instant::now();
        let mut map = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        if map.len() >= MAX_CHALLENGES {
            map.retain(|_, exp| *exp > now);
            if map.len() >= MAX_CHALLENGES {
                if let Some(k) = map.keys().next().cloned() {
                    map.remove(&k);
                }
            }
        }
        map.insert(prefix.clone(), now + CHALLENGE_TTL);
        (prefix, (*self.target_hex).clone())
    }

    /// Verifies `prefix:nonce` against the stored challenge and consumes it (single-use).
    pub fn verify_and_consume(&self, token: &str) -> bool {
        let Some((prefix, nonce)) = token.trim().split_once(':') else {
            return false;
        };
        if prefix.is_empty() || nonce.is_empty() {
            return false;
        }
        let now = Instant::now();
        let exp = {
            let mut map = self.pending.lock().unwrap_or_else(|e| e.into_inner());
            map.remove(prefix)
        };
        let Some(expires_at) = exp else {
            return false;
        };
        if expires_at <= now {
            return false;
        }
        verify_hash(prefix, nonce, &self.target_bytes)
    }
}

pub fn verify_hash(prefix: &str, nonce: &str, target: &[u8; 32]) -> bool {
    let mut h = Sha256::new();
    h.update(prefix.as_bytes());
    h.update(nonce.as_bytes());
    let digest: [u8; 32] = h.finalize().into();
    digest < *target
}

fn parse_target(hex: &str) -> Option<[u8; 32]> {
    if hex.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    for i in 0..32 {
        out[i] = u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn solve(prefix: &str, target_hex: &str) -> String {
        let target = parse_target(target_hex).unwrap();
        let mut nonce: u64 = 0;
        loop {
            let ns = nonce.to_string();
            if verify_hash(prefix, &ns, &target) {
                return format!("{prefix}:{ns}");
            }
            nonce += 1;
        }
    }

    #[test]
    fn issues_verifies_and_consumes_single_use_pow() {
        let mgr = PowManager::new("00ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff");
        let (prefix, target) = mgr.issue();
        let token = solve(&prefix, &target);
        assert!(mgr.verify_and_consume(&token));
        assert!(!mgr.verify_and_consume(&token));
    }

    #[test]
    fn rejects_wrong_nonce_and_unknown_prefix() {
        let mgr = PowManager::new("0000ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff");
        assert!(!mgr.verify_and_consume("deadbeef:0"));
        let (prefix, _) = mgr.issue();
        assert!(!mgr.verify_and_consume(&format!("{prefix}:not-likely-valid")));
    }
}
