//! The `/v1/` device API between a Sprite box and its apps.
//!
//! Every request after claiming is signed with the device's Ed25519 key.
//! The box address and its certificate fingerprint come from the claim link
//! or QR code, and the app pins that certificate.

pub mod seal;
pub mod update;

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
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Locked {
    pub state: BoxState,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NoteSummary {
    pub id: String,
    /// `note`, `task` or `list_item`.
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
    pub detail: String,
    pub ok: bool,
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

impl ConnectorInfo {
    /// The grant an assistant needs to use this connector.
    pub fn grant(&self) -> String {
        format!("plugin:{}", self.id)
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
}

/// Something a connector can do when asked, such as send a message.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ActionInfo {
    pub name: String,
    pub about: String,
    /// `always`: the person approves each one in the app.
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
    #[serde(default)]
    pub actions: Vec<ActionInfo>,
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
    #[serde(default)]
    pub log: Vec<LogLine>,
}

/// `{"paused": true}`, `{"paused": false}` or `{"refresh": true}`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SourceChange {
    #[serde(default)]
    pub paused: Option<bool>,
    #[serde(default)]
    pub refresh: bool,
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

/// One check on an input, such as "arrived is Gym". `field` is `title`,
/// `text` or a field of the item.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WfCheck {
    pub field: String,
    /// `is`, `is_not`, `contains`, `has` (not empty), `above`, `below`.
    pub op: String,
    #[serde(default)]
    pub value: String,
}

/// The input a state waits for.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WfInput {
    /// `item`: a new item of a type arrives. `time`: an amount of time passes.
    pub on: String,
    /// For `item`: the type, such as `location` or `email`.
    #[serde(default)]
    pub kind: String,
    /// For `item`: all must hold.
    #[serde(default)]
    pub checks: Vec<WfCheck>,
    /// For `time`: how long to wait.
    #[serde(default)]
    pub after_secs: u64,
    /// For `item` inside a run: give up after this long and leave by
    /// `otherwise`. 0 waits for ever. For the first state: ignore items
    /// dated longer ago than this; 0 means an hour.
    #[serde(default)]
    pub within_secs: u64,
}

/// What entering a state does. Text may hold `{title}`, `{text}` and
/// `{field}` of the item that started the run.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WfAction {
    /// `notify`: tell the person on their phone. `note`: write a note.
    pub act: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub text: String,
}

/// A state does something on entry (or nothing), then waits for one input
/// (or none) and moves on.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WfState {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub does: Option<WfAction>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub waits: Option<WfInput>,
    /// The state that follows; empty ends the run.
    #[serde(default)]
    pub then: String,
    /// The state that follows when the input did not come in time.
    #[serde(default)]
    pub otherwise: String,
}

/// A workflow as a person or an assistant writes it. Its first state waits
/// for an item; each item that passes its checks starts one run.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkflowDef {
    pub name: String,
    pub start: String,
    pub states: Vec<WfState>,
}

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
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkflowInfo {
    pub id: String,
    #[serde(flatten)]
    pub def: WorkflowDef,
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
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkflowChange {
    #[serde(default)]
    pub enabled: Option<bool>,
    #[serde(default)]
    pub def: Option<WorkflowDef>,
}

/// Something the box tells its person, such as a workflow's message.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Notice {
    pub seq: u64,
    pub at: u64,
    pub title: String,
    pub text: String,
    /// Who said it, such as `workflow:<id>`.
    #[serde(default)]
    pub by: String,
}

impl WorkflowDef {
    pub fn state(&self, id: &str) -> Option<&WfState> {
        self.states.iter().find(|s| s.id == id)
    }

    /// Whether the box can run this, or why not.
    pub fn check(&self) -> Result<(), String> {
        if self.name.trim().is_empty() || self.name.len() > 120 {
            return Err("a workflow needs a short name".into());
        }
        if self.states.is_empty() || self.states.len() > 30 {
            return Err("a workflow has 1 to 30 states".into());
        }
        for (i, state) in self.states.iter().enumerate() {
            if state.id.is_empty() || state.id.len() > 40 || self.states[..i].iter().any(|s| s.id == state.id) {
                return Err(format!("state {} needs a short id of its own", i + 1));
            }
            for next in [&state.then, &state.otherwise] {
                if !next.is_empty() && self.state(next).is_none() {
                    return Err(format!("state {} leads to {next}, which is not a state", state.id));
                }
            }
            if let Some(input) = &state.waits {
                match input.on.as_str() {
                    "item" if input.kind.is_empty() => return Err(format!("state {} waits for an item of no type", state.id)),
                    "item" => {}
                    "time" if input.after_secs == 0 => return Err(format!("state {} waits for no time", state.id)),
                    "time" => {}
                    other => return Err(format!("state {} waits on {other}; it is item or time", state.id)),
                }
                for check in &input.checks {
                    if check.field.is_empty() || !matches!(check.op.as_str(), "is" | "is_not" | "contains" | "has" | "above" | "below") {
                        return Err(format!("state {} has a check the box does not know", state.id));
                    }
                }
            }
            if let Some(action) = &state.does {
                if !matches!(action.act.as_str(), "notify" | "note") {
                    return Err(format!("state {} does {}; it is notify or note", state.id, action.act));
                }
                if action.title.trim().is_empty() {
                    return Err(format!("state {} needs a title for what it writes", state.id));
                }
            }
        }
        match self.state(&self.start).and_then(|s| s.waits.as_ref()) {
            Some(input) if input.on == "item" => {}
            _ => return Err("the first state waits for an item".into()),
        }
        if self.state(&self.start).is_some_and(|s| s.does.is_some()) {
            return Err("the first state only waits; what it leads to does things".into());
        }
        Ok(())
    }
}
