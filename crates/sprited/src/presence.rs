//! Which of a person's devices is in use.
//!
//! A signed request from a device counts as use of it, unless it is one a
//! device makes on its own after a push: asking for a notice's words, or
//! keeping its lease. A notice is announced on the device in use only, so
//! the others stay quiet while the person works on one; with none in use it
//! is announced on all of them. What the box learns here stays on the box.
//!
//! A phone is told by a push. A device that gets none, such as a desktop,
//! holds a connection to the box while its app runs and is told on that:
//! it is one of the person's devices for a notice for as long as it holds
//! one, and not after.

use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use axum::extract::ws::{Message, WebSocket};
use futures_util::{SinkExt, StreamExt};
use rusqlite::params;
use sprite_proto::{DeviceInfo, HeldNews, PushTarget};

use crate::hub::{Device, Hub};
use crate::now;

/// The platform of a device that is told on a connection it holds.
pub const HELD: &str = "held";

/// How often a held connection is looked at: whether the other end is
/// still there, and whether the device is still paired.
const HELD_CHECK: std::time::Duration = std::time::Duration::from_secs(25);

/// A connection a device holds to be told of notices on.
pub(crate) struct Held {
    person_id: String,
    /// Which connection this is: a device that connects again replaces the
    /// one before, and the one before must not take the new one away as it ends.
    connection: u64,
    tell: tokio::sync::mpsc::UnboundedSender<u64>,
}

/// Keep a device's connection: tell it of each notice meant for it, until
/// it hangs up, stops answering, or is no longer paired.
pub async fn hold(hub: Arc<Hub>, device: Device, socket: WebSocket) {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let connection = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let (tell, mut told) = tokio::sync::mpsc::unbounded_channel();
    hub.held.lock().unwrap_or_else(|e| e.into_inner()).insert(
        device.device_id.clone(),
        Held {
            person_id: device.person_id.clone(),
            connection,
            tell,
        },
    );
    let (mut out, mut from) = socket.split();
    let mut check = tokio::time::interval(HELD_CHECK);
    check.tick().await;
    loop {
        tokio::select! {
            notice = told.recv() => {
                // Another connection of this device took this one's place.
                let Some(notice) = notice else { break };
                let words = serde_json::to_string(&HeldNews { notice }).unwrap_or_default();
                if out.send(Message::Text(words.into())).await.is_err() {
                    break;
                }
            }
            heard = from.next() => match heard {
                None | Some(Err(_)) | Some(Ok(Message::Close(_))) => break,
                Some(Ok(_)) => {}
            },
            _ = check.tick() => {
                let paired = matches!(hub.device(&device.device_id), Ok(Some(_)));
                if !paired || out.send(Message::Ping(Vec::new().into())).await.is_err() {
                    break;
                }
            }
        }
    }
    let mut held = hub.held.lock().unwrap_or_else(|e| e.into_inner());
    if held.get(&device.device_id).is_some_and(|h| h.connection == connection) {
        held.remove(&device.device_id);
    }
}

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

    /// The person's devices that hold a connection now, each with the last
    /// use written down for it.
    fn holding(&self, person_id: &str) -> Vec<(String, u64)> {
        let mut ids: Vec<String> = {
            let held = self.held.lock().unwrap_or_else(|e| e.into_inner());
            held.iter().filter(|(_, h)| h.person_id == person_id).map(|(id, _)| id.clone()).collect()
        };
        ids.sort();
        let db = self.db();
        ids.into_iter()
            .filter_map(|id| {
                db.query_row("SELECT last_used FROM devices WHERE id = ?1 AND revoked = 0", [&id], |r| r.get::<_, i64>(0))
                    .ok()
                    .map(|written| (id, written as u64))
            })
            .collect()
    }

    /// Tell a device of a notice on the connection it holds. False when it
    /// holds none any more.
    pub(crate) fn tell_held(&self, device_id: &str, notice: u64) -> bool {
        let held = self.held.lock().unwrap_or_else(|e| e.into_inner());
        held.get(device_id).is_some_and(|h| h.tell.send(notice).is_ok())
    }

    /// Where to announce a notice for a person: the device in use, the most
    /// recently used if there are several; with none in use, every device
    /// of theirs that gave a push token or holds a connection.
    ///
    /// After a restart the box has only the times it wrote down, which can
    /// be up to `WRITE_EVERY_SECS` old. If the most recent of those is that
    /// close to another device's, the box cannot tell which of the two was
    /// used last, and announces on all.
    pub(crate) fn news_targets_of(&self, person_id: &str) -> Vec<(String, PushTarget)> {
        let mut all = self.push_targets_of(person_id);
        for (device_id, written) in self.holding(person_id) {
            if !all.iter().any(|(id, ..)| *id == device_id) {
                let target = PushTarget {
                    platform: HELD.into(),
                    token: String::new(),
                    environment: String::new(),
                };
                all.push((device_id, target, written));
            }
        }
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
