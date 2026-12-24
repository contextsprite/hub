//! One more device for a person who already has one.
//!
//! Two ways in. A **join code** made by a device that is already enrolled,
//! typed or scanned on the new one: twelve characters, one use, ten
//! minutes. Or the **person key**, a signing key the person's devices share
//! through their synced keychain, whose only power is to ask for one more
//! device. Either way the new device makes its own device key, and the box
//! hands it the data key once.
//!
//! A typed code brings no certificate hash, so the code itself has to
//! prove the box. Both sides send a keyed hash made with it: the device
//! over the certificate it sees and its own key, the box over the same
//! with another label. Someone in the middle shows another certificate, so
//! the device's hash fails at the box, and they cannot make the box's.

use hmac::{Hmac, KeyInit, Mac};
use serde::{Deserialize, Serialize};
use sha2::Sha256;

use crate::{ProtoError, b64, unb64};

/// How long a join code lasts, in seconds.
pub const JOIN_CODE_SECS: u64 = 600;
/// Letters and digits that are hard to confuse; 32 of them, so twelve
/// characters are 60 bits.
pub const JOIN_ALPHABET: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";

/// A join code as typed: any case, with or without the dashes. `None` when
/// it is not twelve characters of the alphabet.
pub fn join_code_plain(code: &str) -> Option<String> {
    let plain: String = code
        .chars()
        .filter(|c| !c.is_whitespace() && *c != '-')
        .map(|c| c.to_ascii_uppercase())
        .collect();
    (plain.len() == 12 && plain.bytes().all(|b| JOIN_ALPHABET.contains(&b))).then_some(plain)
}

/// The keyed hash one side sends: `who` is `device` or `box`, the
/// fingerprint is the SHA-256 of the box's certificate in hex, as that
/// side sees it. Base64.
pub fn join_proof(code: &str, who: &str, fingerprint_hex: &str, device_key_b64: &str) -> String {
    let plain = join_code_plain(code).unwrap_or_default();
    let mut mac = Hmac::<Sha256>::new_from_slice(plain.as_bytes()).expect("any length is a key");
    for part in ["sprite-join-v1", who, &fingerprint_hex.to_ascii_lowercase(), device_key_b64.trim()] {
        mac.update(&(part.len() as u32).to_be_bytes());
        mac.update(part.as_bytes());
    }
    b64(&mac.finalize().into_bytes())
}

/// Whether a proof is the one expected, without timing saying where it differs.
pub fn join_proof_is(code: &str, who: &str, fingerprint_hex: &str, device_key_b64: &str, given_b64: &str) -> bool {
    let Ok(given) = unb64(given_b64) else { return false };
    let plain = join_code_plain(code).unwrap_or_default();
    let mut mac = Hmac::<Sha256>::new_from_slice(plain.as_bytes()).expect("any length is a key");
    for part in ["sprite-join-v1", who, &fingerprint_hex.to_ascii_lowercase(), device_key_b64.trim()] {
        mac.update(&(part.len() as u32).to_be_bytes());
        mac.update(part.as_bytes());
    }
    !plain.is_empty() && mac.verify_slice(&given).is_ok()
}

/// What the person key signs to ask for one more device.
pub fn enrol_message(box_id: &str, person_id: &str, device_key_b64: &str, device_name: &str, time: u64) -> Vec<u8> {
    let mut out = Vec::new();
    for part in ["sprite-enrol-v1", box_id, person_id, device_key_b64.trim(), device_name, &time.to_string()] {
        out.extend_from_slice(&(part.len() as u32).to_be_bytes());
        out.extend_from_slice(part.as_bytes());
    }
    out
}

/// `POST /v1/devices/join`'s answer: a code for one more device.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JoinCode {
    /// As shown: `XXXX-XXXX-XXXX`.
    pub code: String,
    /// When it stops working, in seconds since 1970.
    pub expires_at: u64,
    /// The same as a link for a QR code: `sprite://join?addr=..&fp=..&code=..`.
    pub link: String,
}

/// What a join link or QR code carries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JoinLink {
    /// `host:port`, empty when the box doesn't know its own address.
    pub addr: String,
    /// SHA-256 of the box's certificate, in hex.
    pub fingerprint: String,
    pub code: String,
}

impl JoinLink {
    pub fn to_url(&self) -> String {
        format!("sprite://join?addr={}&fp={}&code={}", self.addr, self.fingerprint, self.code)
    }

    pub fn parse(url: &str) -> Result<Self, ProtoError> {
        let query = url.trim().strip_prefix("sprite://join?").ok_or(ProtoError::Link)?;
        let mut link = JoinLink {
            addr: String::new(),
            fingerprint: String::new(),
            code: String::new(),
        };
        for pair in query.split('&') {
            match pair.split_once('=') {
                Some(("addr", v)) => link.addr = v.to_string(),
                Some(("fp", v)) => link.fingerprint = v.to_ascii_lowercase(),
                Some(("code", v)) => link.code = v.to_string(),
                _ => {}
            }
        }
        if link.fingerprint.len() != 64 || join_code_plain(&link.code).is_none() {
            return Err(ProtoError::Link);
        }
        Ok(link)
    }
}

/// `POST /v1/enrol`: let this new device in. Not signed by a device: the
/// proof of the join code, or the person key's signature, is what counts.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct EnrolRequest {
    /// The new device's Ed25519 public key, base64.
    pub device_key: String,
    pub device_name: String,
    /// With a join code: `join_proof(code, "device", ..)`.
    #[serde(default)]
    pub proof: String,
    /// With the person key: whom to enrol as, when, and the person key's
    /// signature over `enrol_message`.
    #[serde(default)]
    pub person_id: String,
    #[serde(default)]
    pub time: u64,
    #[serde(default)]
    pub signature: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EnrolResponse {
    pub box_id: String,
    pub person_id: String,
    pub device_id: String,
    /// With a join code: `join_proof(code, "box", ..)`, for the device to
    /// check before it trusts the certificate. Empty otherwise.
    #[serde(default)]
    pub proof: String,
    /// The keys, when the person's data is open. When it is not, the device
    /// asks once with `GET /v1/keys` after it has been opened.
    #[serde(default)]
    pub keys: Option<DeviceKeys>,
    /// The person asked to be asked first: the device is not in until one
    /// of their other devices allows it. Its signed requests are answered
    /// 403 with `{"state": "waiting"}` until then.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub waiting: bool,
}

/// The person's data key and the household key, base64. The box hands
/// them to a device one time only.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceKeys {
    pub data_key: String,
    pub household_key: String,
}

/// `PUT /v1/person/key`: the public half of the person key, base64.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PersonKey {
    pub public_key: String,
}

/// `GET` and `PUT /v1/person/ask`: whether a device that joins through the
/// person key waits for another device to allow it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AskFirst {
    pub ask_first: bool,
}

/// What a signed request from a waiting device is answered with, as 403.
pub const STATE_WAITING: &str = "waiting";
/// The `run` of the notice that asks about a waiting device is this and
/// the device's id; its choices are `allow` and `refuse`.
pub const DEVICE_ASK_RUN: &str = "device:";
/// How long a waiting device is kept without an answer.
pub const DEVICE_ASK_SECS: u64 = 600;

/// `PUT /v1/devices/{id}`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeviceRename {
    pub name: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_code_is_read_as_typed_and_proves_both_sides() {
        assert_eq!(join_code_plain("abcd-efgh jkmn").as_deref(), Some("ABCDEFGHJKMN"));
        assert_eq!(join_code_plain("ABCD-EFGH"), None);
        assert_eq!(join_code_plain("ABCD-EFGH-JK1O"), None, "1 and O are not in the alphabet");
        let device = join_proof("ABCD-EFGH-JKMN", "device", "AA11", "key");
        assert!(join_proof_is("abcdefghjkmn", "device", "aa11", "key", &device));
        assert!(
            !join_proof_is("ABCD-EFGH-JKMN", "box", "aa11", "key", &device),
            "a device's proof is not the box's"
        );
        assert!(!join_proof_is("ABCD-EFGH-JKMN", "device", "bb22", "key", &device), "another certificate");
        assert!(!join_proof_is("ABCD-EFGH-JKMP", "device", "aa11", "key", &device), "another code");
        assert!(
            !join_proof_is("", "device", "aa11", "key", &join_proof("", "device", "aa11", "key")),
            "no code proves nothing"
        );
    }

    #[test]
    fn a_join_link_round_trips_and_a_claim_link_is_not_one() {
        let link = JoinLink {
            addr: "box.local:8443".into(),
            fingerprint: "ab".repeat(32),
            code: "ABCD-EFGH-JKMN".into(),
        };
        assert_eq!(JoinLink::parse(&link.to_url()).unwrap(), link);
        assert!(JoinLink::parse(&link.to_url().replace("join", "claim")).is_err());
    }

    #[test]
    fn the_person_key_signs_one_device_for_one_box() {
        let person = crate::DeviceKey::generate();
        let message = enrol_message("box_1", "p_1", "devkey", "Mac", 100);
        let sig = person.sign_message(&message);
        assert!(crate::verify_message(&person.public_b64(), &message, &sig).is_ok());
        assert!(crate::verify_message(&person.public_b64(), &enrol_message("box_2", "p_1", "devkey", "Mac", 100), &sig).is_err());
        // Parts cannot be slid into each other.
        assert_ne!(enrol_message("b", "p1", "k", "n", 1), enrol_message("bp", "1", "k", "n", 1));
    }
}
