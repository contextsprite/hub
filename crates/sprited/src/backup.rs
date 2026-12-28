//! Copies of the box, made each night and kept in the person's own cloud
//! storage, locked under a key only their recovery code makes.
//!
//! A copy holds what cannot be had again: everyone's data with the keys
//! that open it, who the devices and assistants are, the box's own
//! certificate, and the person's own plugins. Plugins from the index are
//! fetched again.
//!
//! A copy nobody has opened is a hope, not a backup. So the first one, and
//! one a week after that, is fetched back and every database in it opened
//! and read through.
//!
//! A new box is filled from a copy instead of being claimed. What it holds
//! is put beside the box's own files, whole and checked, and takes their
//! place when the box next starts.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::{BufReader, BufWriter, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use chrono::{DateTime, Datelike, NaiveDate, Timelike};
use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha1::{Digest, Sha1};
use sprite_proto::backup::{BackupInfo, BackupSet, BackupStarted, RestoreRequest, RestoreResponse, recovery_code, recovery_key};
use sprite_proto::{ClaimResponse, b64, new_id, random_bytes, seal, unb64};

use crate::hub::{ClaimError, Hub};
use crate::now;
use crate::store::Store;

pub const DEFAULT_URL: &str = "https://api.backblazeb2.com";
/// In the store of the person who set the box up.
const SET: &str = "backup";
/// What a notice about backups is by.
const BY: &str = "backup";
const MAGIC: &[u8; 8] = b"SPRITEB1";
const CHUNK: usize = 1024 * 1024;
/// The service takes no more than this as one file.
const MOST: u64 = 5_000_000_000;

/// How often in a row a download may bring nothing, and how long it may be
/// silent.
const FETCH_TRIES: u32 = 6;
const QUIET: Duration = Duration::from_secs(60);

const DAY: u64 = 86_400;
const HOUR: u64 = 3600;
const CHECK_EVERY: u64 = 7 * DAY;
/// Without a copy for this long, the person is told.
const TELL_AFTER: u64 = 2 * DAY;

const WORK: &str = "backup.tmp";
/// Holds what the box becomes at its next start, once `READY` is in it.
const NEXT: &str = "restore.next";
const READY: &str = "READY";

/// What the box knows of its backups. The recovery code is not in it, only
/// the key made from it.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
struct Kept {
    key_id: String,
    key: String,
    bucket: String,
    lock: String,
    lock_name: String,
    since: u64,
    last_try: u64,
    last_ok: u64,
    last_size: u64,
    checked: u64,
    copies: u32,
    error: String,
    told: bool,
}

type Ended = tokio::sync::watch::Receiver<Option<std::result::Result<RestoreResponse, String>>>;

/// This box being filled from a copy, and how that ended.
pub struct Filling {
    /// What was asked, to know the same when it is asked again.
    what: String,
    ended: Ended,
}

/// What a copy says about itself, and the keys to the rest of it.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Manifest {
    made_at: u64,
    version: String,
    box_id: String,
    /// Each person's data key, base64.
    people: BTreeMap<String, String>,
    household_key: String,
}

// ---- the locked file ----

fn part(salt: &[u8; 16], n: u64, last: bool) -> Vec<u8> {
    format!("sprite backup v1 {} {n} {last}", hex::encode(salt)).into_bytes()
}

/// Locks what is written to it, a piece at a time: each piece knows its
/// place and whether it is the last, so none can be moved or left out.
struct Locker<W: Write> {
    out: W,
    key: [u8; 32],
    salt: [u8; 16],
    n: u64,
    waiting: Vec<u8>,
    hash: Sha1,
    size: u64,
}

impl<W: Write> Locker<W> {
    fn new(out: W, key: [u8; 32]) -> Result<Self> {
        let salt: [u8; 16] = random_bytes();
        let mut me = Locker {
            out,
            key,
            salt,
            n: 0,
            waiting: Vec::with_capacity(CHUNK),
            hash: Sha1::new(),
            size: 0,
        };
        me.put(MAGIC)?;
        me.put(&salt)?;
        Ok(me)
    }

    fn put(&mut self, bytes: &[u8]) -> std::io::Result<()> {
        self.hash.update(bytes);
        self.size += bytes.len() as u64;
        self.out.write_all(bytes)
    }

    fn piece(&mut self, last: bool) -> std::io::Result<()> {
        let locked = seal::wrap(&self.key, &part(&self.salt, self.n, last), &self.waiting);
        self.put(&[last as u8])?;
        self.put(&(locked.len() as u32).to_le_bytes())?;
        self.put(&locked)?;
        self.waiting.clear();
        self.n += 1;
        Ok(())
    }

    /// The size and SHA-1 of what came out.
    fn finish(mut self) -> Result<(u64, String)> {
        self.piece(true)?;
        self.out.flush()?;
        Ok((self.size, hex::encode(self.hash.finalize())))
    }
}

impl<W: Write> Write for Locker<W> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        // A full piece waits until it is known not to be the last.
        if self.waiting.len() == CHUNK {
            self.piece(false)?;
        }
        let n = bytes.len().min(CHUNK - self.waiting.len());
        self.waiting.extend_from_slice(&bytes[..n]);
        Ok(n)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

struct Opener<R: Read> {
    from: R,
    key: [u8; 32],
    salt: [u8; 16],
    n: u64,
    open: Vec<u8>,
    at: usize,
    done: bool,
}

impl<R: Read> Opener<R> {
    fn new(mut from: R, key: [u8; 32]) -> Result<Self> {
        let (mut magic, mut salt) = ([0u8; 8], [0u8; 16]);
        from.read_exact(&mut magic)
            .and_then(|()| from.read_exact(&mut salt))
            .context("the backup is cut short")?;
        if &magic != MAGIC {
            bail!("this is not a backup this version of Sprite can read");
        }
        Ok(Opener {
            from,
            key,
            salt,
            n: 0,
            open: Vec::new(),
            at: 0,
            done: false,
        })
    }
}

impl<R: Read> Read for Opener<R> {
    fn read(&mut self, into: &mut [u8]) -> std::io::Result<usize> {
        while self.at == self.open.len() {
            if self.done {
                return Ok(0);
            }
            let mut head = [0u8; 5];
            self.from.read_exact(&mut head)?;
            let last = head[0] == 1;
            let len = u32::from_le_bytes([head[1], head[2], head[3], head[4]]) as usize;
            if len > CHUNK + 1024 {
                return Err(std::io::Error::other("the backup is damaged"));
            }
            let mut locked = vec![0u8; len];
            self.from.read_exact(&mut locked)?;
            self.open = seal::unwrap(&self.key, &part(&self.salt, self.n, last), &locked)
                .map_err(|_| std::io::Error::other("the backup is damaged, or the recovery code is not the one it was made with"))?;
            self.at = 0;
            self.n += 1;
            self.done = last;
        }
        let n = into.len().min(self.open.len() - self.at);
        into[..n].copy_from_slice(&self.open[self.at..self.at + n]);
        self.at += n;
        Ok(n)
    }
}

fn add(out: &mut impl Write, name: &str, size: u64, from: &mut impl Read) -> Result<()> {
    out.write_all(&(name.len() as u16).to_le_bytes())?;
    out.write_all(name.as_bytes())?;
    out.write_all(&size.to_le_bytes())?;
    let copied = std::io::copy(&mut from.take(size), out)?;
    if copied != size {
        bail!("{name} changed while it was copied");
    }
    Ok(())
}

fn add_file(out: &mut impl Write, name: &str, path: &Path) -> Result<()> {
    let mut file = File::open(path).with_context(|| format!("read {name}"))?;
    let size = file.metadata()?.len();
    add(out, name, size, &mut file)
}

/// Every plain file under a folder, by its path from there. Links are left
/// out, and so is what an install left half done.
fn files_under(dir: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut look = vec![PathBuf::new()];
    while let Some(at) = look.pop() {
        for entry in std::fs::read_dir(dir.join(&at)).into_iter().flatten().flatten() {
            let Ok(kind) = entry.file_type() else { continue };
            if entry.file_name().to_string_lossy().starts_with('.') {
                continue;
            }
            let path = at.join(entry.file_name());
            if kind.is_dir() {
                look.push(path);
            } else if kind.is_file() {
                found.push(path);
            }
        }
    }
    found.sort();
    found
}

/// A database as it is at this moment, copied while the box goes on using
/// it. One that is locked under a key stays locked under that key.
fn copy_db(from: &Path, key: Option<&[u8; 32]>, to: &Path) -> Result<()> {
    let db = open_db(from, key)?;
    db.busy_timeout(Duration::from_secs(30))?;
    db.execute("VACUUM INTO ?1", [to.to_string_lossy()])?;
    Ok(())
}

fn open_db(path: &Path, key: Option<&[u8; 32]>) -> Result<Connection> {
    if !path.exists() {
        bail!("{} is missing", path.display());
    }
    let db = Connection::open(path)?;
    if let Some(key) = key {
        let _ = db.pragma_update(None, "cipher_log_level", "NONE");
        db.pragma_update(None, "key", format!("x'{}'", hex::encode(key)))?;
    }
    Ok(db)
}

/// Make a copy of the box in one locked file: its size and SHA-1.
fn pack(dir: &Path, work: &Path, lock: [u8; 32], manifest: &Manifest, to: &Path) -> Result<(u64, String)> {
    let mut out = Locker::new(BufWriter::new(File::create(to)?), lock)?;
    let about = serde_json::to_vec(manifest)?;
    add(&mut out, "manifest.json", about.len() as u64, &mut about.as_slice())?;
    let mut dbs = vec![
        ("box.db".to_string(), None),
        ("household.db".to_string(), Some(key_of(&manifest.household_key)?)),
    ];
    for (person, key) in &manifest.people {
        dbs.push((format!("people/{person}.db"), Some(key_of(key)?)));
    }
    for (name, key) in dbs {
        // One at a time, so that a small disk needs room for one more, not all.
        let copy = work.join("copy.db");
        let _ = std::fs::remove_file(&copy);
        copy_db(&dir.join(&name), key.as_ref(), &copy).with_context(|| format!("copy {name}"))?;
        add_file(&mut out, &name, &copy)?;
        std::fs::remove_file(&copy)?;
    }
    for folder in ["tls", "own"] {
        for file in files_under(&dir.join(folder)) {
            let path = Path::new(folder).join(file);
            add_file(&mut out, &path.to_string_lossy(), &dir.join(&path))?;
        }
    }
    out.write_all(&0u16.to_le_bytes())?;
    out.finish()
}

/// Open a copy into an empty folder, and read every database in it through.
fn unpack(from: &Path, lock: [u8; 32], into: &Path) -> Result<Manifest> {
    let mut all = Opener::new(BufReader::new(File::open(from)?), lock)?;
    let mut manifest: Option<Manifest> = None;
    loop {
        let mut len = [0u8; 2];
        all.read_exact(&mut len)?;
        let len = u16::from_le_bytes(len) as usize;
        if len == 0 {
            break;
        }
        let (mut name, mut size) = (vec![0u8; len], [0u8; 8]);
        all.read_exact(&mut name)?;
        all.read_exact(&mut size)?;
        let (name, size) = (String::from_utf8(name).context("the backup is damaged")?, u64::from_le_bytes(size));
        if manifest.is_none() {
            if name != "manifest.json" || size > 1024 * 1024 {
                bail!("the backup is damaged");
            }
            let mut about = Vec::new();
            (&mut all).take(size).read_to_end(&mut about)?;
            manifest = Some(serde_json::from_slice(&about).context("the backup is damaged")?);
            continue;
        }
        let path = Path::new(&name);
        if !path.components().all(|c| matches!(c, Component::Normal(_))) {
            bail!("the backup is damaged");
        }
        let to = into.join(path);
        std::fs::create_dir_all(to.parent().unwrap_or(into))?;
        let mut file = File::create_new(&to)?;
        if std::io::copy(&mut (&mut all).take(size), &mut file)? != size {
            bail!("the backup is cut short");
        }
        file.sync_all()?;
    }
    // Reading on to the end proves that nothing was cut off.
    if all.read(&mut [0u8; 1])? != 0 {
        bail!("the backup is damaged");
    }
    let manifest = manifest.ok_or_else(|| anyhow!("the backup is empty"))?;
    let whole = |name: &str, key: Option<[u8; 32]>| -> Result<()> {
        let db = open_db(&into.join(name), key.as_ref())?;
        let said: String = db
            .query_row("PRAGMA quick_check(1)", [], |r| r.get(0))
            .with_context(|| format!("open {name}"))?;
        if said != "ok" {
            bail!("{name} in the backup is damaged: {said}");
        }
        Ok(())
    };
    whole("box.db", None)?;
    whole("household.db", Some(key_of(&manifest.household_key)?))?;
    if manifest.people.is_empty() {
        bail!("nobody is in the backup");
    }
    for (person, key) in &manifest.people {
        whole(&format!("people/{person}.db"), Some(key_of(key)?))?;
    }
    if !into.join("tls/cert.pem").exists() || !into.join("tls/key.pem").exists() {
        bail!("the box's certificate is not in the backup");
    }
    Ok(manifest)
}

fn key_of(text: &str) -> Result<[u8; 32]> {
    unb64(text)
        .ok()
        .and_then(|k| k.try_into().ok())
        .ok_or_else(|| anyhow!("a key kept for backups is damaged"))
}

/// An empty folder for this alone.
fn fresh(dir: &Path) -> Result<()> {
    let _ = std::fs::remove_dir_all(dir);
    std::fs::create_dir_all(dir).with_context(|| format!("make {}", dir.display()))
}

// ---- where copies are kept ----

/// A bucket at Backblaze B2, signed in to.
struct Bucket {
    http: reqwest::Client,
    api: String,
    download: String,
    token: String,
    id: String,
    name: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Held {
    file_id: String,
    file_name: String,
}

async fn answer(resp: reqwest::Result<reqwest::Response>) -> Result<reqwest::Response> {
    let resp = resp.map_err(|e| anyhow!("could not reach Backblaze: {}", e.without_url()))?;
    if resp.status().is_success() {
        return Ok(resp);
    }
    let status = resp.status().as_u16();
    let said: Value = resp.json().await.unwrap_or(Value::Null);
    match (status, said["code"].as_str().unwrap_or_default()) {
        (401, _) => bail!("Backblaze does not accept this key"),
        (403, "cap_exceeded" | "storage_cap_exceeded" | "transaction_cap_exceeded" | "download_cap_exceeded") => {
            bail!("a limit set in your Backblaze account was reached; see Caps & Alerts there")
        }
        (_, code) => bail!("Backblaze answered {status} {code}"),
    }
}

impl Bucket {
    async fn sign_in(http: &reqwest::Client, url: &str, set: &BackupSet) -> Result<Self> {
        let said: Value = answer(
            http.get(format!("{url}/b2api/v4/b2_authorize_account"))
                .basic_auth(set.key_id.trim(), Some(set.key.trim()))
                .timeout(Duration::from_secs(30))
                .send()
                .await,
        )
        .await?
        .json()
        .await
        .map_err(|_| anyhow!("Backblaze gave an answer this version cannot read"))?;
        let store = &said["apiInfo"]["storageApi"];
        let allowed = &store["allowed"];
        let text = |v: &Value| v.as_str().unwrap_or_default().to_string();
        let [only] = allowed["buckets"].as_array().map(Vec::as_slice).unwrap_or_default() else {
            bail!("this key is not for one bucket alone; at Backblaze, make a key that is for your backup bucket only");
        };
        if !text(&allowed["namePrefix"]).is_empty() {
            bail!("this key is only for part of the bucket; make one without a file name prefix");
        }
        let can: Vec<&str> = allowed["capabilities"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
        if !["listFiles", "readFiles", "writeFiles", "deleteFiles"].iter().all(|c| can.contains(c)) {
            bail!("this key may not both read and write; make one with Read and Write access");
        }
        let me = Bucket {
            http: http.clone(),
            api: text(&store["apiUrl"]),
            download: text(&store["downloadUrl"]),
            token: text(&said["authorizationToken"]),
            id: text(&only["id"]),
            name: text(&only["name"]),
        };
        // The copies are locked, but the token to them travels as it is.
        let safe = |to: &str| to.starts_with("https://") || !url.starts_with("https://");
        if me.id.is_empty() || me.token.is_empty() || !safe(&me.api) || !safe(&me.download) {
            bail!("Backblaze gave an answer this version cannot read");
        }
        Ok(me)
    }

    async fn call(&self, name: &str, body: Value) -> Result<Value> {
        let sent = self
            .http
            .post(format!("{}/b2api/v4/{name}", self.api))
            .header("authorization", &self.token)
            .timeout(Duration::from_secs(60))
            .json(&body)
            .send()
            .await;
        answer(sent)
            .await?
            .json()
            .await
            .map_err(|_| anyhow!("Backblaze gave an answer this version cannot read"))
    }

    /// The backups under a prefix, by name.
    async fn list(&self, prefix: &str) -> Result<Vec<Held>> {
        let mut all = Vec::new();
        let mut from = Value::Null;
        loop {
            let mut ask = json!({ "bucketId": self.id, "prefix": prefix, "maxFileCount": 1000 });
            if !from.is_null() {
                ask["startFileName"] = from;
            }
            let mut said = self.call("b2_list_file_names", ask).await?;
            all.extend(serde_json::from_value::<Vec<Held>>(said["files"].take()).unwrap_or_default());
            from = said["nextFileName"].take();
            if from.is_null() {
                all.retain(|f| when(&f.file_name).is_some());
                return Ok(all);
            }
        }
    }

    async fn upload(&self, name: &str, path: &Path, size: u64, sha1: &str) -> Result<Held> {
        let mut tries = 0;
        loop {
            tries += 1;
            // Each address is for one machine there; a busy one says so, and
            // another is asked for.
            let to = self.call("b2_get_upload_url", json!({ "bucketId": self.id })).await?;
            let file = tokio::fs::File::open(path).await?;
            let sent = self
                .http
                .post(to["uploadUrl"].as_str().unwrap_or_default())
                .header("authorization", to["authorizationToken"].as_str().unwrap_or_default())
                .header("x-bz-file-name", name)
                .header("content-type", "application/octet-stream")
                .header("content-length", size)
                .header("x-bz-content-sha1", sha1)
                .timeout(Duration::from_secs(6 * HOUR))
                .body(file)
                .send()
                .await;
            let again = tries < 4
                && match &sent {
                    Ok(resp) => matches!(resp.status().as_u16(), 401 | 408 | 429 | 500..=599),
                    Err(_) => true,
                };
            if again {
                tokio::time::sleep(Duration::from_secs(tries)).await;
                continue;
            }
            return answer(sent).await?.json().await.map_err(|_| anyhow!("Backblaze did not confirm the backup"));
        }
    }

    /// A connection that breaks or falls silent is made again, and goes on
    /// from where it was.
    async fn fetch(&self, held: &Held, to: &Path) -> Result<()> {
        use tokio::io::AsyncWriteExt;
        let mut file = tokio::fs::File::create(to).await?;
        let (mut have, mut tries) = (0u64, 0u32);
        loop {
            let before = have;
            let stopped = match self.fetch_from(held, &mut file, &mut have).await? {
                Ok(()) => return Ok(file.flush().await?),
                Err(e) => e,
            };
            // As long as some of it comes, it is worth going on.
            tries = if have > before { 1 } else { tries + 1 };
            if tries >= FETCH_TRIES {
                return Err(stopped);
            }
            tokio::time::sleep(Duration::from_secs(1 << tries)).await;
        }
    }

    /// The inner error is a download that stopped, which may go on; the
    /// outer one would come again however often it is asked.
    async fn fetch_from(&self, held: &Held, file: &mut tokio::fs::File, have: &mut u64) -> Result<Result<()>> {
        use tokio::io::{AsyncSeekExt, AsyncWriteExt};
        let sent = self
            .http
            .get(format!("{}/b2api/v4/b2_download_file_by_id?fileId={}", self.download, held.file_id))
            .header("authorization", &self.token)
            .header("range", format!("bytes={have}-"))
            .send();
        let silent = || anyhow!("the download stopped: Backblaze went silent");
        let Ok(sent) = tokio::time::timeout(QUIET, sent).await else {
            return Ok(Err(silent()));
        };
        let no = |s: reqwest::StatusCode| s.is_client_error() && !matches!(s.as_u16(), 408 | 429);
        let refused = sent.as_ref().is_ok_and(|r| no(r.status()));
        let mut resp = match answer(sent).await {
            Ok(resp) => resp,
            Err(e) if refused => return Err(e),
            Err(e) => return Ok(Err(e)),
        };
        if resp.status().as_u16() != 206 {
            // All of it, whatever was asked for.
            *have = 0;
        }
        file.set_len(*have).await?;
        file.seek(std::io::SeekFrom::Start(*have)).await?;
        loop {
            let piece = match tokio::time::timeout(QUIET, resp.chunk()).await {
                Ok(Ok(Some(piece))) => piece,
                Ok(Ok(None)) => return Ok(Ok(())),
                Ok(Err(e)) => return Ok(Err(anyhow!("the download stopped: {}", e.without_url()))),
                Err(_) => return Ok(Err(silent())),
            };
            file.write_all(&piece).await?;
            *have += piece.len() as u64;
        }
    }

    async fn delete(&self, held: &Held) -> Result<()> {
        self.call("b2_delete_file_version", json!({ "fileName": held.file_name, "fileId": held.file_id }))
            .await?;
        Ok(())
    }
}

/// `sprite/<box>/<name of the key>/20261228T031500Z.backup`
fn name_at(box_id: &str, lock_name: &str, at: u64) -> String {
    format!("sprite/{box_id}/{lock_name}/{}.backup", crate::iso(at).replace(['-', ':'], ""))
}

fn when(name: &str) -> Option<chrono::NaiveDateTime> {
    let last = name.rsplit('/').next()?.strip_suffix(".backup")?;
    chrono::NaiveDateTime::parse_from_str(last, "%Y%m%dT%H%M%SZ").ok()
}

/// Which backups go: all but the newest of each of the last seven days,
/// four weeks and six months that have one.
fn too_old(held: &[Held]) -> Vec<Held> {
    let mut all: Vec<(chrono::NaiveDateTime, &Held)> = held.iter().filter_map(|h| Some((when(&h.file_name)?, h))).collect();
    all.sort_by_key(|(at, _)| std::cmp::Reverse(*at));
    let mut keep: BTreeSet<&str> = BTreeSet::new();
    let week = |d: NaiveDate| (d.iso_week().year(), d.iso_week().week());
    let mut newest_of = |most: usize, of: &dyn Fn(NaiveDate) -> (i32, u32)| {
        let mut seen: Vec<(i32, u32)> = Vec::new();
        for (at, held) in &all {
            let one = of(at.date());
            if !seen.contains(&one) && seen.len() < most {
                seen.push(one);
                keep.insert(&held.file_id);
            }
        }
    };
    newest_of(7, &|d| (d.year(), d.ordinal()));
    newest_of(4, &week);
    newest_of(6, &|d| (d.year(), d.month()));
    all.iter()
        .filter(|(_, h)| !keep.contains(h.file_id.as_str()))
        .map(|(_, h)| (*h).clone())
        .collect()
}

/// Whether it is time: at night, once a day; at any hour when a night was
/// missed; and an hour after a try that failed.
fn due(kept: &Kept, now: u64, hour: u32) -> bool {
    let (since_ok, since_try) = (now.saturating_sub(kept.last_ok), now.saturating_sub(kept.last_try));
    since_try >= HOUR && ((since_ok >= 20 * HOUR && (2..6).contains(&hour)) || since_ok >= 30 * HOUR)
}

fn kept(store: &Store) -> Option<Kept> {
    store
        .meta(SET)
        .ok()
        .flatten()
        .filter(|s| !s.is_empty())
        .and_then(|s| serde_json::from_str(&s).ok())
}

fn save(store: &Store, kept: &Kept) -> Result<()> {
    store.set_meta(SET, &serde_json::to_string(kept)?)
}

impl Hub {
    pub fn backup_info(&self, store: &Store) -> BackupInfo {
        let Some(k) = kept(store) else { return BackupInfo::default() };
        BackupInfo {
            on: true,
            bucket: k.bucket,
            running: self.backing_up.try_lock().is_err(),
            last_ok: k.last_ok,
            last_size: k.last_size,
            checked: k.checked,
            copies: k.copies,
            error: k.error,
        }
    }

    /// Switch backups on, with a new recovery code. The first is made at once.
    pub async fn backup_start(self: &Arc<Self>, person_id: &str, store: &Arc<Store>, set: &BackupSet) -> Result<BackupStarted> {
        let bucket = Bucket::sign_in(&self.http, &self.backup_url, set).await?;
        let code = recovery_code();
        let (lock, lock_name) = recovery_key(&code).ok_or_else(|| anyhow!("no recovery code"))?;
        let new = Kept {
            key_id: set.key_id.trim().into(),
            key: set.key.trim().into(),
            bucket: bucket.name,
            lock: b64(&lock),
            lock_name,
            since: now(),
            ..Kept::default()
        };
        save(store, &new)?;
        self.backup_soon(person_id, store);
        Ok(BackupStarted {
            recovery_code: code,
            backup: BackupInfo {
                running: true,
                ..self.backup_info(store)
            },
        })
    }

    /// Stop making backups. Those that were made stay where they are.
    pub fn backup_stop(&self, store: &Store) -> Result<()> {
        store.set_meta(SET, "")
    }

    /// Make one now, in the background.
    pub fn backup_soon(self: &Arc<Self>, person_id: &str, store: &Arc<Store>) {
        let (hub, person_id, store) = (self.clone(), person_id.to_string(), store.clone());
        tokio::spawn(async move { hub.backup_now(&person_id, &store).await });
    }

    async fn backup_now(&self, person_id: &str, store: &Store) {
        let _one = self.backing_up.lock().await;
        let Some(before) = kept(store) else { return };
        let mut done = before.clone();
        let ended = self.backup_steps(&mut done).await;
        let _ = std::fs::remove_dir_all(self.dir.join(WORK));
        // Switched off, or started anew with another code, meanwhile.
        let Some(mut k) = kept(store).filter(|k| k.lock_name == before.lock_name) else {
            return;
        };
        // The copy may have arrived and only its check have failed.
        (k.last_ok, k.last_size, k.checked, k.copies) = (done.last_ok, done.last_size, done.checked, done.copies);
        k.last_try = now();
        k.error = ended.err().map(|e| format!("{e:#}")).unwrap_or_default();
        if k.error.is_empty() {
            k.told = false;
        } else {
            eprintln!("sprited: the backup failed: {}", k.error);
        }
        let quiet = now().saturating_sub(k.last_ok.max(k.since));
        // One that cannot be opened is told at once: it only looks like a backup.
        let bad = !k.error.is_empty() && k.last_ok > before.last_ok;
        let tell = !k.error.is_empty() && !k.told && (quiet > TELL_AFTER || bad);
        k.told |= tell;
        let _ = save(store, &k);
        if tell {
            let title = if bad { "A backup could not be opened" } else { "Backups have stopped" };
            let text = format!("{}. See Backups under Box.", capital(&k.error));
            if let Ok(notice) = store.notice_add(title, &text, BY) {
                crate::push::news(self, person_id, notice).await;
            }
        }
        self.bump();
    }

    /// Make a copy, send it, look at it again when that is due, and clear
    /// away what is too old. `k` says how far it got, also when it fails.
    async fn backup_steps(&self, k: &mut Kept) -> Result<()> {
        let lock = key_of(&k.lock)?;
        let work = self.dir.join(WORK);
        fresh(&work)?;
        let at = now();
        let manifest = self.manifest(at)?;
        let file = work.join("backup");
        let (size, sha1) = {
            let (dir, work, file) = (self.dir.clone(), work.clone(), file.clone());
            tokio::task::spawn_blocking(move || pack(&dir, &work, lock, &manifest, &file)).await??
        };
        if size > MOST {
            bail!("the backup is larger than Backblaze takes as one file");
        }
        let set = BackupSet {
            key_id: k.key_id.clone(),
            key: k.key.clone(),
        };
        let bucket = Bucket::sign_in(&self.http, &self.backup_url, &set).await?;
        let sent = bucket.upload(&name_at(&self.box_id, &k.lock_name, at), &file, size, &sha1).await?;
        std::fs::remove_file(&file)?;
        (k.last_ok, k.last_size) = (at, size);
        if at.saturating_sub(k.checked) >= CHECK_EVERY {
            bucket.fetch(&sent, &file).await?;
            let into = work.join("open");
            fresh(&into)?;
            tokio::task::spawn_blocking(move || unpack(&file, lock, &into)).await??;
            k.checked = now();
        }
        // Only once the new one is known to be there.
        let held = bucket.list(&format!("sprite/{}/", self.box_id)).await?;
        let old = too_old(&held);
        k.copies = (held.len() - old.len()) as u32;
        for one in &old {
            bucket.delete(one).await?;
        }
        Ok(())
    }

    /// Who is on the box, with the keys to their data: all of them must be
    /// open, or a copy would hold what nothing opens.
    fn manifest(&self, at: u64) -> Result<Manifest> {
        let keys = self.keys.lock().unwrap().clone();
        let mut people = BTreeMap::new();
        for person in self.people() {
            let key = keys.get(&person).ok_or_else(|| anyhow!("Sprite was locked"))?;
            people.insert(person, b64(key));
        }
        let household = self.household_key.lock().unwrap().ok_or_else(|| anyhow!("Sprite was locked"))?;
        Ok(Manifest {
            made_at: at,
            version: crate::update::running_version(),
            box_id: self.box_id.clone(),
            people,
            household_key: b64(&household),
        })
    }

    // ---- a new box from a copy ----

    /// Whether a copy waits to take this box's place at its next start.
    pub(crate) fn restoring(&self) -> bool {
        self.dir.join(NEXT).join(READY).exists()
    }

    /// Fetch the newest backup this recovery code opens and put it beside
    /// the box's own files, with the asking device let in. The box must
    /// then start again: see [`finish`].
    ///
    /// This goes on when the phone that asked goes out of reach, as one does
    /// when its screen locks. Asking the same again gives the same answer.
    pub async fn restore(self: &Arc<Self>, req: &RestoreRequest) -> std::result::Result<RestoreResponse, ClaimError> {
        if unb64(&req.device_key).map(|k| k.len()).unwrap_or(0) != 32 {
            return Err(ClaimError::Bad("device_key must be a 32-byte Ed25519 public key".into()));
        }
        let mut ended = self.restore_under_way(req)?;
        let ended = ended.wait_for(Option::is_some).await;
        let done = ended.ok().and_then(|e| e.clone()).unwrap_or_else(|| Err("the restore stopped".into()));
        done.map_err(ClaimError::Bad)
    }

    /// How the restore this asks for ends: one that is under way or done
    /// already, or a new one.
    fn restore_under_way(self: &Arc<Self>, req: &RestoreRequest) -> std::result::Result<Ended, ClaimError> {
        let what = format!("{} {} {} {}", req.code, req.recovery_code, req.device_key, req.from.key_id);
        let mut filling = self.filling.lock().unwrap();
        if let Some(f) = filling.as_ref() {
            let failed = matches!(*f.ended.borrow(), Some(Err(_)));
            if f.what == what && !failed {
                return Ok(f.ended.clone());
            }
            if f.ended.borrow().is_none() && f.ended.has_changed().is_ok() {
                return Err(ClaimError::Bad("a backup is being restored already".into()));
            }
        }
        if req.have {
            return Err(ClaimError::Bad("there is no such restore on this Sprite".into()));
        }
        // The claim code first: without it nobody has this box fetch a thing.
        self.claim_code_is(&req.code)?;
        let (lock, lock_name) =
            recovery_key(&req.recovery_code).ok_or_else(|| ClaimError::Bad("That isn't a whole recovery code: it has 28 letters and digits".into()))?;
        let (tell, ended) = tokio::sync::watch::channel(None);
        *filling = Some(Filling { what, ended: ended.clone() });
        let (hub, req) = (self.clone(), req.clone());
        tokio::spawn(async move {
            let _one = hub.backing_up.lock().await;
            let done = hub.restore_steps(&req, lock, &lock_name).await;
            let _ = std::fs::remove_dir_all(hub.dir.join(WORK));
            if done.is_err() {
                let _ = std::fs::remove_dir_all(hub.dir.join(NEXT));
            }
            let _ = tell.send(Some(done.map_err(|e| format!("{e:#}"))));
        });
        Ok(ended)
    }

    async fn restore_steps(&self, req: &RestoreRequest, lock: [u8; 32], lock_name: &str) -> Result<RestoreResponse> {
        let bucket = Bucket::sign_in(&self.http, &self.backup_url, &req.from).await?;
        let mut held = bucket.list("sprite/").await?;
        if held.is_empty() {
            bail!("there are no backups in {}", bucket.name);
        }
        held.retain(|h| h.file_name.split('/').rev().nth(1) == Some(lock_name));
        let newest = held
            .into_iter()
            .max_by_key(|h| when(&h.file_name))
            .ok_or_else(|| anyhow!("none of the backups in {} was made with this recovery code", bucket.name))?;
        let (work, next) = (self.dir.join(WORK), self.dir.join(NEXT));
        fresh(&work)?;
        fresh(&next)?;
        let file = work.join("backup");
        bucket.fetch(&newest, &file).await?;
        let (device_key, device_name) = (req.device_key.trim().to_string(), req.device_name.trim().to_string());
        let (claim, made_at, cert_pem) = tokio::task::spawn_blocking(move || -> Result<_> {
            let manifest = unpack(&file, lock, &next)?;
            let claim = let_in(&next, &manifest, &device_key, &device_name)?;
            let cert_pem = std::fs::read_to_string(next.join("tls/cert.pem"))?;
            // Last: without it the next start throws all of this away.
            File::create(next.join(READY))?.sync_all()?;
            File::open(&next)?.sync_all()?;
            Ok((claim, manifest.made_at, cert_pem))
        })
        .await??;
        // The next start opens the data with these, as after an update.
        if let Some(keeper) = &self.keeper {
            for (name, key) in [(claim.person_id.as_str(), &claim.data_key), ("household", &claim.household_key)] {
                keeper.put(name, &key_of(key)?);
            }
        }
        Ok(RestoreResponse { claim, cert_pem, made_at })
    }
}

/// Add the device that restores to a copy, as one of its admin's.
fn let_in(dir: &Path, manifest: &Manifest, device_key: &str, device_name: &str) -> Result<ClaimResponse> {
    let db = open_db(&dir.join("box.db"), None)?;
    let person_id: String = db
        .query_row("SELECT id FROM people ORDER BY role = 'admin' DESC, created_at LIMIT 1", [], |r| r.get(0))
        .context("nobody is in the backup")?;
    let data_key = manifest.people.get(&person_id).ok_or_else(|| anyhow!("the backup has no key for its owner"))?;
    let device_id = new_id("d");
    db.execute(
        "INSERT INTO devices (id, person_id, public_key, created_at) VALUES (?1, ?2, ?3, ?4)",
        params![device_id, person_id, device_key, now() as i64],
    )?;
    let store = Store::open(&dir.join("people").join(format!("{person_id}.db")), &key_of(data_key)?, false)?;
    store.set_device_name(&device_id, device_name)?;
    Ok(ClaimResponse {
        box_id: manifest.box_id.clone(),
        person_id,
        device_id,
        data_key: data_key.clone(),
        household_key: manifest.household_key.clone(),
    })
}

/// Put a restored copy in the place of the box's own files, before any of
/// them is opened. Cut short, it goes on at the next start.
pub fn finish(dir: &Path) -> Result<()> {
    let next = dir.join(NEXT);
    let _ = std::fs::remove_dir_all(dir.join(WORK));
    if !next.join(READY).exists() {
        let _ = std::fs::remove_dir_all(&next);
        return Ok(());
    }
    let mut names: Vec<String> = std::fs::read_dir(&next)?
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    // A database comes before its own log.
    names.sort();
    for name in names.iter().filter(|n| *n != READY) {
        let to = dir.join(name);
        if to.is_dir() {
            std::fs::remove_dir_all(&to)?;
        }
        if name.ends_with(".db") {
            // The log of the one it replaces must not be read into it.
            for log in ["-wal", "-shm"] {
                let _ = std::fs::remove_file(dir.join(format!("{name}{log}")));
            }
        }
        std::fs::rename(next.join(name), &to).with_context(|| format!("put {name} back"))?;
    }
    File::open(dir)?.sync_all()?;
    std::fs::remove_dir_all(&next)?;
    println!("sprited: restored from a backup.");
    Ok(())
}

fn capital(text: &str) -> String {
    let mut letters = text.chars();
    letters.next().map(|c| c.to_uppercase().chain(letters).collect()).unwrap_or_default()
}

/// Make a backup each night, for as long as the box is up.
pub fn spawn(hub: Arc<Hub>) {
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_secs(600)).await;
            for (person_id, store) in hub.open_people() {
                let Some(k) = kept(&store) else { continue };
                if hub.role(&person_id) != "admin" {
                    continue;
                }
                let offset = store.meta("utc_offset_min").ok().flatten().and_then(|m| m.parse::<i64>().ok()).unwrap_or(0);
                let hour = DateTime::from_timestamp(now() as i64 + offset * 60, 0).map(|t| t.hour()).unwrap_or(0);
                if due(&k, now(), hour) {
                    hub.backup_now(&person_id, &store).await;
                }
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_locked_file_opens_whole_or_not_at_all() {
        let key = [7; 32];
        for size in [0, 1, CHUNK - 1, CHUNK, CHUNK + 1, 2 * CHUNK] {
            let said: Vec<u8> = (0..size).map(|i| (i % 251) as u8).collect();
            let mut locked = Vec::new();
            let mut out = Locker::new(&mut locked, key).unwrap();
            out.write_all(&said).unwrap();
            let (len, sha1) = out.finish().unwrap();
            assert_eq!((len, sha1), (locked.len() as u64, hex::encode(Sha1::digest(&locked))));
            let read = |bytes: &[u8], key| -> Result<Vec<u8>> {
                let mut open = Vec::new();
                Opener::new(bytes, key)?.read_to_end(&mut open)?;
                Ok(open)
            };
            assert!(read(&locked, key).unwrap() == said, "{size}");
            assert!(read(&locked, [8; 32]).is_err());
            assert!(read(&locked[..locked.len() - 1], key).is_err());
            // Its first piece alone does not pass for the whole.
            if size > CHUNK {
                assert!(read(&locked[..24 + 5 + CHUNK + 40], key).is_err());
            }
        }
    }

    #[test]
    fn old_backups_thin_out() {
        let start = NaiveDate::from_ymd_opt(2026, 1, 1).unwrap();
        let mut held: Vec<Held> = Vec::new();
        for day in 0..300 {
            let day = start + chrono::Days::new(day);
            held.push(Held {
                file_id: day.to_string(),
                file_name: format!("sprite/box_1/k/{}T031500Z.backup", day.format("%Y%m%d")),
            });
            let gone: Vec<String> = too_old(&held).into_iter().map(|h| h.file_id).collect();
            held.retain(|h| !gone.contains(&h.file_id));
            assert_eq!(held.last().unwrap().file_id, day.to_string(), "the newest always stays");
        }
        let left: Vec<&str> = held.iter().map(|h| h.file_id.as_str()).collect();
        assert_eq!(
            left,
            [
                "2026-05-31",
                "2026-06-30",
                "2026-07-31",
                "2026-08-31",
                "2026-09-30",
                "2026-10-11",
                "2026-10-18",
                "2026-10-21",
                "2026-10-22",
                "2026-10-23",
                "2026-10-24",
                "2026-10-25",
                "2026-10-26",
                "2026-10-27"
            ]
        );
    }

    #[test]
    fn a_backup_is_made_at_night_or_when_one_was_missed() {
        let now = 100 * DAY;
        let k = |ok: u64, tried: u64| Kept {
            last_ok: now - ok * HOUR,
            last_try: now - tried * HOUR,
            ..Kept::default()
        };
        assert!(due(&k(24, 24), now, 3));
        assert!(!due(&k(24, 24), now, 12) && !due(&k(3, 3), now, 3));
        assert!(due(&k(31, 31), now, 12), "the night was missed");
        assert!(!due(&k(31, 0), now, 3), "it has just been tried");
    }
}
