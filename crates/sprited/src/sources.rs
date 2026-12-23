//! Sources: the connectors a person has connected, kept running while their
//! data is open, and the approvals for what a connector does on request.
//!
//! A connector is a WebAssembly component plus a manifest. It runs only
//! with what the manifest names and the person's settings fill in: the
//! hosts it may reach, the item types it may write. A locked person's
//! connectors do not run, because there is nowhere to put what they bring.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use serde_json::Value;
use sprite_proto::{ApprovalInfo, ConnectorInfo, LogLine, NewSource, Room, SourceInfo, new_id};
use sprite_wasm::{Backend, Grants, Item, Ledger, Level, Loaded, Runtime};

use crate::hub::Hub;
use crate::store::{ApprovalRow, SourceRow, Store};

pub const DEFAULT_CONNECTORS: &str = "/usr/lib/sprite/connectors";

/// A plugin of the person's own has an id that starts with this, and no
/// other plugin does: the index's and the shipped ones are refused it. So
/// whose a plugin is never has to be found out from what is on the disk.
pub(crate) const OWN: &str = "own-";

/// The two files of a plugin of the person's own, in its folder.
pub(crate) const OWN_MANIFEST: &str = "manifest.json";
pub(crate) const OWN_COMPONENT: &str = "component.wasm";

/// The name of a plugin of the person's own: its id without `own-`.
pub(crate) fn own_name(id: &str) -> Option<&str> {
    id.strip_prefix(OWN).filter(|name| valid_id(id) && valid_id(name))
}

/// Where what a removed plugin of the person's own asked for is noted, the
/// manifest it had: `own/.<name>.was`. No plugin's folder has such a name.
pub(crate) fn own_was(own: &Path, name: &str) -> PathBuf {
    own.join(format!(".{name}.was"))
}

/// Is it there? Anything but "not found" is an error, never a no.
pub(crate) fn there(path: &Path) -> std::io::Result<bool> {
    match path.symlink_metadata() {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

/// Delete a folder or file, if it is there.
pub(crate) fn sweep(path: &Path) -> Result<()> {
    let gone = match path.symlink_metadata() {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => Err(e),
        Ok(meta) if meta.is_dir() => std::fs::remove_dir_all(path),
        Ok(_) => std::fs::remove_file(path),
    };
    gone.with_context(|| format!("deleting {}", path.file_name().unwrap_or_default().to_string_lossy()))
}

/// One revision of a plugin: its manifest and its component as they were
/// read together, and a name for exactly that pair. What the plugin may do
/// is worked out from this manifest and no other, and what was let through
/// on one revision is carried out by that revision or not at all.
#[derive(Clone)]
pub(crate) struct Rev {
    /// A hash over the manifest's bytes and the component's: change either
    /// and it is another revision.
    pub(crate) revision: String,
    pub(crate) info: ConnectorInfo,
    loaded: Loaded,
}

/// The name of a revision: a hash over the manifest's bytes and the
/// component's together, with the manifest's length first so that where
/// one ends and the other begins is part of it.
pub(crate) fn revision_of(manifest: &[u8], component: &[u8]) -> String {
    use sha2::Digest;
    let mut hash = sha2::Sha256::new();
    hash.update((manifest.len() as u64).to_le_bytes());
    hash.update(manifest);
    hash.update(component);
    hex::encode(hash.finalize())
}

/// The compiled plugins, each a revision. And how often one was forgotten:
/// a compile that began before a forget is of a file that may be gone, and
/// is not kept.
#[derive(Default)]
struct Compiled {
    forgets: u64,
    by_id: HashMap<String, Rev>,
}

/// One plugin's gate. Whatever runs the plugin holds the shared side from
/// before it reads which revision is there until the plugin's code has
/// returned; installing, updating and removing hold the other side. So no
/// change lands inside an action, and what starts after a change sees only
/// the new revision.
pub(crate) type Gate = Arc<tokio::sync::RwLock<()>>;

/// The plugins this box can run. The index's and the shipped ones are
/// `<id>.wasm` and `<id>.json`, in the folder they are installed into or,
/// read-only, the folder that came with the box; an installed one stands in
/// front of a shipped one. A plugin of the person's own, not checked by
/// Sprite, has an id `own-<name>` and lives only in `own/<name>/`, both
/// files in the one folder, which comes and goes as one. The two kinds
/// share no id and no folder.
pub struct Connectors {
    pub(crate) dir: PathBuf,
    shipped: PathBuf,
    /// For tests against a local stand-in: connect without TLS.
    plain: bool,
    runtime: OnceLock<std::result::Result<Runtime, String>>,
    loaded: Mutex<Compiled>,
    /// One at a time: what is checked about the plugin folders just before
    /// files are put there or taken away still holds while they are, and a
    /// plugin's two files are read as the pair they were put there as.
    publishing: Mutex<()>,
    /// A gate for each plugin, by id; never one for several.
    gates: Mutex<HashMap<String, Gate>>,
}

impl Connectors {
    pub fn new(dir: PathBuf, shipped: PathBuf, plain: bool) -> Self {
        let connectors = Connectors {
            dir,
            shipped,
            plain,
            runtime: OnceLock::new(),
            loaded: Mutex::new(Compiled::default()),
            publishing: Mutex::new(()),
            gates: Mutex::new(HashMap::new()),
        };
        // Before anything is listed or loaded: what an install or removal
        // that was cut short left behind is settled.
        if let Err(e) = connectors.own_settle_all() {
            eprintln!("sprited: what was left of installing a plugin of your own could not be settled: {e:#}");
        }
        connectors
    }

    pub fn list(&self) -> Vec<ConnectorInfo> {
        let mut found: BTreeMap<String, ConnectorInfo> = BTreeMap::new();
        for dir in [&self.shipped, &self.dir] {
            let Ok(entries) = std::fs::read_dir(dir) else { continue };
            for info in entries
                .flatten()
                .filter(|e| e.path().extension().is_some_and(|x| x == "json"))
                .filter_map(|e| serde_json::from_slice::<ConnectorInfo>(&std::fs::read(e.path()).ok()?).ok())
                .filter(|info| !info.id.starts_with(OWN))
            {
                found.insert(info.id.clone(), ConnectorInfo { private: false, ..info });
            }
        }
        // Theirs is told by where the box keeps it and what it is called
        // there, not by a word in the manifest: the plugin cannot change it.
        match std::fs::read_dir(self.own()) {
            Ok(folders) => {
                for name in folders.flatten().filter_map(|e| e.file_name().into_string().ok()) {
                    let id = format!("{OWN}{name}");
                    if own_name(&id).is_none() {
                        continue;
                    }
                    let read = std::fs::read(self.own().join(&name).join(OWN_MANIFEST));
                    if let Some(info) = read.ok().and_then(|b| serde_json::from_slice::<ConnectorInfo>(&b).ok()).filter(|i| i.id == id) {
                        found.insert(id, ConnectorInfo { private: true, ..info });
                    }
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => eprintln!("sprited: the plugins of your own could not be listed: {e}"),
        }
        found.into_values().collect()
    }

    /// Where the person's own plugins are kept, each in a folder by its name.
    pub(crate) fn own(&self) -> PathBuf {
        self.dir.join("own")
    }

    /// Settle what an install or removal of one of the person's own
    /// plugins left behind when it was cut short. The rule is fixed. A
    /// plugin being put in place waits in `.<name>.new`, and the one it
    /// replaces is moved to `.<name>.old` first. So: an `.old` with no
    /// plugin in place is the plugin, and goes back; with one in place it
    /// is litter. A `.new` never got there and a `.gone` was being
    /// removed: both are litter.
    pub(crate) fn own_settle(&self, name: &str) -> Result<()> {
        let own = self.own();
        let (place, old) = (own.join(name), own.join(format!(".{name}.old")));
        if there(&old)? {
            if there(&place)? {
                sweep(&old)?;
            } else {
                std::fs::rename(&old, &place).with_context(|| format!("putting {OWN}{name} back in place"))?;
            }
        }
        sweep(&own.join(format!(".{name}.new")))?;
        sweep(&own.join(format!(".{name}.gone")))
    }

    fn own_settle_all(&self) -> Result<()> {
        let folders = match std::fs::read_dir(self.own()) {
            Ok(folders) => folders,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e.into()),
        };
        let mut first = Ok(());
        for left in folders.flatten().filter_map(|e| e.file_name().into_string().ok()) {
            let name = left.strip_prefix('.').and_then(|l| l.rsplit_once('.')).map(|(name, _)| name);
            if let Some(name) = name.filter(|name| valid_id(name)) {
                let settled = self.own_settle(name);
                first = first.and(settled);
            }
        }
        first
    }

    /// Held while plugin files are put in place, taken away, or read as a
    /// pair.
    pub(crate) fn publishing(&self) -> std::sync::MutexGuard<'_, ()> {
        self.publishing.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// This plugin's gate, and no other's.
    pub(crate) fn gate(&self, id: &str) -> Gate {
        self.gates.lock().unwrap().entry(id.to_string()).or_default().clone()
    }

    /// Was this plugin installed while the box ran, not shipped with it?
    pub fn installed(&self, id: &str) -> bool {
        id.starts_with(OWN) || (valid_id(id) && self.dir.join(format!("{id}.json")).exists())
    }

    /// Drop the compiled copy, after its file changed or went away.
    pub(crate) fn forget(&self, id: &str) {
        let mut loaded = self.loaded.lock().unwrap();
        loaded.forgets += 1;
        loaded.by_id.remove(id);
    }

    pub(crate) fn plain(&self) -> bool {
        self.plain
    }

    /// A runtime to try a downloaded plugin in before it is kept.
    pub(crate) fn runtime(&self) -> Result<Runtime> {
        self.runtime
            .get_or_init(|| Runtime::new().map_err(|e| e.to_string()))
            .clone()
            .map_err(|e| anyhow!(e))
    }

    pub fn info(&self, id: &str) -> Option<ConnectorInfo> {
        self.list().into_iter().find(|c| c.id == id)
    }

    /// The revision of the plugin that is on the box, compiled. Compiling
    /// takes a moment the first time; call this off the async workers, and
    /// with the plugin's gate held if the answer is to stay true.
    fn loaded(&self, id: &str) -> Result<(Runtime, Rev)> {
        self.loaded_then(id, || ())
    }

    /// As `loaded`; `compiled` is called after each compile, before it is
    /// kept, so a test can have something happen just then.
    fn loaded_then(&self, id: &str, mut compiled: impl FnMut()) -> Result<(Runtime, Rev)> {
        let runtime = self.runtime()?;
        loop {
            let began = {
                let loaded = self.loaded.lock().unwrap();
                if let Some(rev) = loaded.by_id.get(id) {
                    return Ok((runtime, rev.clone()));
                }
                loaded.forgets
            };
            let (info, wasm, revision) = self.pair(id)?;
            let fresh = Rev {
                revision,
                info,
                loaded: runtime.load(&wasm)?,
            };
            compiled();
            let mut loaded = self.loaded.lock().unwrap();
            // Forgotten meanwhile: the files changed or went away while this
            // compiled, so it is not kept or run. Read what is there now,
            // manifest and all.
            if loaded.forgets == began {
                loaded.by_id.insert(id.to_string(), fresh.clone());
                return Ok((runtime, fresh));
            }
        }
    }

    /// A plugin's manifest and component, from the one folder and read
    /// with installing held off, so they are the pair that was put there:
    /// never one plugin's manifest with another's component. A component
    /// with no manifest beside it is not run. With them, the name of the
    /// revision the two bytes for bytes are.
    fn pair(&self, id: &str) -> Result<(ConnectorInfo, Vec<u8>, String)> {
        if !valid_id(id) {
            bail!("no connector called {id}");
        }
        let _one = self.publishing();
        let read = |manifest: &Path, component: &Path, private: bool| -> Result<(ConnectorInfo, Vec<u8>, String)> {
            let bytes = std::fs::read(manifest).with_context(|| format!("{id}'s manifest could not be read"))?;
            let info: ConnectorInfo = serde_json::from_slice(&bytes).with_context(|| format!("{id}'s manifest is not readable"))?;
            if info.id != id {
                bail!("{id}'s manifest is of the plugin {}", info.id);
            }
            let wasm = std::fs::read(component).with_context(|| format!("{id}'s component could not be read"))?;
            let revision = revision_of(&bytes, &wasm);
            Ok((ConnectorInfo { private, ..info }, wasm, revision))
        };
        if id.starts_with(OWN) {
            let folder = self.own().join(own_name(id).ok_or_else(|| anyhow!("no connector called {id}"))?);
            return match there(&folder.join(OWN_MANIFEST)) {
                Ok(true) => read(&folder.join(OWN_MANIFEST), &folder.join(OWN_COMPONENT), true),
                Ok(false) => bail!("this box has no connector called {id}"),
                Err(e) => Err(e).with_context(|| format!("{id} could not be looked up")),
            };
        }
        for dir in [&self.dir, &self.shipped] {
            if there(&dir.join(format!("{id}.json"))).with_context(|| format!("{id} could not be looked up"))? {
                return read(&dir.join(format!("{id}.json")), &dir.join(format!("{id}.wasm")), false);
            }
        }
        bail!("this box has no connector called {id}")
    }
}

/// A caller that has only read a plugin's manifest, to find the action and
/// how it is approved, went by that manifest. The revision that is held
/// must have that very one; if the plugin was changed in between, the
/// action stops there.
fn same_manifest(asked: &ConnectorInfo, held: &Rev) -> std::result::Result<(), String> {
    if serde_json::to_value(asked).ok() == serde_json::to_value(&held.info).ok() {
        return Ok(());
    }
    Err(changed(&asked.name))
}

/// The person's yes was to one revision, manifest and code. It is carried
/// out by that revision only: a plugin whose manifest or component was
/// replaced since, or one asked for before revisions were noted, is asked
/// for again.
fn same_revision(approved: &str, held: &Rev) -> std::result::Result<(), String> {
    if !approved.is_empty() && approved == held.revision {
        return Ok(());
    }
    Err(changed(&held.info.name))
}

fn changed(name: &str) -> String {
    format!("{name} was changed on this box while this was asked for; nothing was done. Ask again")
}

/// A plugin's revision with its gate held: while this lives the plugin is
/// not installed over, updated or removed.
struct Held {
    runtime: Runtime,
    rev: Rev,
    _gate: tokio::sync::OwnedRwLockReadGuard<()>,
}

pub(crate) fn valid_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 40 && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// A source's settings with the manifest's defaults filled in.
fn settings_of(info: &ConnectorInfo, row: &SourceRow) -> HashMap<String, String> {
    let mut settings: HashMap<String, String> = serde_json::from_str(&row.settings).unwrap_or_default();
    for field in &info.settings {
        if let Some(default) = &field.default {
            settings.entry(field.name.clone()).or_insert_with(|| default.clone());
        }
    }
    settings
}

/// What came of asking for an action.
pub enum Did {
    /// It happened; this is its answer.
    Done(String),
    /// It waits for the person's yes in the app, under this request.
    Waiting { id: String, why: String },
}

/// What a source may do: the manifest's hosts with this person's settings
/// filled in, and the types it writes.
fn grants_of(info: &ConnectorInfo, settings: &HashMap<String, String>, room: Room, plain: bool) -> Grants {
    // A host written `home:name:port` is a thing in the person's home.
    let mut home = Vec::new();
    let hosts: Vec<String> = info
        .hosts
        .iter()
        .map(|template| {
            let (at_home, template) = match template.strip_prefix("home:") {
                Some(rest) => (true, rest.to_string()),
                None => (false, template.clone()),
            };
            let mut host = template.clone();
            for (name, value) in settings {
                host = host.replace(&format!("{{{name}}}"), value.trim());
                // A setting that is a web address also offers where it leads,
                // as {name_origin}: its host and port.
                if let Some((scheme, rest)) = value.trim().split_once("://") {
                    let of = rest.split(['/', '?', '#']).next().unwrap_or("");
                    let of = of.rsplit('@').next().unwrap_or(of);
                    let origin = if of.rsplit_once(':').is_some_and(|(_, port)| port.parse::<u16>().is_ok()) {
                        of.to_string()
                    } else {
                        format!("{of}:{}", if scheme.eq_ignore_ascii_case("http") { 80 } else { 443 })
                    };
                    host = host.replace(&format!("{{{name}_origin}}"), &origin);
                }
            }
            if at_home {
                home.push(host.clone());
            }
            host
        })
        .filter(|h| !h.contains('{') && !h.starts_with(':'))
        .collect();
    home.retain(|h| hosts.contains(h));
    Grants {
        hosts,
        home,
        writes: info.writes.clone(),
        memory: (room.memory_mb as usize) << 20,
        download: (room.download_mb as usize) << 20,
        plain,
    }
}

/// What is above the usual in the room a plugin asks for, in words.
pub fn room_words(asks: &Room) -> String {
    let mut parts = Vec::new();
    if asks.download_mb > Room::USUAL.download_mb {
        parts.push(format!("downloads of up to {} MB at a time", asks.download_mb));
    }
    if asks.keep_mb > Room::USUAL.keep_mb {
        parts.push(format!("up to {} MB kept on your box", asks.keep_mb));
    }
    if asks.memory_mb > Room::USUAL.memory_mb {
        parts.push(format!("up to {} MB of memory while it works", asks.memory_mb));
    }
    parts.join(", ")
}

/// The room the person allowed a source; zeros when they were not asked.
fn allowed(row: &SourceRow) -> Room {
    serde_json::from_str(&row.room).unwrap_or_default()
}

/// Where a running connector's items, state and log lines go.
struct StoreBackend {
    hub: Arc<Hub>,
    store: Arc<Store>,
    source_id: String,
    account: String,
    settings: HashMap<String, String>,
    /// The bytes it may keep between runs.
    keep: u64,
    /// The plugins it may have carry out actions; none for a plugin that
    /// is itself being used by another.
    uses: Vec<String>,
}

impl Backend for StoreBackend {
    fn put(&self, kind: &str, items: Vec<Item>) -> std::result::Result<(), String> {
        let mut changed = false;
        for item in items {
            let wrote = self
                .store
                .item_put(&self.source_id, &self.account, kind, &item.id, item.at, &item.title, &item.text, &item.json)
                .map_err(|e| format!("the box could not keep an item: {e}"))?;
            changed |= wrote.is_some();
        }
        let _ = self.store.source_status(&self.source_id, "");
        if changed {
            self.hub.bump();
        }
        Ok(())
    }

    fn keep(&self, kind: &str, ids: Vec<String>) -> std::result::Result<(), String> {
        let dropped = self
            .store
            .items_keep(&self.source_id, kind, &ids)
            .map_err(|e| format!("the box could not drop old items: {e}"))?;
        if dropped > 0 {
            self.hub.bump();
        }
        Ok(())
    }

    /// A file the plugin hands over is read as one the person hands over
    /// in a conversation, and kept as the browser's downloads are.
    fn file(&self, name: &str, body: Vec<u8>) -> std::result::Result<sprite_wasm::Kept, String> {
        // Only the name: nothing of a path a sender may have written.
        let name = name.rsplit(['/', '\\']).next().unwrap_or("").trim();
        let name: String = name.chars().filter(|c| !c.is_control()).take(120).collect();
        let name = if name.is_empty() { "file".to_string() } else { name };
        let read = crate::files::read(&name, &body, "");
        let file = self
            .store
            .file_add(&name, &read.kind, &body, &read.text, &read.about)
            .and_then(|file| self.store.file_keep(&file.id).map(|_| file))
            .map_err(|e| format!("the box could not keep {name}: {e}"))?;
        Ok(sprite_wasm::Kept {
            id: file.id,
            kind: file.kind,
            about: file.about,
        })
    }

    fn secret(&self, name: &str) -> Option<String> {
        self.settings.get(name).cloned()
    }

    fn state_get(&self, key: &str) -> Option<String> {
        self.store.source_state_get(&self.source_id, key)
    }

    fn state_set(&self, key: &str, value: &str) {
        let size = self.store.source_state_size(&self.source_id, key) + (key.len() + value.len()) as u64;
        if size > self.keep {
            let text = format!("could not keep {key}: this plugin may keep {} MB on the box", self.keep >> 20);
            self.store.source_log(&self.source_id, "warn", &text);
            return;
        }
        self.store.source_state_set(&self.source_id, key, value);
    }

    fn call(&self, plugin: &str, action: &str, input: &str) -> std::pin::Pin<Box<dyn Future<Output = std::result::Result<String, String>> + Send>> {
        let (hub, store) = (self.hub.clone(), self.store.clone());
        let allowed = self.uses.iter().any(|u| u == plugin);
        let (plugin, action, input) = (plugin.to_string(), action.to_string(), input.to_string());
        Box::pin(async move {
            if !allowed {
                return Err(format!("this plugin is not set to use {plugin}"));
            }
            let info = hub.connectors.info(&plugin).ok_or_else(|| format!("the plugin {plugin} is not on this box"))?;
            let known = info
                .actions
                .iter()
                .find(|a| a.name == action)
                .ok_or_else(|| format!("{} has no action called {action}", info.name))?;
            if known.approval != "never" {
                return Err(format!("{} asks the person before it does that; a plugin cannot ask for it", info.name));
            }
            let source = store.sources().unwrap_or_default().into_iter().find(|s| s.connector == plugin && !s.paused);
            let source = source.ok_or_else(|| format!("{} is not set up, or is paused", info.name))?;
            hub.source_act_as(&store, &info, &source, &action, &input, true).await
        })
    }

    fn log(&self, level: Level, text: &str) {
        let level = match level {
            Level::Debug => "debug",
            Level::Info => "info",
            Level::Warn => "warn",
        };
        self.store.source_log(&self.source_id, level, text);
        // A connector that has something to say got as far as its server.
        if level != "warn" {
            let _ = self.store.source_status(&self.source_id, "");
        }
    }
}

/// The connectors now running, by person and source.
#[derive(Default)]
pub struct Runners {
    running: HashMap<(String, String), tokio::task::AbortHandle>,
    /// People whose half-done approvals were tidied since they unlocked.
    swept: HashSet<String>,
}

impl Hub {
    fn backend(self: &Arc<Self>, store: &Arc<Store>, info: &ConnectorInfo, row: &SourceRow, used: bool) -> (Arc<StoreBackend>, Grants) {
        let settings = settings_of(info, row);
        // What the plugin asks for, as far as the person allowed it.
        let room = allowed(row).given(&info.asks());
        let grants = grants_of(info, &settings, room, self.connectors.plain);
        let account = settings.get("user").cloned().unwrap_or_default();
        (
            Arc::new(StoreBackend {
                hub: self.clone(),
                store: store.clone(),
                source_id: row.id.clone(),
                account,
                settings,
                keep: room.keep_mb << 20,
                // Never itself: its gate is held while it runs, and is not
                // taken a second time under that.
                uses: if used {
                    Vec::new()
                } else {
                    info.uses.iter().filter(|u| **u != info.id).cloned().collect()
                },
            }),
            grants,
        )
    }

    // ---- what the app asks ----

    pub fn source_info(&self, store: &Store, row: &SourceRow, with_log: bool) -> SourceInfo {
        let info = self.connectors.info(&row.connector);
        let all: BTreeMap<String, String> = serde_json::from_str(&row.settings).unwrap_or_default();
        // Only settings the manifest names and does not call secret are shown.
        let shown = all
            .into_iter()
            .filter(|(name, _)| info.as_ref().is_some_and(|i| i.settings.iter().any(|f| f.name == *name && !f.secret)))
            .collect();
        let state = if row.paused {
            "paused"
        } else if info.as_ref().is_some_and(|i| !i.runs) {
            // Nothing to bring in: it is ready whenever it is asked.
            "working"
        } else if !row.error.is_empty() {
            "trouble"
        } else if row.last_ok > 0 {
            "working"
        } else {
            "starting"
        };
        let log = if with_log {
            store
                .source_log_tail(&row.id, 30)
                .unwrap_or_default()
                .into_iter()
                .map(|(at, level, text)| LogLine { at, level, text })
                .collect()
        } else {
            Vec::new()
        };
        SourceInfo {
            id: row.id.clone(),
            connector: row.connector.clone(),
            name: row.name.clone(),
            settings: shown,
            paused: row.paused,
            state: state.into(),
            last_ok: row.last_ok,
            error: row.error.clone(),
            items: row.items,
            room: allowed(row),
            log,
        }
    }

    pub fn source_add(&self, store: &Store, new: &NewSource) -> Result<SourceInfo> {
        let info = self
            .connectors
            .info(&new.connector)
            .ok_or_else(|| anyhow!("this box has no connector called {}", new.connector))?;
        let mut settings = BTreeMap::new();
        for field in &info.settings {
            let value = new
                .settings
                .get(&field.name)
                .map(|v| if field.secret { v.clone() } else { v.trim().to_string() })
                .unwrap_or_default();
            if value.is_empty() {
                if field.default.is_none() {
                    bail!("{} is needed", field.label);
                }
            } else {
                settings.insert(field.name.clone(), value);
            }
        }
        let account = settings.get("user").cloned().unwrap_or_default();
        // One of each account, and one of a plugin that asks for nothing.
        // A plugin set up by something else it must be given, such as a
        // calendar's link, can be added as often as there are links.
        if (!account.is_empty() || info.settings.iter().all(|f| f.default.is_some()))
            && store.sources()?.iter().any(|s| {
                s.connector == info.id
                    && serde_json::from_str::<BTreeMap<String, String>>(&s.settings).is_ok_and(|x| x.get("user").cloned().unwrap_or_default() == account)
            })
        {
            if account.is_empty() {
                bail!("{} is already set up", info.name);
            }
            bail!("{account} is already connected");
        }
        let name = match new.name.trim() {
            "" if account.is_empty() => info.name.clone(),
            "" => account,
            name => name.to_string(),
        };
        // A plugin that needs more room than the usual is turned on only
        // with the person's yes to what it asks for.
        let asks = info.asks();
        if asks.is_more() && !new.room.covers(&asks) {
            bail!(
                "{} needs more room than plugins usually get: {}. Allow it to turn it on.",
                info.name,
                room_words(&asks)
            );
        }
        let room = if asks.is_more() {
            serde_json::to_string(&new.room.given(&asks))?
        } else {
            String::new()
        };
        let id = new_id("src");
        store.source_add(&id, &info.id, &name, &serde_json::to_string(&settings)?, &room)?;
        self.sources_kick.notify_one();
        self.bump();
        let row = store.source(&id)?.ok_or_else(|| anyhow!("the source was not kept"))?;
        Ok(self.source_info(store, &row, false))
    }

    /// Connect a source for a person. A plugin that can try what was
    /// filled in does so now: a wrong key is told here, not the first
    /// time something needs it, and nothing is kept.
    pub async fn source_connect(self: &Arc<Self>, store: &Arc<Store>, person_id: &str, new: &NewSource) -> std::result::Result<SourceInfo, String> {
        self.source_needs(store, &new.connector).await?;
        let added = self.source_add(store, new).map_err(|e| e.to_string())?;
        let info = self.connectors.info(&added.connector).filter(|info| !info.check.is_empty());
        if let (Some(info), Ok(Some(row))) = (info, store.source(&added.id))
            && let Err(said) = self.source_act(store, &info, &row, &info.check, "{}").await
        {
            let _ = store.source_pause(&added.id, true);
            self.source_restart(person_id, &added.id);
            let _ = store.source_remove(&added.id);
            self.bump();
            return Err(said);
        }
        Ok(added)
    }

    /// Before a plugin is connected, the plugins it uses are: installed if
    /// they are not, and set up for this person if that takes nothing
    /// from them. One that needs something filled in is named, for the
    /// person to add first.
    async fn source_needs(self: &Arc<Self>, store: &Arc<Store>, connector: &str) -> std::result::Result<(), String> {
        let Some(info) = self.connectors.info(connector) else { return Ok(()) };
        for id in &info.uses {
            let used = match self.connectors.info(id) {
                Some(used) => used,
                None => self
                    .plugin_install(id)
                    .await
                    .map_err(|e| format!("{} uses the plugin {id}, which could not be installed: {e}", info.name))?,
            };
            if store.sources().unwrap_or_default().iter().any(|s| s.connector == *id) {
                continue;
            }
            if used.settings.iter().any(|f| f.default.is_none()) {
                return Err(format!(
                    "{} uses {}, which needs setting up first: add {} under Sources, then this",
                    info.name, used.name, used.name
                ));
            }
            let new = NewSource {
                connector: id.clone(),
                name: String::new(),
                settings: BTreeMap::new(),
                room: Room::default(),
            };
            self.source_add(store, &new)
                .map_err(|e| format!("{} uses {}, which could not be set up: {e}", info.name, used.name))?;
        }
        Ok(())
    }

    /// The person's other sources whose plugin uses this one's, by name.
    pub fn source_used_by(&self, store: &Store, connector: &str) -> Vec<String> {
        let sources = store.sources().unwrap_or_default();
        // The last source of a plugin is the one others lean on.
        if sources.iter().filter(|s| s.connector == connector).count() != 1 {
            return Vec::new();
        }
        let leans = |s: &&SourceRow| self.connectors.info(&s.connector).is_some_and(|i| i.uses.iter().any(|u| u == connector));
        sources.iter().filter(leans).map(|s| s.name.clone()).collect()
    }

    /// Whoever runs the box can hand it a source to connect, as a file in
    /// `import/` under its data folder: what the app would send, as JSON
    /// (`connector`, `settings`, and `name` and `room` if wanted). It is
    /// for moving a key from another program on the same machine without
    /// typing it into a phone. The file is taken once a person has
    /// unlocked (the only one, or the one whose id it names as `person`),
    /// and is removed whatever comes of it, since it holds a secret. What
    /// came of it is printed, without the settings. A file that holds
    /// `model_key` instead gives that person's box its model key, tried
    /// first as the app's would be.
    /// A file that holds `table` (with `columns` and `rows`, and `about`
    /// if wanted) adds those rows to that table of the person's; with
    /// `source`, a plugin's id, they become items of the person's source
    /// of that plugin instead.
    async fn imports(self: &Arc<Self>) {
        let Ok(files) = std::fs::read_dir(self.dir.join("import")) else { return };
        let open = self.open_people();
        for file in files.flatten().map(|f| f.path()).filter(|p| p.extension().is_some_and(|e| e == "json")) {
            let name = file.file_name().unwrap_or_default().to_string_lossy().into_owned();
            let Ok(text) = std::fs::read_to_string(&file) else { continue };
            let asked: Value = serde_json::from_str(&text).unwrap_or_default();
            let person = match asked["person"].as_str() {
                Some(id) => open.iter().find(|(person, _)| person == id),
                None if open.len() == 1 => open.first(),
                None => None,
            };
            // Nobody to give it to yet: it waits.
            let Some((person_id, store)) = person else { continue };
            if let Some(key) = asked["model_key"].as_str() {
                let set = sprite_proto::ModelSet {
                    key: Some(key.to_string()),
                    model: asked["model"].as_str().map(str::to_string),
                };
                match self.model_set(store, &set).await {
                    Ok(()) => println!("sprited: import/{name}: the model key is kept"),
                    Err(said) => println!("sprited: import/{name}: the model key is not kept: {said}"),
                }
                let _ = std::fs::remove_file(&file);
                continue;
            }
            // Rows for a table, moved from another program: the table is
            // made if it is not there, and the rows are added to it.
            if let Some(kind) = asked["table"].as_str() {
                let rows = asked["rows"].as_array().cloned().unwrap_or_default();
                let outcome = (|| -> Result<String, String> {
                    if !crate::store::column_name(kind) {
                        return Err("a table's name is lower-case letters, digits and _".into());
                    }
                    let columns: Vec<crate::store::TableColumn> = serde_json::from_value(asked["columns"].clone()).map_err(|e| format!("`columns`: {e}"))?;
                    let table = store
                        .table_define(kind, asked["about"].as_str().unwrap_or(""), &columns, "import")
                        .map_err(|e| e.to_string())?;
                    let Some(plugin) = asked["source"].as_str() else {
                        let (added, changed) = crate::mcp::put_rows(store, &table, &rows)?;
                        return Ok(format!("{added} new and {changed} known rows in the table {kind}"));
                    };
                    // Rows that belong to a source the person has: they are
                    // kept as that source's own items, under the ids it
                    // gives them, so what it brings in later is the same
                    // rows. Rows of the same keys kept before as plain rows
                    // of the table go.
                    let source = store
                        .sources()
                        .map_err(|e| e.to_string())?
                        .into_iter()
                        .find(|s| s.connector == plugin)
                        .ok_or(format!("{plugin} is not connected for this person"))?;
                    let (mut kept, mut keys) = (0, Vec::new());
                    for row in &rows {
                        let row = row.as_object().ok_or("a row is not an object")?;
                        let key = row.get("key").and_then(Value::as_str).filter(|k| !k.is_empty()).ok_or("a row has no `key`")?;
                        let at = row.get("at").and_then(Value::as_str).and_then(crate::mcp::moment).unwrap_or(0);
                        let title = row.get("title").and_then(Value::as_str).unwrap_or(key);
                        let fields: serde_json::Map<String, Value> = row
                            .iter()
                            .filter(|(name, _)| !["key", "at", "title"].contains(&name.as_str()))
                            .map(|(k, v)| (k.clone(), v.clone()))
                            .collect();
                        let text = fields.values().filter_map(Value::as_str).collect::<Vec<_>>().join(" ");
                        let wrote = store
                            .item_put(&source.id, "", kind, key, at, title, &text, &Value::Object(fields).to_string())
                            .map_err(|e| e.to_string())?;
                        kept += usize::from(wrote.is_some());
                        keys.push(key.to_string());
                    }
                    let moved = store.records_drop(kind, &keys).map_err(|e| e.to_string())?;
                    Ok(format!(
                        "{kept} rows kept as items of {} ({moved} of them were plain rows of the table {kind} before)",
                        source.name
                    ))
                })();
                let _ = std::fs::remove_file(&file);
                match outcome {
                    Ok(said) => println!("sprited: import/{name}: {said}"),
                    Err(said) => println!("sprited: import/{name}: no rows kept: {said}"),
                }
                self.bump();
                continue;
            }
            let outcome = async {
                let new: NewSource = serde_json::from_value(asked.clone()).map_err(|e| format!("it is not a source: {e}"))?;
                if self.connectors.info(&new.connector).is_none() {
                    self.plugin_install(&new.connector).await.map_err(|e| e.to_string())?;
                }
                self.source_connect(store, person_id, &new).await
            }
            .await;
            // Gone only once it is dealt with: whoever waits for the file
            // to go then sees what came of it.
            let _ = std::fs::remove_file(&file);
            match outcome {
                Ok(source) => println!("sprited: import/{name}: connected {} ({})", source.name, source.connector),
                Err(said) => println!("sprited: import/{name}: not connected: {said}"),
            }
        }
    }

    /// Stop a source's connector; the supervisor starts it again if it should run.
    pub fn source_restart(&self, person_id: &str, source_id: &str) {
        if let Some(handle) = self.runners.lock().unwrap().running.remove(&(person_id.to_string(), source_id.to_string())) {
            handle.abort();
        }
        self.sources_kick.notify_one();
    }

    pub fn approval_info(&self, store: &Store, row: &ApprovalRow) -> ApprovalInfo {
        let source = store.source(&row.source_id).ok().flatten();
        let connector = source.as_ref().map(|s| s.connector.clone()).unwrap_or_default();
        let about = self
            .connectors
            .info(&connector)
            .and_then(|i| i.actions.into_iter().find(|a| a.name == row.action))
            .map(|a| a.about)
            .unwrap_or_default();
        ApprovalInfo {
            id: row.id.clone(),
            source_id: row.source_id.clone(),
            source_name: source.map(|s| s.name).unwrap_or_default(),
            connector,
            action: row.action.clone(),
            about,
            input: serde_json::from_str(&row.input).unwrap_or(Value::Null),
            asked_by: row.asked_by.clone(),
            asked_at: row.asked_at,
            state: row.state.clone(),
            result: row.result.clone(),
            answered_at: row.answered_at,
        }
    }

    /// Have a source's connector carry out one action now. The caller has
    /// settled whether it may: an approval, or an action that needs none.
    pub async fn source_act(
        self: &Arc<Self>,
        store: &Arc<Store>,
        info: &ConnectorInfo,
        source: &SourceRow,
        action: &str,
        input: &str,
    ) -> std::result::Result<String, String> {
        self.source_act_as(store, info, source, action, input, false).await
    }

    /// As [`Hub::source_act`]; `used` when another plugin asked for it,
    /// in which case this one cannot ask others in turn.
    async fn source_act_as(
        self: &Arc<Self>,
        store: &Arc<Store>,
        info: &ConnectorInfo,
        source: &SourceRow,
        action: &str,
        input: &str,
        used: bool,
    ) -> std::result::Result<String, String> {
        let held = self.hold(&source.connector).await?;
        same_manifest(info, &held.rev)?;
        self.act_held(store, &held, source, action, input, used).await
    }

    /// Take a plugin's gate, then read which revision of it is there. The
    /// gate comes first: the revision read under it is the one on the box
    /// until the gate is let go. Not to be called with this plugin's gate
    /// already held, and never kept while the person is asked something.
    async fn hold(self: &Arc<Self>, id: &str) -> std::result::Result<Held, String> {
        let gate = self.connectors.gate(id).read_owned().await;
        let (hub, connector) = (self.clone(), id.to_string());
        let (runtime, rev) = tokio::task::spawn_blocking(move || hub.connectors.loaded(&connector))
            .await
            .map_err(|e| e.to_string())?
            .map_err(|e| e.to_string())?;
        Ok(Held { runtime, rev, _gate: gate })
    }

    /// Carry one action out with the revision that is held. What it may do
    /// is worked out here, from that revision's manifest, and the gate is
    /// held until the plugin's code has returned or was stopped.
    async fn act_held(
        self: &Arc<Self>,
        store: &Arc<Store>,
        held: &Held,
        source: &SourceRow,
        action: &str,
        input: &str,
        used: bool,
    ) -> std::result::Result<String, String> {
        let (backend, grants) = self.backend(store, &held.rev.info, source, used);
        let act = held.runtime.act(&held.rev.loaded, grants, backend, Arc::new(Ledger::default()), action, input);
        match tokio::time::timeout(Duration::from_secs(120), act).await {
            Ok(Ok(result)) => result,
            Ok(Err(e)) => Err(format!("the connector stopped unexpectedly: {e}")),
            Err(_) => Err("it took longer than two minutes and was stopped; it may or may not have gone through".into()),
        }
    }

    /// Carry an action out for whoever asked, or put it before the person
    /// first, as the action's approval says: one that only reads happens;
    /// one that always asks waits; for one where it depends, the plugin
    /// says which, and if it cannot say, it waits.
    pub async fn action_do(
        self: &Arc<Self>,
        store: &Arc<Store>,
        info: &ConnectorInfo,
        source: &SourceRow,
        action: &sprite_proto::ActionInfo,
        input: &Value,
        by: &str,
    ) -> std::result::Result<Did, String> {
        let text = input.to_string();
        // One revision for all of it: the plugin that says whether to ask
        // is the one that then does it, or the one the person is asked about.
        let held = self.hold(&source.connector).await?;
        same_manifest(info, &held.rev)?;
        let why = match action.approval.as_str() {
            "never" => None,
            "some" => {
                let ask = format!("{}.ask", action.name);
                let said: Value = match self.act_held(store, &held, source, &ask, &text, false).await {
                    Ok(said) => serde_json::from_str(&said).unwrap_or_default(),
                    // What it cannot judge, the person does; what it refuses outright is not asked for.
                    Err(refused) => return Err(refused),
                };
                match said["ask"].as_bool() {
                    Some(false) => None,
                    _ => Some(said["why"].as_str().unwrap_or("").to_string()),
                }
            }
            _ => Some(String::new()),
        };
        match why {
            None => self.act_held(store, &held, source, &action.name, &text, false).await.map(Did::Done),
            // The gate is let go when this returns: it is not held while
            // the person makes up their mind.
            Some(why) => {
                let id = self
                    .approval_put(store, &source.id, &held.rev, &action.name, input, by)
                    .map_err(|e| e.to_string())?;
                Ok(Did::Waiting { id, why })
            }
        }
    }

    /// An agent asks for an action. Nothing happens until the person
    /// answers, and their yes is to the revision of the plugin that is on
    /// the box now.
    /// Nothing of the plugin runs here, so its gate is not taken: if it is
    /// changed just now, the revision noted is the one that went, and the
    /// answer finds that out. Reading the revision can mean compiling;
    /// call this off the async workers.
    pub fn approval_ask(&self, store: &Store, source_id: &str, action: &str, input: &Value, by: &str) -> Result<String> {
        let source = store.source(source_id)?.ok_or_else(|| anyhow!("no such source"))?;
        let (_, rev) = self.connectors.loaded(&source.connector).context("this box no longer has that connector")?;
        self.approval_put(store, source_id, &rev, action, input, by)
    }

    /// Note a request for the person, with the revision it is about.
    fn approval_put(&self, store: &Store, source_id: &str, rev: &Rev, action: &str, input: &Value, by: &str) -> Result<String> {
        let info = &rev.info;
        // Only what the plugin offers; never its own `.ask` helpers.
        if !info.actions.iter().any(|a| a.name == action) {
            bail!("{} has no action called {action}", info.name);
        }
        if store.approvals(200)?.iter().filter(|a| a.state == "waiting").count() >= 20 {
            bail!("twenty requests are already waiting for the person's answer; wait for some to be answered");
        }
        let id = new_id("ask");
        store.approval_add(&id, source_id, action, &input.to_string(), by, &rev.revision)?;
        self.bump();
        Ok(id)
    }

    /// The person's answer. Approving carries the action out, once.
    pub fn approval_answer(self: &Arc<Self>, store: &Arc<Store>, id: &str, approve: bool) -> Result<ApprovalInfo> {
        let row = store.approval(id)?.ok_or_else(|| anyhow!("no such request"))?;
        if !approve {
            if !store.approval_move(id, "waiting", "declined", "")? {
                bail!("that request was already answered");
            }
        } else {
            let source = store.source(&row.source_id)?.ok_or_else(|| anyhow!("its source was removed"))?;
            if self.connectors.info(&source.connector).is_none() {
                bail!("this box no longer has that connector");
            }
            if !store.approval_move(id, "waiting", "approved", "")? {
                bail!("that request was already answered");
            }
            let (hub, store, id) = (self.clone(), store.clone(), id.to_string());
            tokio::spawn(async move {
                // Carried out by the revision that was asked about, with
                // its gate held from reading which one is there to the end.
                let outcome = async {
                    let held = hub.hold(&source.connector).await?;
                    same_revision(&row.revision, &held.rev)?;
                    hub.act_held(&store, &held, &source, &row.action, &row.input, false).await
                }
                .await;
                let _ = match &outcome {
                    Ok(result) => store.approval_move(&id, "approved", "done", result),
                    Err(text) => store.approval_move(&id, "approved", "failed", text),
                };
                hub.bump();
            });
        }
        self.bump();
        let row = store.approval(id)?.ok_or_else(|| anyhow!("no such request"))?;
        Ok(self.approval_info(store, &row))
    }

    // ---- keeping connectors running ----

    /// Make what runs match what should: every unpaused source of every
    /// person whose data is open, and nothing else.
    fn reconcile(self: &Arc<Self>) {
        let open = self.open_people();
        let mut wanted: HashMap<(String, String), (Arc<Store>, SourceRow)> = HashMap::new();
        for (person_id, store) in &open {
            for row in store.sources().unwrap_or_default().into_iter().filter(|s| !s.paused) {
                if self.connectors.info(&row.connector).is_some_and(|i| !i.runs) {
                    continue;
                }
                wanted.insert((person_id.clone(), row.id.clone()), (store.clone(), row));
            }
        }
        let mut runners = self.runners.lock().unwrap();
        runners.running.retain(|key, handle| {
            let keep = wanted.contains_key(key) && !handle.is_finished();
            if !keep {
                handle.abort();
            }
            keep
        });
        runners.swept.retain(|person| open.iter().any(|(p, _)| p == person));
        for (person_id, store) in &open {
            if runners.swept.insert(person_id.clone()) {
                // The box stopped between "approved" and the result.
                for row in store.approvals(200).unwrap_or_default().iter().filter(|a| a.state == "approved") {
                    let _ = store.approval_move(
                        &row.id,
                        "approved",
                        "failed",
                        "the box restarted while this was being carried out; it may or may not have gone through",
                    );
                }
            }
        }
        for (key, (store, row)) in wanted {
            if !runners.running.contains_key(&key) {
                let task = tokio::spawn(self.clone().keep_running(store, row));
                runners.running.insert(key, task.abort_handle());
            }
        }
    }

    /// Run one source's connector, again and again: a minute after it
    /// finishes, and after a growing pause when it fails.
    async fn keep_running(self: Arc<Self>, store: Arc<Store>, row: SourceRow) {
        let mut pause = Duration::from_secs(30);
        loop {
            let started = Instant::now();
            let outcome: std::result::Result<(), String> = async {
                let info = match self.connectors.info(&row.connector) {
                    Some(info) => info,
                    // A source the person set up, whose plugin this box does
                    // not have (a new box image, a restored backup): get it.
                    None => self
                        .plugin_install(&row.connector)
                        .await
                        .map_err(|e| format!("this box does not have the {} plugin, and could not get it: {e}", row.connector))?,
                };
                if !info.runs {
                    return Ok(());
                }
                // The gate is held for as long as it runs, which can be
                // hours. Whoever changes the plugin stops this run first
                // (`Hub::plugin_alone`), and that lets the gate go.
                let held = self.hold(&row.connector).await?;
                // The manifest the code came with says what it may do.
                if !held.rev.info.runs {
                    return Ok(());
                }
                let (backend, grants) = self.backend(&store, &held.rev.info, &row, false);
                held.runtime
                    .run(&held.rev.loaded, grants, backend, Arc::new(Ledger::default()))
                    .await
                    .map_err(|e| format!("the connector stopped unexpectedly: {e}"))?
            }
            .await;
            let wait = match outcome {
                Ok(()) => {
                    let _ = store.source_status(&row.id, "");
                    pause = Duration::from_secs(30);
                    Duration::from_secs(60)
                }
                Err(text) => {
                    store.source_log(&row.id, "warn", &text);
                    let _ = store.source_status(&row.id, &text);
                    // A connection that held for a while and then dropped is ordinary.
                    if started.elapsed() > Duration::from_secs(300) {
                        pause = Duration::from_secs(30);
                    }
                    let wait = pause;
                    pause = (pause * 2).min(Duration::from_secs(900));
                    wait
                }
            };
            self.bump();
            tokio::time::sleep(wait).await;
        }
    }

    /// Stop every connector of a person, at once. Called when they lock.
    pub(crate) fn sources_stop(&self, person_id: &str) {
        let mut runners = self.runners.lock().unwrap();
        runners.running.retain(|(person, _), handle| {
            if person == person_id {
                handle.abort();
            }
            person != person_id
        });
        runners.swept.remove(person_id);
    }
}

/// Keep connectors matched to what should run, for as long as the box is up.
pub fn spawn(hub: Arc<Hub>) {
    tokio::spawn(async move {
        loop {
            hub.imports().await;
            hub.reconcile();
            tokio::select! {
                _ = hub.sources_kick.notified() => {}
                _ = tokio::time::sleep(Duration::from_secs(10)) => {}
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn built(file: &str) -> Vec<u8> {
        let from = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/connectors");
        std::fs::read(from.join(file)).expect("fetch the plugins first: scripts/fetch-plugins.sh")
    }

    /// A plugin removed, or replaced, while a load of it was compiling is
    /// not put back among the compiled ones by that load.
    #[test]
    fn a_compile_that_a_forget_overtook_is_not_kept() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("own/weather");
        std::fs::create_dir_all(&folder).unwrap();
        let mut manifest: Value = serde_json::from_slice(&built("weather.json")).unwrap();
        manifest["id"] = "own-weather".into();
        std::fs::write(folder.join(OWN_MANIFEST), serde_json::to_vec(&manifest).unwrap()).unwrap();
        std::fs::write(folder.join(OWN_COMPONENT), built("weather.wasm")).unwrap();
        let connectors = Connectors::new(dir.path().to_path_buf(), dir.path().join("none"), false);

        // Removed while it compiled: the load fails, and nothing is kept.
        let mut compiles = 0;
        let got = connectors.loaded_then("own-weather", || {
            compiles += 1;
            std::fs::rename(&folder, dir.path().join("away")).unwrap();
            connectors.forget("own-weather");
        });
        assert!(got.is_err(), "what was removed is not run");
        assert_eq!(compiles, 1);
        assert!(connectors.loaded.lock().unwrap().by_id.is_empty());

        // Replaced while it compiled: it is compiled again from what is
        // there now, and that is what is kept.
        std::fs::rename(dir.path().join("away"), &folder).unwrap();
        let mut compiles = 0;
        let got = connectors.loaded_then("own-weather", || {
            compiles += 1;
            if compiles == 1 {
                connectors.forget("own-weather");
            }
        });
        assert!(got.is_ok());
        assert_eq!(compiles, 2, "the overtaken compile was dropped and done again");
        assert!(connectors.loaded.lock().unwrap().by_id.contains_key("own-weather"));

        // Untouched, the kept one is used.
        let mut compiles = 0;
        assert!(connectors.loaded_then("own-weather", || compiles += 1).is_ok());
        assert_eq!(compiles, 0);
    }

    /// The same component with a note at its end: other bytes, and still
    /// a plugin this box can run.
    fn noted(mut wasm: Vec<u8>) -> Vec<u8> {
        wasm.extend_from_slice(&[0, 5, 4, b'n', b'o', b't', b'e']);
        wasm
    }

    fn own_weather(dir: &Path, change: &dyn Fn(&mut Value)) -> (PathBuf, Vec<u8>) {
        let mut manifest: Value = serde_json::from_slice(&built("weather.json")).unwrap();
        manifest["id"] = "own-weather".into();
        change(&mut manifest);
        let (folder, manifest) = (dir.join("own/weather"), serde_json::to_vec(&manifest).unwrap());
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join(OWN_MANIFEST), &manifest).unwrap();
        std::fs::write(folder.join(OWN_COMPONENT), built("weather.wasm")).unwrap();
        (folder, manifest)
    }

    /// An update that overtakes a compile, here one that no longer asks
    /// for a host, does not get the new code run with what the old
    /// manifest allowed: the code comes back with the manifest beside it,
    /// as one revision, and a caller that went by the old manifest stops.
    #[test]
    fn an_update_that_overtakes_a_compile_does_not_run_with_the_old_grants() {
        let dir = tempfile::tempdir().unwrap();
        let (folder, _) = own_weather(dir.path(), &|m| m["hosts"].as_array_mut().unwrap().push("old.example:443".into()));
        let connectors = Connectors::new(dir.path().to_path_buf(), dir.path().join("none"), false);

        // What the caller went by: the manifest that reaches old.example.
        let asked = connectors.info("own-weather").unwrap();
        let reaches = |info: &ConnectorInfo| {
            grants_of(info, &HashMap::new(), Room::default(), false)
                .hosts
                .contains(&"old.example:443".to_string())
        };
        assert!(reaches(&asked));

        // The update, as an install does it: the folder replaced in one
        // step, then the compiled copy forgotten.
        let mut compiles = 0;
        let (_, now) = connectors
            .loaded_then("own-weather", || {
                compiles += 1;
                if compiles == 1 {
                    std::fs::rename(&folder, dir.path().join("own/.weather.old")).unwrap();
                    own_weather(dir.path(), &|m| m["version"] = "9.9.9".into());
                    connectors.forget("own-weather");
                }
            })
            .unwrap();
        assert_eq!(compiles, 2, "the overtaken compile was dropped");
        assert_eq!(now.info.version, "9.9.9", "the code comes with the manifest that was beside it");
        assert!(now.info.private);
        assert!(!reaches(&now.info), "what was taken back is not granted to the new code");
        let stopped = same_manifest(&asked, &now).unwrap_err();
        assert!(stopped.contains("nothing was done"), "{stopped}");

        // Unchanged, an action goes on, and the kept revision is the new one.
        assert!(same_manifest(&connectors.info("own-weather").unwrap(), &now).is_ok());
        let (_, kept) = connectors.loaded_then("own-weather", || compiles += 1).unwrap();
        assert_eq!((compiles, kept.info.version.as_str()), (2, "9.9.9"));
        assert_eq!(kept.revision, now.revision);
    }

    /// The person's yes to an action is to one revision, manifest and
    /// component. Replace only the component, the manifest word for word
    /// as it was, and what waits for their answer is not carried out by
    /// the new code: it is another revision.
    #[test]
    fn a_yes_to_one_revision_is_not_carried_out_by_another_component() {
        let dir = tempfile::tempdir().unwrap();
        let (folder, manifest) = own_weather(dir.path(), &|_| ());
        let connectors = Connectors::new(dir.path().to_path_buf(), dir.path().join("none"), false);

        // Asked for: the revision on the box is noted with the request.
        let (_, asked) = connectors.loaded("own-weather").unwrap();
        assert_eq!(asked.revision, revision_of(&manifest, &built("weather.wasm")));
        assert!(same_revision(&asked.revision, &asked).is_ok(), "unchanged, it is carried out");

        // Only the component is replaced.
        std::fs::write(folder.join(OWN_COMPONENT), noted(built("weather.wasm"))).unwrap();
        connectors.forget("own-weather");
        let (_, now) = connectors.loaded("own-weather").unwrap();
        assert!(same_manifest(&asked.info, &now).is_ok(), "the manifest alone does not tell them apart");
        assert_ne!(asked.revision, now.revision);
        let stopped = same_revision(&asked.revision, &now).unwrap_err();
        assert!(stopped.contains("nothing was done") && stopped.contains("Ask again"), "{stopped}");
        // One asked for before revisions were noted is asked for again.
        assert!(same_revision("", &now).is_err());

        // Only the manifest is replaced: another revision too, and where
        // one file ends and the other begins is part of the name.
        assert_ne!(revision_of(b"ab", b"c"), revision_of(b"a", b"bc"));
        own_weather(dir.path(), &|m| m["version"] = "9.9.9".into());
        connectors.forget("own-weather");
        let (_, newer) = connectors.loaded("own-weather").unwrap();
        assert!(same_revision(&asked.revision, &newer).is_err());
    }

    /// No update lands inside an action. An action holds its plugin's gate
    /// from before it reads the revision until the code has returned; an
    /// update waits for that, and what starts after the update sees only
    /// the new revision. One plugin's gate holds up no other plugin.
    #[tokio::test]
    async fn an_update_waits_for_an_action_and_what_follows_sees_only_the_new_revision() {
        let dir = tempfile::tempdir().unwrap();
        let (_, _) = own_weather(dir.path(), &|m| m["hosts"].as_array_mut().unwrap().push("old.example:443".into()));
        let connectors = Arc::new(Connectors::new(dir.path().to_path_buf(), dir.path().join("none"), false));
        let soon = Duration::from_millis(200);

        // An action: the gate first, then the revision, as `Hub::hold`.
        let acting = connectors.gate("own-weather").read_owned().await;
        let (_, held) = connectors.loaded("own-weather").unwrap();

        // An update that revokes old.example, as an install does it: it
        // takes the other side of the gate before it touches the files.
        let update = tokio::spawn({
            let (connectors, dir) = (connectors.clone(), dir.path().to_path_buf());
            async move {
                let _alone = connectors.gate("own-weather").write_owned().await;
                own_weather(&dir, &|m| m["version"] = "9.9.9".into());
                connectors.forget("own-weather");
            }
        });
        tokio::time::sleep(soon).await;
        assert!(!update.is_finished(), "the update does not land inside the action");
        // All the while what is on the box is what the action holds: the
        // grants it builds now are that revision's, nothing revoked.
        let (_, still) = connectors.loaded("own-weather").unwrap();
        assert_eq!(still.revision, held.revision);
        assert!(still.info.hosts.contains(&"old.example:443".to_string()));
        // Another plugin is not held up by this one's gate.
        assert!(tokio::time::timeout(soon, connectors.gate("own-mail").write_owned()).await.is_ok());
        // An action that comes now waits behind the update, so it cannot
        // read the old revision and run after the new one is in place.
        let next = tokio::spawn({
            let connectors = connectors.clone();
            async move {
                let _acting = connectors.gate("own-weather").read_owned().await;
                connectors.loaded("own-weather").unwrap().1
            }
        });
        tokio::time::sleep(soon).await;
        assert!(!next.is_finished());

        // The action's code returns: the update lands, then the next
        // action runs, on the new revision and without what was revoked.
        drop(acting);
        update.await.unwrap();
        let next = next.await.unwrap();
        assert_eq!(next.info.version, "9.9.9");
        assert_ne!(next.revision, held.revision);
        assert!(!next.info.hosts.contains(&"old.example:443".to_string()));
    }
}
