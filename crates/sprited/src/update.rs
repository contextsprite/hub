//! Updates: the box looks for them, the phone starts them.
//!
//! Every few hours the box asks its update address for the newest release.
//! When it sees one it has not told anyone about, the person who set the
//! box up gets a notice, and their phone a push. Nothing is installed
//! until they say so in the app.
//!
//! `sprited` only fetches a release into the data folder and asks
//! `sprite-init` to take it from there. `sprite-init` checks the signature
//! again, swaps the binaries while keeping the keys, and puts the old one
//! back if the new one does not come up.

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use sprite_proto::update::{MANIFEST_FILE, Manifest, SIGNATURE_FILE, UpdateResult, UpdateState, arch, binary_file, check_file, parse_keys, verify_manifest};

use crate::hub::Hub;
use crate::keeper::{RELEASE_COUNTER_ENV, RELEASE_VERSION_ENV};
use crate::now;

const MAX_BINARY: u64 = 256 * 1024 * 1024;

pub fn running_version() -> String {
    std::env::var(RELEASE_VERSION_ENV)
        .ok()
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| env!("CARGO_PKG_VERSION").to_string())
}

fn running_counter() -> u64 {
    std::env::var(RELEASE_COUNTER_ENV).ok().and_then(|v| v.parse().ok()).unwrap_or(0)
}

impl Hub {
    fn release_keys(&self) -> Vec<[u8; 32]> {
        parse_keys(&std::fs::read_to_string(&self.release_keys).unwrap_or_default())
    }

    fn can_update(&self) -> bool {
        self.keeper.is_some() && !self.update_url.is_empty() && !self.release_keys().is_empty()
    }

    pub fn update_state(&self) -> UpdateState {
        let last = std::fs::read(self.dir.join("updates").join("state.json"))
            .ok()
            .and_then(|bytes| serde_json::from_slice::<UpdateResult>(&bytes).ok());
        UpdateState {
            running: running_version(),
            available: self.available.lock().unwrap().as_ref().map(|m| m.version.clone()),
            can_update: self.can_update(),
            last,
        }
    }

    async fn fetch(&self, file: &str, max: u64) -> Result<Vec<u8>> {
        let url = format!("{}/{file}", self.update_url);
        let mut resp = self
            .http
            .get(&url)
            .timeout(Duration::from_secs(600))
            .send()
            .await
            .map_err(|e| anyhow!("could not reach the update address: {}", e.without_url()))?;
        if !resp.status().is_success() {
            bail!("the update address answered {} for {file}", resp.status());
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = resp.chunk().await.map_err(|e| anyhow!("the download stopped: {}", e.without_url()))? {
            if (bytes.len() + chunk.len()) as u64 > max {
                bail!("{file} is larger than a release may be");
            }
            bytes.extend_from_slice(&chunk);
        }
        Ok(bytes)
    }

    async fn fetch_manifest(&self) -> Result<(Vec<u8>, Vec<u8>, Manifest)> {
        if !self.can_update() {
            bail!("this Sprite does not update itself; whoever runs it updates the container image");
        }
        let manifest_bytes = self.fetch(MANIFEST_FILE, 64 * 1024).await?;
        let signatures = self.fetch(SIGNATURE_FILE, 16 * 1024).await?;
        let manifest = verify_manifest(&manifest_bytes, &String::from_utf8_lossy(&signatures), &self.release_keys())?;
        Ok((manifest_bytes, signatures, manifest))
    }

    /// Look for a newer release. Remembers and returns its version.
    pub async fn update_check(&self) -> Result<Option<String>> {
        let (_, _, manifest) = self.fetch_manifest().await?;
        let newer = (manifest.counter > running_counter() && manifest.expires > now()).then_some(manifest);
        let version = newer.as_ref().map(|m| m.version.clone());
        *self.available.lock().unwrap() = newer;
        Ok(version)
    }

    /// Fetch the newest release and hand it to `sprite-init`. When this
    /// returns `Ok`, this process is about to be stopped and replaced.
    pub async fn update_install(&self) -> Result<String> {
        let (manifest_bytes, signatures, manifest) = self.fetch_manifest().await?;
        if manifest.counter <= running_counter() {
            bail!("this Sprite already runs the newest release");
        }
        let size = manifest
            .files
            .get(arch())
            .map(|f| f.size)
            .ok_or_else(|| anyhow!("the release has no file for this kind of processor"))?;
        if size > MAX_BINARY {
            bail!("the release is larger than a release may be");
        }
        let binary = self.fetch(&binary_file(arch()), size).await?;
        check_file(&manifest, &binary)?;

        let incoming = self.dir.join("updates").join("incoming");
        let _ = std::fs::remove_dir_all(&incoming);
        std::fs::create_dir_all(&incoming).context("make room for the release")?;
        std::fs::write(incoming.join(MANIFEST_FILE), &manifest_bytes)?;
        std::fs::write(incoming.join(SIGNATURE_FILE), &signatures)?;
        std::fs::write(incoming.join("sprited"), &binary)?;

        let keeper = self.keeper.as_ref().ok_or_else(|| anyhow!("no sprite-init"))?;
        if let Err(e) = keeper.swap() {
            let _ = std::fs::remove_dir_all(&incoming);
            return Err(e);
        }
        *self.available.lock().unwrap() = None;
        Ok(manifest.version)
    }
}

/// How long after it starts the box first looks, and how often after that.
const FIRST_LOOK_SECS: u64 = 120;
const LOOK_EVERY_SECS: u64 = 6 * 3600;
/// How soon it tries again to tell someone while everyone is locked.
const TELL_AGAIN_SECS: u64 = 300;
/// In a person's store: the release they were last told about.
const TOLD: &str = "update_told";
/// And the plugin updates they were last told about.
const PLUGINS_TOLD: &str = "plugin_updates_told";

impl Hub {
    /// Tell everyone who may update the box about a release they have not
    /// heard of. False while none of them has their data open.
    async fn update_tell(&self, version: &str) -> bool {
        let mut reached = false;
        for (person_id, store) in self.open_people() {
            if self.role(&person_id) != "admin" {
                continue;
            }
            reached = true;
            if store.meta(TOLD).ok().flatten().as_deref() == Some(version) {
                continue;
            }
            let text = format!("Sprite {version} is ready. Start it under Box, Updates. Nobody gets locked out.");
            if let Ok(notice) = store.notice_add("An update is ready", &text, "update") {
                let _ = store.set_meta(TOLD, version);
                self.bump();
                crate::push::news(self, &person_id, notice).await;
            }
        }
        reached
    }

    /// The installed plugins the index has a newer version of, as
    /// "Bank accounts 0.2.0", by name. None when the index cannot be read.
    /// A plugin of the person's own is left alone: the index has no say
    /// on it.
    pub(crate) async fn plugin_updates(&self) -> Vec<String> {
        let mut found: Vec<String> = self
            .plugin_offers()
            .await
            .plugins
            .into_iter()
            .filter(|p| !p.private && !p.installed.is_empty() && !p.available.is_empty() && p.available != p.installed)
            .map(|p| format!("{} {}", p.name, p.available))
            .collect();
        found.sort();
        found
    }

    /// Tell everyone who may update the box about plugin updates they have
    /// not heard of: once for each set of them. False while none of them
    /// has their data open.
    async fn plugins_tell(&self, updates: &[String]) -> bool {
        let all = updates.join(", ");
        let mut reached = false;
        for (person_id, store) in self.open_people() {
            if self.role(&person_id) != "admin" {
                continue;
            }
            reached = true;
            if store.meta(PLUGINS_TOLD).ok().flatten().as_deref() == Some(all.as_str()) {
                continue;
            }
            let title = if updates.len() == 1 {
                "A plugin update is ready"
            } else {
                "Plugin updates are ready"
            };
            let text = format!("{all}. Start {} under Box, Updates.", if updates.len() == 1 { "it" } else { "them" });
            if let Ok(notice) = store.notice_add(title, &text, "update") {
                let _ = store.set_meta(PLUGINS_TOLD, &all);
                self.bump();
                crate::push::news(self, &person_id, notice).await;
            }
        }
        reached
    }
}

/// Keep looking for a newer release, and for newer versions of its
/// plugins, for as long as the box is up. A box that does not update
/// itself still looks for its plugins'.
pub fn spawn(hub: Arc<Hub>) {
    let test_ms = std::env::var("SPRITE_TEST_UPDATE_MS").ok().and_then(|s| s.parse::<u64>().ok());
    let (every, first, tell_again) = match test_ms {
        Some(ms) => {
            let d = Duration::from_millis(ms.max(50));
            (d, d, d)
        }
        None => {
            let secs = std::env::var("SPRITE_UPDATE_EVERY")
                .ok()
                .and_then(|s| s.parse().ok())
                .unwrap_or(LOOK_EVERY_SECS)
                .max(1);
            (
                Duration::from_secs(secs),
                Duration::from_secs(secs.min(FIRST_LOOK_SECS)),
                Duration::from_secs(secs.min(TELL_AGAIN_SECS)),
            )
        }
    };
    tokio::spawn(async move {
        let mut wait = first;
        loop {
            tokio::time::sleep(wait).await;
            wait = every;
            let plugins = hub.plugin_updates().await;
            if !plugins.is_empty() {
                // Said at the next look if nobody's data is open now.
                hub.plugins_tell(&plugins).await;
            }
            if !hub.can_update() {
                continue;
            }
            match hub.update_check().await {
                Ok(Some(version)) => {
                    while !hub.update_tell(&version).await {
                        tokio::time::sleep(tell_again).await;
                        if hub.available.lock().unwrap().as_ref().map(|m| &m.version) != Some(&version) {
                            break;
                        }
                    }
                }
                Ok(None) => {}
                Err(e) => eprintln!("sprited: could not look for an update ({e})"),
            }
        }
    });
}
