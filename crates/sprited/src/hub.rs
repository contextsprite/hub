//! The box itself: its identity and certificate, who has claimed it, which
//! devices and agents may talk to it, and whose data is unlocked right now.
//!
//! `box.db` is not encrypted and holds only ids, public keys and token
//! hashes, so a locked box can still check who is calling. Names and all
//! content live in the per-person encrypted databases, whose keys exist only
//! in this process's memory and on people's devices.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result, anyhow, bail};
use rusqlite::{Connection, OptionalExtension, params};
use sprite_proto::{AgentCreated, BoxState, ClaimLink, ClaimRequest, ClaimResponse, Grant, b64, new_id, random_bytes, sha256_hex, unb64};

use crate::keeper::Keeper;
use crate::store::{OWN_TYPES, Store};
use crate::{Config, now};

const CLAIM_VALID_SECS: u64 = 24 * 3600;
const CLAIM_MAX_FAILS: u64 = 5;
const CLAIM_PAUSE_SECS: u64 = 600;

pub struct Device {
    pub device_id: String,
    pub person_id: String,
    pub public_key: String,
}

#[derive(Clone)]
pub struct AgentRef {
    pub agent_id: String,
    pub person_id: String,
}

#[derive(Debug)]
pub enum ClaimError {
    AlreadyClaimed,
    Paused { seconds: u64 },
    WrongCode,
    Expired,
    Bad(String),
    Other(anyhow::Error),
}

pub struct Hub {
    pub(crate) browser: crate::browser::Listeners,
    pub(crate) dir: PathBuf,
    pub box_id: String,
    pub cert_pem: String,
    pub key_pem: String,
    /// SHA-256 of the certificate, hex.
    pub fingerprint: String,
    /// `host:port` to print in the claim link; may be empty.
    pub advertised: String,
    /// `https://host[:port]` at which assistants in a provider's cloud reach
    /// this box; empty when it has no public address.
    pub public_url: String,
    pub(crate) connect: Mutex<crate::oauth::Connect>,
    /// Names this start of the box; made new each time.
    pub boot_id: String,
    /// The X25519 key made at this start. Keys sent to the box travel sealed to it.
    pub boot_key: String,
    pub(crate) boot_secret: [u8; 32],
    /// The keys of the people whose data is open, kept to make leases with.
    pub(crate) keys: Mutex<HashMap<String, [u8; 32]>>,
    pub(crate) household_key: Mutex<Option<[u8; 32]>>,
    /// `sprite-init`, which keeps the keys across a swap of this process.
    pub(crate) keeper: Option<Keeper>,
    /// The push relay's address; empty for none.
    pub push_url: String,
    pub(crate) gateway: String,
    pub(crate) net: Mutex<String>,
    /// Where releases come from; empty for none.
    pub update_url: String,
    /// Where copies of the box are kept, and whether one is being made.
    pub(crate) backup_url: String,
    pub(crate) backing_up: tokio::sync::Mutex<()>,
    pub(crate) filling: Mutex<Option<crate::backup::Filling>>,
    pub(crate) release_keys: PathBuf,
    pub(crate) available: Mutex<Option<sprite_proto::update::Manifest>>,
    pub(crate) http: reqwest::Client,
    /// The connectors this box can run, and the ones running now.
    pub connectors: crate::sources::Connectors,
    /// Where the index of plugins is, and the last reading of it.
    pub(crate) plugin_index: String,
    pub(crate) plugin_index_seen: Mutex<Option<(std::time::Instant, Vec<sprite_proto::PluginEntry>)>>,
    pub(crate) runners: Mutex<crate::sources::Runners>,
    pub(crate) sources_kick: tokio::sync::Notify,
    /// Notices not yet announced on their person's phones: (person, number).
    pub(crate) news: Mutex<Vec<(String, u64)>>,
    /// When each device was last used, as seen since this start.
    pub(crate) used: Mutex<HashMap<String, crate::presence::Used>>,
    /// The devices that hold a connection to be told of notices on, by device id.
    pub(crate) held: Mutex<HashMap<String, crate::presence::Held>>,
    /// How long after a request a device counts as in use.
    pub(crate) in_use_secs: u64,
    /// Join codes and devices waiting for their person's data to be open.
    pub(crate) joins: Mutex<crate::devices::Joins>,
    /// The calls going on, by person and conversation.
    /// The call each person is in, if any, and the conversation it listens to.
    pub(crate) ears: Mutex<HashMap<String, (String, crate::voice::Ear)>>,
    box_db: Mutex<Connection>,
    open: Mutex<HashMap<String, Arc<Store>>>,
    household: Mutex<Option<Arc<Store>>>,
    /// Bumped on every write, to wake long-polling devices.
    pub feed: tokio::sync::watch::Sender<u64>,
}

impl Hub {
    pub fn open(config: &Config, keeper: Option<Keeper>) -> Result<Arc<Self>> {
        let (dir, advertised, public_url) = (config.data_dir.as_path(), config.advertised.as_str(), config.public_url.as_str());
        std::fs::create_dir_all(dir.join("people")).with_context(|| format!("create {}", dir.display()))?;
        let (cert_pem, key_pem, cert_der) = load_or_make_cert(&dir.join("tls"))?;
        let db = Connection::open(dir.join("box.db"))?;
        db.pragma_update(None, "journal_mode", "WAL")?;
        db.execute_batch(
            "CREATE TABLE IF NOT EXISTS meta (k TEXT PRIMARY KEY, v TEXT NOT NULL);
             CREATE TABLE IF NOT EXISTS people (id TEXT PRIMARY KEY, role TEXT NOT NULL, created_at INTEGER NOT NULL);
             CREATE TABLE IF NOT EXISTS devices (id TEXT PRIMARY KEY, person_id TEXT NOT NULL, public_key TEXT NOT NULL,
               created_at INTEGER NOT NULL, revoked INTEGER NOT NULL DEFAULT 0);
             CREATE TABLE IF NOT EXISTS agents (id TEXT PRIMARY KEY, person_id TEXT NOT NULL, token_hash TEXT NOT NULL UNIQUE,
               created_at INTEGER NOT NULL, revoked INTEGER NOT NULL DEFAULT 0);
             CREATE TABLE IF NOT EXISTS oauth_clients (id TEXT PRIMARY KEY, name TEXT NOT NULL, redirect_uris TEXT NOT NULL,
               created_at INTEGER NOT NULL);
             CREATE TABLE IF NOT EXISTS oauth_tokens (agent_id TEXT PRIMARY KEY, client_id TEXT NOT NULL,
               access_hash TEXT NOT NULL UNIQUE, access_expires INTEGER NOT NULL, refresh_hash TEXT NOT NULL UNIQUE);
             CREATE TABLE IF NOT EXISTS leases (device_id TEXT PRIMARY KEY, person_id TEXT NOT NULL, wrapped BLOB NOT NULL,
               created_at INTEGER NOT NULL, expires_at INTEGER NOT NULL, fails INTEGER NOT NULL DEFAULT 0);
             CREATE TABLE IF NOT EXISTS push_targets (device_id TEXT PRIMARY KEY, platform TEXT NOT NULL, token TEXT NOT NULL,
               environment TEXT NOT NULL DEFAULT '', updated_at INTEGER NOT NULL);",
        )?;
        // Boxes made before a device's last use was kept.
        if db.prepare("SELECT last_used FROM devices LIMIT 0").is_err() {
            db.execute_batch("ALTER TABLE devices ADD COLUMN last_used INTEGER NOT NULL DEFAULT 0")?;
        }
        // Boxes made before a person could have more than one device.
        if db.prepare("SELECT how FROM devices LIMIT 0").is_err() {
            db.execute_batch(
                "ALTER TABLE devices ADD COLUMN how TEXT NOT NULL DEFAULT 'claim';
                 ALTER TABLE devices ADD COLUMN keys_given INTEGER NOT NULL DEFAULT 2;
                 ALTER TABLE people ADD COLUMN person_key TEXT NOT NULL DEFAULT '';",
            )?;
        }
        // Boxes made before a person could ask to be asked first.
        if db.prepare("SELECT waiting FROM devices LIMIT 0").is_err() {
            db.execute_batch("ALTER TABLE devices ADD COLUMN waiting INTEGER NOT NULL DEFAULT 0")?;
        }
        // Looked at by itself: a box stopped between the two has only the first.
        if db.prepare("SELECT ask_first FROM people LIMIT 0").is_err() {
            db.execute_batch("ALTER TABLE people ADD COLUMN ask_first INTEGER NOT NULL DEFAULT 1")?;
        }
        // Tracks whether a person explicitly chose ask_first, so an untouched
        // person (including one from the earlier DEFAULT 0 build) reads the
        // current default (on) while an explicit off stays off.
        if db.prepare("SELECT ask_first_set FROM people LIMIT 0").is_err() {
            db.execute_batch("ALTER TABLE people ADD COLUMN ask_first_set INTEGER NOT NULL DEFAULT 0")?;
        }
        let box_id = match meta_get(&db, "box_id")? {
            Some(id) => id,
            None => {
                let id = new_id("box");
                meta_set(&db, "box_id", &id)?;
                id
            }
        };
        // The last use of each device that the box wrote down before this
        // start: it does not write one again within the same minute.
        let used: HashMap<String, crate::presence::Used> = {
            let mut stmt = db.prepare("SELECT id, last_used FROM devices WHERE last_used > 0")?;
            let rows = stmt.query_map([], |r| Ok((r.get(0)?, crate::presence::Used::stored(r.get::<_, i64>(1)? as u64))))?;
            rows.collect::<rusqlite::Result<_>>()?
        };
        let (boot_secret, boot_public) = sprite_proto::seal::sealing_keypair();
        let hub = Hub {
            browser: Default::default(),
            dir: dir.to_path_buf(),
            box_id,
            cert_pem,
            key_pem,
            fingerprint: sha256_hex(&cert_der),
            advertised: advertised.to_string(),
            public_url: public_url.trim().trim_end_matches('/').to_string(),
            connect: Mutex::new(Default::default()),
            boot_id: new_id("boot"),
            boot_key: b64(&boot_public),
            boot_secret,
            keys: Mutex::new(HashMap::new()),
            household_key: Mutex::new(None),
            keeper,
            push_url: config.push_url.trim().trim_end_matches('/').to_string(),
            gateway: crate::lease::gateway(),
            net: Mutex::new(String::new()),
            update_url: config.update_url.trim().trim_end_matches('/').to_string(),
            backup_url: config.backup_url.trim().trim_end_matches('/').to_string(),
            backing_up: Default::default(),
            filling: Default::default(),
            release_keys: config.release_keys.clone(),
            available: Mutex::new(None),
            http: reqwest::Client::builder().connect_timeout(std::time::Duration::from_secs(10)).build()?,
            connectors: crate::sources::Connectors::new(
                if config.plugins.as_os_str().is_empty() {
                    config.data_dir.join("plugins")
                } else {
                    config.plugins.clone()
                },
                config.connectors.clone(),
                config.plain_connections,
            )
            .with_wasm_cache(config.wasm_cache.clone()),
            plugin_index: config.plugin_index.trim().to_string(),
            plugin_index_seen: Mutex::new(None),
            ears: Mutex::new(HashMap::new()),
            runners: Mutex::new(Default::default()),
            sources_kick: tokio::sync::Notify::new(),
            news: Mutex::new(Vec::new()),
            used: Mutex::new(used),
            held: Mutex::new(HashMap::new()),
            in_use_secs: config.in_use_secs,
            joins: Mutex::new(Default::default()),
            box_db: Mutex::new(db),
            open: Mutex::new(HashMap::new()),
            household: Mutex::new(None),
            feed: tokio::sync::watch::channel(0).0,
        };
        hub.refresh_claim_code()?;
        Ok(Arc::new(hub))
    }

    pub(crate) fn db(&self) -> std::sync::MutexGuard<'_, Connection> {
        self.box_db.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn claimed(&self) -> bool {
        self.db().query_row("SELECT count(*) FROM people", [], |r| r.get::<_, i64>(0)).unwrap_or(0) > 0
    }

    pub fn bump(&self) {
        self.feed.send_modify(|n| *n += 1);
    }

    // ---- claiming ----

    /// An unclaimed box always has a code that is still valid: a new one is
    /// made on first start and whenever the old one has expired at a start.
    fn refresh_claim_code(&self) -> Result<()> {
        let claim_file = self.dir.join("claim.txt");
        if self.claimed() {
            let _ = std::fs::remove_file(claim_file);
            return Ok(());
        }
        let db = self.db();
        let expires = meta_get(&db, "claim_expires")?.and_then(|v| v.parse::<u64>().ok()).unwrap_or(0);
        if meta_get(&db, "claim_code")?.is_none() || expires <= now() {
            meta_set(&db, "claim_code", &new_claim_code())?;
            meta_set(&db, "claim_expires", &(now() + CLAIM_VALID_SECS).to_string())?;
            meta_set(&db, "claim_fails", "0")?;
            meta_set(&db, "claim_paused_until", "0")?;
        }
        let code = meta_get(&db, "claim_code")?.unwrap_or_default();
        drop(db);
        std::fs::write(&claim_file, format!("{code}\n{}\n", self.claim_link(&code).to_url()))?;
        Ok(())
    }

    fn claim_link(&self, code: &str) -> ClaimLink {
        ClaimLink {
            addr: self.advertised.clone(),
            fingerprint: self.fingerprint.clone(),
            code: code.to_string(),
        }
    }

    /// The code and link to print in the log, while the box is unclaimed.
    pub fn pending_claim(&self) -> Option<(String, ClaimLink)> {
        if self.claimed() {
            return None;
        }
        let code = meta_get(&self.db(), "claim_code").ok()??;
        let link = self.claim_link(&code);
        Some((code, link))
    }

    /// The first phone to send the code becomes the household's admin. The
    /// box makes that person's data key and the household key, hands both to
    /// the phone, and keeps them only in memory.
    pub fn claim(&self, req: &ClaimRequest) -> std::result::Result<ClaimResponse, ClaimError> {
        let key = unb64(&req.device_key).map_err(|_| ClaimError::Bad("device_key is not base64".into()))?;
        if key.len() != 32 {
            return Err(ClaimError::Bad("device_key must be a 32-byte Ed25519 public key".into()));
        }
        if req.person_name.trim().is_empty() {
            return Err(ClaimError::Bad("person_name is empty".into()));
        }
        let person_key = req.person_key.trim();
        if !person_key.is_empty() && unb64(person_key).map(|k| k.len()).unwrap_or(0) != 32 {
            return Err(ClaimError::Bad("person_key must be a 32-byte Ed25519 public key".into()));
        }
        let other = |e: anyhow::Error| ClaimError::Other(e);
        let db = self.db();
        if db.query_row("SELECT count(*) FROM people", [], |r| r.get::<_, i64>(0)).unwrap_or(0) > 0 {
            return Err(ClaimError::AlreadyClaimed);
        }
        if self.restoring() {
            return Err(ClaimError::AlreadyClaimed);
        }
        code_is(&db, &req.code)?;

        let person_id = new_id("p");
        let device_id = new_id("d");
        let data_key: [u8; 32] = random_bytes();
        let household_key: [u8; 32] = random_bytes();
        let store = Store::open(&self.person_path(&person_id), &data_key, true).map_err(other)?;
        store.set_meta("name", req.person_name.trim()).map_err(other)?;
        store.set_device_name(&device_id, req.device_name.trim()).map_err(other)?;
        let household = Store::open(&self.dir.join("household.db"), &household_key, true).map_err(other)?;

        (|| -> Result<()> {
            db.execute(
                "INSERT INTO people (id, role, created_at, person_key, ask_first, ask_first_set) VALUES (?1, 'admin', ?2, ?3, 1, 0)",
                params![person_id, now() as i64, person_key],
            )?;
            db.execute(
                "INSERT INTO devices (id, person_id, public_key, created_at) VALUES (?1, ?2, ?3, ?4)",
                params![device_id, person_id, req.device_key.trim(), now() as i64],
            )?;
            db.execute("DELETE FROM meta WHERE k LIKE 'claim_%'", [])?;
            Ok(())
        })()
        .map_err(other)?;
        drop(db);
        let _ = std::fs::remove_file(self.dir.join("claim.txt"));

        self.open.lock().unwrap().insert(person_id.clone(), Arc::new(store));
        *self.household.lock().unwrap() = Some(Arc::new(household));
        self.keep(&person_id, &data_key, Some(&household_key));
        Ok(ClaimResponse {
            box_id: self.box_id.clone(),
            person_id,
            device_id,
            data_key: b64(&data_key),
            household_key: b64(&household_key),
        })
    }

    /// The claim code, for a box that is filled from a backup instead.
    pub(crate) fn claim_code_is(&self, code: &str) -> std::result::Result<(), ClaimError> {
        if self.claimed() {
            return Err(ClaimError::AlreadyClaimed);
        }
        code_is(&self.db(), code)
    }

    // ---- devices ----

    pub fn device(&self, device_id: &str) -> Result<Option<Device>> {
        Ok(self
            .db()
            .query_row(
                "SELECT id, person_id, public_key FROM devices WHERE id = ?1 AND revoked = 0 AND waiting = 0",
                [device_id],
                |r| {
                    Ok(Device {
                        device_id: r.get(0)?,
                        person_id: r.get(1)?,
                        public_key: r.get(2)?,
                    })
                },
            )
            .optional()?)
    }

    pub fn role(&self, person_id: &str) -> String {
        self.db()
            .query_row("SELECT role FROM people WHERE id = ?1", [person_id], |r| r.get(0))
            .unwrap_or_default()
    }

    // ---- locking ----

    fn person_path(&self, person_id: &str) -> PathBuf {
        self.dir.join("people").join(format!("{person_id}.db"))
    }

    pub fn state(&self, person_id: &str) -> BoxState {
        if self.open.lock().unwrap().contains_key(person_id) {
            BoxState::Ready
        } else {
            BoxState::Locked
        }
    }

    /// Everyone on the box, oldest first.
    pub fn people(&self) -> Vec<String> {
        let db = self.db();
        let Ok(mut stmt) = db.prepare("SELECT id FROM people ORDER BY created_at, rowid") else {
            return Vec::new();
        };
        let rows = stmt.query_map([], |r| r.get(0));
        rows.map(|rows| rows.flatten().collect()).unwrap_or_default()
    }

    /// Everyone whose data is open now.
    pub(crate) fn open_people(&self) -> Vec<(String, Arc<Store>)> {
        self.open.lock().unwrap().iter().map(|(p, s)| (p.clone(), s.clone())).collect()
    }

    /// The person's store, when one of their devices has unlocked it since
    /// this process started.
    pub fn store(&self, person_id: &str) -> Option<Arc<Store>> {
        self.open.lock().unwrap().get(person_id).cloned()
    }

    pub fn unlock(&self, person_id: &str, data_key: &[u8], household_key: Option<&[u8]>) -> Result<()> {
        let data_key: [u8; 32] = data_key.try_into().map_err(|_| anyhow!("a data key is 32 bytes"))?;
        let mut kept_household = None;
        if self.store(person_id).is_none() {
            let store = Store::open(&self.person_path(person_id), &data_key, false)?;
            // Once: what earlier pictures left behind of fields no longer shown.
            crate::picture::forget(&store);
            self.open.lock().unwrap().insert(person_id.to_string(), Arc::new(store));
        }
        if let Some(key) = household_key {
            let key: [u8; 32] = key.try_into().map_err(|_| anyhow!("a household key is 32 bytes"))?;
            let mut household = self.household.lock().unwrap();
            if household.is_none() {
                *household = Some(Arc::new(Store::open(&self.dir.join("household.db"), &key, false)?));
            }
            kept_household = Some(key);
        }
        self.keep(person_id, &data_key, kept_household.as_ref());
        self.devices_opened(person_id);
        self.sources_kick.notify_one();
        self.bump();
        Ok(())
    }

    /// Remember the keys of data that is now open: here, to make leases
    /// with, and in `sprite-init`, so that an update locks nobody.
    fn keep(&self, person_id: &str, data_key: &[u8; 32], household_key: Option<&[u8; 32]>) {
        self.keys.lock().unwrap().insert(person_id.to_string(), *data_key);
        if let Some(keeper) = &self.keeper {
            keeper.put(person_id, data_key);
        }
        if let Some(key) = household_key {
            *self.household_key.lock().unwrap() = Some(*key);
            if let Some(keeper) = &self.keeper {
                keeper.put("household", key);
            }
        }
    }

    /// Open everything `sprite-init` kept keys for while this process was
    /// being swapped. False when a kept key no longer opens its data, which
    /// means this version cannot take over.
    pub fn unlock_kept(&self) -> bool {
        let Some(keeper) = &self.keeper else {
            return true;
        };
        let kept = keeper.list();
        let household = kept.iter().find(|(name, _)| name == "household").map(|(_, key)| *key);
        let mut ok = true;
        for (person_id, key) in kept.iter().filter(|(name, _)| name != "household") {
            if let Err(e) = self.unlock(person_id, key, household.as_ref().map(|k| k.as_slice())) {
                eprintln!("sprited: a key kept by sprite-init does not open its data: {e}");
                ok = false;
            }
        }
        ok
    }

    /// "Lock now": forget this person's key until a device sends it again,
    /// and delete their leases, so no phone brings it back unasked.
    pub fn lock(&self, person_id: &str) {
        self.sources_stop(person_id);
        self.lock_keys(person_id);
        self.console_codes_drop(person_id);
    }

    fn lock_keys(&self, person_id: &str) {
        let mut open = self.open.lock().unwrap();
        open.remove(person_id);
        self.keys.lock().unwrap().remove(person_id);
        self.leases_drop_person(person_id);
        if let Some(keeper) = &self.keeper {
            keeper.forget(person_id);
        }
        if open.is_empty() {
            *self.household.lock().unwrap() = None;
            *self.household_key.lock().unwrap() = None;
            if let Some(keeper) = &self.keeper {
                keeper.forget("household");
            }
        }
    }

    /// Note which network the push relay sees this box on.
    pub(crate) fn net_seen(&self, net: &str) {
        if !net.is_empty() {
            *self.net.lock().unwrap() = net.to_string();
        }
    }

    // ---- agents ----

    pub fn agent_create(&self, person_id: &str, name: &str, grants: &[Grant]) -> Result<AgentCreated> {
        let token = format!("sprite_{}", hex::encode(random_bytes::<32>()));
        let (agent_id, grants) = self.agent_register(person_id, name, grants, Some(&token))?;
        Ok(AgentCreated { agent_id, token, grants })
    }

    /// Record a new agent. With no token of its own it signs in through
    /// OAuth, and its tokens live in `oauth_tokens`.
    pub(crate) fn agent_register(&self, person_id: &str, name: &str, grants: &[Grant], token: Option<&str>) -> Result<(String, Vec<Grant>)> {
        let store = self.store(person_id).ok_or_else(|| anyhow!("locked"))?;
        let name = name.trim();
        if name.is_empty() {
            bail!("an agent needs a name");
        }
        let grants: Vec<Grant> = if grants.is_empty() {
            OWN_TYPES
                .iter()
                .map(|t| Grant {
                    kind: t.to_string(),
                    access: "write".into(),
                })
                .collect()
        } else {
            for g in grants {
                if g.access != "read" && g.access != "write" {
                    bail!("access is read or write");
                }
            }
            grants.to_vec()
        };
        let agent_id = new_id("a");
        // The column is unique and never empty; an OAuth agent gets a value no token hashes to.
        let token_hash = token.map(|t| sha256_hex(t.as_bytes())).unwrap_or_else(|| format!("oauth:{agent_id}"));
        store.agent_add(&agent_id, name, &grants)?;
        self.db().execute(
            "INSERT INTO agents (id, person_id, token_hash, created_at) VALUES (?1, ?2, ?3, ?4)",
            params![agent_id, person_id, token_hash, now() as i64],
        )?;
        Ok((agent_id, grants))
    }

    pub fn agent_revoke(&self, person_id: &str, agent_id: &str) -> Result<bool> {
        let n = self
            .db()
            .execute("UPDATE agents SET revoked = 1 WHERE id = ?1 AND person_id = ?2", [agent_id, person_id])?;
        if n > 0 {
            self.db().execute("DELETE FROM oauth_tokens WHERE agent_id = ?1", [agent_id])?;
        }
        if let Some(store) = self.store(person_id) {
            store.agent_revoke(agent_id)?;
        }
        Ok(n > 0)
    }

    /// The agent a bearer token belongs to: a bridge's own token, or an
    /// OAuth access token that has not expired.
    pub fn agent_by_token(&self, token: &str) -> Option<AgentRef> {
        let hash = sha256_hex(token.as_bytes());
        let db = self.db();
        let found = |r: &rusqlite::Row<'_>| {
            Ok(AgentRef {
                agent_id: r.get(0)?,
                person_id: r.get(1)?,
            })
        };
        db.query_row("SELECT id, person_id FROM agents WHERE token_hash = ?1 AND revoked = 0", [&hash], found)
            .optional()
            .ok()
            .flatten()
            .or_else(|| {
                db.query_row(
                    "SELECT a.id, a.person_id FROM oauth_tokens t JOIN agents a ON a.id = t.agent_id
                     WHERE t.access_hash = ?1 AND t.access_expires > ?2 AND a.revoked = 0",
                    params![hash, now() as i64],
                    found,
                )
                .optional()
                .ok()
                .flatten()
            })
    }
}

/// Whether this is the claim code of an unclaimed box. Counts wrong tries.
fn code_is(db: &Connection, given: &str) -> std::result::Result<(), ClaimError> {
    let other = |e: anyhow::Error| ClaimError::Other(e);
    let get = |k: &str| meta_get(db, k).ok().flatten().and_then(|v| v.parse::<u64>().ok()).unwrap_or(0);
    let paused_until = get("claim_paused_until");
    if paused_until > now() {
        return Err(ClaimError::Paused { seconds: paused_until - now() });
    }
    if get("claim_expires") <= now() {
        return Err(ClaimError::Expired);
    }
    let code = meta_get(db, "claim_code").map_err(other)?.unwrap_or_default();
    if !same_code(&code, given) {
        let fails = get("claim_fails") + 1;
        if fails >= CLAIM_MAX_FAILS {
            meta_set(db, "claim_fails", "0").map_err(other)?;
            meta_set(db, "claim_paused_until", &(now() + CLAIM_PAUSE_SECS).to_string()).map_err(other)?;
        } else {
            meta_set(db, "claim_fails", &fails.to_string()).map_err(other)?;
        }
        return Err(ClaimError::WrongCode);
    }
    Ok(())
}

fn meta_get(db: &Connection, key: &str) -> Result<Option<String>> {
    Ok(db.query_row("SELECT v FROM meta WHERE k = ?1", [key], |r| r.get(0)).optional()?)
}

fn meta_set(db: &Connection, key: &str, value: &str) -> Result<()> {
    db.execute("INSERT INTO meta (k, v) VALUES (?1, ?2) ON CONFLICT (k) DO UPDATE SET v = ?2", [key, value])?;
    Ok(())
}

/// Eight characters such as `K7QX-2MFD`, from letters and digits that are
/// hard to confuse.
fn new_claim_code() -> String {
    const ALPHABET: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";
    let raw: [u8; 8] = random_bytes();
    let s: String = raw.iter().map(|b| ALPHABET[(b & 31) as usize] as char).collect();
    format!("{}-{}", &s[..4], &s[4..])
}

fn same_code(expected: &str, given: &str) -> bool {
    let norm = |s: &str| {
        s.chars()
            .filter(|c| c.is_ascii_alphanumeric())
            .map(|c| c.to_ascii_uppercase())
            .collect::<Vec<_>>()
    };
    let (a, b) = (norm(expected), norm(given));
    // Compare every character, so timing says nothing about where they differ.
    a.len() == b.len() && !a.is_empty() && a.iter().zip(&b).fold(0u32, |acc, (x, y)| acc | (*x as u32 ^ *y as u32)) == 0
}

/// The box's own certificate, made on first start. Apps pin its fingerprint,
/// which they get from the claim link.
fn load_or_make_cert(dir: &Path) -> Result<(String, String, Vec<u8>)> {
    std::fs::create_dir_all(dir)?;
    let (cert_path, key_path) = (dir.join("cert.pem"), dir.join("key.pem"));
    if !cert_path.exists() || !key_path.exists() {
        let made = rcgen::generate_simple_self_signed(vec![sprite_proto::TLS_NAME.to_string(), "localhost".to_string()])?;
        std::fs::write(&key_path, made.signing_key.serialize_pem())?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&key_path, std::fs::Permissions::from_mode(0o600))?;
        }
        std::fs::write(&cert_path, made.cert.pem())?;
    }
    let cert_pem = std::fs::read_to_string(&cert_path)?;
    let key_pem = std::fs::read_to_string(&key_path)?;
    let der = pem_to_der(&cert_pem).ok_or_else(|| anyhow!("{} is not a certificate", cert_path.display()))?;
    Ok((cert_pem, key_pem, der))
}

pub fn pem_to_der(pem: &str) -> Option<Vec<u8>> {
    let body: String = pem.lines().filter(|l| !l.starts_with("-----")).collect();
    unb64(&body).ok()
}
