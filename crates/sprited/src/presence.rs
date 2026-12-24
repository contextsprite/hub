//! Which of a person's devices is in use.
//!
//! Every signed request from a device counts as use of it. A notice is
//! announced on the device in use only, so the others stay quiet while the
//! person works on one; with none in use it is announced on all of them.
//! What the box learns here stays on the box.

use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::params;
use sprite_proto::{DeviceInfo, PushTarget};

use crate::hub::Hub;
use crate::now;

/// A device that made a request within this long is in use.
pub const IN_USE_SECS: u64 = 5 * 60;

/// A device's last use is written to the box's database at most this often.
/// Between writes it is kept in memory, to the millisecond.
const WRITE_EVERY_SECS: u64 = 60;

/// When a device was last used, and when that was last written down.
#[derive(Clone, Copy, Default)]
pub(crate) struct Used {
    seen_ms: u64,
    written: u64,
}

fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

impl Hub {
    /// A device made a signed request just now.
    pub(crate) fn device_used(&self, device_id: &str) {
        let at = now();
        let write = {
            let mut used = self.used.lock().unwrap_or_else(|e| e.into_inner());
            let entry = used.entry(device_id.to_string()).or_default();
            entry.seen_ms = now_ms();
            let due = at.saturating_sub(entry.written) >= WRITE_EVERY_SECS;
            if due {
                entry.written = at;
            }
            due
        };
        if write {
            let _ = self
                .db()
                .execute("UPDATE devices SET last_used = ?2 WHERE id = ?1", params![device_id, at as i64]);
        }
    }

    /// When the device was last used, in milliseconds: what this start of
    /// the box saw, or else what was written down before it.
    fn last_used_ms(&self, device_id: &str, written: u64) -> u64 {
        let seen = self
            .used
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(device_id)
            .map(|u| u.seen_ms)
            .unwrap_or(0);
        seen.max(written * 1000)
    }

    fn in_use(&self, last_used_ms: u64) -> bool {
        last_used_ms > 0 && now_ms().saturating_sub(last_used_ms) < self.in_use_secs * 1000
    }

    /// Where to announce a notice for a person: the device in use, the most
    /// recently used if there are several; with none in use, every device
    /// of theirs that gave a push token.
    pub(crate) fn news_targets_of(&self, person_id: &str) -> Vec<(String, PushTarget)> {
        let all = self.push_targets_of(person_id);
        let newest = all
            .iter()
            .map(|(device_id, _, written)| self.last_used_ms(device_id, *written))
            .enumerate()
            .filter(|(_, used)| self.in_use(*used))
            .max_by_key(|(_, used)| *used)
            .map(|(i, _)| i);
        let all = all.into_iter().map(|(device_id, target, _)| (device_id, target));
        match newest {
            Some(i) => all.skip(i).take(1).collect(),
            None => all.collect(),
        }
    }

    /// A person's devices, the one asking first. Names are filled in by
    /// whoever holds the person's store.
    pub fn devices_of(&self, person_id: &str, asking: &str) -> Vec<DeviceInfo> {
        let rows: Vec<(String, u64, u64)> = {
            let db = self.db();
            let Ok(mut stmt) = db.prepare("SELECT id, created_at, last_used FROM devices WHERE person_id = ?1 AND revoked = 0 ORDER BY created_at, id") else {
                return Vec::new();
            };
            let rows = stmt.query_map([person_id], |r| Ok((r.get(0)?, r.get::<_, i64>(1)? as u64, r.get::<_, i64>(2)? as u64)));
            rows.map(|rows| rows.flatten().collect()).unwrap_or_default()
        };
        let mut devices: Vec<DeviceInfo> = rows
            .into_iter()
            .map(|(device_id, created_at, written)| {
                let used = self.last_used_ms(&device_id, written);
                DeviceInfo {
                    this: device_id == asking,
                    device_id,
                    name: String::new(),
                    created_at,
                    last_used: used / 1000,
                    in_use: self.in_use(used),
                }
            })
            .collect();
        devices.sort_by_key(|d| !d.this);
        devices
    }
}
