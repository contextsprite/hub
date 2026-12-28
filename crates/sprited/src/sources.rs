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

/// Is it there? Anything but "not found" is an error, never a no.
pub(crate) fn there(path: &Path) -> std::io::Result<bool> {
    match path.symlink_metadata() {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

#[cfg(test)]
thread_local! {
    /// For a test: a folder or file that `sweep`, on this thread, cannot
    /// delete while it is there, whoever runs the test.
    static STUCK: std::cell::RefCell<Option<PathBuf>> = const { std::cell::RefCell::new(None) };
}

/// Delete a folder or file, if it is there.
pub(crate) fn sweep(path: &Path) -> Result<()> {
    let gone = match path.symlink_metadata() {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => Err(e),
        #[cfg(test)]
        Ok(_) if STUCK.with(|stuck| stuck.borrow().as_deref() == Some(path)) => Err(std::io::Error::other("held by a test")),
        Ok(meta) if meta.is_dir() => std::fs::remove_dir_all(path),
        Ok(_) => std::fs::remove_file(path),
    };
    gone.with_context(|| format!("deleting {}", path.file_name().unwrap_or_default().to_string_lossy()))
}

/// The two files of one of the index's plugins, the manifest first.
fn index_files(id: &str) -> [String; 2] {
    [format!("{id}.json"), format!("{id}.wasm")]
}

/// Have a folder's entries, as they are now, outlast the box stopping.
/// Where that cannot be asked for, it is not.
fn sync_dir(dir: &Path) {
    if let Ok(dir) = std::fs::File::open(dir) {
        let _ = dir.sync_all();
    }
}

/// The compiled plugins, each with the manifest that was beside its
/// component when it was read: the two are one revision, and what a plugin
/// may do is worked out from that manifest and no other. And how often one
/// was forgotten: a compile that began before a forget is of a file that
/// may be gone, and is not kept.
#[derive(Default)]
struct Compiled {
    forgets: u64,
    by_id: HashMap<String, (ConnectorInfo, Loaded)>,
}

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
    #[cfg(feature = "test-hooks")]
    wasm_cache: Option<PathBuf>,
    runtime: OnceLock<std::result::Result<Runtime, String>>,
    loaded: Mutex<Compiled>,
    /// One at a time: what is checked about the plugin folders just before
    /// files are put there or taken away still holds while they are, and a
    /// plugin's two files are read as the pair they were put there as.
    publishing: Mutex<()>,
}

impl Connectors {
    pub fn new(dir: PathBuf, shipped: PathBuf, plain: bool) -> Self {
        let connectors = Connectors {
            dir,
            shipped,
            plain,
            #[cfg(feature = "test-hooks")]
            wasm_cache: None,
            runtime: OnceLock::new(),
            loaded: Mutex::new(Compiled::default()),
            publishing: Mutex::new(()),
        };
        // Before anything is listed or loaded: what an install or removal
        // that was cut short left behind is settled.
        if let Err(e) = connectors.own_settle_all() {
            eprintln!("sprited: what was left of installing a plugin of your own could not be settled: {e:#}");
        }
        if let Err(e) = connectors.index_settle_all() {
            eprintln!("sprited: what was left of installing a plugin could not be settled: {e:#}");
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
                found.insert(info.id.clone(), crate::picture::fit(ConnectorInfo { private: false, ..info }));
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
                        found.insert(id, crate::picture::fit(ConnectorInfo { private: true, ..info }));
                    }
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => eprintln!("sprited: the plugins of your own could not be listed: {e}"),
        }
        // What the box itself knows how to take from a phone. Last, so that
        // no file by the same id stands in front of it.
        let health: ConnectorInfo = serde_json::from_str(include_str!("health.json")).expect("the box's own manifest");
        found.insert(health.id.clone(), health);
        found.into_values().collect()
    }

    /// Where the person's own plugins are kept, each in a folder by its name.
    pub(crate) fn own(&self) -> PathBuf {
        self.dir.join("own")
    }

    /// Delete what an install or removal of one of the person's own
    /// plugins left behind when it was cut short. A plugin being put in
    /// place waits in `.<name>.new` and never got there; one being removed
    /// is in `.<name>.gone`. Neither is a plugin: both are litter.
    pub(crate) fn own_settle(&self, name: &str) -> Result<()> {
        let own = self.own();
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

    /// Put one of the index's plugins in place, new or over the one that
    /// is there, so that it is the whole old one or the whole new one
    /// whenever the box stops, and the whole old one when this fails.
    ///
    /// Everything is made ready in `.<id>.new` first: the new pair, and
    /// under `old` the pair that is installed, or for a file that is not
    /// there a note saying so. A failure there leaves what is installed
    /// untouched. That folder is then renamed `.<id>.ready` in one step,
    /// and the new files are moved from it to where they are read from.
    /// If the box stops there, `index_settle` finishes the move before
    /// anything reads them. If a move fails, the folder is renamed
    /// `.<id>.back` in one step and the old pair is put back from it.
    /// A folder that is done with is renamed `.<id>.done` before it is
    /// deleted, so one that is half deleted is never read as anything.
    /// Call with `publishing` held.
    pub(crate) fn index_publish(&self, id: &str, manifest: &[u8], wasm: &[u8]) -> Result<()> {
        self.index_publish_then(id, manifest, wasm, &mut |_| Ok(()))
    }

    /// As `index_publish`; `step` is called between the two writes
    /// (`written`) and after each file is moved into place (its name),
    /// so a test can have it fail just there.
    fn index_publish_then(&self, id: &str, manifest: &[u8], wasm: &[u8], step: &mut dyn FnMut(&str) -> Result<()>) -> Result<()> {
        let (new, ready) = (self.dir.join(format!(".{id}.new")), self.dir.join(format!(".{id}.ready")));
        std::fs::create_dir_all(&self.dir)?;
        self.index_settle(id)?;
        // Litter that cannot be deleted would be in the way at the end:
        // better to find that out before anything is changed.
        sweep(&self.dir.join(format!(".{id}.done")))?;
        let staged = (|| -> Result<()> {
            let put = |at: PathBuf, bytes: &[u8]| -> Result<()> {
                let mut file = std::fs::File::create(at)?;
                std::io::Write::write_all(&mut file, bytes)?;
                Ok(file.sync_all()?)
            };
            std::fs::create_dir(&new)?;
            put(new.join(format!("{id}.wasm")), wasm)?;
            step("written")?;
            put(new.join(format!("{id}.json")), manifest)?;
            let old = new.join("old");
            std::fs::create_dir(&old)?;
            for name in index_files(id) {
                let (from, to) = (self.dir.join(&name), old.join(&name));
                if !there(&from)? {
                    put(old.join(format!("{name}.none")), b"")?;
                } else if std::fs::hard_link(&from, &to).is_err() {
                    put(to, &std::fs::read(&from)?)?;
                }
            }
            sync_dir(&old);
            sync_dir(&new);
            Ok(std::fs::rename(&new, &ready)?)
        })();
        if staged.is_err() {
            let _ = sweep(&new);
            return staged;
        }
        sync_dir(&self.dir);
        match self.index_forward(id, step) {
            Ok(()) => Ok(()),
            Err(e) => match self.index_back(id) {
                Ok(()) => Err(e),
                Err(back) => Err(e.context(format!("and the plugin that was there could not be put back yet: {back:#}"))),
            },
        }
    }

    /// Move what is left in `.<id>.ready` into place. A file that is not
    /// in it has moved already: the folder is whole when it gets that
    /// name, and is renamed before anything in it is deleted.
    fn index_forward(&self, id: &str, step: &mut dyn FnMut(&str) -> Result<()>) -> Result<()> {
        let ready = self.dir.join(format!(".{id}.ready"));
        for name in [format!("{id}.wasm"), format!("{id}.json")] {
            match std::fs::rename(ready.join(&name), self.dir.join(&name)) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e).with_context(|| format!("putting {name} in place")),
            }
            step(&name)?;
        }
        sync_dir(&self.dir);
        self.index_done(&ready)
    }

    /// Take back an update that could not be put in place: `.<id>.ready`
    /// becomes `.<id>.back` in one step, and from it the pair that was
    /// installed is put back, or what was put where there was nothing is
    /// deleted, the manifest first. Finishes one that was cut short.
    fn index_back(&self, id: &str) -> Result<()> {
        let (ready, back) = (self.dir.join(format!(".{id}.ready")), self.dir.join(format!(".{id}.back")));
        match std::fs::rename(&ready, &back) {
            Ok(()) => sync_dir(&self.dir),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e).context("taking the update back"),
        }
        if !there(&back)? {
            return Ok(());
        }
        for name in index_files(id) {
            let (old, place) = (back.join("old").join(&name), self.dir.join(&name));
            let put = if there(&back.join("old").join(format!("{name}.none")))? {
                std::fs::remove_file(&place)
            } else {
                // Not there: it was put back before this was cut short.
                std::fs::rename(&old, &place)
            };
            match put {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e).with_context(|| format!("putting back {name}")),
            }
        }
        sync_dir(&self.dir);
        self.index_done(&back)
    }

    /// Delete a folder an update is finished with. It is renamed first,
    /// in one step, so that if deleting it is cut short what is left has
    /// a name that says it is litter, and is not taken for an update.
    /// That rename is where the update, or the taking back of it, is
    /// over: nothing will finish or undo it after that, so from there
    /// this does not fail. Litter that cannot be deleted now is said so,
    /// and is deleted the next time the plugin is settled.
    fn index_done(&self, folder: &Path) -> Result<()> {
        let done = folder.with_extension("done");
        sweep(&done)?;
        std::fs::rename(folder, &done).with_context(|| format!("clearing {}", folder.file_name().unwrap_or_default().to_string_lossy()))?;
        if let Err(e) = sweep(&done) {
            eprintln!("sprited: what a plugin's update left behind could not be deleted yet: {e:#}");
        }
        Ok(())
    }

    /// Finish or throw away what putting one of the index's plugins in
    /// place left when it was cut short. `.<id>.new` never became whole
    /// and `.<id>.done` was finished with: both are litter. `.<id>.back`
    /// is an update being taken back: the rest of the old pair is put
    /// back. `.<id>.ready` is the whole new pair, less the files that
    /// already moved: the rest move now, and if they cannot, the update
    /// is taken back. Until one of those is done the plugin is not read.
    pub(crate) fn index_settle(&self, id: &str) -> Result<()> {
        sweep(&self.dir.join(format!(".{id}.new")))?;
        // Litter that cannot be deleted yet does not keep the plugin from
        // being read: it is nothing to finish, and is tried again later.
        let _ = sweep(&self.dir.join(format!(".{id}.done")));
        if there(&self.dir.join(format!(".{id}.back")))? {
            self.index_back(id)?;
        }
        if !there(&self.dir.join(format!(".{id}.ready")))? {
            return Ok(());
        }
        let Err(e) = self.index_forward(id, &mut |_| Ok(())) else {
            return Ok(());
        };
        // Without what it was to replace there is no going back, only on.
        if !there(&self.dir.join(format!(".{id}.ready/old")))? {
            return Err(e);
        }
        self.index_back(id)
            .with_context(|| format!("after the update could not be put in place: {e:#}"))?;
        eprintln!("sprited: an update of plugin {id} could not be put in place and was taken back: {e:#}");
        Ok(())
    }

    /// Remove one of the index's plugins. An update of it that was cut
    /// short is finished or taken back first, so what is deleted is one
    /// whole plugin; then the manifest goes first, so what is left of it
    /// is not listed or run, and removing again deletes the rest. Call
    /// with `publishing` held.
    pub(crate) fn index_remove(&self, id: &str) -> Result<bool> {
        self.index_settle(id)?;
        let mut removed = false;
        for name in index_files(id) {
            match std::fs::remove_file(self.dir.join(&name)) {
                Ok(()) => removed = true,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e).with_context(|| format!("deleting {name}")),
            }
        }
        Ok(removed)
    }

    fn index_settle_all(&self) -> Result<()> {
        let entries = match std::fs::read_dir(&self.dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e.into()),
        };
        let mut first = Ok(());
        for left in entries.flatten().filter_map(|e| e.file_name().into_string().ok()) {
            let Some((id, kind)) = left.strip_prefix('.').and_then(|l| l.rsplit_once('.')) else {
                continue;
            };
            let settled = match kind {
                "new" | "ready" | "back" | "done" if valid_id(id) => self.index_settle(id),
                // What installing left before it worked this way.
                "part" if id.rsplit_once('.').is_some_and(|(id, kind)| valid_id(id) && matches!(kind, "wasm" | "json")) => sweep(&self.dir.join(&left)),
                _ => Ok(()),
            };
            first = first.and(settled);
        }
        first
    }

    /// Held while plugin files are put in place, taken away, or read as a
    /// pair.
    pub(crate) fn publishing(&self) -> std::sync::MutexGuard<'_, ()> {
        self.publishing.lock().unwrap_or_else(|e| e.into_inner())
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

    /// Use a trusted host-owned folder to cache compiled components (tests only).
    #[cfg(feature = "test-hooks")]
    pub fn with_wasm_cache(mut self, dir: Option<PathBuf>) -> Self {
        self.wasm_cache = dir;
        self
    }

    /// No-op when `test-hooks` is not enabled.
    #[cfg(not(feature = "test-hooks"))]
    pub fn with_wasm_cache(self, _dir: Option<PathBuf>) -> Self {
        self
    }

    /// A runtime to try a downloaded plugin in before it is kept.
    pub(crate) fn runtime(&self) -> Result<Runtime> {
        self.runtime
            .get_or_init(|| {
                #[cfg(feature = "test-hooks")]
                let rt = Runtime::with_cache(self.wasm_cache.clone());
                #[cfg(not(feature = "test-hooks"))]
                let rt = Runtime::new();
                rt.map_err(|e| e.to_string())
            })
            .clone()
            .map_err(|e| anyhow!(e))
    }

    pub fn info(&self, id: &str) -> Option<ConnectorInfo> {
        self.list().into_iter().find(|c| c.id == id)
    }

    /// The compiled connector and the manifest it came with, one revision
    /// of the plugin. Compiling takes a moment the first time; call this
    /// off the async workers.
    fn loaded(&self, id: &str) -> Result<(Runtime, Loaded, ConnectorInfo)> {
        self.loaded_then(id, || ())
    }

    /// As `loaded`; `compiled` is called after each compile, before it is
    /// kept, so a test can have something happen just then.
    fn loaded_then(&self, id: &str, mut compiled: impl FnMut()) -> Result<(Runtime, Loaded, ConnectorInfo)> {
        let runtime = self.runtime()?;
        loop {
            let began = {
                let loaded = self.loaded.lock().unwrap();
                if let Some((info, loaded)) = loaded.by_id.get(id) {
                    return Ok((runtime, loaded.clone(), info.clone()));
                }
                loaded.forgets
            };
            let (info, wasm) = self.pair(id)?;
            let fresh = runtime.load(&wasm)?;
            compiled();
            let mut loaded = self.loaded.lock().unwrap();
            // Forgotten meanwhile: the files changed or went away while this
            // compiled, so it is not kept or run. Read what is there now,
            // manifest and all.
            if loaded.forgets == began {
                loaded.by_id.insert(id.to_string(), (info.clone(), fresh.clone()));
                return Ok((runtime, fresh, info));
            }
        }
    }

    /// A plugin's manifest and component, from the one folder and read
    /// with installing held off, so they are the pair that was put there:
    /// never one plugin's manifest with another's component. A component
    /// with no manifest beside it is not run.
    fn pair(&self, id: &str) -> Result<(ConnectorInfo, Vec<u8>)> {
        if !valid_id(id) {
            bail!("no connector called {id}");
        }
        let _one = self.publishing();
        let read = |manifest: &Path, component: &Path, private: bool| -> Result<(ConnectorInfo, Vec<u8>)> {
            let info = std::fs::read(manifest).with_context(|| format!("{id}'s manifest could not be read"))?;
            let info: ConnectorInfo = serde_json::from_slice(&info).with_context(|| format!("{id}'s manifest is not readable"))?;
            if info.id != id {
                bail!("{id}'s manifest is of the plugin {}", info.id);
            }
            let wasm = std::fs::read(component).with_context(|| format!("{id}'s component could not be read"))?;
            Ok((crate::picture::fit(ConnectorInfo { private, ..info }), wasm))
        };
        if id.starts_with(OWN) {
            let folder = self.own().join(own_name(id).ok_or_else(|| anyhow!("no connector called {id}"))?);
            return match there(&folder.join(OWN_MANIFEST)) {
                Ok(true) => read(&folder.join(OWN_MANIFEST), &folder.join(OWN_COMPONENT), true),
                Ok(false) => bail!("this box has no connector called {id}"),
                Err(e) => Err(e).with_context(|| format!("{id} could not be looked up")),
            };
        }
        // An update that was cut short is finished first, or nothing of it is read.
        self.index_settle(id).with_context(|| format!("{id}'s update could not be finished"))?;
        for dir in [&self.dir, &self.shipped] {
            if there(&dir.join(format!("{id}.json"))).with_context(|| format!("{id} could not be looked up"))? {
                return read(&dir.join(format!("{id}.json")), &dir.join(format!("{id}.wasm")), false);
            }
        }
        bail!("this box has no connector called {id}")
    }
}

/// An action was let through on one manifest: its approval, what it may
/// reach. It is carried out only by the component that came with that very
/// manifest. A plugin that was installed again meanwhile is another
/// revision, and the action stops there.
fn same_revision(asked: &ConnectorInfo, now: &ConnectorInfo) -> std::result::Result<(), String> {
    if serde_json::to_value(asked).ok() == serde_json::to_value(now).ok() {
        return Ok(());
    }
    Err(format!(
        "{} was changed on this box while this was asked for; nothing was done. Ask again",
        asked.name
    ))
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
    /// It takes pictures for notices only: what it hands over is a
    /// picture, kept a week.
    passing: bool,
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
        if self.passing && read.kind != crate::files::PHOTO {
            return Err(format!("{name} is not a picture, and this plugin hands over only those"));
        }
        let file = self
            .store
            .file_add(&name, &read.kind, &body, &read.text, &read.about)
            .and_then(|file| {
                if self.passing {
                    self.store.file_keep_a_week(&file.id)?;
                } else {
                    self.store.file_keep(&file.id)?;
                }
                Ok(file)
            })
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
                uses: if used { Vec::new() } else { info.uses.clone() },
                passing: !info.writes.iter().any(|kind| kind == "file"),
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
            shared: store.source_shared(&row.id).unwrap_or_default(),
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
        let (hub, connector) = (self.clone(), source.connector.clone());
        let (runtime, loaded, now) = tokio::task::spawn_blocking(move || hub.connectors.loaded(&connector))
            .await
            .map_err(|e| e.to_string())?
            .map_err(|e| e.to_string())?;
        // What it may do is worked out only now, from the manifest the
        // code came with, and only if that is the one the caller went by.
        same_revision(info, &now)?;
        let (backend, grants) = self.backend(store, &now, source, used);
        let act = runtime.act(&loaded, grants, backend, Arc::new(Ledger::default()), action, input);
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
        let why = match action.approval.as_str() {
            "never" => None,
            "some" => {
                let said: Value = match self.source_act(store, info, source, &format!("{}.ask", action.name), &text).await {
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
            None => self.source_act(store, info, source, &action.name, &text).await.map(Did::Done),
            Some(why) => {
                let id = self.approval_ask(store, &source.id, &action.name, input, by).map_err(|e| e.to_string())?;
                Ok(Did::Waiting { id, why })
            }
        }
    }

    /// An agent asks for an action. Nothing happens until the person answers.
    pub fn approval_ask(&self, store: &Store, source_id: &str, action: &str, input: &Value, by: &str) -> Result<String> {
        let source = store.source(source_id)?.ok_or_else(|| anyhow!("no such source"))?;
        let info = self
            .connectors
            .info(&source.connector)
            .ok_or_else(|| anyhow!("this box no longer has that connector"))?;
        // Only what the plugin offers; never its own `.ask` helpers.
        if !info.actions.iter().any(|a| a.name == action) {
            bail!("{} has no action called {action}", info.name);
        }
        if store.approvals(200)?.iter().filter(|a| a.state == "waiting").count() >= 20 {
            bail!("twenty requests are already waiting for the person's answer; wait for some to be answered");
        }
        let id = new_id("ask");
        store.approval_add(&id, source_id, action, &input.to_string(), by)?;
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
            let info = self
                .connectors
                .info(&source.connector)
                .ok_or_else(|| anyhow!("this box no longer has that connector"))?;
            if !store.approval_move(id, "waiting", "approved", "")? {
                bail!("that request was already answered");
            }
            let (hub, store, id) = (self.clone(), store.clone(), id.to_string());
            tokio::spawn(async move {
                let outcome = hub.source_act(&store, &info, &source, &row.action, &row.input).await;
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
            runners.running.entry(key).or_insert_with(|| {
                let task = tokio::spawn(self.clone().keep_running(store, row));
                task.abort_handle()
            });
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
                let (hub, connector) = (self.clone(), row.connector.clone());
                let (runtime, loaded, info) = tokio::task::spawn_blocking(move || hub.connectors.loaded(&connector))
                    .await
                    .map_err(|e| e.to_string())?
                    .map_err(|e| e.to_string())?;
                // The manifest the code came with says what it may do.
                if !info.runs {
                    return Ok(());
                }
                let (backend, grants) = self.backend(&store, &info, &row, false);
                runtime
                    .run(&loaded, grants, backend, Arc::new(Ledger::default()))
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

fn sources_poll_interval() -> Duration {
    #[cfg(feature = "test-hooks")]
    if let Some(ms) = std::env::var("SPRITE_TEST_SOURCES_MS")
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .filter(|&ms| ms >= 10)
    {
        return Duration::from_millis(ms);
    }
    Duration::from_millis(10_000)
}

/// Keep connectors matched to what should run, for as long as the box is up.
pub fn spawn(hub: Arc<Hub>) {
    let poll = sources_poll_interval();
    tokio::spawn(async move {
        loop {
            hub.imports().await;
            hub.reconcile();
            tokio::select! {
                _ = hub.sources_kick.notified() => {}
                _ = tokio::time::sleep(poll) => {}
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_wasm_cache() -> Option<PathBuf> {
        Some(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/wasm-cache"))
    }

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
        let connectors = Connectors::new(dir.path().to_path_buf(), dir.path().join("none"), false).with_wasm_cache(test_wasm_cache());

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

    /// An action is let through on one manifest. A plugin removed and
    /// installed again while it compiles, here one that no longer asks for a host, does not get
    /// the new code run with what the old manifest allowed: the code comes
    /// back with the manifest beside it, and the action stops.
    #[test]
    fn a_reinstall_that_overtakes_a_compile_does_not_run_with_the_old_grants() {
        let own = |change: &dyn Fn(&mut Value)| {
            let mut manifest: Value = serde_json::from_slice(&built("weather.json")).unwrap();
            manifest["id"] = "own-weather".into();
            change(&mut manifest);
            serde_json::to_vec(&manifest).unwrap()
        };
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("own/weather");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(
            folder.join(OWN_MANIFEST),
            own(&|m| m["hosts"].as_array_mut().unwrap().push("old.example:443".into())),
        )
        .unwrap();
        std::fs::write(folder.join(OWN_COMPONENT), built("weather.wasm")).unwrap();
        let connectors = Connectors::new(dir.path().to_path_buf(), dir.path().join("none"), false).with_wasm_cache(test_wasm_cache());

        // What the caller went by: the manifest that reaches old.example.
        let asked = connectors.info("own-weather").unwrap();
        let reaches = |info: &ConnectorInfo| {
            grants_of(info, &HashMap::new(), Room::default(), false)
                .hosts
                .contains(&"old.example:443".to_string())
        };
        assert!(reaches(&asked));

        // Removed, then installed again, as the box does it: the folder
        // out of the way, the new one in place in one step, the compiled
        // copy forgotten.
        let mut compiles = 0;
        let (_, _, now) = connectors
            .loaded_then("own-weather", || {
                compiles += 1;
                if compiles == 1 {
                    let _one = connectors.publishing();
                    let new = dir.path().join("own/.weather.new");
                    std::fs::create_dir(&new).unwrap();
                    std::fs::write(new.join(OWN_MANIFEST), own(&|m| m["version"] = "9.9.9".into())).unwrap();
                    std::fs::write(new.join(OWN_COMPONENT), built("weather.wasm")).unwrap();
                    std::fs::rename(&folder, dir.path().join("own/.weather.gone")).unwrap();
                    std::fs::rename(&new, &folder).unwrap();
                    drop(_one);
                    connectors.forget("own-weather");
                }
            })
            .unwrap();
        assert_eq!(compiles, 2, "the overtaken compile was dropped");
        assert_eq!(now.version, "9.9.9", "the code comes with the manifest that was beside it");
        assert!(now.private);
        assert!(!reaches(&now), "what was taken back is not granted to the new code");
        let stopped = same_revision(&asked, &now).unwrap_err();
        assert!(stopped.contains("nothing was done"), "{stopped}");

        // Unchanged, an action goes on, and the kept pair is the new one.
        assert!(same_revision(&now, &connectors.info("own-weather").unwrap()).is_ok());
        let (_, _, kept) = connectors.loaded_then("own-weather", || compiles += 1).unwrap();
        assert_eq!((compiles, kept.version.as_str()), (2, "9.9.9"));
    }

    /// A manifest of the index's plugin `clock`, at one version, reaching one host.
    fn clock(version: &str, host: &str) -> Vec<u8> {
        serde_json::to_vec(&serde_json::json!({ "id": "clock", "name": "Clock", "version": version, "hosts": [host] })).unwrap()
    }

    /// The pair a cold load of `clock` would run: its version, hosts and component.
    fn cold(connectors: &Connectors) -> (String, Vec<String>, Vec<u8>) {
        let (info, wasm) = connectors.pair("clock").unwrap();
        (info.version, info.hosts, wasm)
    }

    fn whole(version: &str, host: &str, wasm: &[u8]) -> (String, Vec<String>, Vec<u8>) {
        (version.to_string(), vec![host.to_string()], wasm.to_vec())
    }

    /// The box stopped while an update of an index plugin was being put in
    /// place, the new component there and the old manifest still beside
    /// it: when it starts again the update is finished before anything
    /// loads, and the new component never runs with what the old manifest
    /// allowed.
    #[test]
    fn an_update_the_box_stopped_in_is_finished_when_it_starts() {
        let dir = tempfile::tempdir().unwrap();
        let at = dir.path();
        std::fs::write(at.join("clock.wasm"), b"new code").unwrap();
        std::fs::write(at.join("clock.json"), clock("1.0.0", "old.example:443")).unwrap();
        std::fs::create_dir(at.join(".clock.ready")).unwrap();
        std::fs::write(at.join(".clock.ready/clock.json"), clock("2.0.0", "new.example:443")).unwrap();

        let connectors = Connectors::new(at.to_path_buf(), at.join("none"), false);
        assert_eq!(cold(&connectors), whole("2.0.0", "new.example:443", b"new code"));
        assert_eq!(connectors.info("clock").unwrap().version, "2.0.0");
        assert!(!at.join(".clock.ready").exists(), "nothing of the update is left over");

        // Stopped one step earlier, with neither file moved yet: the same.
        let dir = tempfile::tempdir().unwrap();
        let at = dir.path();
        std::fs::write(at.join("clock.wasm"), b"old code").unwrap();
        std::fs::write(at.join("clock.json"), clock("1.0.0", "old.example:443")).unwrap();
        std::fs::create_dir(at.join(".clock.ready")).unwrap();
        std::fs::write(at.join(".clock.ready/clock.wasm"), b"new code").unwrap();
        std::fs::write(at.join(".clock.ready/clock.json"), clock("2.0.0", "new.example:443")).unwrap();
        let connectors = Connectors::new(at.to_path_buf(), at.join("none"), false);
        assert_eq!(cold(&connectors), whole("2.0.0", "new.example:443", b"new code"));
        assert!(!at.join(".clock.ready").exists());
    }

    /// The box stopped while an update was still being written, before it
    /// was whole: what was written is thrown away when it starts, and the
    /// old plugin is all there is.
    #[test]
    fn an_update_that_was_never_whole_is_thrown_away_when_the_box_starts() {
        let dir = tempfile::tempdir().unwrap();
        let at = dir.path();
        std::fs::write(at.join("clock.wasm"), b"old code").unwrap();
        std::fs::write(at.join("clock.json"), clock("1.0.0", "old.example:443")).unwrap();
        std::fs::create_dir(at.join(".clock.new")).unwrap();
        std::fs::write(at.join(".clock.new/clock.wasm"), b"new co").unwrap();

        let connectors = Connectors::new(at.to_path_buf(), at.join("none"), false);
        assert_eq!(cold(&connectors), whole("1.0.0", "old.example:443", b"old code"));
        assert!(!at.join(".clock.new").exists(), "nothing of the update is left over");
    }

    /// An update fails between its two files: the plugin on the box is
    /// the old one, both files, and the failure is reported.
    #[test]
    fn an_update_that_fails_between_its_two_files_leaves_the_old_plugin() {
        let dir = tempfile::tempdir().unwrap();
        let at = dir.path();
        std::fs::write(at.join("clock.wasm"), b"old code").unwrap();
        std::fs::write(at.join("clock.json"), clock("1.0.0", "old.example:443")).unwrap();
        let connectors = Connectors::new(at.to_path_buf(), at.join("none"), false);
        let new = clock("2.0.0", "new.example:443");

        let failed = connectors.index_publish_then("clock", &new, b"new code", &mut |at| match at {
            "written" => bail!("the disk is full"),
            _ => Ok(()),
        });
        assert_eq!(failed.unwrap_err().to_string(), "the disk is full");
        assert_eq!(cold(&connectors), whole("1.0.0", "old.example:443", b"old code"));
        assert_eq!(hidden(at), Vec::<String>::new(), "nothing of the update is left over");

        // The manifest cannot be put in place after the component was:
        // the old component is put back beside the old manifest, here
        // and after a restart, and the failure is reported.
        let failed = connectors.index_publish_then("clock", &new, b"new code", &mut |at| match at {
            "clock.wasm" => bail!("the manifest could not be moved"),
            _ => Ok(()),
        });
        assert_eq!(failed.unwrap_err().to_string(), "the manifest could not be moved");
        assert_eq!(cold(&connectors), whole("1.0.0", "old.example:443", b"old code"));
        assert_eq!(hidden(at), Vec::<String>::new(), "nothing of the update is left over");
        let again = Connectors::new(at.to_path_buf(), at.join("none"), false);
        assert_eq!(cold(&again), whole("1.0.0", "old.example:443", b"old code"));

        // The same after both were: it is not installed until it is whole.
        let failed = connectors.index_publish_then("clock", &new, b"new code", &mut |at| match at {
            "clock.json" => bail!("it could not be made to last"),
            _ => Ok(()),
        });
        assert!(failed.is_err());
        assert_eq!(cold(&connectors), whole("1.0.0", "old.example:443", b"old code"));
        assert_eq!(hidden(at), Vec::<String>::new());

        // And one that goes through replaces both.
        connectors.index_publish("clock", &clock("3.0.0", "newer.example:443"), b"newer code").unwrap();
        assert_eq!(cold(&connectors), whole("3.0.0", "newer.example:443", b"newer code"));
    }

    /// A first install that fails between its two files leaves no plugin,
    /// not a component without its manifest.
    #[test]
    fn a_first_install_that_fails_between_its_two_files_leaves_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let connectors = Connectors::new(dir.path().join("plugins"), dir.path().join("none"), false);
        let failed = connectors.index_publish_then("clock", &clock("1.0.0", "a.example:443"), b"code", &mut |at| match at {
            "written" => bail!("the disk is full"),
            _ => Ok(()),
        });
        assert!(failed.is_err());
        assert!(connectors.pair("clock").is_err() && connectors.info("clock").is_none());
        assert_eq!(std::fs::read_dir(dir.path().join("plugins")).unwrap().count(), 0);

        // Nor does one whose manifest cannot be put in place after its component.
        let failed = connectors.index_publish_then("clock", &clock("1.0.0", "a.example:443"), b"code", &mut |at| match at {
            "clock.wasm" => bail!("the manifest could not be moved"),
            _ => Ok(()),
        });
        assert!(failed.is_err());
        assert!(connectors.pair("clock").is_err() && connectors.info("clock").is_none());
        assert_eq!(std::fs::read_dir(dir.path().join("plugins")).unwrap().count(), 0);
        connectors.index_publish("clock", &clock("1.0.0", "a.example:443"), b"code").unwrap();
        assert_eq!(cold(&connectors), whole("1.0.0", "a.example:443", b"code"));
    }

    /// What an update keeps beside the plugin while it is put in place,
    /// as it is on the disk when the box stops at one point of it. The
    /// old pair is installed; `folder` is the name the update's folder
    /// has, with the new pair in it and the old one under `old`.
    fn stopped(at: &Path, folder: &str) -> PathBuf {
        std::fs::write(at.join("clock.wasm"), b"old code").unwrap();
        std::fs::write(at.join("clock.json"), clock("1.0.0", "old.example:443")).unwrap();
        let folder = at.join(folder);
        std::fs::create_dir_all(folder.join("old")).unwrap();
        std::fs::write(folder.join("clock.wasm"), b"new code").unwrap();
        std::fs::write(folder.join("clock.json"), clock("2.0.0", "new.example:443")).unwrap();
        std::fs::hard_link(at.join("clock.wasm"), folder.join("old/clock.wasm")).unwrap();
        std::fs::hard_link(at.join("clock.json"), folder.join("old/clock.json")).unwrap();
        folder
    }

    /// The names in the plugins' folder that are not plugins.
    fn hidden(at: &Path) -> Vec<String> {
        let names = std::fs::read_dir(at).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap());
        names.filter(|n| n.starts_with('.')).collect()
    }

    /// The box stopped while the folder of an update that was finished
    /// with was being deleted, one of its files gone and one left: what
    /// is left is litter, whichever file it is, and is not put beside
    /// the other file of the plugin that is installed.
    #[test]
    fn a_half_deleted_update_is_not_taken_for_one_to_finish() {
        for left in ["clock.json", "clock.wasm"] {
            let dir = tempfile::tempdir().unwrap();
            let at = dir.path();
            let done = stopped(at, ".clock.done");
            for name in ["clock.json", "clock.wasm"].into_iter().filter(|name| *name != left) {
                std::fs::remove_file(done.join(name)).unwrap();
            }
            let connectors = Connectors::new(at.to_path_buf(), at.join("none"), false);
            assert_eq!(cold(&connectors), whole("1.0.0", "old.example:443", b"old code"), "{left} was left");
            assert_eq!(hidden(at), Vec::<String>::new());
        }

        // An update never deletes inside the folder it is finished from:
        // when it is through, that folder is gone in one step.
        let dir = tempfile::tempdir().unwrap();
        let at = dir.path();
        stopped(at, ".clock.ready");
        let connectors = Connectors::new(at.to_path_buf(), at.join("none"), false);
        assert_eq!(cold(&connectors), whole("2.0.0", "new.example:443", b"new code"));
        assert_eq!(hidden(at), Vec::<String>::new());
    }

    /// The folder an update is finished with cannot be deleted once both
    /// files are in place: the update is installed, and is said to be,
    /// since nothing would take it back; here and after a restart the
    /// plugin is the whole new one, and the litter goes when it can.
    #[test]
    fn an_update_whose_leftovers_cannot_be_deleted_is_installed() {
        let dir = tempfile::tempdir().unwrap();
        let at = dir.path();
        std::fs::write(at.join("clock.wasm"), b"old code").unwrap();
        std::fs::write(at.join("clock.json"), clock("1.0.0", "old.example:443")).unwrap();
        let connectors = Connectors::new(at.to_path_buf(), at.join("none"), false);

        // Once both files have moved, the folder the update is finished
        // with is made impossible to delete, whoever runs this.
        let stuck = at.join(".clock.done");
        let published = connectors.index_publish_then("clock", &clock("2.0.0", "new.example:443"), b"new code", &mut |step| {
            if step == "clock.json" {
                STUCK.with(|held| *held.borrow_mut() = Some(stuck.clone()));
            }
            Ok(())
        });
        published.expect("an update that is in place is installed");
        assert_eq!(hidden(at), [".clock.done"], "the litter is still there");
        assert_eq!(cold(&connectors), whole("2.0.0", "new.example:443", b"new code"));
        let again = Connectors::new(at.to_path_buf(), at.join("none"), false);
        assert_eq!(cold(&again), whole("2.0.0", "new.example:443", b"new code"));

        // While it is in the way the next update changes nothing, and says so.
        let next = clock("3.0.0", "newer.example:443");
        assert!(connectors.index_publish("clock", &next, b"newer code").is_err());
        assert_eq!(cold(&connectors), whole("2.0.0", "new.example:443", b"new code"));
        assert_eq!(hidden(at), [".clock.done"]);

        // When it can be deleted it is, and updates go through again.
        STUCK.with(|held| *held.borrow_mut() = None);
        connectors.index_publish("clock", &next, b"newer code").unwrap();
        assert_eq!(cold(&connectors), whole("3.0.0", "newer.example:443", b"newer code"));
        assert_eq!(hidden(at), Vec::<String>::new());
    }

    /// The box stopped while an update that failed was being taken back,
    /// the new component in place and the old one not yet put back: when
    /// it starts the old pair is whole again before anything loads.
    #[test]
    fn an_update_being_taken_back_is_taken_back_when_the_box_starts() {
        let dir = tempfile::tempdir().unwrap();
        let at = dir.path();
        let back = stopped(at, ".clock.back");
        std::fs::rename(back.join("clock.wasm"), at.join("clock.wasm")).unwrap();
        let connectors = Connectors::new(at.to_path_buf(), at.join("none"), false);
        assert_eq!(cold(&connectors), whole("1.0.0", "old.example:443", b"old code"));
        assert_eq!(hidden(at), Vec::<String>::new());

        // Stopped later, the old component back and the manifest not yet.
        let dir = tempfile::tempdir().unwrap();
        let at = dir.path();
        let back = stopped(at, ".clock.back");
        std::fs::rename(back.join("clock.json"), at.join("clock.json")).unwrap();
        std::fs::remove_file(back.join("old/clock.wasm")).unwrap();
        let connectors = Connectors::new(at.to_path_buf(), at.join("none"), false);
        assert_eq!(cold(&connectors), whole("1.0.0", "old.example:443", b"old code"));
        assert_eq!(hidden(at), Vec::<String>::new());

        // A first install being taken back: there was nothing, and nothing is left.
        let dir = tempfile::tempdir().unwrap();
        let at = dir.path();
        std::fs::create_dir_all(at.join(".clock.back/old")).unwrap();
        std::fs::write(at.join(".clock.back/old/clock.wasm.none"), b"").unwrap();
        std::fs::write(at.join(".clock.back/old/clock.json.none"), b"").unwrap();
        std::fs::write(at.join(".clock.back/clock.json"), clock("2.0.0", "new.example:443")).unwrap();
        std::fs::write(at.join("clock.wasm"), b"new code").unwrap();
        let connectors = Connectors::new(at.to_path_buf(), at.join("none"), false);
        assert!(connectors.pair("clock").is_err() && connectors.info("clock").is_none());
        assert_eq!(std::fs::read_dir(at).unwrap().count(), 0);
    }

    /// A plugin is removed while an update of it was cut short after its
    /// component moved: the update is settled first, so nothing of the
    /// plugin is left, old or new, now or after a restart.
    #[test]
    fn removing_a_plugin_whose_update_was_cut_short_leaves_nothing() {
        for folder in [".clock.ready", ".clock.back"] {
            let dir = tempfile::tempdir().unwrap();
            let at = dir.path();
            let connectors = Connectors::new(at.to_path_buf(), at.join("none"), false);
            let update = stopped(at, folder);
            std::fs::rename(update.join("clock.wasm"), at.join("clock.wasm")).unwrap();
            assert!(connectors.index_remove("clock").unwrap());
            assert_eq!(std::fs::read_dir(at).unwrap().count(), 0, "{folder}");
            assert!(!connectors.index_remove("clock").unwrap());
            let again = Connectors::new(at.to_path_buf(), at.join("none"), false);
            assert!(again.pair("clock").is_err() && again.info("clock").is_none());
        }
    }

    /// Reusing plugins from the local cache copies via staging + rename
    /// rather than hardlinking, so later writes or updates in one worktree
    /// never mutate files in the cache or in another tree.
    #[cfg(unix)]
    #[test]
    fn fetch_plugins_stages_independent_copies_without_hardlinking() {
        use std::os::unix::fs::MetadataExt;
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let seed = root.join("target/connectors");
        let dir = tempfile::tempdir().unwrap();
        let cache = dir.path().join("cache");
        let out = dir.path().join("out");
        let other = dir.path().join("other");
        std::fs::create_dir_all(&cache).unwrap();
        std::fs::create_dir_all(&out).unwrap();
        std::fs::create_dir_all(&other).unwrap();
        for entry in std::fs::read_dir(&seed).expect("fetch the plugins first: scripts/fetch-plugins.sh") {
            let path = entry.unwrap().path();
            if path.is_file() {
                std::fs::copy(&path, cache.join(path.file_name().unwrap())).unwrap();
            }
        }
        // Pre-seed a stale hardlink in `out` shared with `other` to verify
        // fetch-plugins.sh replaces it via rename rather than writing through.
        let other_wasm = other.join("weather.wasm");
        std::fs::write(&other_wasm, b"old version in another tree").unwrap();
        std::fs::hard_link(&other_wasm, out.join("weather.wasm")).unwrap();

        let status = std::process::Command::new("bash")
            .arg(root.join("scripts/fetch-plugins.sh"))
            .arg(&out)
            .env("SPRITE_PLUGIN_CACHE", &cache)
            .status()
            .unwrap();
        assert!(status.success(), "scripts/fetch-plugins.sh failed");

        // The other tree's file must remain untouched.
        assert_eq!(std::fs::read(&other_wasm).unwrap(), b"old version in another tree");

        // Every reused file in `out` must be an independent inode, not hardlinked to `cache`.
        let out_wasm = out.join("weather.wasm");
        let cache_wasm = cache.join("weather.wasm");
        let out_meta = std::fs::symlink_metadata(&out_wasm).unwrap();
        let cache_meta = std::fs::symlink_metadata(&cache_wasm).unwrap();
        assert_eq!(out_meta.nlink(), 1);
        assert_ne!(out_meta.ino(), cache_meta.ino());

        // Overwriting the output file must not affect the cache copy.
        let orig = std::fs::read(&cache_wasm).unwrap();
        std::fs::write(&out_wasm, b"mutated").unwrap();
        assert_eq!(std::fs::read(&cache_wasm).unwrap(), orig);
    }
}
