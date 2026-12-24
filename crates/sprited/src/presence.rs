//! Which of a person's devices is in use.
//!
//! A signed request from a device counts as use of it, unless it is one a
//! device makes on its own after a push: asking for a notice's words, or
//! keeping its lease. A notice is announced on the device in use only, so
//! the others stay quiet while the person works on one; with none in use it
//! is announced on all of them. What the box learns here stays on the box.

use std::sync::Arc;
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

/// What the box keeps in memory about a device's use.
#[derive(Clone, Copy, Default)]
pub(crate) struct Used {
    /// When this start of the box last saw it used, in milliseconds. 0 for
    /// not yet.
    seen_ms: u64,
    /// The last use that was written down, in seconds: by this start of the
    /// box, or by the one before it.
    written: u64,
}

impl Used {
    /// What a starting box knows of a device: the last use written down.
    pub(crate) fn stored(written: u64) -> Self {
        Used { seen_ms: 0, written }
    }
}

/// When a device was last used, as far as the box can tell.
#[derive(Clone, Copy)]
struct LastUsed {
    ms: u64,
    /// Whether this start of the box saw it. If not, the time is the one
    /// written down before the restart, and the device may have been used
    /// for up to `WRITE_EVERY_SECS` after it.
    exact: bool,
}

fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

impl Hub {
    /// A person used a device just now. The request that shows it does not
    /// wait for the box to write that down, and does not hear of it if the
    /// write fails.
    pub(crate) fn device_used(self: &Arc<Self>, device_id: &str) {
        let at = now();
        let due = {
            let mut used = self.used.lock().unwrap_or_else(|e| e.into_inner());
            let entry = used.entry(device_id.to_string()).or_default();
            entry.seen_ms = now_ms();
            let due = at.saturating_sub(entry.written) >= WRITE_EVERY_SECS;
            if due {
                entry.written = at;
            }
            due
        };
        if !due {
            return;
        }
        let (hub, device_id) = (self.clone(), device_id.to_string());
        let write = move || {
            let _ = hub
                .db()
                .execute("UPDATE devices SET last_used = ?2 WHERE id = ?1", params![device_id, at as i64]);
        };
        match tokio::runtime::Handle::try_current() {
            Ok(runtime) => drop(runtime.spawn_blocking(write)),
            Err(_) => drop(std::thread::spawn(write)),
        }
    }

    /// When the device was last used: what this start of the box saw, or
    /// else what was written down before it.
    fn last_used(&self, device_id: &str, written: u64) -> LastUsed {
        let seen = self
            .used
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(device_id)
            .map(|u| u.seen_ms)
            .unwrap_or(0);
        match seen {
            0 => LastUsed {
                ms: written * 1000,
                exact: false,
            },
            ms => LastUsed { ms, exact: true },
        }
    }

    fn in_use(&self, last_used_ms: u64) -> bool {
        last_used_ms > 0 && now_ms().saturating_sub(last_used_ms) < self.in_use_secs * 1000
    }

    /// Where to announce a notice for a person: the device in use, the most
    /// recently used if there are several; with none in use, every device
    /// of theirs that gave a push token.
    ///
    /// After a restart the box has only the times it wrote down, which can
    /// be up to `WRITE_EVERY_SECS` old. If the most recent of those is that
    /// close to another device's, the box cannot tell which of the two was
    /// used last, and announces on all.
    pub(crate) fn news_targets_of(&self, person_id: &str) -> Vec<(String, PushTarget)> {
        let all = self.push_targets_of(person_id);
        let used: Vec<LastUsed> = all.iter().map(|(device_id, _, written)| self.last_used(device_id, *written)).collect();
        let newest = (0..used.len())
            .filter(|i| self.in_use(used[*i].ms))
            .max_by_key(|i| used[*i].ms)
            .filter(|newest| {
                let is = used[*newest];
                is.exact
                    || !used
                        .iter()
                        .enumerate()
                        .any(|(i, other)| i != *newest && !other.exact && other.ms > 0 && is.ms.abs_diff(other.ms) <= WRITE_EVERY_SECS * 1000)
            });
        let all = all.into_iter().map(|(device_id, target, _)| (device_id, target));
        match newest {
            Some(i) => all.skip(i).take(1).collect(),
            None => all.collect(),
        }
    }

    /// A person's devices, the one asking first. Names are filled in by
    /// whoever holds the person's store.
    pub fn devices_of(&self, person_id: &str, asking: &str) -> Vec<DeviceInfo> {
        let rows: Vec<(String, u64, u64, String, bool, bool)> = {
            let db = self.db();
            let Ok(mut stmt) = db.prepare(
                "SELECT d.id, d.created_at, d.last_used, d.how, EXISTS (SELECT 1 FROM leases l WHERE l.device_id = d.id), d.waiting
                 FROM devices d WHERE d.person_id = ?1 AND d.revoked = 0 ORDER BY d.created_at, d.rowid",
            ) else {
                return Vec::new();
            };
            let rows = stmt.query_map([person_id], |r| {
                Ok((
                    r.get(0)?,
                    r.get::<_, i64>(1)? as u64,
                    r.get::<_, i64>(2)? as u64,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                ))
            });
            rows.map(|rows| rows.flatten().collect()).unwrap_or_default()
        };
        let mut devices: Vec<DeviceInfo> = rows
            .into_iter()
            .map(|(device_id, created_at, written, how, leased, waiting)| {
                let used = self.last_used(&device_id, written).ms;
                DeviceInfo {
                    this: device_id == asking,
                    device_id,
                    name: String::new(),
                    created_at,
                    last_used: used / 1000,
                    in_use: self.in_use(used),
                    how,
                    leased,
                    waiting,
                }
            })
            .collect();
        devices.sort_by_key(|d| !d.this);
        devices
    }
}
