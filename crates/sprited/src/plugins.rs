//! Installing plugins while the box runs. The box reads an index of
//! plugins, fetches the release a person picks, checks both files against
//! the hashes the index gives, tries the component, and only then keeps it
//! in its data folder. A person can also hand the box a plugin's two files
//! directly, as their own: it is tried the same way and kept marked as
//! theirs, not checked by Sprite. Updating is installing again; removing
//! deletes the files. Nothing here needs a restart.

use std::sync::Arc;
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
        self.plugin_keep(id, info, &manifest, &wasm, false).await
    }

    /// Install a plugin from the person's own two files, handed over by the
    /// app as base64 in `PluginFiles`: the manifest and the component. It is
    /// tried as the index's are and kept marked as theirs, not checked by
    /// Sprite; the mark is the box's own file next to the plugin's, so the
    /// plugin cannot take it off. An id the index offers, one that came with
    /// the box, or one already installed from the index is refused: theirs
    /// never replaces those. Installing again with a newer file updates it.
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
        if self.plugin_index().await.is_ok_and(|entries| entries.iter().any(|e| e.id == id)) {
            bail!("the index offers a plugin called {id}; one of your own cannot use that id");
        }
        if self.connectors.shipped(id) {
            bail!("{id} came with the box; one of your own cannot replace it");
        }
        if self.connectors.installed(id) && !self.connectors.private(id) {
            bail!("{id} is installed from the index; one of your own cannot replace it");
        }
        self.plugin_keep(id, info, &manifest, &wasm, true).await
    }

    /// Try a plugin's component and, if it compiles, keep its two files,
    /// marked as the person's own or as the index's checked ones.
    async fn plugin_keep(self: &Arc<Self>, id: &str, info: ConnectorInfo, manifest: &[u8], wasm: &[u8], private: bool) -> Result<ConnectorInfo> {
        // Compiling is the check that it is a plugin this box can run.
        let (hub, component) = (self.clone(), wasm.to_vec());
        tokio::task::spawn_blocking(move || hub.connectors.runtime()?.load(&component).map(|_| ()))
            .await?
            .with_context(|| format!("{id} is not a plugin this box can run"))?;

        let dir = &self.connectors.dir;
        std::fs::create_dir_all(dir)?;
        for (name, bytes) in [(format!("{id}.wasm"), wasm), (format!("{id}.json"), manifest)] {
            let part = dir.join(format!(".{name}.part"));
            std::fs::write(&part, bytes)?;
            std::fs::rename(&part, dir.join(name))?;
        }
        // The mark is the box's own file, not a word in the manifest. A
        // plugin installed from the index loses it: its files are checked.
        let mark = dir.join(format!("{id}.private"));
        if private {
            std::fs::write(&mark, b"yours, not checked by Sprite\n")?;
        } else {
            let _ = std::fs::remove_file(&mark);
        }
        self.connectors.forget(id);
        self.plugin_restart(id);
        println!(
            "sprited: installed plugin {id} {}{}",
            info.version,
            if private { " (yours, not checked by Sprite)" } else { "" }
        );
        Ok(ConnectorInfo { private, ..info })
    }

    /// Remove a plugin that was installed. People's sources of it stay, and
    /// rest until it is installed again.
    pub fn plugin_remove(self: &Arc<Self>, id: &str) -> Result<bool> {
        if !self.connectors.installed(id) {
            return Ok(false);
        }
        let dir = &self.connectors.dir;
        std::fs::remove_file(dir.join(format!("{id}.json")))?;
        let _ = std::fs::remove_file(dir.join(format!("{id}.wasm")));
        let _ = std::fs::remove_file(dir.join(format!("{id}.private")));
        self.connectors.forget(id);
        self.plugin_restart(id);
        println!("sprited: removed plugin {id}");
        Ok(true)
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
