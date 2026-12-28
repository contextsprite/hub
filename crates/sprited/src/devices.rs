//! One more device for a person: a join code made on a device that is
//! already in, or the person key from their synced keychain. Also taking a
//! device off again. See `sprite_proto::join` for the two proofs.
//!
//! Join codes live in memory only: a restart ends them, and nothing about
//! them is written to `box.db`. A device that waits for a yes is a row there
//! and outlives a restart; the question about it is in its person's data,
//! and is put right when that is opened.
//!
//! A wrong proof of a join code is not counted. The proof does not say
//! which code it was meant for, so a count could only be charged to every
//! live code, and then anyone on the network could end them all with a few
//! requests. Guessing is hopeless without a count: a code has 60 bits and
//! lives ten minutes. Bad person-key signatures are not counted either: a
//! signature cannot be guessed, and any count is a way to lock the person out.
//!
//! The keys reach a device at most twice, and the count is in `box.db`
//! (`devices.keys_given`): once in the answer that made it (1), and once
//! by `GET /v1/keys`, which only the holder of the device's key can sign
//! (2). The second covers a device that joined a locked box, and one that
//! lost the first answer.
//!
//! "Ask me on another device first": with that on, a device that comes in
//! through the person key is kept as waiting. It gets no keys and its signed
//! requests are refused until one of the person's devices allows it; refused
//! or unanswered for ten minutes, it is gone. A join code is a yes already.

use std::collections::HashMap;

use anyhow::{Result, anyhow, bail};
use rusqlite::{OptionalExtension, params};
use sprite_proto::{
    DEVICE_ASK_RUN, DEVICE_ASK_SECS, DeviceKeys, EnrolRequest, EnrolResponse, JOIN_ALPHABET, JOIN_CODE_SECS, JoinCode, JoinLink, MAX_SKEW_SECS, b64,
    enrol_message, join_proof, join_proof_is, new_id, random_bytes, unb64, verify_message,
};

use crate::hub::{Device, Hub};
use crate::now;

/// How many devices one person can have.
pub const MAX_DEVICES: i64 = 12;

struct Code {
    plain: String,
    /// The device that made it; empty for one made at the box's console.
    by_device: String,
    expires_at: u64,
}

/// A device that came in while its person's data was locked: its name and
/// the notice about it are written when the data is next opened.
struct Unwritten {
    person_id: String,
    device_id: String,
    name: String,
    how: &'static str,
}

/// For tests: a pause between reading the questions and settling them, so
/// that a device can be made to come in right there.
fn settle_pause() {
    #[cfg(feature = "test-hooks")]
    if let Some(ms) = std::env::var("SPRITE_TEST_SETTLE_MS").ok().and_then(|s| s.parse::<u64>().ok()) {
        std::thread::sleep(std::time::Duration::from_millis(ms));
    }
}

/// How long a waiting device is kept without an answer.
fn ask_secs() -> u64 {
    #[cfg(feature = "test-hooks")]
    if let Some(secs) = std::env::var("SPRITE_TEST_ASK_SECS").ok().and_then(|s| s.parse::<u64>().ok()) {
        return secs;
    }
    DEVICE_ASK_SECS
}

#[derive(Default)]
pub struct Joins {
    /// One live code per person.
    codes: HashMap<String, Code>,
    unwritten: Vec<Unwritten>,
}

#[derive(Debug)]
pub enum EnrolError {
    /// The code or the signature does not let a device in. One answer for
    /// every such reason, so it says nothing about which it was.
    Refused,
    Full,
    Bad(String),
    Other(anyhow::Error),
}

#[derive(Debug)]
pub enum KeysError {
    Locked,
    Given,
}

/// Twelve characters such as `K7QX-2MFD-9PLA`.
fn new_join_code() -> (String, String) {
    let raw: [u8; 12] = random_bytes();
    let plain: String = raw.iter().map(|b| JOIN_ALPHABET[(b & 31) as usize] as char).collect();
    let shown = format!("{}-{}-{}", &plain[..4], &plain[4..8], &plain[8..]);
    (plain, shown)
}

impl Hub {
    fn joins(&self) -> std::sync::MutexGuard<'_, Joins> {
        self.joins.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// A code for one more device of this device's person. It replaces the
    /// one made before. None for a device that was taken off meanwhile.
    pub fn join_code(&self, device: &Device) -> Option<JoinCode> {
        self.code_make(&device.person_id, &device.device_id)
    }

    /// A code made at the box's console (see `console`), for a person who
    /// may have no device left. Only while their data is open: the keys the
    /// new device needs are then in memory, and nowhere else on the box.
    /// The same rules as any join code. None while the data is locked.
    pub fn console_join_code(&self, person_id: &str) -> Option<JoinCode> {
        self.code_make(person_id, "")
    }

    fn has_keys(&self, person_id: &str) -> bool {
        self.keys.lock().unwrap_or_else(|e| e.into_inner()).contains_key(person_id)
    }

    /// Locking a person's data ends a code made at the console for them.
    pub(crate) fn console_codes_drop(&self, person_id: &str) {
        let mut joins = self.joins();
        if joins.codes.get(person_id).is_some_and(|c| c.by_device.is_empty()) {
            joins.codes.remove(person_id);
        }
    }

    /// `by_device` is the device that asks, or empty for the console.
    fn code_make(&self, person_id: &str, by_device: &str) -> Option<JoinCode> {
        let (plain, shown) = new_join_code();
        let expires_at = now() + JOIN_CODE_SECS;
        {
            // Removal marks the device in the database first and clears its
            // codes under this lock after: looked at under the lock, a
            // removed device either is refused here or has its code cleared.
            // Locking forgets the key first and clears a console code under
            // this lock after, in the same way.
            let mut joins = self.joins();
            let may = if by_device.is_empty() {
                self.has_keys(person_id)
            } else {
                let live: i64 = self
                    .db()
                    .query_row("SELECT count(*) FROM devices WHERE id = ?1 AND revoked = 0", [by_device], |r| r.get(0))
                    .unwrap_or(0);
                live != 0
            };
            if !may {
                return None;
            }
            joins.codes.insert(
                person_id.to_string(),
                Code {
                    plain,
                    by_device: by_device.to_string(),
                    expires_at,
                },
            );
        }
        let link = JoinLink {
            addr: self.advertised.clone(),
            fingerprint: self.fingerprint.clone(),
            code: shown.clone(),
        };
        Some(JoinCode {
            code: shown,
            expires_at,
            link: link.to_url(),
        })
    }

    /// Whom a join code's proof lets in, the box's proof in answer, and
    /// whether the code was made at the console. The code is used up.
    fn enrol_by_code(&self, req: &EnrolRequest) -> std::result::Result<(String, String, bool), EnrolError> {
        let mut joins = self.joins();
        let at = now();
        joins.codes.retain(|_, c| c.expires_at > at);
        let found = joins
            .codes
            .iter()
            .find(|(_, c)| join_proof_is(&c.plain, "device", &self.fingerprint, &req.device_key, &req.proof))
            .map(|(person, _)| person.clone());
        let Some(person_id) = found else {
            return Err(EnrolError::Refused);
        };
        let code = joins.codes.remove(&person_id).expect("found above");
        let console = code.by_device.is_empty();
        // A console code is for a device that gets the keys in its answer.
        if console && !self.has_keys(&person_id) {
            return Err(EnrolError::Refused);
        }
        Ok((person_id, join_proof(&code.plain, "box", &self.fingerprint, &req.device_key), console))
    }

    /// Whom the person key's signature lets in. Bad signatures are refused
    /// and not counted: a signature cannot be guessed, and a count would
    /// only let someone who knows a person's id pause that person's way in.
    fn enrol_by_person_key(&self, req: &EnrolRequest) -> std::result::Result<String, EnrolError> {
        let key = self.person_key(&req.person_id);
        let message = enrol_message(&self.box_id, &req.person_id, &req.device_key, &req.device_name, req.time);
        let good = !key.is_empty() && req.time.abs_diff(now()) <= MAX_SKEW_SECS && verify_message(&key, &message, &req.signature).is_ok();
        if good { Ok(req.person_id.clone()) } else { Err(EnrolError::Refused) }
    }

    /// Let a new device in: by the proof of a join code, or by the person
    /// key's signature. The same device asking again gets the same row.
    pub fn enrol(&self, req: &EnrolRequest) -> std::result::Result<EnrolResponse, EnrolError> {
        let key = unb64(&req.device_key).map_err(|_| EnrolError::Bad("device_key is not base64".into()))?;
        if key.len() != 32 {
            return Err(EnrolError::Bad("device_key must be a 32-byte Ed25519 public key".into()));
        }
        let name: String = req.device_name.trim().chars().take(80).collect();
        if name.is_empty() {
            return Err(EnrolError::Bad("device_name is empty".into()));
        }
        let (person_id, proof, how, console) = match (req.proof.is_empty(), req.signature.is_empty()) {
            (false, true) => {
                let (person, proof, console) = self.enrol_by_code(req)?;
                (person, proof, "code", console)
            }
            (true, false) => (self.enrol_by_person_key(req)?, String::new(), "icloud", false),
            _ => return Err(EnrolError::Bad("send either the proof of a join code or the person key's signature".into())),
        };
        let other = EnrolError::Other;
        self.waiting_sweep();
        // A join code is a yes from a device that is in; the person key
        // alone is not one for a person who asked to be asked first.
        // A setting that cannot be read lets nobody in.
        let ask = how == "icloud" && self.ask_first(&person_id).map_err(other)?;

        let device_key = req.device_key.trim();
        let (device_id, again) = {
            let db = self.db();
            let known: Option<(String, String, i64, i64)> = db
                .query_row(
                    "SELECT id, person_id, revoked, last_used FROM devices WHERE public_key = ?1",
                    [device_key],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                )
                .optional()
                .map_err(|e| other(e.into()))?;
            match known {
                // A key that was taken off, or is someone else's, is not let back in.
                Some((_, person, revoked, _)) if revoked != 0 || person != person_id => return Err(EnrolError::Refused),
                Some((id, ..)) => (id, true),
                None => {
                    let live: i64 = db
                        .query_row("SELECT count(*) FROM devices WHERE person_id = ?1 AND revoked = 0", [&person_id], |r| r.get(0))
                        .map_err(|e| other(e.into()))?;
                    // Only a code from the box's console lets a device in
                    // where no other is left.
                    if live == 0 && !console {
                        return Err(EnrolError::Refused);
                    }
                    if live >= MAX_DEVICES {
                        return Err(EnrolError::Full);
                    }
                    let id = new_id("d");
                    db.execute(
                        "INSERT INTO devices (id, person_id, public_key, created_at, how, keys_given, waiting) VALUES (?1, ?2, ?3, ?4, ?5, 0, ?6)",
                        params![id, person_id, device_key, now() as i64, how, ask as i64],
                    )
                    .map_err(|e| other(e.into()))?;
                    (id, false)
                }
            }
        };

        if !again {
            match self.store(&person_id) {
                Some(store) if ask => self.device_ask(&person_id, &store, &device_id, &name, true),
                Some(store) => self.device_announce(&person_id, &store, &device_id, &name, how),
                None => self.joins().unwritten.push(Unwritten {
                    person_id: person_id.clone(),
                    device_id: device_id.clone(),
                    name,
                    how,
                }),
            }
            self.bump();
        } else if how == "code" && self.device_waits(&device_id) == Some(true) {
            // It waited for a yes and now brings a code: that is the yes.
            self.device_let_in(&person_id, &device_id).map_err(other)?;
        }
        let waiting = self.device_waits(&device_id) == Some(true);
        // The keys are in the answer that made the device. The same request
        // sent again is answered without them: whoever repeats it need not
        // hold the device's key. A waiting device gets none, and one reading
        // of "waits" decides both: a yes that lands after it leaves the keys
        // untaken, for the device to fetch once it is told.
        let keys = if waiting || again {
            None
        } else {
            self.keys_take(&person_id, &device_id, 1).ok()
        };
        Ok(EnrolResponse {
            box_id: self.box_id.clone(),
            person_id,
            device_id,
            proof,
            keys,
            waiting,
        })
    }

    // ---- "Ask me on another device first" ----

    pub fn ask_first(&self, person_id: &str) -> Result<bool> {
        let (on, set): (i64, i64) = self
            .db()
            .query_row("SELECT ask_first, ask_first_set FROM people WHERE id = ?1", [person_id], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })?;
        Ok(set == 0 || on != 0)
    }

    pub fn ask_first_set(&self, person_id: &str, on: bool) -> Result<()> {
        self.db().execute(
            "UPDATE people SET ask_first = ?2, ask_first_set = 1 WHERE id = ?1",
            params![person_id, on as i64],
        )?;
        Ok(())
    }

    /// Whether a device that is not taken off waits for a yes. `None` for
    /// one that is gone.
    fn device_waits(&self, device_id: &str) -> Option<bool> {
        self.db()
            .query_row("SELECT waiting FROM devices WHERE id = ?1 AND revoked = 0", [device_id], |r| r.get::<_, i64>(0))
            .ok()
            .map(|w| w != 0)
    }

    /// A waiting device by its id: what its signed requests are checked
    /// against, so that only the device itself is told it waits.
    pub fn device_waiting(&self, device_id: &str) -> Option<Device> {
        self.db()
            .query_row(
                "SELECT id, person_id, public_key FROM devices WHERE id = ?1 AND revoked = 0 AND waiting = 1",
                [device_id],
                |r| {
                    Ok(Device {
                        device_id: r.get(0)?,
                        person_id: r.get(1)?,
                        public_key: r.get(2)?,
                    })
                },
            )
            .ok()
    }

    /// Drop the devices that waited too long for an answer. Their rows go,
    /// so the same device can ask again.
    pub fn waiting_sweep(&self) {
        let before = now().saturating_sub(ask_secs()) as i64;
        let gone: Vec<(String, String)> = {
            let db = self.db();
            let Ok(mut stmt) = db.prepare("SELECT id, person_id FROM devices WHERE waiting = 1 AND created_at <= ?1") else {
                return;
            };
            let rows = stmt.query_map([before], |r| Ok((r.get(0)?, r.get(1)?)));
            let gone: Vec<(String, String)> = rows.map(|rows| rows.flatten().collect()).unwrap_or_default();
            drop(stmt);
            for (id, _) in &gone {
                let _ = db.execute("DELETE FROM devices WHERE id = ?1 AND waiting = 1", [id]);
            }
            gone
        };
        if gone.is_empty() {
            return;
        }
        for (device_id, person_id) in &gone {
            self.ask_close(person_id, device_id);
        }
        self.bump();
    }

    /// The question about a device is answered or over: it leaves the
    /// person's dashboard and can no longer be answered.
    fn ask_close(&self, person_id: &str, device_id: &str) {
        self.joins().unwritten.retain(|w| w.device_id != device_id);
        if let Some(store) = self.store(person_id) {
            let _ = store.notices_close(&format!("{DEVICE_ASK_RUN}{device_id}"));
        }
    }

    /// Ask the person's devices about a waiting one. `named` says the name
    /// is the device's own, from its enrolment; without it the name is what
    /// was kept, or none, and a question that already stands is left alone.
    fn device_ask(&self, person_id: &str, store: &crate::store::Store, device_id: &str, name: &str, named: bool) {
        let run = format!("{DEVICE_ASK_RUN}{device_id}");
        // One question about a device: enrolment and the settling on opening
        // can both come here for the same one, and take turns on this lock.
        // Whichever is first, the question that stays has the device's name.
        let _one = self.joins();
        if store.notices_asking(&run).is_ok_and(|asked| asked.contains(&run)) {
            if !named {
                return;
            }
            let _ = store.notices_close(&run);
        }
        let _ = store.set_device_name(device_id, name);
        let text = format!("{name} asks to join through iCloud. Allow it only if that is you. Unanswered, it is turned away after ten minutes.");
        let choices = ["allow".to_string(), "refuse".to_string()];
        let Ok(seq) = store.notice_ask("Allow a new device?", &text, "sprite", &run, &choices, None, "", &[]) else {
            return;
        };
        // The device is listed before its question is written. An answer
        // given from the list in between found no question to close, so
        // this one is closed here. An answer after this reading finds it.
        if self.device_waits(device_id) != Some(true) {
            let _ = store.notices_close(&run);
            return;
        }
        self.news.lock().unwrap().push((person_id.to_string(), seq));
    }

    /// A waiting device becomes a device like any other.
    fn device_let_in(&self, person_id: &str, device_id: &str) -> Result<()> {
        let changed = self.db().execute(
            "UPDATE devices SET waiting = 0 WHERE id = ?1 AND person_id = ?2 AND waiting = 1 AND revoked = 0",
            params![device_id, person_id],
        )?;
        if changed == 0 {
            bail!("no such waiting device");
        }
        // With the data open it is announced now; with it locked, what was
        // kept for the question is written as the announcement on opening.
        if let Some(store) = self.store(person_id) {
            let _ = store.notices_close(&format!("{DEVICE_ASK_RUN}{device_id}"));
            let name = store.device_names().ok().and_then(|mut n| n.remove(device_id)).unwrap_or_default();
            let name = if name.is_empty() { "A device".to_string() } else { name };
            self.device_announce(person_id, &store, device_id, &name, "icloud");
        }
        self.bump();
        Ok(())
    }

    /// One of the person's devices says yes to a waiting one. Its keys are
    /// handed over once, as to any device: when it next asks.
    pub fn device_allow(&self, by: &Device, device_id: &str) -> Result<()> {
        self.waiting_sweep();
        self.device_let_in(&by.person_id, device_id)
    }

    /// One of the person's devices says no to a waiting one: it is taken
    /// off, and its key is not let back in.
    pub fn device_refuse(&self, by: &Device, device_id: &str) -> Result<()> {
        self.waiting_sweep();
        let changed = self.db().execute(
            "UPDATE devices SET revoked = 1, waiting = 0 WHERE id = ?1 AND person_id = ?2 AND waiting = 1 AND revoked = 0",
            params![device_id, by.person_id],
        )?;
        if changed == 0 {
            bail!("no such waiting device");
        }
        self.ask_close(&by.person_id, device_id);
        self.bump();
        Ok(())
    }

    /// `step` 1 is the answer to enrolment, 2 the device's own signed fetch.
    /// A waiting device gets the keys at neither.
    fn keys_take(&self, person_id: &str, device_id: &str, step: i64) -> std::result::Result<DeviceKeys, KeysError> {
        let data_key = self.keys.lock().unwrap().get(person_id).copied().ok_or(KeysError::Locked)?;
        let household_key = self.household_key.lock().unwrap().ok_or(KeysError::Locked)?;
        let db = self.db();
        // One statement: of two requests at once, one gets the keys.
        let taken = db
            .execute(
                "UPDATE devices SET keys_given = ?2 WHERE id = ?1 AND revoked = 0 AND waiting = 0 AND keys_given < ?2",
                params![device_id, step],
            )
            .map_err(|_| KeysError::Given)?;
        if taken == 0 {
            return Err(KeysError::Given);
        }
        Ok(DeviceKeys {
            data_key: b64(&data_key),
            household_key: b64(&household_key),
        })
    }

    /// The keys for a device that came in while the data was locked: once,
    /// and only after one of the person's other devices has opened it.
    pub fn keys_once(&self, device: &Device) -> std::result::Result<DeviceKeys, KeysError> {
        self.keys_take(&device.person_id, &device.device_id, 2)
    }

    fn device_announce(&self, person_id: &str, store: &crate::store::Store, device_id: &str, name: &str, how: &str) {
        let _ = store.set_device_name(device_id, name);
        let way = if how == "icloud" { "through iCloud" } else { "with a join code" };
        let text = format!("{name} was added {way}. If that was not you, remove it under Devices.");
        let _ = self.tell(person_id, store, "A device was added", &text, "sprite");
    }

    /// Write down what waited for the person's data to be open.
    pub(crate) fn devices_opened(&self, person_id: &str) {
        let Some(store) = self.store(person_id) else { return };
        self.waiting_sweep();
        let unwritten: Vec<Unwritten> = {
            let mut joins = self.joins();
            let (mine, rest) = std::mem::take(&mut joins.unwritten).into_iter().partition(|w| w.person_id == person_id);
            joins.unwritten = rest;
            mine
        };
        for w in unwritten {
            match self.device_waits(&w.device_id) {
                Some(true) => self.device_ask(person_id, &store, &w.device_id, &w.name, true),
                Some(false) => self.device_announce(person_id, &store, &w.device_id, &w.name, w.how),
                None => {}
            }
        }
        self.asks_settle(person_id, &store);
    }

    /// Make the questions in the person's data fit the devices that wait.
    /// They drift apart while the data is locked or the box is stopped: a
    /// device is answered or dropped and its question stays, or a device
    /// still waits and the question about it was never written.
    ///
    /// Devices come in while this runs. A question is written after its
    /// device's row, so the questions are read first and each device is
    /// looked up after: a question read here whose device is not found has
    /// lost it, and one that came in meanwhile is never taken for stale.
    fn asks_settle(&self, person_id: &str, store: &crate::store::Store) {
        let Ok(asked) = store.notices_asking(DEVICE_ASK_RUN) else { return };
        settle_pause();
        let mut names = store.device_names().unwrap_or_default();
        let mut name_of = |id: &str| names.remove(id).filter(|n| !n.is_empty()).unwrap_or_else(|| "A new device".to_string());
        for run in &asked {
            let device_id = &run[DEVICE_ASK_RUN.len()..];
            match self.device_waits(device_id) {
                Some(true) => {}
                // Allowed meanwhile: the usual notice stands in its place.
                Some(false) => {
                    let _ = store.notices_close(run);
                    self.device_announce(person_id, store, device_id, &name_of(device_id), "icloud");
                }
                None => {
                    let _ = store.notices_close(run);
                }
            }
        }
        // Those that wait with no question. `device_ask` writes none where
        // one stands, so a device that is asked about meanwhile is asked once.
        let waiting: Vec<String> = {
            let db = self.db();
            let Ok(mut stmt) = db.prepare("SELECT id FROM devices WHERE person_id = ?1 AND revoked = 0 AND waiting = 1") else {
                return;
            };
            let Ok(rows) = stmt.query_map([person_id], |r| r.get::<_, String>(0)) else {
                return;
            };
            let Ok(waiting) = rows.collect::<rusqlite::Result<_>>() else { return };
            waiting
        };
        for device_id in &waiting {
            self.device_ask(person_id, store, device_id, &name_of(device_id), false);
        }
    }

    /// Take one of the person's devices off: its requests, its lease, its
    /// push target and any join code it made stop at once. `lost` also
    /// switches joining through the synced keychain off, since a lost device
    /// may still carry the person key.
    pub fn device_remove(&self, by: &Device, device_id: &str, lost: bool) -> Result<()> {
        self.device_remove_of(&by.person_id, device_id, lost)
    }

    /// The same from the box's console, where a device is taken off as
    /// lost. Gives the person it was of and how many devices they have left
    /// that are in (waiting ones do not count: they hold no keys).
    pub fn console_remove(&self, device_id: &str) -> Result<(String, i64)> {
        self.waiting_sweep();
        let person_id: String = self
            .db()
            .query_row("SELECT person_id FROM devices WHERE id = ?1 AND revoked = 0", [device_id], |r| r.get(0))
            .optional()?
            .ok_or_else(|| anyhow!("no such device"))?;
        self.device_remove_of(&person_id, device_id, true)?;
        let left: i64 = self.db().query_row(
            "SELECT count(*) FROM devices WHERE person_id = ?1 AND revoked = 0 AND waiting = 0",
            [&person_id],
            |r| r.get(0),
        )?;
        Ok((person_id, left))
    }

    fn device_remove_of(&self, person_id: &str, device_id: &str, lost: bool) -> Result<()> {
        {
            let db = self.db();
            let changed = db.execute(
                "UPDATE devices SET revoked = 1, waiting = 0 WHERE id = ?1 AND person_id = ?2 AND revoked = 0",
                params![device_id, person_id],
            )?;
            if changed == 0 {
                bail!("no such device");
            }
            db.execute("DELETE FROM leases WHERE device_id = ?1", [device_id])?;
            db.execute("DELETE FROM push_targets WHERE device_id = ?1", [device_id])?;
            if lost {
                db.execute("UPDATE people SET person_key = '' WHERE id = ?1", [person_id])?;
            }
        }
        {
            let mut joins = self.joins();
            joins.codes.retain(|_, c| c.by_device != device_id);
        }
        self.ask_close(person_id, device_id);
        self.used.lock().unwrap_or_else(|e| e.into_inner()).remove(device_id);
        self.bump();
        Ok(())
    }

    pub fn device_rename(&self, by: &Device, device_id: &str, name: &str) -> Result<()> {
        let name: String = name.trim().chars().take(80).collect();
        if name.is_empty() {
            bail!("a device needs a name");
        }
        let mine: i64 = self.db().query_row(
            "SELECT count(*) FROM devices WHERE id = ?1 AND person_id = ?2 AND revoked = 0",
            params![device_id, by.person_id],
            |r| r.get(0),
        )?;
        if mine == 0 {
            bail!("no such device");
        }
        let store = self.store(&by.person_id).ok_or_else(|| anyhow!("locked"))?;
        store.set_device_name(device_id, &name)?;
        self.bump();
        Ok(())
    }

    // ---- the person key ----

    /// The public half of a person's key, base64; empty for none.
    pub fn person_key(&self, person_id: &str) -> String {
        self.db()
            .query_row("SELECT person_key FROM people WHERE id = ?1", [person_id], |r| r.get(0))
            .unwrap_or_default()
    }

    /// Set or, with an empty key, clear the person key.
    pub fn person_key_set(&self, person_id: &str, public_b64: &str) -> Result<()> {
        let key = public_b64.trim();
        if !key.is_empty() && unb64(key).map(|k| k.len()).unwrap_or(0) != 32 {
            bail!("a person key is a 32-byte Ed25519 public key");
        }
        self.db().execute("UPDATE people SET person_key = ?2 WHERE id = ?1", params![person_id, key])?;
        Ok(())
    }
}
