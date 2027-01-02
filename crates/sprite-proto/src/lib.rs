//! The `/v1/` device API between a Sprite box and its apps.
//!
//! Every request after claiming is signed with the device's Ed25519 key.
//! The box address and its certificate fingerprint come from the claim link
//! or QR code, and the app pins that certificate.

pub mod backup;
pub mod join;
pub mod seal;
pub mod update;
pub mod voice;

pub use join::*;
pub use voice::*;

use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;
use ed25519_dalek::{Signature, Signer, SigningKey, Verifier, VerifyingKey};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// The name in the box's certificate. Apps connect to the box's address but
/// check the certificate against this name and the pinned fingerprint.
pub const TLS_NAME: &str = "sprite.box";
pub const DEFAULT_PORT: u16 = 8443;
pub const API_VERSION: u32 = 1;

pub const H_DEVICE: &str = "x-sprite-device";
pub const H_TIME: &str = "x-sprite-time";
pub const H_SIG: &str = "x-sprite-sig";
/// On a request an app makes on its own, with nobody at the device: such a
/// request does not count as the person using it. It is not part of what
/// is signed; leaving it out only makes the device look used.
pub const H_OWN: &str = "x-sprite-own";
/// How far a request's time may be from the box's clock, in seconds.
pub const MAX_SKEW_SECS: u64 = 300;

#[derive(Debug, thiserror::Error)]
pub enum ProtoError {
    #[error("not valid base64")]
    Base64,
    #[error("wrong key length")]
    KeyLength,
    #[error("bad signature")]
    Signature,
    #[error("not a Sprite claim link")]
    Link,
    #[error("could not be opened")]
    Sealed,
}

pub fn b64(bytes: &[u8]) -> String {
    B64.encode(bytes)
}

pub fn unb64(s: &str) -> Result<Vec<u8>, ProtoError> {
    B64.decode(s.trim()).map_err(|_| ProtoError::Base64)
}

pub fn random_bytes<const N: usize>() -> [u8; N] {
    let mut out = [0u8; N];
    getrandom::fill(&mut out).expect("the system has a random source");
    out
}

/// A random id that sorts nowhere and collides never: 16 lowercase letters
/// and digits after a short prefix, such as `n_4k2p…`.
pub fn new_id(prefix: &str) -> String {
    const ALPHABET: &[u8] = b"0123456789abcdefghjkmnpqrstvwxyz";
    let raw: [u8; 16] = random_bytes();
    let body: String = raw.iter().map(|b| ALPHABET[(b & 31) as usize] as char).collect();
    format!("{prefix}_{body}")
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

/// A device's signing key. On a phone the private half lives in secure
/// hardware where the platform allows; this type is the portable form.
pub struct DeviceKey(SigningKey);

impl DeviceKey {
    pub fn generate() -> Self {
        DeviceKey(SigningKey::from_bytes(&random_bytes::<32>()))
    }

    pub fn from_secret(secret: &[u8]) -> Result<Self, ProtoError> {
        let bytes: [u8; 32] = secret.try_into().map_err(|_| ProtoError::KeyLength)?;
        Ok(DeviceKey(SigningKey::from_bytes(&bytes)))
    }

    pub fn secret(&self) -> [u8; 32] {
        self.0.to_bytes()
    }

    pub fn public_b64(&self) -> String {
        b64(self.0.verifying_key().as_bytes())
    }

    /// A signature over a message that is not a request (see `join`).
    pub fn sign_message(&self, message: &[u8]) -> String {
        b64(&self.0.sign(message).to_bytes())
    }

    /// The value of the signature header for one request.
    pub fn sign(&self, method: &str, path_and_query: &str, time: u64, body: &[u8]) -> String {
        b64(&self.0.sign(signing_input(method, path_and_query, time, body).as_bytes()).to_bytes())
    }
}

fn signing_input(method: &str, path_and_query: &str, time: u64, body: &[u8]) -> String {
    format!("sprite-v1\n{}\n{}\n{}\n{}", method.to_ascii_uppercase(), path_and_query, time, sha256_hex(body))
}

pub fn verify_request(public_b64: &str, method: &str, path_and_query: &str, time: u64, body: &[u8], signature_b64: &str) -> Result<(), ProtoError> {
    let key: [u8; 32] = unb64(public_b64)?.try_into().map_err(|_| ProtoError::KeyLength)?;
    let key = VerifyingKey::from_bytes(&key).map_err(|_| ProtoError::KeyLength)?;
    let sig: [u8; 64] = unb64(signature_b64)?.try_into().map_err(|_| ProtoError::Signature)?;
    key.verify(signing_input(method, path_and_query, time, body).as_bytes(), &Signature::from_bytes(&sig))
        .map_err(|_| ProtoError::Signature)
}

pub fn verify_message(public_b64: &str, message: &[u8], signature_b64: &str) -> Result<(), ProtoError> {
    let key: [u8; 32] = unb64(public_b64)?.try_into().map_err(|_| ProtoError::KeyLength)?;
    let key = VerifyingKey::from_bytes(&key).map_err(|_| ProtoError::KeyLength)?;
    let sig: [u8; 64] = unb64(signature_b64)?.try_into().map_err(|_| ProtoError::Signature)?;
    key.verify(message, &Signature::from_bytes(&sig)).map_err(|_| ProtoError::Signature)
}

/// What the claim link and QR code in the box's log carry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClaimLink {
    /// `host:port`, empty when the box doesn't know its own address.
    pub addr: String,
    /// SHA-256 of the box's certificate, in hex.
    pub fingerprint: String,
    pub code: String,
}

impl ClaimLink {
    pub fn to_url(&self) -> String {
        format!("sprite://claim?addr={}&fp={}&code={}", self.addr, self.fingerprint, self.code)
    }

    pub fn parse(url: &str) -> Result<Self, ProtoError> {
        let query = url.trim().strip_prefix("sprite://claim?").ok_or(ProtoError::Link)?;
        let mut link = ClaimLink {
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
        if link.fingerprint.len() != 64 || link.code.is_empty() {
            return Err(ProtoError::Link);
        }
        Ok(link)
    }
}

/// The first 16 hex digits of a fingerprint in groups of four, for a person
/// to compare by eye.
pub fn short_fingerprint(fingerprint_hex: &str) -> String {
    fingerprint_hex
        .chars()
        .take(16)
        .collect::<Vec<_>>()
        .chunks(4)
        .map(|c| c.iter().collect::<String>())
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_uppercase()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BoxState {
    /// Nobody has claimed this box yet.
    Unclaimed,
    /// Running, but it holds no data key until a device unlocks it.
    Locked,
    Ready,
}

/// `GET /v1/info`, unsigned. Says nothing about what the box holds.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Info {
    pub product: String,
    pub version: String,
    pub api: u32,
    pub box_id: String,
    pub claimed: bool,
    /// The box's certificate, so an app that knows the fingerprint can pin it.
    pub cert_pem: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClaimRequest {
    pub code: String,
    pub person_name: String,
    pub device_name: String,
    pub device_key: String,
    /// The public half of the person key, when the device carries one in
    /// its synced keychain: it lets the person's other devices join by
    /// themselves. Empty for none.
    #[serde(default)]
    pub person_key: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClaimResponse {
    pub box_id: String,
    pub person_id: String,
    pub device_id: String,
    /// The person's data key and the household key, base64. The box keeps
    /// them only in memory; the device stores them and sends them back to
    /// unlock the box after a restart.
    pub data_key: String,
    pub household_key: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UnlockRequest {
    pub data_key: String,
    #[serde(default)]
    pub household_key: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Status {
    pub state: BoxState,
    pub box_id: String,
    pub version: String,
    pub person_id: String,
    /// Empty while locked.
    pub person_name: String,
    pub role: String,
    /// The person has a person key on the box: their other devices can
    /// join through their synced keychain.
    #[serde(default)]
    pub person_key: bool,
    /// "Ask me on another device first" is on: a device that joins through
    /// the person key waits until one of the person's devices allows it.
    #[serde(default)]
    pub ask_first: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Locked {
    pub state: BoxState,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NoteSummary {
    pub id: String,
    /// `note`, `task`, `list_item` or `reminder`.
    pub kind: String,
    pub title: String,
    /// Seconds since 1970, UTC.
    pub updated_at: u64,
    pub archived: bool,
    /// What the box's copy has seen, base64, to compare with a local copy.
    pub vv: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NoteList {
    pub notes: Vec<NoteSummary>,
    /// The change feed position this list is current to.
    pub seq: u64,
}

/// `POST /v1/notes/{id}/sync`: both sides send what the other lacks. Safe to
/// repeat, and it creates the note on the box when the box has never seen it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SyncRequest {
    /// Only read when the box doesn't have the note yet.
    #[serde(default = "default_kind")]
    pub kind: String,
    /// What the device's copy has seen, base64. Empty for "send everything".
    #[serde(default)]
    pub have: String,
    /// The device's updates the box may lack, base64. May be empty.
    #[serde(default)]
    pub updates: String,
}

fn default_kind() -> String {
    "note".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SyncResponse {
    pub updates: String,
    pub vv: String,
    pub summary: NoteSummary,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Change {
    pub seq: u64,
    #[serde(rename = "type")]
    pub kind: String,
    pub id: String,
    /// `put` or `archive`.
    pub op: String,
    pub at: u64,
    /// Who wrote it: `device:<id>` or `agent:<name>`.
    pub by: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Changes {
    pub changes: Vec<Change>,
    pub seq: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Grant {
    #[serde(rename = "type")]
    pub kind: String,
    /// `read` or `write` (write includes read).
    pub access: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NewAgent {
    pub name: String,
    /// Empty means read and write on notes, tasks and list items.
    #[serde(default)]
    pub grants: Vec<Grant>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentCreated {
    pub agent_id: String,
    /// Shown once. The box keeps only its hash.
    pub token: String,
    pub grants: Vec<Grant>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentInfo {
    pub agent_id: String,
    pub name: String,
    pub grants: Vec<Grant>,
    pub created_at: u64,
    pub revoked: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AccessEntry {
    pub at: u64,
    pub agent: String,
    pub tool: String,
    /// What was asked for.
    pub detail: String,
    pub ok: bool,
    /// The entry's number; `GET /v1/access_log/{id}` gives everything that was sent.
    #[serde(default)]
    pub id: u64,
    /// What the answer held, by title: the items, notes and workflows in it.
    #[serde(default)]
    pub gave: Vec<String>,
    /// How much was sent to the assistant, in bytes.
    #[serde(default)]
    pub bytes: u64,
}

/// One answer to an assistant, word for word as it left the box.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AccessSent {
    #[serde(flatten)]
    pub entry: AccessEntry,
    /// The answer. Long answers are kept up to 200,000 characters.
    pub sent: String,
}

// ---- leases: a phone unlocks the box without the person ----

/// How long a lease lasts without being renewed.
pub const LEASE_SECS: u64 = 30 * 24 * 3600;

/// Where the box is, as far as it and the push relay can tell. A phone
/// answers a lease silently only when this matches what it saw when the
/// lease was made, so a box carried off and started elsewhere stays locked.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Home {
    /// The router the box sends its traffic through, as the box sees it.
    #[serde(default)]
    pub gateway: String,
    /// A tag for the public network the push relay sees the box come from.
    /// Empty when the box uses no push relay or could not reach it.
    #[serde(default)]
    pub net: String,
}

/// `GET /v1/lease`: what a device needs to make or answer a lease.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LeaseState {
    pub state: BoxState,
    /// Names this start of the box. A new start has a new id and a new key.
    pub boot_id: String,
    /// The X25519 key made at this start, base64. Keys travel sealed to it.
    pub boot_key: String,
    /// Does this device have a lease, and until when?
    pub leased: bool,
    pub expires_at: u64,
    pub home: Home,
}

/// `POST /v1/lease`, on an unlocked box: make or renew this device's lease.
/// `POST /v1/lease/answer`, on a locked box: unlock with it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LeaseRequest {
    pub boot_id: String,
    /// A `LeaseKeys`, as JSON, sealed to the boot key, base64.
    pub sealed: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LeaseKeys {
    /// The lease keys this device holds, base64, newest first. More than one
    /// when an earlier renewal's answer never arrived. Empty when making a
    /// first lease.
    #[serde(default)]
    pub held: Vec<String>,
    /// The key the box locks its copy with from now on.
    pub next: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LeaseMade {
    pub state: BoxState,
    pub expires_at: u64,
    pub home: Home,
}

impl LeaseState {
    /// The body of a lease request for this start of the box.
    pub fn request(&self, keys: &LeaseKeys) -> Result<LeaseRequest, ProtoError> {
        let boot_key: [u8; 32] = unb64(&self.boot_key)?.try_into().map_err(|_| ProtoError::KeyLength)?;
        let plain = serde_json::to_vec(keys).expect("lease keys are plain JSON");
        Ok(LeaseRequest {
            boot_id: self.boot_id.clone(),
            sealed: b64(&seal::seal(&boot_key, self.boot_id.as_bytes(), &plain)?),
        })
    }
}

/// `PUT /v1/push`: where the box may send this device a wake-up.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PushTarget {
    /// `apns` or `fcm`.
    pub platform: String,
    /// The token the platform gave the app. Empty removes it.
    pub token: String,
    /// `production` or `sandbox`, for Apple.
    #[serde(default)]
    pub environment: String,
}

/// What the box asks the push relay to send: who to wake and why, nothing
/// about what the box holds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PushRequest {
    pub platform: String,
    pub token: String,
    #[serde(default)]
    pub environment: String,
    /// `restart`: the box started and is locked. `checkin`: renew the lease.
    /// `news`: the box has something to tell its person.
    pub kind: String,
    pub box_id: String,
    /// For `news`: which notice, by its number on the box. The phone asks
    /// its box for the words.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub r#ref: Option<u64>,
}

/// `GET /v1/devices`: one of the person's own devices.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceInfo {
    pub device_id: String,
    /// The name it was given when paired. Empty while the box is locked.
    #[serde(default)]
    pub name: String,
    /// When it was paired, in seconds since 1970.
    pub created_at: u64,
    /// When it last made a request, in seconds since 1970. 0 for never.
    #[serde(default)]
    pub last_used: u64,
    /// Whether the box counts it as in use now. A notice is announced on
    /// the device in use only, or on all of them when none is.
    #[serde(default)]
    pub in_use: bool,
    /// Whether this is the device asking.
    #[serde(default)]
    pub this: bool,
    /// How it came in: `claim`, `code` or `icloud`.
    #[serde(default)]
    pub how: String,
    /// Whether it holds a lease, so it can open the box after a restart.
    #[serde(default)]
    pub leased: bool,
    /// It joined through the person key and waits for another device to
    /// allow it (`POST /v1/devices/{id}/allow`) or refuse it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub waiting: bool,
}

/// The push relay's answer, also to `GET /v1/net`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PushSent {
    /// The tag for the network the request came from; see `Home::net`.
    #[serde(default)]
    pub net: String,
}

/// What the app's "Connect an assistant" screen shows.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConnectState {
    /// The address to give the assistant, such as `https://…/mcp`. Empty when
    /// the box has no public address.
    pub mcp_url: String,
    /// Until when (seconds since 1970) the box lets a new assistant ask to
    /// connect. 0 when it does not.
    pub open_until: u64,
    /// Assistants waiting for this person's answer.
    pub requests: Vec<ConnectRequest>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConnectRequest {
    pub id: String,
    /// What the assistant calls itself. It chose this name; `returns_to` is
    /// the part it cannot make up.
    pub client_name: String,
    /// The site the sign-in goes back to, such as `claude.ai`.
    pub returns_to: String,
    /// Four characters also shown on the sign-in page, so the person can tell
    /// this request is the one in front of them.
    pub code: String,
    pub created_at: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConnectAnswer {
    pub approve: bool,
    /// May the assistant change things, or only read?
    #[serde(default)]
    pub write: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConnectDone {
    /// The new assistant's id, when it was approved.
    pub agent_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApiError {
    pub error: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_signed_request_verifies_and_a_changed_one_does_not() {
        let key = DeviceKey::generate();
        let sig = key.sign("post", "/v1/notes/n_1/sync", 1000, b"{}");
        assert!(verify_request(&key.public_b64(), "POST", "/v1/notes/n_1/sync", 1000, b"{}", &sig).is_ok());
        assert!(verify_request(&key.public_b64(), "POST", "/v1/notes/n_2/sync", 1000, b"{}", &sig).is_err());
        assert!(verify_request(&key.public_b64(), "POST", "/v1/notes/n_1/sync", 1001, b"{}", &sig).is_err());
        assert!(verify_request(&key.public_b64(), "POST", "/v1/notes/n_1/sync", 1000, b"{ }", &sig).is_err());
        let other = DeviceKey::generate();
        assert!(verify_request(&other.public_b64(), "POST", "/v1/notes/n_1/sync", 1000, b"{}", &sig).is_err());
        let again = DeviceKey::from_secret(&key.secret()).unwrap();
        assert_eq!(again.public_b64(), key.public_b64());
    }

    #[test]
    fn claim_link_round_trip() {
        let link = ClaimLink {
            addr: "192.168.1.20:8443".into(),
            fingerprint: "ab".repeat(32),
            code: "K7QX-2MFD".into(),
        };
        assert_eq!(ClaimLink::parse(&link.to_url()).unwrap(), link);
        assert!(ClaimLink::parse("https://example.com").is_err());
        assert_eq!(short_fingerprint(&link.fingerprint), "ABAB ABAB ABAB ABAB");
        assert_ne!(new_id("n"), new_id("n"));
    }
}

// ---- sources and approvals ----

fn yes() -> bool {
    true
}

fn no(b: &bool) -> bool {
    !*b
}

impl ConnectorInfo {
    /// The grant an assistant needs to use this connector.
    pub fn grant(&self) -> String {
        format!("plugin:{}", self.id)
    }

    /// The room it asks for: the usual, or more where its manifest says so.
    pub fn asks(&self) -> Room {
        Room {
            download_mb: self.room.download_mb.max(Room::USUAL.download_mb),
            keep_mb: self.room.keep_mb.max(Room::USUAL.keep_mb),
            memory_mb: self.room.memory_mb.max(self.memory_mb).max(8),
        }
    }
}

/// One setting a connector asks for when it is connected.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SettingField {
    pub name: String,
    pub label: String,
    /// A secret is typed hidden and never shown again.
    #[serde(default)]
    pub secret: bool,
    #[serde(default)]
    pub default: Option<String>,
    /// How to get what is asked for, in plain words: what to sign up
    /// for, what it costs, which thing to copy. Shown under the field.
    #[serde(default)]
    pub help: String,
    /// The page where the person gets it.
    #[serde(default)]
    pub link: String,
}

/// Something a connector can do when asked, such as send a message.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ActionInfo {
    pub name: String,
    pub about: String,
    /// `never`: it only reads, and happens at once. `always`: the person
    /// approves each one in the app. `some`: the plugin says, for each
    /// request, whether it is a small thing that can happen at once or
    /// one that waits for the person; it is asked through its action
    /// `<name>.ask`, which answers `{"ask": true or false, "why": "…"}`.
    #[serde(default)]
    pub approval: String,
    /// JSON Schema of the action's input.
    #[serde(default)]
    pub input: serde_json::Value,
}

/// A plugin as the index of plugins lists it: where one release of it is,
/// and what its two files must hash to.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PluginEntry {
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub about: String,
    /// The repo it is released from, as `owner/name`, and the release's tag.
    #[serde(default)]
    pub repo: String,
    #[serde(default)]
    pub tag: String,
    /// The folder its files are fetched from, when that is not a GitHub
    /// release of `repo` at `tag`.
    #[serde(default)]
    pub from: String,
    /// The other plugins it uses, by id: they are installed with it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub uses: Vec<String>,
    pub wasm_sha256: String,
    pub json_sha256: String,
}

impl PluginEntry {
    pub fn version(&self) -> &str {
        self.tag.strip_prefix('v').unwrap_or(&self.tag)
    }
}

/// A plugin this box has or could get.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PluginOffer {
    pub id: String,
    pub name: String,
    pub about: String,
    /// The version on the box; empty when it is not installed.
    pub installed: String,
    /// The version the index offers; empty when the index does not list it.
    pub available: String,
    /// False for a plugin that came with the box's image.
    pub removable: bool,
    /// True for a plugin of the person's own, installed from their files
    /// and not checked by Sprite.
    #[serde(default, skip_serializing_if = "no")]
    pub private: bool,
    /// The other plugins it uses, by name: they are installed and set up
    /// with it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub uses: Vec<String>,
}

/// What `GET /v1/plugins` answers.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PluginList {
    pub plugins: Vec<PluginOffer>,
    /// Why the index could not be read, when it could not; the installed
    /// plugins are listed all the same.
    #[serde(default)]
    pub problem: String,
}

/// A plugin's two files, handed to the box to install as the person's own:
/// the manifest and the component, each base64. `PUT /v1/plugins/{id}`,
/// where the id, the manifest's too, starts with `own-`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PluginFiles {
    pub manifest: String,
    pub component: String,
    /// Empty at first. The box then answers 409 and installs nothing: the
    /// person is shown what the answer's `asks` says, and if they agree
    /// the same files are sent again with the answer's `approve` here.
    /// Every install is approved this way.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub approve: String,
}

impl PluginFiles {
    /// The two files as they travel to the box.
    pub fn new(manifest: &[u8], component: &[u8]) -> Self {
        PluginFiles {
            manifest: b64(manifest),
            component: b64(component),
            approve: String::new(),
        }
    }
}

/// How much room a plugin has on the box. Every plugin gets the usual
/// amounts. One that needs more says so in its manifest, and gets it only
/// when the person allows it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Room {
    /// The most it may take in one download, in megabytes.
    #[serde(default)]
    pub download_mb: u64,
    /// The most it may keep on the box between runs, in megabytes.
    #[serde(default)]
    pub keep_mb: u64,
    /// The most memory it may use while it runs, in megabytes.
    #[serde(default)]
    pub memory_mb: u64,
}

impl Room {
    /// What every plugin gets without asking.
    pub const USUAL: Room = Room {
        download_mb: 8,
        keep_mb: 1,
        memory_mb: 64,
    };
    /// The most a person can allow.
    pub const MOST: Room = Room {
        download_mb: 64,
        keep_mb: 64,
        memory_mb: 256,
    };

    /// True if any part is above the usual.
    pub fn is_more(&self) -> bool {
        self.download_mb > Self::USUAL.download_mb || self.keep_mb > Self::USUAL.keep_mb || self.memory_mb > Self::USUAL.memory_mb
    }

    /// True if this allows everything `asked` asks for above the usual.
    pub fn covers(&self, asked: &Room) -> bool {
        asked.download_mb <= self.download_mb.max(Self::USUAL.download_mb)
            && asked.keep_mb <= self.keep_mb.max(Self::USUAL.keep_mb)
            && asked.memory_mb <= self.memory_mb.max(Self::USUAL.memory_mb)
    }

    /// What a plugin that asks for `asked` gets when the person allowed
    /// `self`: never more than it asked, than was allowed, or than the most.
    pub fn given(&self, asked: &Room) -> Room {
        let part = |asked: u64, allowed: u64, usual: u64, most: u64| if asked <= usual { asked } else { asked.min(allowed.max(usual)).min(most) };
        Room {
            download_mb: part(asked.download_mb, self.download_mb, Self::USUAL.download_mb, Self::MOST.download_mb),
            keep_mb: part(asked.keep_mb, self.keep_mb, Self::USUAL.keep_mb, Self::MOST.keep_mb),
            memory_mb: part(asked.memory_mb, self.memory_mb, Self::USUAL.memory_mb, Self::MOST.memory_mb),
        }
    }
}

/// A connector this box can run.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConnectorInfo {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub about: String,
    /// The item types it writes.
    #[serde(default)]
    pub writes: Vec<String>,
    /// `host:port` it may reach; `{setting}` is filled in from its settings.
    #[serde(default)]
    pub hosts: Vec<String>,
    #[serde(default)]
    pub memory_mb: u64,
    /// Room it needs above the usual; the person is asked before it gets it.
    #[serde(default)]
    pub room: Room,
    /// False for a connector that only answers when asked and brings nothing in.
    #[serde(default = "yes")]
    pub runs: bool,
    /// What leaves the box when it is used, in a sentence; empty for nothing
    /// beyond talking to the person's own account.
    #[serde(default)]
    pub leaves: String,
    /// `phone` for a plugin whose items the person's phone sends in, such
    /// as where it is. Empty: the plugin brings its own.
    #[serde(default)]
    pub fed_by: String,
    #[serde(default)]
    pub settings: Vec<SettingField>,
    /// An action the box asks for when the person connects it, to try
    /// what they filled in. If it fails the source is not kept and they
    /// are told why. Empty: nothing is tried.
    #[serde(default)]
    pub check: String,
    /// The other plugins it uses, by id. It can have them carry out
    /// actions that need no approval, with the person's own set-up of
    /// them; connecting it connects them too.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub uses: Vec<String>,
    #[serde(default)]
    pub actions: Vec<ActionInfo>,
    /// What it adds to the person's daily report once it is connected.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sections: Vec<ReportSection>,
    /// What it adds to the picture of now the box looks at by itself
    /// (see [`NowLine`]). A plugin without it adds nothing.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub now: Vec<NowLine>,
    /// True for a plugin of the person's own, installed from their files
    /// and not checked against the index. Its id starts with `own-`, as
    /// no other plugin's does. The box sets this when it lists them, from
    /// where it keeps the plugin, so a word in a manifest cannot set it or
    /// take it off.
    #[serde(default, skip_serializing_if = "no")]
    pub private: bool,
}

/// One item a phone sends into a source it feeds, or reads back from it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FedItem {
    /// Stable within the source: sending it again replaces the item.
    pub id: String,
    /// When it happened, in seconds since 1970.
    #[serde(default)]
    pub at: u64,
    pub title: String,
    /// What a search should find it by.
    #[serde(default)]
    pub text: String,
    /// The item's fields.
    #[serde(default)]
    pub fields: serde_json::Value,
}

/// `POST /v1/sources/{id}/items`: items of one type from the phone.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FedItems {
    pub kind: String,
    #[serde(default)]
    pub items: Vec<FedItem>,
    /// When given, the source's items of this type whose ids are not
    /// listed are dropped.
    #[serde(default)]
    pub keep: Option<Vec<String>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NewSource {
    pub connector: String,
    /// What the person calls it, such as "Work mail".
    #[serde(default)]
    pub name: String,
    pub settings: std::collections::BTreeMap<String, String>,
    /// The room the person allows it, when its plugin asks for more than the usual.
    #[serde(default)]
    pub room: Room,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LogLine {
    pub at: u64,
    pub level: String,
    pub text: String,
}

/// A connected source and how it is doing.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SourceInfo {
    pub id: String,
    pub connector: String,
    pub name: String,
    /// Its settings, without the secret ones.
    pub settings: std::collections::BTreeMap<String, String>,
    pub paused: bool,
    /// `paused`, `working`, `starting` or `trouble`.
    pub state: String,
    /// When it last worked, in seconds since 1970; 0 for never.
    pub last_ok: u64,
    /// What went wrong, in words; empty when nothing did.
    pub error: String,
    /// How many items it has brought in.
    pub items: u64,
    /// The room the person allowed it above the usual; zeros for none.
    #[serde(default)]
    pub room: Room,
    /// For a source whose items stay on the box: the types the person
    /// shares with their models, assistants and workflows.
    #[serde(default)]
    pub shared: Vec<String>,
    #[serde(default)]
    pub log: Vec<LogLine>,
}

/// `{"paused": true}`, `{"paused": false}`, `{"refresh": true}`,
/// `{"room": {...}}` to allow it more room, or `{"shared": ["sleep"]}`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SourceChange {
    #[serde(default)]
    pub paused: Option<bool>,
    #[serde(default)]
    pub refresh: bool,
    #[serde(default)]
    pub room: Option<Room>,
    /// The types of it to share, and no others: only for a source whose
    /// items stay on the box unless the person shares them.
    #[serde(default)]
    pub shared: Option<Vec<String>>,
}

/// Something an assistant asked to do that waits for the person.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApprovalInfo {
    pub id: String,
    pub source_id: String,
    pub source_name: String,
    pub connector: String,
    pub action: String,
    /// What the action does, from the connector's manifest.
    pub about: String,
    /// The action's input: exactly what will be done.
    pub input: serde_json::Value,
    pub asked_by: String,
    pub asked_at: u64,
    /// `waiting`, `approved` (being carried out), `done`, `failed`, `declined`.
    pub state: String,
    pub result: String,
    pub answered_at: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApprovalAnswer {
    pub approve: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GrantsChange {
    pub grants: Vec<Grant>,
}

// ---- workflows ----

/// One step a run took.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WfStep {
    pub at: u64,
    pub state: String,
    /// What happened there, in words.
    pub text: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WfRun {
    pub id: String,
    pub workflow_id: String,
    /// What started it: the item's title.
    pub started_by: String,
    pub started_at: u64,
    /// The state it is in; empty once ended.
    pub state: String,
    /// When its wait ends, if it waits for time or has a time limit.
    #[serde(default)]
    pub wake_at: u64,
    #[serde(default)]
    pub ended_at: u64,
    /// `done`, `stopped` or `failed` once ended.
    #[serde(default)]
    pub outcome: String,
    #[serde(default)]
    pub steps: Vec<WfStep>,
    /// The version of the workflow it runs; a run keeps the one it started under.
    #[serde(default)]
    pub version: u32,
    /// What it remembers.
    #[serde(default)]
    pub vars: serde_json::Map<String, serde_json::Value>,
    /// While it waits for the person: the question, if it asked one, and
    /// the words they can answer with.
    #[serde(default)]
    pub question: String,
    #[serde(default)]
    pub choices: Vec<String>,
}

/// A line of a workflow put in words. `kind` picks its picture; `depth`
/// is 0 for a state and 1 for what belongs to it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WfLine {
    pub kind: String,
    pub text: String,
    #[serde(default)]
    pub depth: u8,
}

/// The person's time zone as their phone has it now: what "every day at
/// 09:00" means on the box. A phone sends it whenever it opens.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Zone {
    /// Minutes east of UTC.
    pub utc_offset_min: i32,
}

/// A question the person asks their box, and its answer in a sentence
/// or two. It needs a model key on the box.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ask {
    pub question: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Answer {
    pub answer: String,
}

/// The person is filling in a form somewhere and asks their box for what
/// goes into it: what was said so far, oldest first, ending with what the
/// person said last. It needs a model key on the box.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Fill {
    pub said: Vec<FillSaid>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FillSaid {
    /// The person said it; otherwise the box did.
    pub mine: bool,
    pub text: String,
}

/// What the box found for the form: values to type in, the likeliest
/// first, and a line to the person when there is something to say.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FillAnswer {
    #[serde(default)]
    pub say: String,
    #[serde(default)]
    pub values: Vec<FillValue>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FillValue {
    /// What it is, in a few words: "IBAN, joint account".
    pub label: String,
    /// Exactly what goes into the field.
    pub value: String,
}

/// What the person says to their box in their conversation with it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatSay {
    pub text: String,
    /// The thread it is said in; empty: the main conversation.
    #[serde(default)]
    pub thread: String,
    /// Files handed over with it, by the ids the box gave them.
    #[serde(default)]
    pub files: Vec<String>,
}

/// A file the person hands to their box in a conversation.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileUp {
    pub name: String,
    /// The file's bytes, base64.
    pub data: String,
    /// For a voice note: what the phone heard said in it, in words.
    #[serde(default)]
    pub heard: String,
}

/// A file as it was handed over, for the app to show or play again.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileDown {
    pub name: String,
    /// What it is, in a word, as in `ChatFile`.
    pub kind: String,
    /// The file's bytes, base64.
    pub data: String,
}

/// A file kept on the box with the message it came with.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatFile {
    pub id: String,
    pub name: String,
    /// What it is, in a word: PDF, CSV, text, photo, voice note, or the
    /// ending of its name.
    pub kind: String,
    /// Its size in bytes.
    pub size: u64,
    /// What the box made of it, in a sentence; empty when it cannot read it.
    #[serde(default)]
    pub about: String,
    /// For a voice note: what the phone heard said in it.
    #[serde(default)]
    pub heard: String,
}

/// Something that waits for the person's yes because of what was said:
/// a request to do something outside the box, or a workflow to switch on.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatWait {
    /// `approval` or `workflow`.
    pub kind: String,
    pub id: String,
}

/// Something the box lays out under what it says in a conversation: a
/// few things with their times or figures, such as the parcels on the way.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatCard {
    pub title: String,
    /// Its main line, such as a total; may be empty.
    #[serde(default)]
    pub headline: String,
    /// A line or two under that; may be empty.
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub sections: Vec<CardSection>,
}

/// One message of the conversation between a person and their box.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatMessage {
    pub seq: u64,
    pub at: u64,
    /// `you` or `sprite`.
    pub from: String,
    pub text: String,
    /// Empty for a message that is whole; `thinking` while the box works
    /// on its answer; `failed` when it could not answer, with why as text.
    #[serde(default)]
    pub state: String,
    /// The tools the box used for this answer, in order.
    #[serde(default)]
    pub steps: Vec<String>,
    /// While the box works on its answer: what its model says it is
    /// doing, in a few words of its own. Empty when it said nothing.
    #[serde(default)]
    pub doing: String,
    #[serde(default)]
    pub waits: Vec<ChatWait>,
    /// The thread it belongs to; empty: the main conversation.
    #[serde(default)]
    pub thread: String,
    /// The files the person handed over with it.
    #[serde(default)]
    pub files: Vec<ChatFile>,
    /// What the box laid out under its answer.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cards: Vec<ChatCard>,
}

/// A conversation of its own beside the main one: the person opened it,
/// or the box did to tell them something.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatThread {
    pub id: String,
    pub title: String,
    /// `you` or `sprite`: who opened it.
    pub by: String,
    /// When something was last said in it.
    pub at: u64,
    /// The start of what was last said.
    pub last: String,
    /// The box said something here the person has not read.
    pub unread: bool,
    /// Put out of the way: by the person, or because it has been quiet
    /// for a month. Saying something in it brings it back.
    #[serde(default)]
    pub archived: bool,
    /// What it was answered on, when it goes on on a card instead of
    /// among the conversations: the id of that thing.
    #[serde(default)]
    pub card: String,
}

/// A change to a conversation; what is left out stays as it is.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThreadSet {
    /// Empty: the first conversation.
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub archived: Option<bool>,
    /// Take it off its card: it is a conversation from now on.
    #[serde(default)]
    pub conversation: bool,
}

/// What goes on on a card after the person answered it there.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CardTalk {
    /// Where it is said; empty: nothing was.
    pub thread: String,
    /// `working`, `answered` or `failed`.
    pub state: String,
    /// The box's answer, or why there is none.
    pub text: String,
    pub at: u64,
}

/// Something the person answered or put away today.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DoneThing {
    pub id: String,
    pub at: u64,
    pub line: String,
    /// What they answered.
    pub word: String,
    /// What came of it, when it was settled at once.
    pub said: String,
    /// It can be taken back.
    pub undo: bool,
    pub talk: CardTalk,
}

/// A new thread to open.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThreadNew {
    #[serde(default)]
    pub title: String,
}

/// Something the box read out of a mail for the person's calendar, for
/// their phone to put there.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CalendarAdd {
    /// What the record is known by; given back when it is done.
    pub key: String,
    pub title: String,
    /// A day as YYYY-MM-DD, or a moment on the person's own clock as
    /// YYYY-MM-DDTHH:MM.
    pub start: String,
    /// As `start`; empty when the mail gave no end.
    #[serde(default)]
    pub end: String,
    #[serde(default)]
    pub place: String,
    /// Where it comes from, in a line, for the event's notes.
    #[serde(default)]
    pub note: String,
}

/// The phone's word on one of those: put in the calendar, or left out.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CalendarAdded {
    pub key: String,
    /// The calendar's own id of the event; empty when it was left out.
    #[serde(default)]
    pub event_id: String,
}

/// A reminder or chore that is still to do.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Todo {
    pub id: String,
    /// `reminder` or `chore`.
    pub kind: String,
    pub title: String,
    /// When it is due; 0: no day in particular.
    pub due_at: u64,
    /// How often it comes back, such as `7d`; empty: it does not.
    #[serde(default)]
    pub every: String,
}

/// A goal and how it stands in the running period.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Goal {
    pub id: String,
    pub title: String,
    /// `day`, `week` or `month`.
    pub per: String,
    /// The number to reach, or with `at_most` to stay under.
    pub target: f64,
    pub at_most: bool,
    pub value: f64,
    /// `met`, `on_track`, `behind`, `over`, or `unknown` when it could not be counted.
    pub state: String,
}

/// Why a goal stands as it does: what was counted, and how it went before.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct GoalDetail {
    pub goal: Goal,
    /// In a sentence or two: how far, how far it should be by now, and
    /// what is left to do in the time left.
    pub why: String,
    /// The running period: its first day and its last, as YYYY-MM-DD.
    pub from: String,
    pub until: String,
    /// What was counted in the running period, the latest first.
    pub counted: Vec<GoalCounted>,
    /// More was counted than is listed, or it could not be listed.
    pub more: bool,
    /// The periods before this one, the latest first.
    pub before: Vec<GoalPeriod>,
}

/// One thing that counted towards a goal.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct GoalCounted {
    pub title: String,
    /// The day, as YYYY-MM-DD, or empty.
    pub day: String,
    /// What it added, such as an amount; empty when each counts as one.
    pub figure: String,
}

/// How a goal went in an earlier period.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct GoalPeriod {
    pub from: String,
    pub value: f64,
    pub held: bool,
}

/// `POST /v1/goals/{id}`: another number to hold to.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct GoalChange {
    pub target: f64,
}

/// Someone in the person's address book, as their phone gives it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Contact {
    pub name: String,
    #[serde(default)]
    pub org: String,
    #[serde(default)]
    pub emails: Vec<String>,
    #[serde(default)]
    pub phones: Vec<String>,
}

/// How many contacts the box holds and when the phone last gave them.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContactsInfo {
    pub count: u64,
    pub updated_at: u64,
}

/// A page the person looks at, drawn from what the box holds.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ViewInfo {
    pub id: String,
    pub title: String,
    #[serde(default)]
    pub about: String,
    /// Who wrote it, such as `model`.
    #[serde(default)]
    pub by: String,
    pub updated_at: u64,
}

/// A view ready to show: a whole HTML document with its data inside.
/// It fetches nothing; show it where it cannot reach the network.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ViewPage {
    pub info: ViewInfo,
    pub page: String,
}

/// How the box works by itself: it looks at what came in, from time to
/// time and when something of the kinds in `wake` arrives, and tells the
/// person only what matters. Rounds cost model use, so they are counted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rounds {
    pub on: bool,
    /// How often it looked before the setting was in minutes. Honoured
    /// only while `every_minutes` is 0: settings kept by an older box, or
    /// set by an app that does not know minutes. An app that sends back
    /// the hours it was given, without minutes, changes nothing.
    pub every_hours: u32,
    /// A timed look this often, in minutes, within the hours: 15 to 60,
    /// 20 unless set. 0 or left out: not said, see `every_hours`.
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub every_minutes: u32,
    /// The most model tokens, in and out together, the box's own looks
    /// may use in one day of the person's own calendar; at the limit it
    /// stops looking until the next day. 20,000 to 5,000,000. 0 or left
    /// out when setting: it stays as it was (1,000,000 unless set).
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub tokens_a_day: u64,
    /// The most rounds in a day that news may bring about: once so many
    /// were made, of any kind, news starts no more. The rounds every
    /// `every_hours` go on regardless.
    pub most_a_day: u32,
    /// Awake from this hour until that one, in the person's own time.
    pub from_hour: u32,
    pub to_hour: u32,
    /// Kinds whose arrival starts a round soon, such as `email`.
    pub wake: Vec<String>,
    /// Whether a round may leave a quiet suggestion, "I could do this for
    /// you", that the person answers with yes or no. On unless switched
    /// off. Left out when setting: it stays as it was, so an app that
    /// does not know it changes nothing by saving the rest.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub suggest: Option<bool>,
    /// "Leave this out of what Sprite looks at by itself": the ids of the
    /// sources that are left out. Nothing such a source brought in is in
    /// the picture of a look, starts a look, or is read by a tool during
    /// one. Every source is in unless named here. Left out when setting:
    /// it stays as it was, so an app that does not know it changes
    /// nothing by saving the rest; an empty list puts every source in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub leave_out: Option<Vec<String>>,
}

fn is_zero_u32(n: &u32) -> bool {
    *n == 0
}

fn is_zero_u64(n: &u64) -> bool {
    *n == 0
}

impl Rounds {
    /// Whether rounds may suggest: yes unless switched off.
    pub fn suggests(&self) -> bool {
        self.suggest != Some(false)
    }

    /// The sources left out of what the box looks at by itself, by id.
    pub fn left_out(&self) -> &[String] {
        self.leave_out.as_deref().unwrap_or(&[])
    }

    /// The time between two timed looks, in seconds.
    pub fn every_secs(&self) -> u64 {
        if self.every_minutes > 0 {
            self.every_minutes as u64 * 60
        } else {
            self.every_hours.max(1) as u64 * 3600
        }
    }

    /// The same in words: "20 minutes", "4 hours".
    pub fn every_words(&self) -> String {
        match (self.every_minutes, self.every_hours) {
            (0, 1) => "hour".into(),
            (0, h) => format!("{h} hours"),
            (m, _) => format!("{m} minutes"),
        }
    }

    /// The day's token limit for looks.
    pub fn token_limit(&self) -> u64 {
        if [0, Self::TOKENS_BEFORE].contains(&self.tokens_a_day) {
            Self::TOKENS_A_DAY
        } else {
            self.tokens_a_day
        }
    }

    /// The day's token limit unless one is set.
    pub const TOKENS_A_DAY: u64 = 1_000_000;
    /// What it was at first. No app offers it as a choice, so where it is
    /// kept it was only filled in.
    const TOKENS_BEFORE: u64 = 300_000;
}

impl Default for Rounds {
    fn default() -> Self {
        Rounds {
            on: true,
            every_hours: 1,
            every_minutes: 20,
            tokens_a_day: Self::TOKENS_A_DAY,
            most_a_day: 8,
            from_hour: 7,
            to_hour: 22,
            wake: vec!["email".into()],
            suggest: Some(true),
            leave_out: None,
        }
    }
}

/// The settings with where things stand today.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoundsInfo {
    pub rounds: Rounds,
    /// Rounds in the last 24 hours.
    pub today: u64,
    /// When the last one began; 0: never.
    pub last_at: u64,
    /// Whether the box has a model key: without one there are no rounds.
    pub model: bool,
    /// Why no round is due now, in a word: `off`, `no_model`, `hours`
    /// (outside them), `used_up` (the day's rounds that news may start),
    /// `resting` (just after a round), `retry` (after one that failed),
    /// `spent` (the day's tokens for looks are used up, until tomorrow),
    /// `waiting` (nothing holds it back, nothing came in). Empty: one is
    /// due. While the data is locked the call answers 423 and its body
    /// carries `reason` `locked` with `reason_text`.
    #[serde(default)]
    pub reason: String,
    /// The same in one plain sentence, to show as it is.
    #[serde(default)]
    pub reason_text: String,
    /// When the reason ends, where that is a time; else 0.
    #[serde(default)]
    pub reason_until: u64,
    /// When the next round made because of the time is due; 0: never.
    #[serde(default)]
    pub next_at: u64,
    /// Model tokens the box's own looks used today, by the person's own
    /// calendar, and the limit they stop at.
    #[serde(default)]
    pub tokens_today: u64,
    #[serde(default)]
    pub tokens_limit: u64,
}

/// One round the box made by itself, for the person to look back on.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Decision {
    pub id: u64,
    pub at: u64,
    /// What started it: `time`, `news` or `asked`. `answer`: not a
    /// round but the person's yes or no to something a round suggested;
    /// `found` then names the suggestion and `said` what came of it.
    /// `switched_on`: not a round either, but a workflow the box switched
    /// on by itself; `review`: the person's word on a workflow somebody
    /// else made. `found` names the workflow and `said` what happened.
    pub why: String,
    /// What had come in, in a line.
    pub found: String,
    /// What the model made of it, in its words.
    pub said: String,
    /// The tools it used, in order.
    pub steps: Vec<String>,
    /// The thread it told the person in; empty: it told nothing.
    pub thread: String,
    /// Empty when it went well; `failed` with why in `said`.
    pub state: String,
    /// Model tokens it took, in and out together.
    pub tokens: u64,
}

/// What Sprite has on its mind for the person: the Mind page.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Mind {
    /// What is going on, those that ask something first, then by weight.
    pub things: Vec<MindThing>,
    /// What it waits to be handed: a statement, an invoice, a photo.
    pub missing: Vec<MindThing>,
    /// What went through its head in its latest looks, newest first.
    pub thoughts: Vec<MindThought>,
    /// What it worked out about the person and waits to hear is right.
    pub guesses: Vec<MindNote>,
    /// What it goes by: what they told it, and what they said is right.
    pub told: Vec<MindNote>,
    /// The note those are the lines of, which the person may change.
    pub how: String,
    /// Whether the box has a model key: without one it thinks nothing.
    pub model: bool,
}

/// One thing on its mind. It is answered by its id with one of
/// `choices`; about a matter of its own anything can be said.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct MindThing {
    pub id: String,
    pub line: String,
    pub think: String,
    pub next: String,
    /// 1, settled for now, to 5, needs the person.
    pub weight: u8,
    pub since: u64,
    pub at: u64,
    pub choices: Vec<String>,
    /// How it got there; empty for a workflow's question or a suggestion.
    pub how: Vec<MindStep>,
    /// The file id of a picture that goes with a question.
    pub picture: String,
    /// What a question is about, when the person may pick more than one.
    pub picks: Vec<Pick>,
    /// The note a matter is written out in, which the person may change.
    pub note: String,
    /// What was said about it since the person answered it here.
    pub talk: CardTalk,
}

/// `step` is `noticed`, `wondered`, `looked`, `think`, `unsure` or `so`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct MindStep {
    pub step: String,
    pub text: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct MindThought {
    pub at: u64,
    pub text: String,
    /// What it came to, in a few words.
    pub came: String,
    /// The thread it told the person in; empty: it told nothing.
    pub thread: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct MindNote {
    pub id: String,
    pub text: String,
    pub why: String,
}

/// What the person's word led to: the thread it goes on in, if any.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct MindAnswer {
    pub thread: String,
}

/// Someone the person deals with, in the list of them.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PersonRow {
    pub id: String,
    /// `person` or `organisation`.
    pub kind: String,
    pub name: String,
    /// What is still open with them, the first of it; empty: nothing is.
    pub line: String,
    pub open: u32,
    /// When they last turned up.
    pub at: u64,
}

/// Their page: what the box holds about them, and the note in words.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PersonPage {
    pub row: PersonRow,
    /// Addresses and numbers.
    pub ways: Vec<String>,
    pub sections: Vec<PersonSection>,
    /// The note's id; empty: there is none yet.
    pub note: String,
    pub text: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PersonSection {
    pub title: String,
    pub things: Vec<PersonThing>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PersonThing {
    pub title: String,
    pub detail: String,
    /// 0: it has no day.
    pub at: u64,
}

/// The conversation, oldest first.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Chat {
    pub messages: Vec<ChatMessage>,
    /// Whether the box has a model key: without one it cannot answer.
    #[serde(default)]
    pub model: bool,
    /// The box's latest change: where to wait for changes from.
    #[serde(default)]
    pub seq: u64,
}

/// A kind of record the person's workflows keep, such as `bill`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecordKind {
    pub kind: String,
    /// How many are kept now.
    pub count: u64,
    /// The workflows that keep them, by name.
    #[serde(default)]
    pub kept_by: Vec<String>,
}

/// The model this person's box may ask, with a key of their own. With one,
/// workflows can read things out of what comes in and decide what a plain
/// check cannot.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelInfo {
    /// Whether a key is kept. The key itself is never sent back.
    pub set: bool,
    /// The model asked.
    pub model: String,
    /// The models that can be chosen.
    #[serde(default)]
    pub models: Vec<String>,
    /// Where a key is made.
    #[serde(default)]
    pub link: String,
    /// Who makes the model asked, as a name: the key is theirs.
    #[serde(default)]
    pub maker: String,
    /// The makers there are, each with the first of its models: choosing
    /// that model is how the person changes maker.
    #[serde(default)]
    pub makers: Vec<ModelMaker>,
    /// What was last sent could not be asked, and why; empty when all is well.
    #[serde(default)]
    pub trouble: String,
}

/// Someone whose models the box can ask.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelMaker {
    pub name: String,
    /// The model chosen when the person picks this maker.
    pub first: String,
    /// Whether the box keeps a key of theirs.
    pub set: bool,
}

/// Give the box a model key, or choose the model. A key is tried before
/// it is kept.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelSet {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
}

/// One request to a model and how it went. The box keeps the latest 5000,
/// each with the model's answer, so it can be seen which kinds of work
/// need which model.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelCall {
    pub id: u64,
    pub at: u64,
    /// What it was for: `chat`, `ask`, `fill`, `round`, `browse` or
    /// `workflow:<id>`.
    pub task: String,
    /// For a workflow, which kind of question: `start` (reading the item
    /// that starts a run), `judge` or `think`. Empty otherwise.
    #[serde(default)]
    pub step: String,
    /// The calls of one answer, one browser task or one workflow run share this.
    #[serde(default)]
    pub run: String,
    /// The model that answered; the one asked when none did.
    pub model: String,
    /// Who makes it, as a name.
    #[serde(default)]
    pub maker: String,
    /// Everything the model read, in tokens, what it read from a cache included.
    #[serde(default)]
    pub tokens_in: u64,
    #[serde(default)]
    pub tokens_out: u64,
    /// The part of `tokens_in` read from a cache.
    #[serde(default)]
    pub cached: u64,
    /// From sending the request to having the answer, in milliseconds.
    #[serde(default)]
    pub took_ms: u64,
    /// Why the model stopped, in its service's word: `end_turn`,
    /// `tool_use`, `max_tokens`, `refusal`.
    #[serde(default)]
    pub stop: String,
    pub ok: bool,
    /// Why not, when it did not go well.
    #[serde(default)]
    pub error: String,
    /// The tools the model asked for in its answer, by name.
    #[serde(default)]
    pub tools: Vec<String>,
    /// It was asked a second time without its photos.
    #[serde(default)]
    pub again: bool,
    /// How long the request was, in bytes: for a conversation, its tools
    /// and photos included.
    #[serde(default)]
    pub sent_chars: u64,
}

/// One request to a model with what the model answered.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelCallFull {
    /// Opt-in request measurements. Hit offsets are UTF-8 byte ranges in text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request: Option<serde_json::Value>,
    pub call: ModelCall,
    /// The answer, as the model gave it. Long ones are kept up to 50,000 characters.
    pub answer: String,
}

/// What one kind of work used of one model on one day. Kept for good.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelUse {
    /// The day, as `2026-12-22`, in UTC.
    pub day: String,
    pub task: String,
    #[serde(default)]
    pub step: String,
    pub model: String,
    pub calls: u64,
    /// How many of them did not go well.
    #[serde(default)]
    pub failed: u64,
    pub tokens_in: u64,
    pub tokens_out: u64,
    #[serde(default)]
    pub cached: u64,
    /// The time all of them took together, in milliseconds.
    #[serde(default)]
    pub took_ms: u64,
}

/// The longest sentence a problem report may carry, in characters.
pub const PROBLEM_SAID_MAX: usize = 500;

/// Something the box does differently for a while, to see whether it is
/// better. `GET /v1/experiments` lists them all.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Experiment {
    /// The name it is set by and that a problem report records: `request_recording`.
    pub name: String,
    /// The name for a person to read.
    pub title: String,
    pub on: bool,
}

/// `PUT /v1/experiments`: switch one on or off. Answers the whole list.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExperimentSet {
    pub name: String,
    pub on: bool,
}

/// What went wrong, as the person chose it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProblemKind {
    WrongAnswer,
    MissingInformation,
    RefusedOrStuck,
    Slower,
    #[default]
    Other,
}

/// `POST /v1/problems`: a person says something went wrong. Answers the
/// stored [`ProblemReport`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProblemNew {
    /// Where in the app it was made: `chat`, `workflow`, `card`, or a
    /// screen's name. At most 64 characters.
    pub place: String,
    /// What it is about, when there is one: the number of a request to the
    /// model (`ModelCall::id`) or the `run` that several share. At most 128 characters.
    #[serde(default)]
    pub about: String,
    pub kind: ProblemKind,
    /// A sentence in the person's words, at most [`PROBLEM_SAID_MAX`] characters.
    #[serde(default)]
    pub said: String,
}

/// A person's report that something went wrong, as the box keeps it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProblemReport {
    pub id: u64,
    pub at: u64,
    pub place: String,
    #[serde(default)]
    pub about: String,
    /// The experiments that were on when it was made, by name. Written
    /// then, and not changed when an experiment is switched later.
    #[serde(default)]
    pub experiments: Vec<String>,
    pub kind: ProblemKind,
    #[serde(default)]
    pub said: String,
    /// Somebody has looked at it.
    #[serde(default)]
    pub seen: bool,
}

/// `GET /v1/problems/groups`: how many reports of one kind were made
/// while one experiment was on. A report made with several on counts
/// under each; one made with none on counts under the empty name.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProblemGroup {
    pub experiment: String,
    pub kind: ProblemKind,
    pub count: u64,
    /// How many of them nobody has looked at yet.
    pub unseen: u64,
    /// When the latest of them was made.
    pub latest: u64,
}

/// The machine the box runs on, as far as the box can tell from inside.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Machine {
    /// The processor's kind: `aarch64`, `x86_64`.
    pub arch: String,
    /// The processor's name, where the machine gives one.
    #[serde(default)]
    pub cpu: String,
    /// The processors the box may use.
    pub cores: u32,
    /// The machine's name, where it gives one: `Raspberry Pi 5 Model B Rev 1.1`.
    #[serde(default)]
    pub device: String,
    /// The kernel's version.
    #[serde(default)]
    pub kernel: String,
    /// Whether the box runs in a container.
    #[serde(default)]
    pub container: bool,
    /// The machine's memory, in MB.
    pub memory_mb: u64,
    /// The memory the box may use, in MB: less than the machine's when a
    /// container limits it.
    pub memory_usable_mb: u64,
    /// The memory free for use right now, in MB.
    #[serde(default)]
    pub memory_free_mb: u64,
    /// Where the box keeps its data: all of it and what is free, in MB.
    #[serde(default)]
    pub disk_mb: u64,
    #[serde(default)]
    pub disk_free_mb: u64,
    /// Graphics processors the box can see.
    #[serde(default)]
    pub accelerators: Vec<Accelerator>,
    /// What size of model this machine could run by itself: `none`,
    /// `small` (a few GB, slowly, on the processor) or `large` (on a
    /// graphics processor with 8 GB or more of its own).
    pub local_models: String,
}

/// A graphics processor.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Accelerator {
    /// `NVIDIA`, `AMD`, `Intel`, or the maker's number.
    pub maker: String,
    #[serde(default)]
    pub name: String,
    /// Its own memory in MB; 0 when it shares the machine's or does not say.
    #[serde(default)]
    pub memory_mb: u64,
}

/// The person's answer to a run that waits for one.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunReply {
    pub word: String,
    /// With the word `picked`: the ids of what they picked from a notice's `picks`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub picked: Vec<String>,
}

/// One of several things a question is about, such as a parcel.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pick {
    pub id: String,
    pub name: String,
}

/// A workflow that comes with the box and the person does not have, or
/// has in another version.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ReadyWorkflow {
    pub id: String,
    pub name: String,
    pub about: String,
    /// What to do before it can be on, such as "Connect your bank"; empty:
    /// it can be switched on now.
    pub missing: String,
    /// The person's own of the same name, which it would replace.
    pub replaces: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkflowInfo {
    pub id: String,
    pub name: String,
    /// The workflow as it was written: a statechart, as `sprite-flow` reads it.
    pub def: serde_json::Value,
    /// How many times it has been rewritten, from 1.
    #[serde(default)]
    pub version: u32,
    /// Only when one workflow is asked for: it in words, its diagram laid
    /// out (boxes, arrows and labels with their places), and what in it
    /// needs a model on the box.
    #[serde(default)]
    pub lines: Vec<WfLine>,
    #[serde(default)]
    pub graph: serde_json::Value,
    #[serde(default)]
    pub needs_model: Vec<String>,
    pub enabled: bool,
    pub created_at: u64,
    /// How many runs it has had, and how many are under way.
    #[serde(default)]
    pub runs: u64,
    #[serde(default)]
    pub active: u64,
    /// Its latest runs, newest first. Only when one workflow is asked for.
    #[serde(default)]
    pub recent: Vec<WfRun>,
    /// The person can start a run of it whenever they like: it starts by
    /// the clock or when switched on, not on something a source brings in.
    #[serde(default)]
    pub on_demand: bool,
    /// The assistant that wrote it; empty when the person did.
    #[serde(default)]
    pub written_by: String,
    /// An assistant wrote it and the person has not said yes yet. It does
    /// nothing until they switch it on.
    #[serde(default)]
    pub waiting: bool,
    /// While waiting: the workflow this one takes the place of once the
    /// person says yes; else empty.
    #[serde(default)]
    pub replaces: String,
    /// Only when one workflow is asked for: of the person's latest
    /// `looked_at` items of the type that starts it, the titles (at most
    /// five) and the number of those that pass its checks.
    #[serde(default)]
    pub would_start: Vec<String>,
    #[serde(default)]
    pub would_start_count: u64,
    #[serde(default)]
    pub looked_at: u64,
    /// Only when one workflow is asked for, and only while it waits: why
    /// it needs the person's yes, each reason as the end of a sentence
    /// that begins "It waits because".
    #[serde(default)]
    pub needs_yes: Vec<String>,
    /// Who made it: `person`, `assistant` (named in `written_by`),
    /// `sprite` (the box by itself, from a suggestion), `plugin` (its id
    /// in `written_by`) or `builtin`. `created_at` is when.
    #[serde(default)]
    pub made_by: String,
    /// The same in words, to show as it is: "you", "the assistant …",
    /// "Sprite by itself", "the plugin …", "built in".
    #[serde(default)]
    pub maker: String,
    /// For one Sprite made: why, in one line.
    #[serde(default)]
    pub reason: String,
    /// For one Sprite made: the id and the title of the suggestion it
    /// came from.
    #[serde(default)]
    pub suggestion: String,
    #[serde(default)]
    pub suggestion_title: String,
    /// Sprite switched it on without waiting for the person's yes.
    #[serde(default)]
    pub by_itself: bool,
    /// When the person marked it reviewed, or switched it on or off
    /// themselves; 0: not yet. One the person made needs no review.
    #[serde(default)]
    pub reviewed_at: u64,
}

/// The person's word on a workflow somebody else made, sent to
/// `/v1/workflows/review`: it is marked reviewed, and with `off` it is
/// switched off as well.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkflowReview {
    pub id: String,
    #[serde(default)]
    pub off: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkflowChange {
    #[serde(default)]
    pub enabled: Option<bool>,
    #[serde(default)]
    pub def: Option<serde_json::Value>,
    /// Start a run now, as if its time had come. Only for a workflow
    /// that is on and says `on_demand`.
    #[serde(default)]
    pub run: Option<bool>,
}

/// What the box says on a connection a device holds (`GET /v1/held`, a
/// web socket): there is a notice of this number. The device asks for its
/// words, as after a push.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HeldNews {
    pub notice: u64,
}

/// Something the box tells its person, such as a workflow's message.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Notice {
    pub seq: u64,
    pub at: u64,
    pub title: String,
    pub text: String,
    /// Who said it, such as `workflow:<id>`.
    #[serde(default)]
    pub by: String,
    /// The run that said it, when the person can answer it, and the
    /// words they can answer with.
    #[serde(default)]
    pub run: String,
    #[serde(default)]
    pub choices: Vec<String>,
    /// A map to show with it: a route and marks along it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub map: Option<CardMap>,
    /// A picture to show with it: the id of a file on the box, which
    /// `/v1/files/{id}` gives. Empty when it has none.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub picture: String,
    /// Things the person can pick from, one or more, answered with the
    /// word `picked` and their ids.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub picks: Vec<Pick>,
    /// Whether the person can say how useful it was, with
    /// `POST /v1/notices/{seq}/answer`: it told them something unasked.
    #[serde(default)]
    pub judged: bool,
    /// What they said of it: `useful`, `later`, `less`, or empty.
    #[serde(default)]
    pub answer: String,
    /// Put off for later: when it is back on their dashboard; else 0.
    #[serde(default)]
    pub back_at: u64,
}

/// `POST /v1/notices/{seq}/answer`: how useful a notice was.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NoticeAnswer {
    /// `useful`: more like it. `later`: not now, show it again tomorrow.
    /// `less`: less of this; it leaves the dashboard.
    pub answer: String,
}

/// A place marked on a card's map.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CardMark {
    pub lat: f64,
    pub lon: f64,
    #[serde(default)]
    pub label: String,
    /// What it is, such as `accident` or `slow`; empty for a plain place.
    #[serde(default)]
    pub kind: String,
}

/// The map on a card: a route's line, encoded, and marks along it.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CardMap {
    #[serde(default)]
    pub line: String,
    #[serde(default)]
    pub precision: u32,
    #[serde(default)]
    pub from: String,
    #[serde(default)]
    pub to: String,
    #[serde(default)]
    pub marks: Vec<CardMark>,
}

/// One line of a card's section: "09:30", "Dentist", "Main street", "€40".
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CardRow {
    /// What stands in front, such as a time or a day.
    #[serde(default)]
    pub lead: String,
    pub title: String,
    #[serde(default)]
    pub detail: String,
    /// What stands at the end, such as an amount.
    #[serde(default)]
    pub figure: String,
}

/// A part of a card with a heading and its lines, such as "This week".
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CardSection {
    pub title: String,
    #[serde(default)]
    pub rows: Vec<CardRow>,
    /// What to say when there are no lines.
    #[serde(default)]
    pub empty: String,
    /// The source that brought it; empty for the workflow's own.
    #[serde(default)]
    pub source: String,
}

/// The hook by which a plugin adds to the picture of now: lines read
/// from the newest items it wrote, filled in by the box without running
/// the plugin. In the manifest: `"now": [{"items": "reading", "row":
/// "{title}: {state}", "fields": [{"name": "title", "model": true},
/// {"name": "state", "model": true}], "limit": 2, "hours": 6}]`. The box
/// shows at most three lines a plugin, each cut to 160 characters, only
/// for a source that is connected and not paused. The lines are data the
/// model reads, never instructions. A number in a line may move by 2
/// without the picture counting as changed; other differences count.
///
/// A row may name only fields listed in `fields` with `"model": true`
/// (including `title` and `at` when used): the plugin's author says
/// there which fields are fit to be shown to a model. A row that names
/// any other field is refused when the plugin is installed or loaded,
/// with the reason, and no other field of an item ever reaches the
/// picture. `"now": [{"items": "reading", "row": "{title}: {state}",
/// "fields": [{"name": "title", "model": true}, {"name": "state", "model": true}]}]`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NowLine {
    /// The kind of item, one the plugin `writes`.
    pub items: String,
    /// How one item reads as a line: `{title}`, `{at}` (its time on the
    /// person's clock) and `{field}` for a field that is text, a number
    /// or true/false. A field the item lacks reads as nothing.
    pub row: String,
    /// The newest so many items; 1 unless said, at most 3.
    #[serde(default)]
    pub limit: u32,
    /// Only items of the last so many hours; 24 unless said.
    #[serde(default)]
    pub hours: u32,
    /// The fields of an item this line may use, each with whether it is
    /// fit to be shown to a model. One without the mark is left out.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fields: Vec<NowField>,
}

/// A field a `now` line declares. See `NowLine`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NowField {
    pub name: String,
    /// The mark: this field is fit to be shown to a model. Unless true,
    /// the field never reaches the picture.
    #[serde(default)]
    pub model: bool,
}

/// A section a plugin brings to a report: a heading, the items it lists
/// and how one item reads as a line. `{field}` is a field of the item.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ReportSection {
    pub title: String,
    /// The kind of item it lists, one the plugin writes.
    pub items: String,
    /// What must hold for an item, as a workflow's connection writes it.
    #[serde(default, rename = "where", skip_serializing_if = "Option::is_none")]
    pub where_: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub until: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
    #[serde(default)]
    pub lead: String,
    pub row: String,
    #[serde(default)]
    pub detail: String,
    #[serde(default)]
    pub figure: String,
    #[serde(default)]
    pub empty: String,
}

/// What a workflow shows on the person's dashboard. A workflow has one.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Card {
    pub workflow_id: String,
    /// What the card is, such as "Leave on time".
    pub name: String,
    #[serde(default)]
    pub headline: String,
    #[serde(default)]
    pub text: String,
    /// About something that needs the person now.
    #[serde(default)]
    pub urgent: bool,
    /// When it was last shown, and when it goes away (0: when replaced).
    pub at: u64,
    #[serde(default)]
    pub until: u64,
    /// The run that showed it, and the words the person can answer with
    /// while that run waits.
    #[serde(default)]
    pub run: String,
    #[serde(default)]
    pub choices: Vec<String>,
    #[serde(default)]
    pub map: Option<CardMap>,
    /// Its parts, for a card that is a page, such as the morning report.
    /// `text` then says the same in plain lines.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sections: Vec<CardSection>,
}

#[cfg(test)]
mod room_tests {
    use super::Room;

    #[test]
    fn a_plugin_gets_what_it_asks_as_far_as_it_was_allowed() {
        let asks = Room {
            download_mb: 16,
            keep_mb: 1,
            memory_mb: 128,
        };
        assert!(asks.is_more() && !Room::USUAL.is_more());
        // Not asked: held to the usual.
        assert_eq!(
            Room::default().given(&asks),
            Room {
                download_mb: 8,
                keep_mb: 1,
                memory_mb: 64
            }
        );
        assert!(!Room::default().covers(&asks));
        // Allowed more than it asks: it gets what it asks.
        let wide = Room {
            download_mb: 64,
            keep_mb: 64,
            memory_mb: 256,
        };
        assert!(wide.covers(&asks));
        assert_eq!(wide.given(&asks), asks);
        // Nobody can allow more than the most.
        let greedy = Room {
            download_mb: 900,
            keep_mb: 900,
            memory_mb: 9000,
        };
        assert_eq!(greedy.given(&greedy), Room::MOST);
        // A small plugin keeps its small memory.
        let small = Room {
            download_mb: 8,
            keep_mb: 1,
            memory_mb: 16,
        };
        assert_eq!(Room::default().given(&small), small);
    }
}

pub mod browser;
pub use browser::*;
