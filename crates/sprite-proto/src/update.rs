//! What a release of `sprited` looks like to the box: a manifest that says
//! which file is which version, signed by a release key.

use ed25519_dalek::{Signature, Signer, SigningKey, Verifier, VerifyingKey};
use serde::{Deserialize, Serialize};

use crate::{ProtoError, b64, sha256_hex, unb64};

pub const MANIFEST_FILE: &str = "manifest.json";
pub const SIGNATURE_FILE: &str = "manifest.sig";

/// The name a release uses for this machine's kind of processor.
pub fn arch() -> &'static str {
    std::env::consts::ARCH
}

/// The name of the `sprited` file for one kind of processor.
pub fn binary_file(arch: &str) -> String {
    format!("sprited-{arch}")
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Manifest {
    /// Always `sprited`.
    pub product: String,
    pub version: String,
    /// Goes up by at least one with every release. A box never installs a
    /// release whose number is not higher than the one it runs.
    pub counter: u64,
    /// Seconds since 1970 after which a box no longer installs this release.
    pub expires: u64,
    /// By kind of processor, such as `x86_64` and `aarch64`.
    pub files: std::collections::BTreeMap<String, ReleaseFile>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReleaseFile {
    pub sha256: String,
    pub size: u64,
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum ReleaseError {
    #[error("this box trusts no release key, so it installs no updates")]
    NoKeys,
    #[error("the release is not signed by a key this box trusts")]
    Signature,
    #[error("the release manifest cannot be read")]
    Manifest,
    #[error("the release is not newer than what is installed")]
    NotNewer,
    #[error("the release has expired")]
    Expired,
    #[error("the release has no file for this kind of processor")]
    NoFile,
    #[error("the file does not match the release manifest")]
    File,
}

/// The release keys in a keys file: one base64 Ed25519 public key a line;
/// blank lines and lines starting with `#` are skipped.
pub fn parse_keys(text: &str) -> Vec<[u8; 32]> {
    text.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .filter_map(|l| unb64(l).ok()?.try_into().ok())
        .collect()
}

/// Check a manifest's signature and read it. `signatures` holds one base64
/// signature a line; one good signature by a trusted key is enough.
pub fn verify_manifest(manifest: &[u8], signatures: &str, keys: &[[u8; 32]]) -> Result<Manifest, ReleaseError> {
    if keys.is_empty() {
        return Err(ReleaseError::NoKeys);
    }
    let keys: Vec<VerifyingKey> = keys.iter().filter_map(|k| VerifyingKey::from_bytes(k).ok()).collect();
    let signed = signatures
        .lines()
        .filter_map(|l| unb64(l).ok()?.try_into().ok())
        .map(|s: [u8; 64]| Signature::from_bytes(&s))
        .any(|sig| keys.iter().any(|k| k.verify(&signing_input(manifest), &sig).is_ok()));
    if !signed {
        return Err(ReleaseError::Signature);
    }
    let manifest: Manifest = serde_json::from_slice(manifest).map_err(|_| ReleaseError::Manifest)?;
    if manifest.product != "sprited" {
        return Err(ReleaseError::Manifest);
    }
    Ok(manifest)
}

/// Everything a box checks before it runs a downloaded `sprited`.
pub fn verify_release(manifest: &[u8], signatures: &str, keys: &[[u8; 32]], binary: &[u8], running_counter: u64, now: u64) -> Result<Manifest, ReleaseError> {
    let manifest = verify_manifest(manifest, signatures, keys)?;
    if manifest.counter <= running_counter {
        return Err(ReleaseError::NotNewer);
    }
    if manifest.expires <= now {
        return Err(ReleaseError::Expired);
    }
    check_file(&manifest, binary)?;
    Ok(manifest)
}

pub fn check_file(manifest: &Manifest, binary: &[u8]) -> Result<(), ReleaseError> {
    let file = manifest.files.get(arch()).ok_or(ReleaseError::NoFile)?;
    if file.size != binary.len() as u64 || !file.sha256.eq_ignore_ascii_case(&sha256_hex(binary)) {
        return Err(ReleaseError::File);
    }
    Ok(())
}

fn signing_input(manifest: &[u8]) -> Vec<u8> {
    [b"sprite release v1\n".as_slice(), manifest].concat()
}

/// For the release pipeline and for tests: sign a manifest's exact bytes.
pub fn sign_manifest(secret: &[u8], manifest: &[u8]) -> Result<String, ProtoError> {
    let bytes: [u8; 32] = secret.try_into().map_err(|_| ProtoError::KeyLength)?;
    Ok(b64(&SigningKey::from_bytes(&bytes).sign(&signing_input(manifest)).to_bytes()))
}

/// The public half of a release key, as a line for a keys file.
pub fn release_public(secret: &[u8]) -> Result<String, ProtoError> {
    let bytes: [u8; 32] = secret.try_into().map_err(|_| ProtoError::KeyLength)?;
    Ok(b64(SigningKey::from_bytes(&bytes).verifying_key().as_bytes()))
}

/// What the app shows about updates. The box writes the last result to its
/// data folder, so it survives the swap it describes.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateState {
    /// The version of `sprited` that is running.
    pub running: String,
    /// A newer release the box has seen, if any.
    #[serde(default)]
    pub available: Option<String>,
    /// False when this box cannot update itself: it trusts no release key,
    /// has no update address, or was started without `sprite-init`.
    pub can_update: bool,
    #[serde(default)]
    pub last: Option<UpdateResult>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateResult {
    pub version: String,
    /// `installed`, `rolled_back` or `refused`.
    pub result: String,
    /// Why, in a sentence, when it did not install.
    #[serde(default)]
    pub reason: String,
    pub at: u64,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::random_bytes;

    fn release(counter: u64, binary: &[u8]) -> Vec<u8> {
        let manifest = Manifest {
            product: "sprited".into(),
            version: "9.9.9".into(),
            counter,
            expires: 2_000,
            files: [(
                arch().to_string(),
                ReleaseFile {
                    sha256: sha256_hex(binary),
                    size: binary.len() as u64,
                },
            )]
            .into(),
        };
        serde_json::to_vec(&manifest).unwrap()
    }

    #[test]
    fn a_release_is_checked_every_way() {
        let secret: [u8; 32] = random_bytes();
        let keys = parse_keys(&format!("# release keys\n\n{}\n", release_public(&secret).unwrap()));
        assert_eq!(keys.len(), 1);
        let manifest = release(5, b"binary");
        let sig = sign_manifest(&secret, &manifest).unwrap();

        assert_eq!(verify_release(&manifest, &sig, &keys, b"binary", 4, 1_000).unwrap().version, "9.9.9");
        assert_eq!(verify_release(&manifest, &sig, &keys, b"binary", 5, 1_000), Err(ReleaseError::NotNewer));
        assert_eq!(verify_release(&manifest, &sig, &keys, b"binary", 4, 2_000), Err(ReleaseError::Expired));
        assert_eq!(verify_release(&manifest, &sig, &keys, b"binarx", 4, 1_000), Err(ReleaseError::File));
        assert_eq!(verify_release(&manifest, &sig, &[], b"binary", 4, 1_000), Err(ReleaseError::NoKeys));

        let other: [u8; 32] = random_bytes();
        let forged = sign_manifest(&other, &manifest).unwrap();
        assert_eq!(verify_release(&manifest, &forged, &keys, b"binary", 4, 1_000), Err(ReleaseError::Signature));
        // A signature covers the exact bytes: one more space and it is void.
        let mut padded = manifest.clone();
        padded.push(b' ');
        assert_eq!(verify_release(&padded, &sig, &keys, b"binary", 4, 1_000), Err(ReleaseError::Signature));
        // Any one good line among several is enough.
        assert!(verify_release(&manifest, &format!("{forged}\n{sig}\n"), &keys, b"binary", 4, 1_000).is_ok());
    }
}
