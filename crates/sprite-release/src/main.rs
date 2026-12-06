//! `sprite-release`: the release pipeline's side of updates.
//!
//!   sprite-release keygen
//!       Print a new release key: the secret half for the pipeline's secret
//!       store, the public half for the image's `release.keys`.
//!
//!   sprite-release sign <dir> <version> <counter> [days]
//!       `<dir>` holds `sprited-x86_64`, `sprited-aarch64` or both. Writes
//!       `manifest.json` and `manifest.sig` next to them. The secret key
//!       comes from the environment variable SPRITE_RELEASE_KEY, never from
//!       the command line. A box installs the release for `days` days
//!       (default 90) and only if `counter` is higher than what it runs.
//!
//!   sprite-release verify <dir> <keys-file>
//!       Check a signed release the way a box does.

use std::collections::BTreeMap;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow, bail};
use sprite_proto::update::*;
use sprite_proto::{b64, random_bytes, sha256_hex, unb64};

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    match args.as_slice() {
        ["keygen"] => {
            let secret: [u8; 32] = random_bytes();
            println!("secret (keep it out of the repository): {}", b64(&secret));
            println!("public (a line for release.keys):       {}", release_public(&secret)?);
            Ok(())
        }
        ["sign", dir, version, counter] => sign(Path::new(dir), version, counter, "90"),
        ["sign", dir, version, counter, days] => sign(Path::new(dir), version, counter, days),
        ["verify", dir, keys] => {
            let dir = Path::new(dir);
            let keys = parse_keys(&std::fs::read_to_string(keys).context("read the keys file")?);
            let manifest = verify_manifest(
                &std::fs::read(dir.join(MANIFEST_FILE))?,
                &std::fs::read_to_string(dir.join(SIGNATURE_FILE))?,
                &keys,
            )?;
            for (arch, file) in &manifest.files {
                let bytes = std::fs::read(dir.join(binary_file(arch))).with_context(|| format!("read {}", binary_file(arch)))?;
                if file.size != bytes.len() as u64 || file.sha256 != sha256_hex(&bytes) {
                    bail!("{} does not match the manifest", binary_file(arch));
                }
            }
            println!("release {} (counter {}) is signed and its files match", manifest.version, manifest.counter);
            Ok(())
        }
        _ => bail!("usage: sprite-release keygen | sign <dir> <version> <counter> [days] | verify <dir> <keys-file>"),
    }
}

fn sign(dir: &Path, version: &str, counter: &str, days: &str) -> Result<()> {
    let secret = std::env::var("SPRITE_RELEASE_KEY").map_err(|_| anyhow!("set SPRITE_RELEASE_KEY to the secret release key"))?;
    let secret = unb64(&secret).map_err(|_| anyhow!("SPRITE_RELEASE_KEY is not base64"))?;
    let counter: u64 = counter.parse().context("the counter is a whole number")?;
    let days: u64 = days.parse().context("days is a whole number")?;
    let mut files = BTreeMap::new();
    for arch in ["x86_64", "aarch64"] {
        if let Ok(bytes) = std::fs::read(dir.join(binary_file(arch))) {
            files.insert(
                arch.to_string(),
                ReleaseFile {
                    sha256: sha256_hex(&bytes),
                    size: bytes.len() as u64,
                },
            );
        }
    }
    if files.is_empty() {
        bail!("{} holds neither sprited-x86_64 nor sprited-aarch64", dir.display());
    }
    let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
    let manifest = Manifest {
        product: "sprited".into(),
        version: version.to_string(),
        counter,
        expires: now + days * 86_400,
        files,
    };
    let bytes = serde_json::to_vec_pretty(&manifest)?;
    std::fs::write(dir.join(SIGNATURE_FILE), format!("{}\n", sign_manifest(&secret, &bytes)?))?;
    std::fs::write(dir.join(MANIFEST_FILE), &bytes)?;
    println!(
        "signed release {version} (counter {counter}) for {}",
        manifest.files.keys().cloned().collect::<Vec<_>>().join(", ")
    );
    Ok(())
}
