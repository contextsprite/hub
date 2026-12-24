//! Leases: a person's phone unlocks the box after a restart without them.
//!
//! The box keeps each person's keys locked under a lease key that only that
//! phone holds. After a restart the phone sends the lease key, sealed to a
//! key the box made at this start, and names the next one; the box unlocks
//! and locks its copy again under the next key, so an old lease key copied
//! from a phone backup opens nothing. The box alone can never open its copy.

use anyhow::{Result, anyhow};
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use sprite_proto::{BoxState, Home, LEASE_SECS, LeaseKeys, LeaseMade, LeaseRequest, LeaseState, PushTarget, b64, seal, unb64};

use crate::hub::{Device, Hub};
use crate::now;

/// A lease that fails to open this many times in a row is deleted.
const MAX_FAILS: i64 = 10;

#[derive(Debug)]
pub enum LeaseError {
    /// The request was made for an earlier start of the box.
    Restarted,
    /// This device has no lease, or it ran out.
    NoLease,
    /// None of the keys the device sent opens the box's copy.
    WrongKey,
    /// Making a lease needs the person's data to be unlocked.
    Locked,
    Bad(String),
}

/// What the box keeps under a lease key.
#[derive(Serialize, Deserialize)]
struct Kept {
    data_key: String,
    #[serde(default)]
    household_key: Option<String>,
}

impl Hub {
    fn lease_context(&self, device_id: &str) -> Vec<u8> {
        format!("sprite lease v1 {} {device_id}", self.box_id).into_bytes()
    }

    fn lease_expiry(&self, device_id: &str) -> Option<u64> {
        self.db()
            .query_row("SELECT expires_at FROM leases WHERE device_id = ?1", [device_id], |r| r.get::<_, i64>(0))
            .optional()
            .ok()
            .flatten()
            .map(|t| t as u64)
            .filter(|t| *t > now())
    }

    pub fn lease_state(&self, device: &Device) -> LeaseState {
        let expires_at = self.lease_expiry(&device.device_id).unwrap_or(0);
        LeaseState {
            state: self.state(&device.person_id),
            boot_id: self.boot_id.clone(),
            boot_key: self.boot_key.clone(),
            leased: expires_at > 0,
            expires_at,
            home: self.home(),
        }
    }

    fn lease_keys(&self, req: &LeaseRequest) -> Result<(Vec<[u8; 32]>, [u8; 32]), LeaseError> {
        if req.boot_id != self.boot_id {
            return Err(LeaseError::Restarted);
        }
        let bad = |what: &str| LeaseError::Bad(what.to_string());
        let sealed = unb64(&req.sealed).map_err(|_| bad("sealed is not base64"))?;
        let plain = seal::open(&self.boot_secret, self.boot_id.as_bytes(), &sealed).map_err(|_| bad("sealed does not open with this start's key"))?;
        let keys: LeaseKeys = serde_json::from_slice(&plain).map_err(|_| bad("sealed does not hold lease keys"))?;
        let key = |s: &str| -> Result<[u8; 32], LeaseError> { unb64(s).ok().and_then(|k| k.try_into().ok()).ok_or_else(|| bad("a lease key is 32 bytes")) };
        let held = keys.held.iter().take(4).map(|k| key(k)).collect::<Result<Vec<_>, _>>()?;
        Ok((held, key(&keys.next)?))
    }

    fn lease_store(&self, device: &Device, next: &[u8; 32]) -> Result<u64> {
        let data_key = *self.keys.lock().unwrap().get(&device.person_id).ok_or_else(|| anyhow!("locked"))?;
        let kept = Kept {
            data_key: b64(&data_key),
            household_key: self.household_key.lock().unwrap().map(|k| b64(&k)),
        };
        let wrapped = seal::wrap(next, &self.lease_context(&device.device_id), &serde_json::to_vec(&kept)?);
        let expires_at = now() + LEASE_SECS;
        self.db().execute(
            "INSERT INTO leases (device_id, person_id, wrapped, created_at, expires_at, fails) VALUES (?1, ?2, ?3, ?4, ?5, 0)
             ON CONFLICT (device_id) DO UPDATE SET wrapped = ?3, expires_at = ?5, fails = 0",
            params![device.device_id, device.person_id, wrapped, now() as i64, expires_at as i64],
        )?;
        Ok(expires_at)
    }

    /// Make or renew this device's lease. The person's data must be open.
    pub fn lease_make(&self, device: &Device, req: &LeaseRequest) -> Result<LeaseMade, LeaseError> {
        if self.store(&device.person_id).is_none() {
            return Err(LeaseError::Locked);
        }
        let (_, next) = self.lease_keys(req)?;
        let expires_at = self.lease_store(device, &next).map_err(|e| LeaseError::Bad(e.to_string()))?;
        Ok(LeaseMade {
            state: BoxState::Ready,
            expires_at,
            home: self.home(),
        })
    }

    /// Unlock with a lease, and move the lease on to its next key.
    pub fn lease_answer(&self, device: &Device, req: &LeaseRequest) -> Result<LeaseMade, LeaseError> {
        let (held, next) = self.lease_keys(req)?;
        let row: Option<(Vec<u8>, i64)> = self
            .db()
            .query_row("SELECT wrapped, expires_at FROM leases WHERE device_id = ?1", [&device.device_id], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .optional()
            .map_err(|e| LeaseError::Bad(e.to_string()))?;
        let Some((wrapped, expires_at)) = row else {
            return Err(LeaseError::NoLease);
        };
        if expires_at as u64 <= now() {
            self.lease_drop(&device.device_id);
            return Err(LeaseError::NoLease);
        }
        let context = self.lease_context(&device.device_id);
        let kept = held
            .iter()
            .find_map(|key| seal::unwrap(key, &context, &wrapped).ok())
            .and_then(|plain| serde_json::from_slice::<Kept>(&plain).ok());
        let Some(kept) = kept else {
            let _ = self
                .db()
                .execute("UPDATE leases SET fails = fails + 1 WHERE device_id = ?1", [&device.device_id]);
            let _ = self
                .db()
                .execute("DELETE FROM leases WHERE device_id = ?1 AND fails >= ?2", params![device.device_id, MAX_FAILS]);
            return Err(LeaseError::WrongKey);
        };
        let key = |s: &str| unb64(s).map_err(|_| LeaseError::WrongKey);
        let household = match &kept.household_key {
            Some(k) => Some(key(k)?),
            None => None,
        };
        self.unlock(&device.person_id, &key(&kept.data_key)?, household.as_deref())
            .map_err(|_| LeaseError::WrongKey)?;
        let expires_at = self.lease_store(device, &next).map_err(|e| LeaseError::Bad(e.to_string()))?;
        Ok(LeaseMade {
            state: BoxState::Ready,
            expires_at,
            home: self.home(),
        })
    }

    pub fn lease_drop(&self, device_id: &str) {
        let _ = self.db().execute("DELETE FROM leases WHERE device_id = ?1", [device_id]);
    }

    pub(crate) fn leases_drop_person(&self, person_id: &str) {
        let _ = self.db().execute("DELETE FROM leases WHERE person_id = ?1", [person_id]);
    }

    // ---- where to send a wake-up ----

    pub fn push_target_set(&self, device_id: &str, target: &PushTarget) -> Result<()> {
        if target.token.trim().is_empty() {
            self.db().execute("DELETE FROM push_targets WHERE device_id = ?1", [device_id])?;
            return Ok(());
        }
        if !matches!(target.platform.as_str(), "apns" | "fcm") || target.token.len() > 4096 {
            anyhow::bail!("platform is apns or fcm, with the token the platform gave the app");
        }
        self.db().execute(
            "INSERT INTO push_targets (device_id, platform, token, environment, updated_at) VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT (device_id) DO UPDATE SET platform = ?2, token = ?3, environment = ?4, updated_at = ?5",
            params![device_id, target.platform, target.token.trim(), target.environment, now() as i64],
        )?;
        Ok(())
    }

    /// Every device of a person that gave a push token, by device id, with
    /// the last use of it that was written down.
    pub(crate) fn push_targets_of(&self, person_id: &str) -> Vec<(String, PushTarget, u64)> {
        let db = self.db();
        let Ok(mut stmt) = db.prepare(
            "SELECT p.device_id, p.platform, p.token, p.environment, d.last_used FROM push_targets p
             JOIN devices d ON d.id = p.device_id AND d.revoked = 0 WHERE d.person_id = ?1 AND p.token != ''",
        ) else {
            return Vec::new();
        };
        let rows = stmt.query_map([person_id], |r| {
            let target = PushTarget {
                platform: r.get(1)?,
                token: r.get(2)?,
                environment: r.get(3)?,
            };
            Ok((r.get::<_, String>(0)?, target, r.get::<_, i64>(4)? as u64))
        });
        rows.map(|rows| rows.flatten().collect()).unwrap_or_default()
    }

    /// Devices worth waking, by device id: those of people whose data is
    /// locked, that hold a lease and gave a push token. With `renew_within`,
    /// instead those whose lease runs out within that many seconds.
    pub(crate) fn push_targets(&self, renew_within: Option<u64>) -> Vec<(String, PushTarget)> {
        let db = self.db();
        let Ok(mut stmt) = db.prepare(
            "SELECT l.device_id, l.person_id, l.expires_at, p.platform, p.token, p.environment FROM leases l
             JOIN push_targets p ON p.device_id = l.device_id
             JOIN devices d ON d.id = l.device_id AND d.revoked = 0
             WHERE l.expires_at > ?1",
        ) else {
            return Vec::new();
        };
        let rows = stmt.query_map([now() as i64], |r| {
            let target = PushTarget {
                platform: r.get(3)?,
                token: r.get(4)?,
                environment: r.get(5)?,
            };
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)? as u64, target))
        });
        let Ok(rows) = rows else {
            return Vec::new();
        };
        rows.flatten()
            .filter(|(_, person, expires, _)| match renew_within {
                Some(secs) => *expires < now() + secs,
                None => self.store(person).is_none(),
            })
            .map(|(device, _, _, target)| (device, target))
            .collect()
    }

    pub fn home(&self) -> Home {
        Home {
            gateway: self.gateway.clone(),
            net: self.net.lock().unwrap().clone(),
        }
    }
}

/// The address of the router this machine sends its traffic through. Its
/// hardware address is left out on purpose: inside a container the router
/// is the container engine's bridge, whose hardware address changes when the
/// host restarts, and a restart is exactly when this is compared. The push
/// relay's view of the public network carries the weight of the home check.
pub fn gateway() -> String {
    let routes = std::fs::read_to_string("/proc/net/route").unwrap_or_default();
    routes
        .lines()
        .skip(1)
        .find_map(|line| {
            let f: Vec<&str> = line.split_whitespace().collect();
            if f.len() > 2 && f[1] == "00000000" {
                let n = u32::from_str_radix(f[2], 16).ok()?;
                Some(std::net::Ipv4Addr::from(n.swap_bytes()).to_string())
            } else {
                None
            }
        })
        .unwrap_or_default()
}
