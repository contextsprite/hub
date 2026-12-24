//! One more device for a person: a join code made on a device that is
//! already in, or the person key from their synced keychain. Also taking a
//! device off again. See `sprite_proto::join` for the two proofs.
//!
//! Join codes and the count of bad signatures live in memory only: a
//! restart ends them, and nothing about them is written to `box.db`.
//!
//! A wrong proof of a join code is not counted. The proof does not say
//! which code it was meant for, so a count could only be charged to every
//! live code, and then anyone on the network could end them all with a few
//! requests. Guessing is hopeless without a count: a code has 60 bits and
//! lives ten minutes. Bad person-key signatures are counted per person, and
//! only for a person who has a person key, so a stranger who does not know
//! a person's id cannot pause that person's way in.

use std::collections::HashMap;

use anyhow::{Result, anyhow, bail};
use rusqlite::{OptionalExtension, params};
use sprite_proto::{
    DeviceKeys, EnrolRequest, EnrolResponse, JOIN_ALPHABET, JOIN_CODE_SECS, JoinCode, JoinLink, MAX_SKEW_SECS, b64, enrol_message, join_proof, join_proof_is,
    new_id, random_bytes, unb64, verify_message,
};

use crate::hub::{Device, Hub};
use crate::now;

/// How many devices one person can have.
pub const MAX_DEVICES: i64 = 12;
const ENROL_MAX_FAILS: u32 = 5;
const ENROL_PAUSE_SECS: u64 = 600;

struct Code {
    plain: String,
    by_device: String,
    expires_at: u64,
}

/// A device that came in while its person's data was locked: its name and
/// the notice about it are written when the data is next opened.
struct Waiting {
    person_id: String,
    device_id: String,
    name: String,
    how: &'static str,
}

#[derive(Default)]
pub struct Joins {
    /// One live code per person.
    codes: HashMap<String, Code>,
    /// Per person: bad person-key signatures since the last pause, and
    /// until when that way in is paused.
    bad: HashMap<String, (u32, u64)>,
    waiting: Vec<Waiting>,
}

#[derive(Debug)]
pub enum EnrolError {
    /// The code or the signature does not let a device in. One answer for
    /// every such reason, so it says nothing about which it was.
    Refused,
    Paused {
        seconds: u64,
    },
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
        let (plain, shown) = new_join_code();
        let expires_at = now() + JOIN_CODE_SECS;
        {
            // Removal marks the device in the database first and clears its
            // codes under this lock after: looked at under the lock, a
            // removed device either is refused here or has its code cleared.
            let mut joins = self.joins();
            let live: i64 = self
                .db()
                .query_row("SELECT count(*) FROM devices WHERE id = ?1 AND revoked = 0", [&device.device_id], |r| r.get(0))
                .unwrap_or(0);
            if live == 0 {
                return None;
            }
            joins.codes.insert(
                device.person_id.clone(),
                Code {
                    plain,
                    by_device: device.device_id.clone(),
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

    /// Whom a join code's proof lets in, and the box's proof in answer. The
    /// code is used up.
    fn enrol_by_code(&self, req: &EnrolRequest) -> std::result::Result<(String, String), EnrolError> {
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
        Ok((person_id, join_proof(&code.plain, "box", &self.fingerprint, &req.device_key)))
    }

    /// Whom the person key's signature lets in. Five bad ones for a person
    /// pause this way in for that person for ten minutes.
    fn enrol_by_person_key(&self, req: &EnrolRequest) -> std::result::Result<String, EnrolError> {
        let at = now();
        let key = self.person_key(&req.person_id);
        if key.is_empty() {
            // Nobody by that id, or this way in is off: nothing to count.
            return Err(EnrolError::Refused);
        }
        if let Some((_, until)) = self.joins().bad.get(&req.person_id)
            && *until > at
        {
            return Err(EnrolError::Paused { seconds: until - at });
        }
        let message = enrol_message(&self.box_id, &req.person_id, &req.device_key, &req.device_name, req.time);
        let good = req.time.abs_diff(at) <= MAX_SKEW_SECS && verify_message(&key, &message, &req.signature).is_ok();
        if !good {
            let mut joins = self.joins();
            let bad = joins.bad.entry(req.person_id.clone()).or_insert((0, 0));
            bad.0 += 1;
            if bad.0 >= ENROL_MAX_FAILS {
                *bad = (0, at + ENROL_PAUSE_SECS);
            }
            return Err(EnrolError::Refused);
        }
        Ok(req.person_id.clone())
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
        let (person_id, proof, how) = match (req.proof.is_empty(), req.signature.is_empty()) {
            (false, true) => {
                let (person, proof) = self.enrol_by_code(req)?;
                (person, proof, "code")
            }
            (true, false) => (self.enrol_by_person_key(req)?, String::new(), "icloud"),
            _ => return Err(EnrolError::Bad("send either the proof of a join code or the person key's signature".into())),
        };
        let other = EnrolError::Other;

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
                    if live == 0 {
                        return Err(EnrolError::Refused);
                    }
                    if live >= MAX_DEVICES {
                        return Err(EnrolError::Full);
                    }
                    let id = new_id("d");
                    db.execute(
                        "INSERT INTO devices (id, person_id, public_key, created_at, how, keys_given) VALUES (?1, ?2, ?3, ?4, ?5, 0)",
                        params![id, person_id, device_key, now() as i64, how],
                    )
                    .map_err(|e| other(e.into()))?;
                    (id, false)
                }
            }
        };

        if !again {
            match self.store(&person_id) {
                Some(store) => self.device_announce(&person_id, &store, &device_id, &name, how),
                None => self.joins().waiting.push(Waiting {
                    person_id: person_id.clone(),
                    device_id: device_id.clone(),
                    name,
                    how,
                }),
            }
            self.bump();
        }
        // The keys go out once, in the answer that made the device. The same
        // request sent again is answered without them: whoever repeats it
        // need not hold the device's key. A device that never made a signed
        // request may have lost the first answer, so it may fetch them once
        // with `GET /v1/keys`, which only the holder of its key can sign.
        let keys = if again {
            self.keys_again(&device_id);
            None
        } else {
            self.keys_take(&person_id, &device_id).ok()
        };
        Ok(EnrolResponse {
            box_id: self.box_id.clone(),
            person_id,
            device_id,
            proof,
            keys,
        })
    }

    /// Let a device that never made a signed request fetch its keys once more.
    fn keys_again(&self, device_id: &str) {
        if self.used.lock().unwrap_or_else(|e| e.into_inner()).contains_key(device_id) {
            return;
        }
        let _ = self
            .db()
            .execute("UPDATE devices SET keys_given = 0 WHERE id = ?1 AND revoked = 0 AND last_used = 0", [device_id]);
    }

    fn keys_take(&self, person_id: &str, device_id: &str) -> std::result::Result<DeviceKeys, KeysError> {
        let data_key = self.keys.lock().unwrap().get(person_id).copied().ok_or(KeysError::Locked)?;
        let household_key = self.household_key.lock().unwrap().ok_or(KeysError::Locked)?;
        let db = self.db();
        // One statement: of two requests at once, one gets the keys.
        let taken = db
            .execute(
                "UPDATE devices SET keys_given = 1 WHERE id = ?1 AND revoked = 0 AND keys_given = 0",
                [device_id],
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
        self.keys_take(&device.person_id, &device.device_id)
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
        let waiting: Vec<Waiting> = {
            let mut joins = self.joins();
            let (mine, rest) = std::mem::take(&mut joins.waiting).into_iter().partition(|w| w.person_id == person_id);
            joins.waiting = rest;
            mine
        };
        for w in waiting {
            self.device_announce(person_id, &store, &w.device_id, &w.name, w.how);
        }
    }

    /// Take one of the person's devices off: its requests, its lease, its
    /// push target and any join code it made stop at once. `lost` also
    /// switches joining through the synced keychain off, since a lost device
    /// may still carry the person key.
    pub fn device_remove(&self, by: &Device, device_id: &str, lost: bool) -> Result<()> {
        {
            let db = self.db();
            let changed = db.execute(
                "UPDATE devices SET revoked = 1 WHERE id = ?1 AND person_id = ?2 AND revoked = 0",
                params![device_id, by.person_id],
            )?;
            if changed == 0 {
                bail!("no such device");
            }
            db.execute("DELETE FROM leases WHERE device_id = ?1", [device_id])?;
            db.execute("DELETE FROM push_targets WHERE device_id = ?1", [device_id])?;
            if lost {
                db.execute("UPDATE people SET person_key = '' WHERE id = ?1", [&by.person_id])?;
            }
        }
        {
            let mut joins = self.joins();
            joins.codes.retain(|_, c| c.by_device != device_id);
            joins.waiting.retain(|w| w.device_id != device_id);
        }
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
