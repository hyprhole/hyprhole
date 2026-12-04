//! Pairing (one-time code shown on the desktop) and device tokens.
//!
//! Tokens are random 256-bit values; only their SHA-256 is stored on disk.

use anyhow::{Result, bail};
use base64::Engine;
use rand::Rng;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const COOKIE: &str = "hyprhole_token";
const CODE_TTL: Duration = Duration::from_secs(120);
const MAX_ATTEMPTS: u32 = 5;
const MAX_PENDING: usize = 4;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Device {
    pub id: String,
    pub name: String,
    pub token_sha256: String,
    pub created: u64,
    #[serde(default)]
    pub last_seen: u64,
}

struct Pending {
    code: String,
    name: String,
    created: Instant,
    attempts: u32,
}

#[derive(Clone)]
pub struct Auth {
    path: PathBuf,
    devices: Arc<Mutex<Vec<Device>>>,
    pending: Arc<Mutex<HashMap<String, Pending>>>,
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

fn sha(s: &str) -> String {
    let d = Sha256::digest(s.as_bytes());
    d.iter().map(|b| format!("{b:02x}")).collect()
}

fn rand_b64(n: usize) -> String {
    let mut b = vec![0u8; n];
    rand::rng().fill(&mut b[..]);
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(b)
}

fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

impl Auth {
    pub fn load() -> Result<Self> {
        let path = crate::config::state_dir().join("devices.json");
        let devices = match std::fs::read_to_string(&path) {
            Ok(t) => serde_json::from_str(&t)?,
            Err(_) => vec![],
        };
        Ok(Self { path, devices: Arc::new(Mutex::new(devices)), pending: Default::default() })
    }

    fn save(&self, devices: &[Device]) -> Result<()> {
        if let Some(dir) = self.path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let tmp = self.path.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_vec_pretty(devices)?)?;
        // Token hashes are still worth keeping private.
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600))?;
        std::fs::rename(tmp, &self.path)?;
        Ok(())
    }

    pub fn devices(&self) -> Vec<Device> {
        self.devices.lock().unwrap().clone()
    }

    pub fn revoke(&self, id: &str) -> Result<bool> {
        let mut d = self.devices.lock().unwrap();
        let before = d.len();
        d.retain(|x| x.id != id);
        let removed = d.len() != before;
        self.save(&d)?;
        Ok(removed)
    }

    /// Returns the device id if `token` is valid.
    pub fn check(&self, token: &str) -> Option<String> {
        let h = sha(token);
        let mut d = self.devices.lock().unwrap();
        let dev = d.iter_mut().find(|x| ct_eq(x.token_sha256.as_bytes(), h.as_bytes()))?;
        let t = now();
        let id = dev.id.clone();
        if t.saturating_sub(dev.last_seen) > 3600 {
            dev.last_seen = t;
            let snapshot = d.clone();
            drop(d);
            let _ = self.save(&snapshot);
        }
        Some(id)
    }

    /// Start pairing: returns (pair_id, code). The caller shows the code on the desktop only.
    pub fn start(&self, name: &str) -> Result<(String, String)> {
        let mut p = self.pending.lock().unwrap();
        p.retain(|_, v| v.created.elapsed() < CODE_TTL);
        if p.len() >= MAX_PENDING {
            bail!("too many pairing attempts in progress; try again in a couple of minutes");
        }
        let code = format!("{:06}", rand::rng().random_range(0..1_000_000u32));
        let id = rand_b64(12);
        let name: String = name.chars().filter(|c| !c.is_control()).take(60).collect();
        p.insert(id.clone(), Pending { code: code.clone(), name, created: Instant::now(), attempts: 0 });
        Ok((id, code))
    }

    /// Finish pairing: returns a new device token on success.
    pub fn finish(&self, pair_id: &str, code: &str) -> Result<String> {
        let name = {
            let mut p = self.pending.lock().unwrap();
            let Some(pend) = p.get_mut(pair_id) else { bail!("pairing request expired; start again") };
            if pend.created.elapsed() > CODE_TTL {
                p.remove(pair_id);
                bail!("pairing code expired; start again");
            }
            pend.attempts += 1;
            if !ct_eq(pend.code.as_bytes(), code.trim().as_bytes()) {
                if pend.attempts >= MAX_ATTEMPTS {
                    p.remove(pair_id);
                    bail!("too many wrong codes; start again");
                }
                bail!("wrong code");
            }
            p.remove(pair_id).unwrap().name
        };
        let token = rand_b64(32);
        let dev = Device {
            id: rand_b64(6),
            name: if name.is_empty() { "phone".into() } else { name },
            token_sha256: sha(&token),
            created: now(),
            last_seen: now(),
        };
        let mut d = self.devices.lock().unwrap();
        d.push(dev);
        self.save(&d)?;
        Ok(token)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_auth() -> Auth {
        let dir = std::env::temp_dir().join(format!("hyprhole-test-{}", rand_b64(6)));
        Auth { path: dir.join("devices.json"), devices: Default::default(), pending: Default::default() }
    }

    #[test]
    fn pairing_issues_a_token_that_checks() {
        let a = tmp_auth();
        let (id, code) = a.start("Pixel").unwrap();
        assert_eq!(code.len(), 6);
        assert!(a.finish(&id, "not-it").is_err());
        let token = a.finish(&id, &code).unwrap();
        assert!(a.check(&token).is_some());
        assert!(a.check("bogus").is_none());
        // Codes are single use.
        assert!(a.finish(&id, &code).is_err());
        let devs = a.devices();
        assert_eq!(devs.len(), 1);
        assert_eq!(devs[0].name, "Pixel");
        assert_ne!(devs[0].token_sha256, token, "only the hash is stored");
        assert!(a.revoke(&devs[0].id).unwrap());
        assert!(a.check(&token).is_none());
    }

    #[test]
    fn too_many_wrong_codes_kill_the_request() {
        let a = tmp_auth();
        let (id, code) = a.start("").unwrap();
        for _ in 0..MAX_ATTEMPTS {
            let _ = a.finish(&id, "000000x");
        }
        assert!(a.finish(&id, &code).is_err());
    }

    #[test]
    fn pending_requests_are_capped() {
        let a = tmp_auth();
        for _ in 0..MAX_PENDING {
            a.start("x").unwrap();
        }
        assert!(a.start("x").is_err());
    }
}
