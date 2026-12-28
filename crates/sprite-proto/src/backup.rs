//! Copies of a box, kept away from it.
//!
//! The person holds a recovery code. The box locks each copy under a key
//! made from it, so the place that keeps the copies cannot read them, and
//! the code opens them again when the box and every device are gone.

use hkdf::Hkdf;
use serde::{Deserialize, Serialize};
use sha2::Sha256;

use crate::random_bytes;

/// Letters and digits that are hard to confuse. There are 32 of them.
const ALPHABET: &[u8; 32] = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";
/// 28 of them: 140 bits, too many to guess, so no slow hash is needed.
const LETTERS: usize = 28;

/// A new recovery code, in groups of four.
pub fn recovery_code() -> String {
    let raw: [u8; LETTERS] = random_bytes();
    let letters: Vec<char> = raw.iter().map(|b| ALPHABET[(b & 31) as usize] as char).collect();
    letters.chunks(4).map(|c| c.iter().collect::<String>()).collect::<Vec<_>>().join("-")
}

/// The key a recovery code makes, and a name for that key which says
/// nothing about it. None when this is not a whole code.
pub fn recovery_key(code: &str) -> Option<([u8; 32], String)> {
    let letters: Vec<u8> = code.bytes().filter(|b| b.is_ascii_alphanumeric()).map(|b| b.to_ascii_uppercase()).collect();
    if letters.len() != LETTERS || letters.iter().any(|b| !ALPHABET.contains(b)) {
        return None;
    }
    let make = Hkdf::<Sha256>::new(None, &letters);
    let (mut key, mut name) = ([0u8; 32], [0u8; 8]);
    make.expand(b"sprite backup key v1", &mut key).ok()?;
    make.expand(b"sprite backup name v1", &mut name).ok()?;
    Some((key, hex::encode(name)))
}

/// Where copies go: a key of a Backblaze B2 account, for one bucket.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct BackupSet {
    pub key_id: String,
    pub key: String,
}

/// Copies were switched on. The code is shown to the person now, and the
/// box does not keep it.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct BackupStarted {
    pub recovery_code: String,
    pub backup: BackupInfo,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct BackupInfo {
    pub on: bool,
    #[serde(default)]
    pub bucket: String,
    /// One is being made now.
    #[serde(default)]
    pub running: bool,
    /// When the last one was made, and its size in bytes; 0 for never.
    #[serde(default)]
    pub last_ok: u64,
    #[serde(default)]
    pub last_size: u64,
    /// When one was last fetched back and opened, whole.
    #[serde(default)]
    pub checked: u64,
    /// How many are kept.
    #[serde(default)]
    pub copies: u32,
    /// Why the last try failed; empty when it did not.
    #[serde(default)]
    pub error: String,
}

/// Fill a new box from a copy. Takes the box's claim code, as claiming does.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RestoreRequest {
    pub code: String,
    pub recovery_code: String,
    #[serde(flatten)]
    pub from: BackupSet,
    pub device_name: String,
    pub device_key: String,
    /// The app says when it has the answer, with `have`. Until then the box
    /// does not start again, so that an answer lost on its way can be asked
    /// for once more. An app from before this leaves it out.
    #[serde(default)]
    pub confirms: bool,
    #[serde(default)]
    pub have: bool,
}

/// The device is in, and the box starts again with what the copy held. It
/// then answers with the certificate it had, so that the person's other
/// devices still know it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RestoreResponse {
    #[serde(flatten)]
    pub claim: crate::ClaimResponse,
    pub cert_pem: String,
    /// When the copy was made.
    pub made_at: u64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_code_makes_one_key_however_it_is_typed() {
        let code = recovery_code();
        assert_eq!((code.len(), code.matches('-').count()), (34, 6));
        let (key, name) = recovery_key(&code).unwrap();
        assert_eq!(recovery_key(&code.to_lowercase().replace('-', " ")).unwrap(), (key, name.clone()));
        assert_ne!(recovery_key(&recovery_code()).unwrap().0, key);
        assert_ne!(hex::encode(&key[..8]), name);
        assert!(recovery_key(&code[..33]).is_none() && recovery_key("").is_none());
        assert!(recovery_key(&code.replacen(|c: char| c.is_ascii_alphanumeric(), "0", 1)).is_none());
    }
}
