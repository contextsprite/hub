//! Installing plugins while the box runs. The box reads an index of
//! plugins, fetches the release a person picks, checks both files against
//! the hashes the index gives, tries the component, and only then keeps it
//! in its data folder. A person can also hand the box a plugin's two files
//! directly, as their own: it is tried the same way and kept in a folder
//! of its own, which marks it as theirs, not checked by Sprite. Updating is
//! installing again; removing deletes the files. Nothing here needs a
//! restart.

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use sha2::Digest;
use sprite_proto::{ConnectorInfo, PluginEntry, PluginFiles, PluginList, PluginOffer};

use crate::hub::Hub;
use crate::sources::valid_id;

/// The index of first-party plugins.
pub const DEFAULT_INDEX: &str = "https://raw.githubusercontent.com/contextsprite/hub/main/plugins.json";

/// The largest plugin file the box will take.
const MAX_FILE: usize = 32 << 20;

/// The most the two hand-held files may take as one request: both base64,
/// with room for the JSON around them.
pub(crate) const FILES_MOST: usize = (MAX_FILE + (1 << 20)) / 3 * 4 + 65_536;

/// The ids the index offered when it was last read, kept in the plugin
/// folder by the box so it still knows them when the index is out of reach.
const INDEX_SEEN: &str = ".index-seen";

/// One at a time: what is checked about the plugin folder just before
/// files are put there or taken away still holds while they are.
static PUBLISHING: Mutex<()> = Mutex::new(());

/// A newer file of a person's own plugin asks for something else than the
/// one on the box does. Nothing was replaced; installing it again with
/// `approve` says the person saw what it asks for and agrees.
#[derive(Debug)]
pub struct NeedsApproval {
    /// What to send back as `PluginFiles::approve`.
    pub approve: String,
    /// The newer file's manifest: what it asks for.
    pub asks: ConnectorInfo,
}

impl std::fmt::Display for NeedsApproval {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} {} asks for something else than the one on the box; nothing was replaced. Look at what it asks for and approve it to install it",
            self.asks.name, self.asks.version
        )
    }
}

impl std::error::Error for NeedsApproval {}

impl Hub {
    async fn plugin_fetch(&self, url: &str, limit: usize) -> Result<Vec<u8>> {
        if !(url.starts_with("https://") || (self.connectors.plain() && url.starts_with("http://"))) {
            bail!("plugins are fetched over https only");
        }
        let mut answer = self
            .http
            .get(url)
            .timeout(Duration::from_secs(120))
            .send()
            .await
            .map_err(|e| anyhow!("could not reach it: {}", e.without_url()))?;
        if !answer.status().is_success() {
            bail!("the server answered {}", answer.status().as_u16());
        }
        let mut body = Vec::new();
        while let Some(chunk) = answer.chunk().await.map_err(|e| anyhow!("the download broke off: {}", e.without_url()))? {
            if body.len() + chunk.len() > limit {
                bail!("it is larger than a plugin may be");
            }
            body.extend_from_slice(&chunk);
        }
        Ok(body)
    }

    /// The index of plugins, read at most once a minute.
    pub async fn plugin_index(&self) -> Result<Vec<PluginEntry>> {
        if self.plugin_index.is_empty() {
            bail!("this box has no index of plugins set");
        }
        if let Some((at, entries)) = self.plugin_index_seen.lock().unwrap().as_ref() {
            if at.elapsed() < Duration::from_secs(60) {
                return Ok(entries.clone());
            }
        }
        let body = self
            .plugin_fetch(&self.plugin_index, 1 << 20)
            .await
            .context("the index of plugins could not be read")?;
        let entries: Vec<PluginEntry> = serde_json::from_slice(&body).context("the index of plugins is not readable")?;
        let entries: Vec<PluginEntry> = entries.into_iter().filter(|e| valid_id(&e.id)).collect();
        *self.plugin_index_seen.lock().unwrap() = Some((Instant::now(), entries.clone()));
        // Kept for when the index is out of reach. If it cannot be kept, a
        // plugin of the person's own is refused then, which is the safe way.
        let ids: Vec<&str> = entries.iter().map(|e| e.id.as_str()).collect();
        let dir = &self.connectors.dir;
        let part = dir.join(format!("{INDEX_SEEN}.part"));
        let kept = std::fs::create_dir_all(dir)
            .and_then(|_| std::fs::write(&part, serde_json::to_vec(&ids).unwrap_or_default()))
            .and_then(|_| std::fs::rename(&part, dir.join(INDEX_SEEN)));
        if let Err(e) = kept {
            eprintln!("sprited: the reading of the index of plugins could not be kept: {e}");
        }
        Ok(entries)
    }

    /// The ids the index offers, which a plugin of the person's own may not
    /// use: as the index says now or, when it cannot be read, as the box
    /// kept them from its last reading. With neither there is no telling,
    /// and that is an error. A box with no index set offers none.
    async fn plugin_index_ids(&self) -> Result<Vec<String>> {
        let unread = match self.plugin_index().await {
            Ok(entries) => return Ok(entries.into_iter().map(|e| e.id).collect()),
            Err(e) => e,
        };
        let kept = std::fs::read(self.connectors.dir.join(INDEX_SEEN))
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Vec<String>>(&bytes).ok());
        match kept {
            Some(ids) => Ok(ids),
            None if self.plugin_index.is_empty() => Ok(Vec::new()),
            None => Err(unread.context("this box has no earlier reading of the index to go by either")),
        }
    }

    /// Every plugin this box has, and every one the index offers.
    pub async fn plugin_offers(&self) -> PluginList {
        let (entries, problem) = match self.plugin_index().await {
            Ok(entries) => (entries, String::new()),
            Err(e) => (Vec::new(), format!("{e:#}")),
        };
        let mut plugins: Vec<PluginOffer> = self
            .connectors
            .list()
            .into_iter()
            .map(|c| PluginOffer {
                available: entries.iter().find(|e| e.id == c.id).map(|e| e.version().to_string()).unwrap_or_default(),
                removable: self.connectors.installed(&c.id),
                uses: c.uses,
                id: c.id,
                name: c.name,
                about: c.about,
                installed: c.version,
                private: c.private,
            })
            .collect();
        for entry in &entries {
            if !plugins.iter().any(|p| p.id == entry.id) {
                plugins.push(PluginOffer {
                    id: entry.id.clone(),
                    name: if entry.name.is_empty() { entry.id.clone() } else { entry.name.clone() },
                    about: entry.about.clone(),
                    installed: String::new(),
                    available: entry.version().to_string(),
                    removable: false,
                    uses: entry.uses.clone(),
                    private: false,
                });
            }
        }
        // By name, as the person knows them.
        let names: Vec<(String, String)> = plugins.iter().map(|p| (p.id.clone(), p.name.clone())).collect();
        for plugin in &mut plugins {
            for used in &mut plugin.uses {
                if let Some((_, name)) = names.iter().find(|(id, _)| id == used) {
                    *used = name.clone();
                }
            }
        }
        plugins.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
        PluginList { plugins, problem }
    }

    /// Install the release the index offers, or update to it.
    pub async fn plugin_install(self: &Arc<Self>, id: &str) -> Result<ConnectorInfo> {
        if !valid_id(id) {
            bail!("no plugin called {id}");
        }
        if self.connectors.private(id) {
            bail!("{id} is on this box as a plugin of your own; remove yours first to install the index's");
        }
        let entry = self
            .plugin_index()
            .await?
            .into_iter()
            .find(|e| e.id == id)
            .ok_or_else(|| anyhow!("the index has no plugin called {id}"))?;
        let from = match entry.from.trim_end_matches('/') {
            "" if valid_repo(&entry.repo) && valid_id(entry.tag.replace('.', "-").as_str()) => {
                format!("https://github.com/{}/releases/download/{}", entry.repo, entry.tag)
            }
            "" => bail!("the index does not say where {id} is"),
            from => from.to_string(),
        };
        let manifest = self
            .plugin_fetch(&format!("{from}/{id}.json"), 1 << 20)
            .await
            .with_context(|| format!("fetching {id}'s manifest"))?;
        let wasm = self
            .plugin_fetch(&format!("{from}/{id}.wasm"), MAX_FILE)
            .await
            .with_context(|| format!("fetching {id}"))?;
        for (what, bytes, want) in [("manifest", &manifest, &entry.json_sha256), ("component", &wasm, &entry.wasm_sha256)] {
            if !hex::encode(sha2::Sha256::digest(bytes)).eq_ignore_ascii_case(want.trim()) {
                bail!("{id}'s {what} is not the file the index names; nothing was installed");
            }
        }
        let info: ConnectorInfo = serde_json::from_slice(&manifest).with_context(|| format!("{id}'s manifest is not readable"))?;
        if info.id != id {
            bail!("that file is the plugin {}, not {id}", info.id);
        }
        self.plugin_keep(id, info, &manifest, &wasm, None).await
    }

    /// Install a plugin from the person's own two files, handed over by the
    /// app as base64 in `PluginFiles`: the manifest and the component. It is
    /// tried as the index's are and kept in a folder of its own, which is
    /// the box's mark that it is theirs, not checked by Sprite; the plugin
    /// cannot take it off. An id the index offers, one that came with the
    /// box, or one already installed from the index is refused: theirs
    /// never replaces those. When the index cannot be read and the box has
    /// no earlier reading of it, it is refused too: there is no telling
    /// whose the id is. Installing again with a newer file updates it; a
    /// newer file that asks for something else is a `NeedsApproval` error
    /// until the person approves it.
    pub async fn plugin_install_files(self: &Arc<Self>, id: &str, files: &PluginFiles) -> Result<ConnectorInfo> {
        if !valid_id(id) {
            bail!("no plugin called {id}");
        }
        let manifest = plugin_bytes("manifest", &files.manifest, 1 << 20)?;
        let wasm = plugin_bytes("component", &files.component, MAX_FILE)?;
        let info: ConnectorInfo = serde_json::from_slice(&manifest).with_context(|| format!("{id}'s manifest is not readable"))?;
        if info.id != id {
            bail!("that file is the plugin {}, not {id}", info.id);
        }
        let offered = self
            .plugin_index_ids()
            .await
            .with_context(|| format!("the box cannot tell whether the index offers a plugin called {id}, so nothing was installed"))?;
        if offered.iter().any(|offered| offered == id) {
            bail!("the index offers a plugin called {id}; one of your own cannot use that id");
        }
        refuse_theirs(self, id)?;
        self.plugin_keep(id, info, &manifest, &wasm, Some(files.approve.trim())).await
    }

    /// Try a plugin's component and, if it compiles, keep its two files:
    /// as the index's checked ones or, with `own` (what the person
    /// approved, if anything), as the person's own.
    async fn plugin_keep(self: &Arc<Self>, id: &str, info: ConnectorInfo, manifest: &[u8], wasm: &[u8], own: Option<&str>) -> Result<ConnectorInfo> {
        // Compiling is the check that it is a plugin this box can run.
        let (hub, component) = (self.clone(), wasm.to_vec());
        tokio::task::spawn_blocking(move || hub.connectors.runtime()?.load(&component).map(|_| ()))
            .await?
            .with_context(|| format!("{id} is not a plugin this box can run"))?;

        {
            // Compiling took a while: look again at what is there, and hold
            // everyone else off until the files are in place.
            let _one = PUBLISHING.lock().unwrap_or_else(|e| e.into_inner());
            match own {
                Some(approved) => {
                    refuse_theirs(self, id)?;
                    self.plugin_approved(id, &info, manifest, approved)?;
                    publish_own(&self.connectors.own(), id, manifest, wasm).with_context(|| format!("{id} could not be kept; what was there is as it was"))?;
                }
                None => {
                    if self.connectors.private(id) {
                        bail!("{id} is on this box as a plugin of your own; remove yours first to install the index's");
                    }
                    let dir = &self.connectors.dir;
                    std::fs::create_dir_all(dir)?;
                    for (name, bytes) in [(format!("{id}.wasm"), wasm), (format!("{id}.json"), manifest)] {
                        let part = dir.join(format!(".{name}.part"));
                        std::fs::write(&part, bytes)?;
                        std::fs::rename(&part, dir.join(name))?;
                    }
                }
            }
        }
        self.connectors.forget(id);
        self.plugin_restart(id);
        let private = own.is_some();
        println!(
            "sprited: installed plugin {id} {}{}",
            info.version,
            if private { " (yours, not checked by Sprite)" } else { "" }
        );
        Ok(ConnectorInfo { private, ..info })
    }

    /// A newer file of a person's own plugin that asks for something else
    /// than the one on the box is not put in its place, and so does not
    /// run, until the person has approved that very manifest. The one on
    /// the box keeps running meanwhile.
    fn plugin_approved(&self, id: &str, info: &ConnectorInfo, manifest: &[u8], approved: &str) -> Result<()> {
        if !self.connectors.private(id) {
            return Ok(());
        }
        let now = std::fs::read(self.connectors.own_of(id).join(format!("{id}.json")))
            .ok()
            .and_then(|bytes| serde_json::from_slice::<ConnectorInfo>(&bytes).ok());
        let approve = hex::encode(sha2::Sha256::digest(manifest));
        if now.is_some_and(|now| asks(&now) == asks(info)) || approved.eq_ignore_ascii_case(&approve) {
            return Ok(());
        }
        Err(NeedsApproval { approve, asks: info.clone() }.into())
    }

    /// Remove a plugin that was installed. People's sources of it stay, and
    /// rest until it is installed again. False when there was nothing of it
    /// to remove. When a file cannot be deleted that is an error, and
    /// removing it again finishes what is left.
    pub fn plugin_remove(self: &Arc<Self>, id: &str) -> Result<bool> {
        if !valid_id(id) {
            return Ok(false);
        }
        let _one = PUBLISHING.lock().unwrap_or_else(|e| e.into_inner());
        let done = self.plugin_delete(id);
        // Whatever went: it must not keep running from the compiled copy.
        self.connectors.forget(id);
        self.plugin_restart(id);
        let removed = done.with_context(|| format!("{id} could not be removed completely; remove it again to finish"))?;
        if removed {
            println!("sprited: removed plugin {id}");
        }
        Ok(removed)
    }

    fn plugin_delete(&self, id: &str) -> Result<bool> {
        let mut removed = false;
        // The person's own: out of the way in one step, so it is whole or
        // gone, and then deleted. What an earlier try left is deleted too.
        let own = self.connectors.own();
        let (place, gone) = (own.join(id), own.join(format!(".{id}.gone")));
        if place.exists() {
            sweep(&gone)?;
            std::fs::rename(&place, &gone)?;
        }
        for (left, counts) in [(gone, true), (own.join(format!(".{id}.old")), false), (own.join(format!(".{id}.new")), false)] {
            if left.symlink_metadata().is_ok() {
                sweep(&left)?;
                removed |= counts;
            }
        }
        // The index's: the manifest last, so until all of it is gone it is
        // still listed and can be removed again.
        for name in [format!("{id}.wasm"), format!("{id}.json")] {
            match std::fs::remove_file(self.connectors.dir.join(&name)) {
                Ok(()) => removed = true,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e).with_context(|| format!("deleting {name}")),
            }
        }
        Ok(removed)
    }

    /// Stop what runs of a plugin, so it starts again from the new file.
    fn plugin_restart(&self, id: &str) {
        for (person, store) in self.open_people() {
            for source in store.sources().unwrap_or_default().iter().filter(|s| s.connector == id) {
                self.source_restart(&person, &source.id);
            }
        }
        self.sources_kick.notify_one();
        self.bump();
    }
}

fn valid_repo(repo: &str) -> bool {
    let ok = |part: &str| !part.is_empty() && part.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_' || b == b'.');
    matches!(repo.split_once('/'), Some((owner, name)) if ok(owner) && ok(name))
}

/// One of a hand-held plugin's two files, decoded from base64 and within
/// its limit.
fn plugin_bytes(what: &str, encoded: &str, limit: usize) -> Result<Vec<u8>> {
    if encoded.len() > limit / 3 * 4 + 4 {
        bail!("the {what} is larger than a plugin may be");
    }
    let bytes = sprite_proto::unb64(encoded).map_err(|_| anyhow!("the {what} is not readable base64"))?;
    if bytes.len() > limit {
        bail!("the {what} is larger than a plugin may be");
    }
    Ok(bytes)
}

/// A plugin of the person's own never takes the place of one that came
/// with the box or one installed from the index.
fn refuse_theirs(hub: &Hub, id: &str) -> Result<()> {
    if hub.connectors.shipped(id) {
        bail!("{id} came with the box; one of your own cannot replace it");
    }
    if hub.connectors.indexed(id) {
        bail!("{id} is installed from the index; one of your own cannot replace it");
    }
    Ok(())
}

/// What a plugin asks for: its manifest without what only describes it.
fn asks(info: &ConnectorInfo) -> serde_json::Value {
    let mut asks = serde_json::to_value(info).unwrap_or_default();
    if let Some(fields) = asks.as_object_mut() {
        for told in ["name", "version", "about", "private"] {
            fields.remove(told);
        }
    }
    asks
}

/// Put a person's own plugin in its folder, `own/<id>/`: both files are
/// written to a folder beside it first and that folder takes the place in
/// one step, so the pair and the mark that it is theirs are there together
/// or not at all. If anything fails, what was there before is there still.
fn publish_own(own: &Path, id: &str, manifest: &[u8], wasm: &[u8]) -> Result<()> {
    let (place, new, old) = (own.join(id), own.join(format!(".{id}.new")), own.join(format!(".{id}.old")));
    std::fs::create_dir_all(own)?;
    // What a try that was cut short left behind.
    sweep(&new)?;
    sweep(&old)?;
    let staged = (|| -> Result<()> {
        std::fs::create_dir(&new)?;
        for (name, bytes) in [(format!("{id}.wasm"), wasm), (format!("{id}.json"), manifest)] {
            let mut file = std::fs::File::create(new.join(name))?;
            std::io::Write::write_all(&mut file, bytes)?;
            file.sync_all()?;
        }
        let had = place.symlink_metadata().is_ok();
        if had {
            std::fs::rename(&place, &old)?;
        }
        if let Err(e) = std::fs::rename(&new, &place) {
            if had {
                std::fs::rename(&old, &place).context("and the one that was there could not be put back")?;
            }
            return Err(e.into());
        }
        Ok(())
    })();
    if staged.is_err() {
        let _ = sweep(&new);
        return staged;
    }
    // The new one is in place; the old one is only litter now, and the
    // next install or removal deletes it if this cannot.
    let _ = sweep(&old);
    Ok(())
}

/// Delete a folder or file, if it is there.
fn sweep(path: &Path) -> Result<()> {
    let gone = match path.symlink_metadata() {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => Err(e),
        Ok(meta) if meta.is_dir() => std::fs::remove_dir_all(path),
        Ok(_) => std::fs::remove_file(path),
    };
    gone.with_context(|| format!("deleting {}", path.file_name().unwrap_or_default().to_string_lossy()))
}
