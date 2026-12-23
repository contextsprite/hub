//! Installing plugins while the box runs. The box reads an index of
//! plugins, fetches the release a person picks, checks both files against
//! the hashes the index gives, tries the component, and only then keeps it
//! in its data folder. A person can also hand the box a plugin's two files
//! directly, as their own: it is tried the same way and kept under an id
//! that starts with `own-`, in a folder of its own. No plugin of the
//! index's has such an id, so the two never meet. Updating is installing
//! again; removing deletes the files. Nothing here needs a restart.

use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use sha2::Digest;
use sprite_proto::{ConnectorInfo, PluginEntry, PluginFiles, PluginList, PluginOffer};

use crate::hub::Hub;
use crate::sources::{OWN, OWN_COMPONENT, OWN_MANIFEST, own_name, own_was, revision_of, sweep, there, valid_id};

/// The index of first-party plugins.
pub const DEFAULT_INDEX: &str = "https://raw.githubusercontent.com/contextsprite/hub/main/plugins.json";

/// The largest plugin file the box will take.
const MAX_FILE: usize = 32 << 20;

/// The most the two hand-held files may take as one request: both base64,
/// with room for the JSON around them.
pub(crate) const FILES_MOST: usize = (MAX_FILE + (1 << 20)) / 3 * 4 + 65_536;

/// A file of a person's own plugin asks for something else than the one
/// on the box does, or would take the place of one that was removed.
/// Nothing was replaced; installing it again with `approve` says the
/// person saw what it asks for and agrees.
#[derive(Debug)]
pub struct NeedsApproval {
    /// What to send back as `PluginFiles::approve`: the revision, a hash
    /// over this manifest and this component. A yes to it is a yes to
    /// these two files and no others.
    pub approve: String,
    /// The newer file's manifest: what it asks for.
    pub asks: ConnectorInfo,
}

impl std::fmt::Display for NeedsApproval {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} {} asks for something else than the one on the box, or takes the place of one that was removed, and what was set up with that one would start again with it; nothing was replaced. Look at what it asks for and approve it to install it",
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
        // An id that starts with `own-` is a person's own: the index has none.
        let entries: Vec<PluginEntry> = entries.into_iter().filter(|e| valid_id(&e.id) && !e.id.starts_with(OWN)).collect();
        *self.plugin_index_seen.lock().unwrap() = Some((Instant::now(), entries.clone()));
        Ok(entries)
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
        if id.starts_with(OWN) {
            bail!("an id that starts with {OWN} is a plugin of your own; the index has none, install it from its files");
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
        self.plugin_try(id, &wasm).await?;
        let _alone = self.plugin_alone(id).await;
        {
            let _one = self.connectors.publishing();
            let dir = &self.connectors.dir;
            std::fs::create_dir_all(dir)?;
            for (name, bytes) in [(format!("{id}.wasm"), &wasm), (format!("{id}.json"), &manifest)] {
                let part = dir.join(format!(".{name}.part"));
                std::fs::write(&part, bytes)?;
                std::fs::rename(&part, dir.join(name))?;
            }
        }
        self.plugin_kept(id);
        println!("sprited: installed plugin {id} {}", info.version);
        Ok(ConnectorInfo { private: false, ..info })
    }

    /// Install a plugin from the person's own two files, handed over by the
    /// app as base64 in `PluginFiles`: the manifest and the component. Its
    /// id starts with `own-`, which no plugin of the index's or the box's
    /// does, and that is what says it is theirs, not checked by Sprite; any
    /// other id is refused. It is tried as the index's are and kept in a
    /// folder of its own. Installing again with a newer file updates it; a
    /// newer file that asks for something else, and any file under the id
    /// of one that was removed, is a `NeedsApproval` error until the
    /// person approves that very pair of files.
    pub async fn plugin_install_files(self: &Arc<Self>, id: &str, files: &PluginFiles) -> Result<ConnectorInfo> {
        let Some(name) = own_name(id) else {
            bail!(
                "a plugin of your own has an id that starts with {OWN}, then letters, digits, - or _, 40 at most in all; {id} is not one. Ids without {OWN} are the index's and the box's"
            );
        };
        let manifest = plugin_bytes("manifest", &files.manifest, 1 << 20)?;
        let wasm = plugin_bytes("component", &files.component, MAX_FILE)?;
        let info: ConnectorInfo = serde_json::from_slice(&manifest).with_context(|| format!("{id}'s manifest is not readable"))?;
        if info.id != id {
            bail!("that file is the plugin {}, not {id}", info.id);
        }
        self.plugin_try(id, &wasm).await?;
        // Not held while the person is asked: an install that needs their
        // approval ends here with the question, and comes again.
        let _alone = self.plugin_alone(id).await;
        {
            // Compiling took a while: what is there is looked at only now,
            // with everyone else held off until the files are in place.
            let _one = self.connectors.publishing();
            (|| {
                self.connectors.own_settle(name)?;
                self.plugin_approved(name, &info, &revision_of(&manifest, &wasm), files.approve.trim())?;
                publish_own(&self.connectors.own(), name, &manifest, &wasm)?;
                // The one in place says what was agreed to from here on.
                let _ = sweep(&own_was(&self.connectors.own(), name));
                Ok(())
            })()
            .map_err(|e: anyhow::Error| match e.downcast_ref::<NeedsApproval>() {
                Some(_) => e,
                None => e.context(format!("{id} could not be kept; what was there is as it was")),
            })?;
        }
        self.plugin_kept(id);
        println!("sprited: installed plugin {id} {} (yours, not checked by Sprite)", info.version);
        Ok(ConnectorInfo { private: true, ..info })
    }

    /// Compiling is the check that it is a plugin this box can run.
    async fn plugin_try(self: &Arc<Self>, id: &str, wasm: &[u8]) -> Result<()> {
        let (hub, component) = (self.clone(), wasm.to_vec());
        tokio::task::spawn_blocking(move || hub.connectors.runtime()?.load(&component).map(|_| ()))
            .await?
            .with_context(|| format!("{id} is not a plugin this box can run"))
    }

    /// Take a plugin's gate to change it: nothing of it runs from here
    /// until the guard is dropped, and what runs after sees only what was
    /// put there. An action that is under way is waited for, two minutes
    /// at most. A source's run can last hours and is not waited for: it is
    /// stopped, again if one got started in between, and starts afresh
    /// once the change is made. One plugin's gate only, never two.
    async fn plugin_alone(&self, id: &str) -> tokio::sync::OwnedRwLockWriteGuard<()> {
        let gate = self.connectors.gate(id);
        loop {
            self.plugin_stop(id);
            if let Ok(alone) = tokio::time::timeout(Duration::from_secs(1), gate.clone().write_owned()).await {
                return alone;
            }
        }
    }

    /// Stop what runs of a plugin for the people whose data is open.
    fn plugin_stop(&self, id: &str) {
        for (person, store) in self.open_people() {
            for source in store.sources().unwrap_or_default().iter().filter(|s| s.connector == id) {
                self.source_restart(&person, &source.id);
            }
        }
    }

    /// A file of a person's own plugin is put in place without a question
    /// in two cases only: under an id this box never had a plugin under,
    /// where nothing is set up with it yet, and over the one on the box
    /// when it asks for the same, which is an update. Otherwise the person
    /// approves that very revision first, manifest and component. Over one
    /// that was removed this has no exception, whatever the new one asks
    /// for: sources set up with the removed one may still be there, in the
    /// data of someone who is locked too, and would start again with
    /// whatever takes its id.
    fn plugin_approved(&self, name: &str, info: &ConnectorInfo, revision: &str, approved: &str) -> Result<()> {
        if approved.eq_ignore_ascii_case(revision) {
            return Ok(());
        }
        let own = self.connectors.own();
        let folder = own.join(name);
        let update = if there(&folder)? {
            // One that cannot be read is not known to ask for the same.
            std::fs::read(folder.join(OWN_MANIFEST))
                .ok()
                .and_then(|bytes| serde_json::from_slice::<ConnectorInfo>(&bytes).ok())
                .is_some_and(|now| asks(&now) == asks(info))
        } else if there(&own_was(&own, name))? {
            false
        } else {
            return Ok(());
        };
        if update {
            return Ok(());
        }
        Err(NeedsApproval {
            approve: revision.to_string(),
            asks: info.clone(),
        }
        .into())
    }

    /// Remove a plugin that was installed. People's sources of it stay, and
    /// rest until it is installed again; of a person's own, a note that
    /// it was there is kept, so nothing is installed in its place without
    /// their approval. False when there was nothing of it
    /// to remove. When it cannot be looked up or a file cannot be deleted
    /// that is an error, and removing it again finishes what is left.
    pub async fn plugin_remove(self: &Arc<Self>, id: &str) -> Result<bool> {
        if !valid_id(id) {
            return Ok(false);
        }
        let _alone = self.plugin_alone(id).await;
        let _one = self.connectors.publishing();
        let done = if id.starts_with(OWN) {
            self.plugin_delete_own(id)
        } else {
            self.plugin_delete(id)
        };
        // Whatever went: it must not keep running from the compiled copy.
        self.plugin_kept(id);
        let removed = done.with_context(|| format!("{id} could not be removed completely; remove it again to finish"))?;
        if removed {
            println!("sprited: removed plugin {id}");
        }
        Ok(removed)
    }

    /// The person's own: what it asked for is written down first, then it
    /// is out of the way in one step, so it is whole or gone, and then
    /// deleted. If the note cannot be written it is not removed.
    fn plugin_delete_own(&self, id: &str) -> Result<bool> {
        let Some(name) = own_name(id) else { return Ok(false) };
        let own = self.connectors.own();
        let (place, gone) = (own.join(name), own.join(format!(".{name}.gone")));
        // What an earlier try could not delete is finished now, and counts.
        let left = there(&gone)?;
        self.connectors.own_settle(name)?;
        if there(&place)? {
            // One with no manifest is not known to have asked for anything
            // a newer one does: the empty note says so.
            let asked = match std::fs::read(place.join(OWN_MANIFEST)) {
                Ok(asked) => asked,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
                Err(e) => return Err(e).context("reading what it asks for"),
            };
            let mut note = std::fs::File::create(own_was(&own, name)).context("noting what it asked for")?;
            std::io::Write::write_all(&mut note, &asked).context("noting what it asked for")?;
            note.sync_all().context("noting what it asked for")?;
        }
        match std::fs::rename(&place, &gone) {
            Ok(()) => sweep(&gone).map(|_| true),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(left),
            Err(e) => Err(e).context("moving it out of the way"),
        }
    }

    /// The index's: the manifest first, so what is left of it is not
    /// listed or run, and removing again deletes the rest.
    fn plugin_delete(&self, id: &str) -> Result<bool> {
        let mut removed = false;
        for name in [format!("{id}.json"), format!("{id}.wasm")] {
            match std::fs::remove_file(self.connectors.dir.join(&name)) {
                Ok(()) => removed = true,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e).with_context(|| format!("deleting {name}")),
            }
        }
        Ok(removed)
    }

    /// Its files changed or went: drop the compiled copy and stop what
    /// runs of it, so it starts again from what is there now.
    fn plugin_kept(&self, id: &str) {
        self.connectors.forget(id);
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

/// Put a person's own plugin in its folder, `own/<name>/`: both files are
/// written to a folder beside it first and that folder takes the place in
/// one step, so the pair is there together or not at all. One that is
/// replaced is moved aside first; if the box stops between the two steps,
/// `Connectors::own_settle` puts it back. Call that first.
fn publish_own(own: &Path, name: &str, manifest: &[u8], wasm: &[u8]) -> Result<()> {
    let (place, new, old) = (own.join(name), own.join(format!(".{name}.new")), own.join(format!(".{name}.old")));
    std::fs::create_dir_all(own)?;
    let staged = (|| -> Result<()> {
        std::fs::create_dir(&new)?;
        for (file, bytes) in [(OWN_COMPONENT, wasm), (OWN_MANIFEST, manifest)] {
            let mut file = std::fs::File::create(new.join(file))?;
            std::io::Write::write_all(&mut file, bytes)?;
            file.sync_all()?;
        }
        let had = there(&place)?;
        if had {
            std::fs::rename(&place, &old)?;
        }
        if let Err(e) = std::fs::rename(&new, &place) {
            if had {
                std::fs::rename(&old, &place).context("and the one that was there could not be put back yet")?;
            }
            return Err(e.into());
        }
        Ok(())
    })();
    if staged.is_err() {
        let _ = sweep(&new);
        return staged;
    }
    // The new one is in place; the old one is only litter now, and
    // settling deletes it if this cannot.
    let _ = sweep(&old);
    Ok(())
}
