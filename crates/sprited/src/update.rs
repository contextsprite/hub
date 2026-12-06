//! Updates started from the phone.
//!
//! `sprited` only fetches a release into the data folder and asks
//! `sprite-init` to take it from there. `sprite-init` checks the signature
//! again, swaps the binaries while keeping the keys, and puts the old one
//! back if the new one does not come up.

use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use sprite_proto::update::{MANIFEST_FILE, Manifest, SIGNATURE_FILE, UpdateResult, UpdateState, arch, binary_file, check_file, parse_keys, verify_manifest};

use crate::hub::Hub;
use crate::keeper::{RELEASE_COUNTER_ENV, RELEASE_VERSION_ENV};
use crate::now;

const MAX_BINARY: u64 = 256 * 1024 * 1024;

pub fn running_version() -> String {
    std::env::var(RELEASE_VERSION_ENV).unwrap_or_else(|_| env!("CARGO_PKG_VERSION").to_string())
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
