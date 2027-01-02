//! The `/v1/` device API. Every call after claiming is signed by a paired
//! device; data calls answer 423 while that person's data is locked.

use std::sync::Arc;
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post, put};
use axum::{Json, Router};
use serde::Deserialize;
use sprite_proto::backup::{BackupInfo, BackupStarted, RestoreRequest, RestoreResponse};
use sprite_proto::*;

use crate::hub::{ClaimError, Device, Hub};
use crate::lease::LeaseError;
use crate::now;
use crate::store::Store;

pub struct ApiErr(StatusCode, serde_json::Value);

impl ApiErr {
    fn new(code: StatusCode, msg: impl Into<String>) -> Self {
        ApiErr(code, serde_json::json!({ "error": msg.into() }))
    }
    fn bad(msg: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, msg)
    }
    /// For a device that waits for one of its person's other devices to
    /// allow it: not "removed", which is 401.
    fn waiting() -> Self {
        ApiErr(
            StatusCode::FORBIDDEN,
            serde_json::json!({ "state": STATE_WAITING, "error": "this device waits for one of your other devices to allow it" }),
        )
    }
    fn locked() -> Self {
        ApiErr(StatusCode::LOCKED, serde_json::json!({ "state": "locked" }))
    }
}

impl IntoResponse for ApiErr {
    fn into_response(self) -> Response {
        (self.0, Json(self.1)).into_response()
    }
}

impl From<anyhow::Error> for ApiErr {
    fn from(e: anyhow::Error) -> Self {
        ApiErr::bad(e.to_string())
    }
}

type Res<T> = Result<Json<T>, ApiErr>;

pub fn router(hub: Arc<Hub>) -> Router {
    Router::new()
        .route("/v1/info", get(info))
        .route("/v1/claim", post(claim))
        .route("/v1/restore", post(restore))
        .route("/v1/backup", get(backup).put(backup_start).post(backup_now).delete(backup_stop))
        .route("/v1/status", get(status))
        .route("/v1/unlock", post(unlock))
        .route("/v1/lock", post(lock))
        .route("/v1/lease", get(lease_state).post(lease_make).delete(lease_drop))
        .route("/v1/lease/answer", post(lease_answer))
        .route("/v1/push", put(push_target))
        .route("/v1/held", get(held))
        .route("/v1/devices", get(devices))
        .route("/v1/devices/join", post(device_join))
        .route("/v1/devices/{id}", put(device_rename).delete(device_remove))
        .route("/v1/devices/{id}/allow", post(device_allow))
        .route("/v1/devices/{id}/refuse", post(device_refuse))
        .route("/v1/enrol", post(enrol))
        .route("/v1/keys", get(keys_once))
        .route("/v1/person/key", put(person_key_set).delete(person_key_clear))
        .route("/v1/person/ask", get(ask_first).put(ask_first_set))
        .route("/v1/update", get(update_state).post(update))
        .route("/v1/notes", get(notes))
        .route("/v1/notes/{id}/sync", post(note_sync))
        .route("/v1/notes/{id}/archive", post(note_archive))
        .route("/v1/changes", get(changes))
        .route("/v1/agents", get(agents).post(agent_create))
        .route("/v1/agents/{id}", delete(agent_revoke).put(agent_grants))
        .route("/v1/connectors", get(connectors))
        .route("/v1/plugins", get(plugins))
        .route(
            "/v1/plugins/{id}",
            post(plugin_install)
                .delete(plugin_remove)
                .put(plugin_install_files)
                .layer(axum::extract::DefaultBodyLimit::max(crate::plugins::FILES_MOST)),
        )
        .route("/v1/sources", get(sources).post(source_add))
        .route("/v1/sources/{id}", get(source).post(source_change).delete(source_remove))
        .route("/v1/sources/{id}/items", get(source_items).post(source_feed))
        .route("/v1/approvals", get(approvals))
        .route("/v1/approvals/{id}", post(approval_answer))
        .route("/v1/workflows", get(workflows).post(workflow_add))
        .route("/v1/workflows/review", get(workflows_review).post(workflow_review))
        .route("/v1/workflows/ready", get(workflows_ready))
        .route("/v1/workflows/ready/{id}", post(workflow_ready_on))
        .route("/v1/workflows/{id}", get(workflow).post(workflow_change).delete(workflow_remove))
        .route("/v1/runs/{id}/reply", post(run_reply))
        .route("/v1/zone", put(zone))
        .route("/v1/model", get(model).put(model_set).delete(model_clear))
        .route("/v1/records", get(records))
        .route("/v1/ask", post(ask))
        .route("/v1/fill", post(fill))
        .route("/v1/browser/next", get(browser_next))
        .route("/v1/browser/done", post(browser_done))
        .route("/v1/browser/session", post(browser_control))
        .route("/v1/browser/sites", get(browser_sites).put(browser_sites_set))
        .route("/v1/browser/steps", get(browser_steps))
        .route("/v1/browser/steps/{id}/shot", get(browser_shot))
        .route("/v1/chat", get(chat).post(chat_say).delete(chat_clear))
        .route("/v1/chat/stop", post(chat_stop))
        .route("/v1/voice", get(voice).put(voice_set))
        .route("/v1/voice/info", get(voice_info))
        .route(
            "/v1/files",
            // Room for the file as text, and for what was heard in a voice note.
            post(file_add).layer(axum::extract::DefaultBodyLimit::max(crate::files::MOST * 4 / 3 + 65_536)),
        )
        .route("/v1/files/{id}", get(file_get))
        .route("/v1/threads", get(threads).post(thread_new).put(thread_set))
        .route("/v1/done", get(done))
        .route("/v1/done/{id}/undo", post(done_undo))
        .route("/v1/rounds", get(rounds).put(rounds_set))
        .route("/v1/rounds/now", post(round_now))
        .route("/v1/decisions", get(decisions))
        .route("/v1/people", get(people))
        .route("/v1/people/{id}", get(person))
        .route("/v1/people/{id}/note", post(person_note))
        .route("/v1/mind", get(mind))
        .route("/v1/mind/{id}", post(mind_answer).delete(mind_put_away))
        .route("/v1/mind/{id}/later", post(mind_later))
        .route("/v1/goals", get(goals))
        .route("/v1/goals/{id}", get(goal).post(goal_change).delete(goal_stop))
        .route("/v1/calendar/adds", get(calendar_adds).post(calendar_added))
        .route("/v1/todo", get(todo))
        .route("/v1/todo/{id}/done", post(todo_done))
        .route("/v1/contacts", get(contacts).put(contacts_set))
        .route("/v1/views", get(views))
        .route("/v1/views/{id}", get(view).delete(view_remove))
        .route("/v1/notices", get(notices))
        .route("/v1/cards", get(cards))
        .route("/v1/notices/{seq}", get(notice).delete(notice_done))
        .route("/v1/notices/{seq}/answer", post(notice_answer))
        .route("/v1/model/calls", get(model_calls))
        .route("/v1/model/calls/{id}", get(model_call))
        .route("/v1/model/measurements", get(measurements))
        .route("/v1/model/recording", get(recording).put(set_recording))
        .route("/v1/model/use", get(model_use))
        .route("/v1/machine", get(machine))
        .route("/v1/experiments", get(experiments).put(experiment_set))
        .route("/v1/problems", get(problems).post(problem_add))
        .route("/v1/problems/groups", get(problem_groups))
        .route("/v1/problems/{id}/seen", post(problem_seen))
        .route("/v1/access_log", get(access_log))
        .route("/v1/access_log/{id}", get(access_sent))
        .route("/v1/connect", get(connect_state).post(connect_open))
        .route("/v1/connect/{id}", post(connect_answer))
        .with_state(hub)
}

/// Check the device's signature over this exact request, and count it as
/// the person using that device, unless the app says it asks on its own.
fn authed(hub: &Arc<Hub>, method: &Method, uri: &Uri, headers: &HeaderMap, body: &[u8]) -> Result<Device, ApiErr> {
    let device = signed(hub, method, uri, headers, body)?;
    if !headers.contains_key(H_OWN) {
        hub.device_used(&device.device_id);
    }
    Ok(device)
}

/// Check the device's signature over this exact request. For the requests
/// a device makes on its own after a push, which say nothing about whether
/// a person is using it.
fn signed(hub: &Hub, method: &Method, uri: &Uri, headers: &HeaderMap, body: &[u8]) -> Result<Device, ApiErr> {
    let denied = || ApiErr::new(StatusCode::UNAUTHORIZED, "this request is not signed by a paired device");
    let header = |name: &str| headers.get(name).and_then(|v| v.to_str().ok()).ok_or_else(denied);
    let device_id = header(H_DEVICE)?;
    let time: u64 = header(H_TIME)?.parse().map_err(|_| denied())?;
    let sig = header(H_SIG)?;
    if time.abs_diff(now()) > MAX_SKEW_SECS {
        return Err(ApiErr::new(StatusCode::UNAUTHORIZED, "the request's time is too far from the box's clock"));
    }
    hub.waiting_sweep();
    let path = uri.path_and_query().map(|p| p.as_str()).unwrap_or(uri.path());
    let Some(device) = hub.device(device_id)? else {
        // A device that waits for a yes is told so, once it has shown the
        // request is its own. Nothing it asks for is done.
        let waiting = hub.device_waiting(device_id).ok_or_else(denied)?;
        verify_request(&waiting.public_key, method.as_str(), path, time, body, sig).map_err(|_| denied())?;
        return Err(ApiErr::waiting());
    };
    verify_request(&device.public_key, method.as_str(), path, time, body, sig).map_err(|_| denied())?;
    Ok(device)
}

fn store_for(hub: &Hub, device: &Device) -> Result<Arc<Store>, ApiErr> {
    hub.store(&device.person_id).ok_or_else(ApiErr::locked)
}

fn parse<T: serde::de::DeserializeOwned>(body: &[u8]) -> Result<T, ApiErr> {
    serde_json::from_slice(body).map_err(|e| ApiErr::bad(format!("bad request body: {e}")))
}

fn decode(field: &str, value: &str) -> Result<Vec<u8>, ApiErr> {
    if value.is_empty() {
        return Ok(Vec::new());
    }
    unb64(value).map_err(|_| ApiErr::bad(format!("{field} is not base64")))
}

async fn info(State(hub): State<Arc<Hub>>) -> Json<Info> {
    Json(Info {
        product: "sprite".into(),
        version: crate::update::running_version(),
        api: API_VERSION,
        box_id: hub.box_id.clone(),
        claimed: hub.claimed(),
        cert_pem: hub.cert_pem.clone(),
    })
}

async fn claim(State(hub): State<Arc<Hub>>, body: Bytes) -> Res<ClaimResponse> {
    let req: ClaimRequest = parse(&body)?;
    let done = hub.claim(&req)?;
    println!("sprited: claimed. The first device is paired and its person is the admin.");
    Ok(Json(done))
}

impl From<ClaimError> for ApiErr {
    fn from(e: ClaimError) -> Self {
        match e {
            ClaimError::AlreadyClaimed => ApiErr::new(StatusCode::CONFLICT, "this Sprite is already claimed"),
            ClaimError::Paused { seconds } => ApiErr::new(
                StatusCode::TOO_MANY_REQUESTS,
                format!("too many wrong codes; try again in {} minutes", seconds.div_ceil(60)),
            ),
            ClaimError::WrongCode => ApiErr::new(StatusCode::FORBIDDEN, "wrong claim code"),
            ClaimError::Expired => ApiErr::new(StatusCode::FORBIDDEN, "the claim code has expired; restart Sprite for a new one"),
            ClaimError::Bad(msg) => ApiErr::bad(msg),
            ClaimError::Other(e) => ApiErr::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
        }
    }
}

/// Fill this unclaimed box from a backup, then start again as that box.
async fn restore(State(hub): State<Arc<Hub>>, body: Bytes) -> Res<RestoreResponse> {
    let req: RestoreRequest = parse(&body)?;
    let done = hub.restore(&req).await?;
    if req.confirms && !req.have {
        return Ok(Json(done));
    }
    println!("sprited: a backup is ready; starting again to become that box.");
    tokio::spawn(async {
        // Time for the answer to reach the phone. Whatever runs `sprited`
        // starts it again.
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        unsafe { libc::raise(libc::SIGTERM) };
    });
    Ok(Json(done))
}

/// The store of the person who set this Sprite up: backups are theirs.
fn backup_store(hub: &Hub, device: &Device) -> Result<Arc<Store>, ApiErr> {
    if hub.role(&device.person_id) != "admin" {
        return Err(ApiErr::new(
            StatusCode::FORBIDDEN,
            "only the person who set this Sprite up may see to its backups",
        ));
    }
    store_for(hub, device)
}

async fn backup(State(hub): State<Arc<Hub>>, method: Method, uri: Uri, headers: HeaderMap) -> Res<BackupInfo> {
    let device = authed(&hub, &method, &uri, &headers, b"")?;
    Ok(Json(hub.backup_info(&*backup_store(&hub, &device)?)))
}

async fn backup_start(State(hub): State<Arc<Hub>>, method: Method, uri: Uri, headers: HeaderMap, body: Bytes) -> Res<BackupStarted> {
    let device = authed(&hub, &method, &uri, &headers, &body)?;
    let store = backup_store(&hub, &device)?;
    Ok(Json(hub.backup_start(&device.person_id, &store, &parse(&body)?).await?))
}

async fn backup_now(State(hub): State<Arc<Hub>>, method: Method, uri: Uri, headers: HeaderMap, body: Bytes) -> Res<BackupInfo> {
    let device = authed(&hub, &method, &uri, &headers, &body)?;
    let store = backup_store(&hub, &device)?;
    let info = hub.backup_info(&store);
    if !info.on {
        return Err(ApiErr::bad("backups are off"));
    }
    if !info.running {
        hub.backup_soon(&device.person_id, &store);
    }
    Ok(Json(BackupInfo { running: true, ..info }))
}

async fn backup_stop(State(hub): State<Arc<Hub>>, method: Method, uri: Uri, headers: HeaderMap, body: Bytes) -> Res<BackupInfo> {
    let device = authed(&hub, &method, &uri, &headers, &body)?;
    let store = backup_store(&hub, &device)?;
    hub.backup_stop(&store)?;
    Ok(Json(hub.backup_info(&store)))
}

async fn status(State(hub): State<Arc<Hub>>, method: Method, uri: Uri, headers: HeaderMap) -> Res<Status> {
    let device = authed(&hub, &method, &uri, &headers, b"")?;
    let person_name = match hub.store(&device.person_id) {
        Some(store) => store.meta("name")?.unwrap_or_default(),
        None => String::new(),
    };
    Ok(Json(Status {
        state: hub.state(&device.person_id),
        box_id: hub.box_id.clone(),
        version: crate::update::running_version(),
        role: hub.role(&device.person_id),
        person_key: !hub.person_key(&device.person_id).is_empty(),
        ask_first: hub.ask_first(&device.person_id)?,
        person_id: device.person_id,
        person_name,
    }))
}

async fn unlock(State(hub): State<Arc<Hub>>, method: Method, uri: Uri, headers: HeaderMap, body: Bytes) -> Res<Locked> {
    let device = authed(&hub, &method, &uri, &headers, &body)?;
    let req: UnlockRequest = parse(&body)?;
    let data_key = decode("data_key", &req.data_key)?;
    let household_key = match &req.household_key {
        Some(k) => Some(decode("household_key", k)?),
        None => None,
    };
    hub.unlock(&device.person_id, &data_key, household_key.as_deref())
        .map_err(|_| ApiErr::new(StatusCode::FORBIDDEN, "that key does not open this person's data"))?;
    Ok(Json(Locked { state: BoxState::Ready }))
}

async fn lock(State(hub): State<Arc<Hub>>, method: Method, uri: Uri, headers: HeaderMap, body: Bytes) -> Res<Locked> {
    let device = authed(&hub, &method, &uri, &headers, &body)?;
    hub.lock(&device.person_id);
    Ok(Json(Locked { state: BoxState::Locked }))
}

impl From<LeaseError> for ApiErr {
    fn from(e: LeaseError) -> Self {
        match e {
            LeaseError::Restarted => ApiErr::new(StatusCode::CONFLICT, "the box has restarted since; ask for its lease state again"),
            LeaseError::NoLease => ApiErr::new(StatusCode::GONE, "this device has no lease on this box"),
            LeaseError::WrongKey => ApiErr::new(StatusCode::FORBIDDEN, "that lease key does not open this person's data"),
            LeaseError::Locked => ApiErr::locked(),
            LeaseError::Bad(msg) => ApiErr::bad(msg),
        }
    }
}

async fn lease_state(State(hub): State<Arc<Hub>>, method: Method, uri: Uri, headers: HeaderMap) -> Res<LeaseState> {
    let device = signed(&hub, &method, &uri, &headers, b"")?;
    Ok(Json(hub.lease_state(&device)))
}

/// Make or renew this device's lease, while its person's data is open.
async fn lease_make(State(hub): State<Arc<Hub>>, method: Method, uri: Uri, headers: HeaderMap, body: Bytes) -> Res<LeaseMade> {
    let device = signed(&hub, &method, &uri, &headers, &body)?;
    let req: LeaseRequest = parse(&body)?;
    // The phone remembers where the box was when the lease was made.
    crate::push::refresh_net(&hub).await;
    Ok(Json(hub.lease_make(&device, &req)?))
}

/// Unlock with a lease. This is the call a phone makes in the background.
async fn lease_answer(State(hub): State<Arc<Hub>>, method: Method, uri: Uri, headers: HeaderMap, body: Bytes) -> Res<LeaseMade> {
    let device = signed(&hub, &method, &uri, &headers, &body)?;
    let req: LeaseRequest = parse(&body)?;
    let made = hub.lease_answer(&device, &req)?;
    println!("sprited: unlocked by a leased device.");
    Ok(Json(made))
}

/// The person's own devices and when each was last used. Names are in the
/// person's store, so a locked box gives them empty.
async fn devices(State(hub): State<Arc<Hub>>, method: Method, uri: Uri, headers: HeaderMap) -> Res<Vec<DeviceInfo>> {
    let device = authed(&hub, &method, &uri, &headers, b"")?;
    let mut devices = hub.devices_of(&device.person_id, &device.device_id);
    if let Some(store) = hub.store(&device.person_id) {
        let names = store.device_names()?;
        for d in &mut devices {
            d.name = names.get(&d.device_id).cloned().unwrap_or_default();
        }
    }
    Ok(Json(devices))
}

/// A code for one more device of this person, made by a device already in.
async fn device_join(State(hub): State<Arc<Hub>>, method: Method, uri: Uri, headers: HeaderMap, body: Bytes) -> Res<JoinCode> {
    let device = authed(&hub, &method, &uri, &headers, &body)?;
    hub.join_code(&device)
        .map(Json)
        .ok_or_else(|| ApiErr::new(StatusCode::UNAUTHORIZED, "this request is not signed by a paired device"))
}

/// Let a new device in. Not signed by a device: the proof of a join code,
/// or the person key's signature, is what counts.
async fn enrol(State(hub): State<Arc<Hub>>, body: Bytes) -> Res<EnrolResponse> {
    use crate::devices::EnrolError;
    let req: EnrolRequest = parse(&body)?;
    match hub.enrol(&req) {
        Ok(done) => Ok(Json(done)),
        Err(EnrolError::Refused) => Err(ApiErr::new(StatusCode::FORBIDDEN, "that does not let a device in")),
        Err(EnrolError::Full) => Err(ApiErr::new(
            StatusCode::CONFLICT,
            "this person has as many devices as Sprite allows; remove one first",
        )),
        Err(EnrolError::Bad(msg)) => Err(ApiErr::bad(msg)),
        Err(EnrolError::Other(e)) => Err(ApiErr::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string())),
    }
}

/// The keys for a device that came in while the data was locked. Once.
async fn keys_once(State(hub): State<Arc<Hub>>, method: Method, uri: Uri, headers: HeaderMap) -> Res<DeviceKeys> {
    use crate::devices::KeysError;
    let device = signed(&hub, &method, &uri, &headers, b"")?;
    match hub.keys_once(&device) {
        Ok(keys) => Ok(Json(keys)),
        Err(KeysError::Locked) => Err(ApiErr::locked()),
        Err(KeysError::Given) => Err(ApiErr::new(StatusCode::GONE, "this device was given its keys already")),
    }
}

#[derive(Deserialize)]
struct RemoveQuery {
    #[serde(default)]
    lost: Option<String>,
}

async fn device_remove(
    State(hub): State<Arc<Hub>>,
    Path(id): Path<String>,
    Query(q): Query<RemoveQuery>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Res<serde_json::Value> {
    let device = authed(&hub, &method, &uri, &headers, &body)?;
    hub.device_remove(&device, &id, q.lost.as_deref() == Some("1"))
        .map_err(|e| ApiErr::new(StatusCode::NOT_FOUND, e.to_string()))?;
    Ok(Json(serde_json::json!({})))
}

async fn device_rename(
    State(hub): State<Arc<Hub>>,
    Path(id): Path<String>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Res<serde_json::Value> {
    let device = authed(&hub, &method, &uri, &headers, &body)?;
    store_for(&hub, &device)?;
    let req: DeviceRename = parse(&body)?;
    hub.device_rename(&device, &id, &req.name)?;
    Ok(Json(serde_json::json!({})))
}

/// Set the person key, so the person's other devices can join through
/// their synced keychain.
async fn person_key_set(State(hub): State<Arc<Hub>>, method: Method, uri: Uri, headers: HeaderMap, body: Bytes) -> Res<serde_json::Value> {
    let device = authed(&hub, &method, &uri, &headers, &body)?;
    let req: PersonKey = parse(&body)?;
    if req.public_key.trim().is_empty() {
        return Err(ApiErr::bad("public_key is empty"));
    }
    hub.person_key_set(&device.person_id, &req.public_key)?;
    Ok(Json(serde_json::json!({})))
}

async fn person_key_clear(State(hub): State<Arc<Hub>>, method: Method, uri: Uri, headers: HeaderMap, body: Bytes) -> Res<serde_json::Value> {
    let device = authed(&hub, &method, &uri, &headers, &body)?;
    hub.person_key_set(&device.person_id, "")?;
    Ok(Json(serde_json::json!({})))
}

/// Whether a device that joins through the person key waits for another
/// device's yes.
async fn ask_first(State(hub): State<Arc<Hub>>, method: Method, uri: Uri, headers: HeaderMap) -> Res<AskFirst> {
    let device = authed(&hub, &method, &uri, &headers, b"")?;
    Ok(Json(AskFirst {
        ask_first: hub.ask_first(&device.person_id)?,
    }))
}

async fn ask_first_set(State(hub): State<Arc<Hub>>, method: Method, uri: Uri, headers: HeaderMap, body: Bytes) -> Res<AskFirst> {
    let device = authed(&hub, &method, &uri, &headers, &body)?;
    let req: AskFirst = parse(&body)?;
    hub.ask_first_set(&device.person_id, req.ask_first)?;
    Ok(Json(req))
}

/// Yes to a device that waits: it is a device like any other from now.
async fn device_allow(
    State(hub): State<Arc<Hub>>,
    Path(id): Path<String>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Res<serde_json::Value> {
    let device = authed(&hub, &method, &uri, &headers, &body)?;
    hub.device_allow(&device, &id).map_err(|e| ApiErr::new(StatusCode::NOT_FOUND, e.to_string()))?;
    Ok(Json(serde_json::json!({})))
}

/// No to a device that waits: it is taken off.
async fn device_refuse(
    State(hub): State<Arc<Hub>>,
    Path(id): Path<String>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Res<serde_json::Value> {
    let device = authed(&hub, &method, &uri, &headers, &body)?;
    hub.device_refuse(&device, &id).map_err(|e| ApiErr::new(StatusCode::NOT_FOUND, e.to_string()))?;
    Ok(Json(serde_json::json!({})))
}

async fn lease_drop(State(hub): State<Arc<Hub>>, method: Method, uri: Uri, headers: HeaderMap, body: Bytes) -> Res<serde_json::Value> {
    let device = authed(&hub, &method, &uri, &headers, &body)?;
    hub.lease_drop(&device.device_id);
    Ok(Json(serde_json::json!({ "leased": false })))
}

async fn push_target(State(hub): State<Arc<Hub>>, method: Method, uri: Uri, headers: HeaderMap, body: Bytes) -> Res<serde_json::Value> {
    let device = authed(&hub, &method, &uri, &headers, &body)?;
    let target: PushTarget = parse(&body)?;
    hub.push_target_set(&device.device_id, &target)?;
    Ok(Json(serde_json::json!({ "saved": true })))
}

/// A device that gets no pushes, such as a desktop, holds a connection
/// instead and is told of notices on it. Holding it is not use of the device.
async fn held(
    State(hub): State<Arc<Hub>>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    upgrade: axum::extract::ws::WebSocketUpgrade,
) -> Result<Response, ApiErr> {
    let device = signed(&hub, &method, &uri, &headers, b"")?;
    Ok(upgrade
        .max_message_size(1024)
        .on_upgrade(move |socket| crate::presence::hold(hub, device, socket)))
}

async fn update_state(State(hub): State<Arc<Hub>>, method: Method, uri: Uri, headers: HeaderMap) -> Res<update::UpdateState> {
    authed(&hub, &method, &uri, &headers, b"")?;
    Ok(Json(hub.update_state()))
}

#[derive(Deserialize)]
struct UpdateAsk {
    /// `check` or `install`.
    action: String,
}

/// Look for a release, or install the newest one. Only the admin may.
async fn update(State(hub): State<Arc<Hub>>, method: Method, uri: Uri, headers: HeaderMap, body: Bytes) -> Res<update::UpdateState> {
    let device = authed(&hub, &method, &uri, &headers, &body)?;
    if hub.role(&device.person_id) != "admin" {
        return Err(ApiErr::new(StatusCode::FORBIDDEN, "only the person who set this Sprite up may update it"));
    }
    let ask: UpdateAsk = parse(&body)?;
    let unavailable = |e: anyhow::Error| ApiErr::new(StatusCode::CONFLICT, e.to_string());
    match ask.action.as_str() {
        "check" => {
            hub.update_check().await.map_err(unavailable)?;
        }
        "install" => {
            let version = hub.update_install().await.map_err(unavailable)?;
            println!("sprited: handing over to release {version}.");
        }
        _ => return Err(ApiErr::bad("action is check or install")),
    }
    Ok(Json(hub.update_state()))
}

async fn notes(State(hub): State<Arc<Hub>>, method: Method, uri: Uri, headers: HeaderMap) -> Res<NoteList> {
    let device = authed(&hub, &method, &uri, &headers, b"")?;
    let (notes, seq) = store_for(&hub, &device)?.note_list()?;
    Ok(Json(NoteList { notes, seq }))
}

/// Off the lists, or back on them; what it says is kept.
async fn note_archive(
    State(hub): State<Arc<Hub>>,
    Path(id): Path<String>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Res<serde_json::Value> {
    let device = authed(&hub, &method, &uri, &headers, &body)?;
    let store = store_for(&hub, &device)?;
    let word: serde_json::Value = parse(&body)?;
    let note = store.note(&id)?.ok_or_else(|| ApiErr::new(StatusCode::NOT_FOUND, "no such note"))?;
    let by = format!("device:{}", device.device_id);
    store.note_edit(&id, &note.note.version(), &[], Some(word["archived"] != false), &by)?;
    hub.bump();
    Ok(Json(serde_json::json!({ "ok": true })))
}

async fn note_sync(State(hub): State<Arc<Hub>>, Path(id): Path<String>, method: Method, uri: Uri, headers: HeaderMap, body: Bytes) -> Res<SyncResponse> {
    let device = authed(&hub, &method, &uri, &headers, &body)?;
    let store = store_for(&hub, &device)?;
    let req: SyncRequest = parse(&body)?;
    if id.len() > 64 || !id.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-') {
        return Err(ApiErr::bad("a note id is letters, digits, _ and -"));
    }
    let have = decode("have", &req.have)?;
    let updates = decode("updates", &req.updates)?;
    let before = store.note(&id)?.map(|v| v.summary.vv);
    let (back, summary) = store
        .note_sync(&id, &req.kind, &have, &updates, &format!("device:{}", device.device_id))
        .map_err(|e| {
            if e.to_string() == "no such note" {
                ApiErr::new(StatusCode::NOT_FOUND, "no such note")
            } else {
                e.into()
            }
        })?;
    if before.as_deref() != Some(summary.vv.as_str()) {
        hub.bump();
    }
    Ok(Json(SyncResponse {
        updates: b64(&back),
        vv: summary.vv.clone(),
        summary,
    }))
}

#[derive(Deserialize)]
struct ChangesQuery {
    #[serde(default)]
    since: u64,
    /// Seconds to wait for a change before answering with none (at most 55).
    #[serde(default)]
    wait: u64,
}

async fn changes(State(hub): State<Arc<Hub>>, Query(q): Query<ChangesQuery>, method: Method, uri: Uri, headers: HeaderMap) -> Res<Changes> {
    let device = authed(&hub, &method, &uri, &headers, b"")?;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(q.wait.min(55));
    let mut feed = hub.feed.subscribe();
    loop {
        feed.borrow_and_update();
        let (changes, seq) = store_for(&hub, &device)?.changes_since(q.since)?;
        if !changes.is_empty() || tokio::time::Instant::now() >= deadline {
            return Ok(Json(Changes { changes, seq }));
        }
        if tokio::time::timeout_at(deadline, feed.changed()).await.is_err() {
            return Ok(Json(Changes { changes: Vec::new(), seq }));
        }
    }
}

async fn agents(State(hub): State<Arc<Hub>>, method: Method, uri: Uri, headers: HeaderMap) -> Res<Vec<AgentInfo>> {
    let device = authed(&hub, &method, &uri, &headers, b"")?;
    Ok(Json(store_for(&hub, &device)?.agents()?))
}

async fn agent_create(State(hub): State<Arc<Hub>>, method: Method, uri: Uri, headers: HeaderMap, body: Bytes) -> Res<AgentCreated> {
    let device = authed(&hub, &method, &uri, &headers, &body)?;
    store_for(&hub, &device)?;
    let req: NewAgent = parse(&body)?;
    Ok(Json(hub.agent_create(&device.person_id, &req.name, &req.grants)?))
}

async fn agent_revoke(
    State(hub): State<Arc<Hub>>,
    Path(id): Path<String>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Res<serde_json::Value> {
    let device = authed(&hub, &method, &uri, &headers, &body)?;
    if !hub.agent_revoke(&device.person_id, &id)? {
        return Err(ApiErr::new(StatusCode::NOT_FOUND, "no such agent"));
    }
    Ok(Json(serde_json::json!({ "revoked": true })))
}

/// Change what an assistant may read and write, such as letting it see mail.
async fn agent_grants(State(hub): State<Arc<Hub>>, Path(id): Path<String>, method: Method, uri: Uri, headers: HeaderMap, body: Bytes) -> Res<Vec<AgentInfo>> {
    let device = authed(&hub, &method, &uri, &headers, &body)?;
    let store = store_for(&hub, &device)?;
    let change: GrantsChange = parse(&body)?;
    if change.grants.iter().any(|g| g.access != "read" && g.access != "write") {
        return Err(ApiErr::bad("access is read or write"));
    }
    if !store.agent_grants_set(&id, &change.grants)? {
        return Err(ApiErr::new(StatusCode::NOT_FOUND, "no such agent"));
    }
    Ok(Json(store.agents()?))
}

// ---- sources and approvals ----

async fn connectors(State(hub): State<Arc<Hub>>, method: Method, uri: Uri, headers: HeaderMap) -> Res<Vec<ConnectorInfo>> {
    authed(&hub, &method, &uri, &headers, b"")?;
    Ok(Json(hub.connectors.list()))
}

async fn plugins(State(hub): State<Arc<Hub>>, method: Method, uri: Uri, headers: HeaderMap) -> Res<sprite_proto::PluginList> {
    authed(&hub, &method, &uri, &headers, b"")?;
    Ok(Json(hub.plugin_offers().await))
}

/// Install a plugin from the index, or update it to what the index offers.
async fn plugin_install(State(hub): State<Arc<Hub>>, Path(id): Path<String>, method: Method, uri: Uri, headers: HeaderMap, body: Bytes) -> Res<ConnectorInfo> {
    authed(&hub, &method, &uri, &headers, &body)?;
    hub.plugin_install(&id)
        .await
        .map(Json)
        .map_err(|e| ApiErr::new(StatusCode::BAD_GATEWAY, format!("{e:#}")))
}

/// Install a plugin from the person's own two files, base64 in
/// `PluginFiles`, under an id that starts with `own-`. The first answer
/// is always 409 with what it asks for; nothing is installed until the
/// same files are sent again with that answer's `approve`. It is kept as
/// theirs, not checked by Sprite, and they are told once per install what
/// that means. One that is installed is not replaced: it is removed first.
async fn plugin_install_files(
    State(hub): State<Arc<Hub>>,
    Path(id): Path<String>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Res<ConnectorInfo> {
    let device = authed(&hub, &method, &uri, &headers, &body)?;
    let store = store_for(&hub, &device)?;
    let files: PluginFiles = parse(&body)?;
    let info = hub
        .plugin_install_files(&id, &files)
        .await
        .map_err(|e| match e.downcast_ref::<crate::plugins::NeedsApproval>() {
            Some(needs) => ApiErr(
                StatusCode::CONFLICT,
                serde_json::json!({ "error": needs.to_string(), "approve": needs.approve, "asks": needs.asks }),
            ),
            None => ApiErr::bad(format!("{e:#}")),
        })?;
    let text = format!(
        "{} {} is yours, not checked by Sprite. It can read what its sources give it and call out as its manifest says. Review the code or trust who made it.",
        info.name, info.version
    );
    let _ = store.notice_add("A plugin of your own is installed", &text, "plugins");
    Ok(Json(info))
}

async fn plugin_remove(State(hub): State<Arc<Hub>>, Path(id): Path<String>, method: Method, uri: Uri, headers: HeaderMap) -> Res<serde_json::Value> {
    let device = authed(&hub, &method, &uri, &headers, b"")?;
    let store = store_for(&hub, &device)?;
    if store.sources()?.iter().any(|s| s.connector == id) {
        return Err(ApiErr::new(StatusCode::CONFLICT, "remove what you set up with this plugin first"));
    }
    if hub.connectors.info(&id).is_some() && !hub.connectors.installed(&id) {
        return Err(ApiErr::new(StatusCode::CONFLICT, "this plugin came with the box and cannot be removed"));
    }
    let removed = hub
        .plugin_remove(&id)
        .map_err(|e| ApiErr::new(StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")))?;
    Ok(Json(serde_json::json!({ "removed": removed })))
}

async fn sources(State(hub): State<Arc<Hub>>, method: Method, uri: Uri, headers: HeaderMap) -> Res<Vec<SourceInfo>> {
    let device = authed(&hub, &method, &uri, &headers, b"")?;
    let store = store_for(&hub, &device)?;
    Ok(Json(store.sources()?.iter().map(|row| hub.source_info(&store, row, false)).collect()))
}

async fn source(State(hub): State<Arc<Hub>>, Path(id): Path<String>, method: Method, uri: Uri, headers: HeaderMap) -> Res<SourceInfo> {
    let device = authed(&hub, &method, &uri, &headers, b"")?;
    let store = store_for(&hub, &device)?;
    let row = store.source(&id)?.ok_or_else(|| ApiErr::new(StatusCode::NOT_FOUND, "no such source"))?;
    Ok(Json(hub.source_info(&store, &row, true)))
}

async fn source_add(State(hub): State<Arc<Hub>>, method: Method, uri: Uri, headers: HeaderMap, body: Bytes) -> Res<SourceInfo> {
    let device = authed(&hub, &method, &uri, &headers, &body)?;
    let store = store_for(&hub, &device)?;
    let new: NewSource = parse(&body)?;
    hub.source_connect(&store, &device.person_id, &new).await.map(Json).map_err(ApiErr::bad)
}

async fn source_change(State(hub): State<Arc<Hub>>, Path(id): Path<String>, method: Method, uri: Uri, headers: HeaderMap, body: Bytes) -> Res<SourceInfo> {
    let device = authed(&hub, &method, &uri, &headers, &body)?;
    let store = store_for(&hub, &device)?;
    let change: SourceChange = parse(&body)?;
    if let Some(paused) = change.paused
        && !store.source_pause(&id, paused)?
    {
        return Err(ApiErr::new(StatusCode::NOT_FOUND, "no such source"));
    }
    // The person allows it more room, after an update that asks for more.
    if let Some(room) = change.room
        && !store.source_room(&id, &serde_json::to_string(&room).unwrap_or_default())?
    {
        return Err(ApiErr::new(StatusCode::NOT_FOUND, "no such source"));
    }
    // What stays on the box is shared by the person alone, from their own
    // device: no assistant and no model has a way here.
    if let Some(shared) = &change.shared {
        let row = store.source(&id)?.ok_or_else(|| ApiErr::new(StatusCode::NOT_FOUND, "no such source"))?;
        let writes = hub.connectors.info(&row.connector).map(|i| i.writes).unwrap_or_default();
        if !crate::store::HOME_ONLY.contains(&row.connector.as_str()) || shared.iter().any(|kind| !writes.contains(kind)) {
            return Err(ApiErr::bad("this source has no such thing to share here"));
        }
        store.source_share(&id, shared)?;
    }
    // Either way the connector starts afresh, or stops.
    hub.source_restart(&device.person_id, &id);
    hub.bump();
    let row = store.source(&id)?.ok_or_else(|| ApiErr::new(StatusCode::NOT_FOUND, "no such source"))?;
    Ok(Json(hub.source_info(&store, &row, true)))
}

/// The source and its plugin, when the plugin is one a phone feeds and
/// may write this type.
fn fed(hub: &Hub, store: &crate::store::Store, id: &str, kind: &str) -> Result<crate::store::SourceRow, ApiErr> {
    let row = store.source(id)?.ok_or_else(|| ApiErr::new(StatusCode::NOT_FOUND, "no such source"))?;
    let info = hub
        .connectors
        .info(&row.connector)
        .ok_or_else(|| ApiErr::new(StatusCode::CONFLICT, "this box does not have that plugin"))?;
    if info.fed_by != "phone" || !info.writes.iter().any(|k| k == kind) {
        return Err(ApiErr::new(
            StatusCode::FORBIDDEN,
            format!("{} does not take {kind} items from a phone", info.name),
        ));
    }
    Ok(row)
}

/// The phone sends items into a source it feeds, such as where it is.
async fn source_feed(State(hub): State<Arc<Hub>>, Path(id): Path<String>, method: Method, uri: Uri, headers: HeaderMap, body: Bytes) -> Res<serde_json::Value> {
    let device = authed(&hub, &method, &uri, &headers, &body)?;
    let store = store_for(&hub, &device)?;
    let fed_items: FedItems = parse(&body)?;
    let row = fed(&hub, &store, &id, &fed_items.kind)?;
    if row.paused {
        return Err(ApiErr::new(StatusCode::CONFLICT, "this source is switched off"));
    }
    if fed_items.items.len() > 500 {
        return Err(ApiErr::bad("at most 500 items at a time"));
    }
    let mut changed = 0;
    for item in &fed_items.items {
        if item.id.is_empty() || item.id.len() > 200 || item.title.len() > 500 {
            return Err(ApiErr::bad("an item needs a short id and title"));
        }
        let fields = if item.fields.is_object() { item.fields.to_string() } else { "{}".into() };
        if store
            .item_put(&row.id, "", &fed_items.kind, &item.id, item.at, &item.title, &item.text, &fields)?
            .is_some()
        {
            changed += 1;
        }
    }
    if let Some(keep) = &fed_items.keep {
        changed += store.items_keep(&row.id, &fed_items.kind, keep)?;
    }
    let _ = store.source_status(&row.id, "");
    if changed > 0 {
        hub.bump();
    }
    Ok(Json(serde_json::json!({ "changed": changed })))
}

#[derive(serde::Deserialize)]
struct ItemsQuery {
    kind: String,
    #[serde(default)]
    limit: Option<usize>,
}

/// What a phone-fed source holds of one type, latest first, for the phone to show.
async fn source_items(
    State(hub): State<Arc<Hub>>,
    Path(id): Path<String>,
    Query(q): Query<ItemsQuery>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
) -> Res<Vec<FedItem>> {
    let device = authed(&hub, &method, &uri, &headers, b"")?;
    let store = store_for(&hub, &device)?;
    let row = fed(&hub, &store, &id, &q.kind)?;
    let items = store.source_items(&row.id, &q.kind, q.limit.unwrap_or(100).min(500))?;
    Ok(Json(
        items
            .into_iter()
            .map(|(id, at, title, payload)| FedItem {
                id,
                at,
                title,
                text: String::new(),
                fields: serde_json::from_str(&payload).unwrap_or_default(),
            })
            .collect(),
    ))
}

async fn source_remove(
    State(hub): State<Arc<Hub>>,
    Path(id): Path<String>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Res<serde_json::Value> {
    let device = authed(&hub, &method, &uri, &headers, &body)?;
    let store = store_for(&hub, &device)?;
    if let Some(row) = store.source(&id)? {
        let leaning = hub.source_used_by(&store, &row.connector);
        if !leaning.is_empty() {
            return Err(ApiErr::bad(format!("{} uses it. Remove that first.", leaning.join(" and "))));
        }
    }
    // Stop it first, so nothing lands after its items are gone.
    store.source_pause(&id, true)?;
    hub.source_restart(&device.person_id, &id);
    tokio::time::sleep(Duration::from_millis(50)).await;
    if !store.source_remove(&id)? {
        return Err(ApiErr::new(StatusCode::NOT_FOUND, "no such source"));
    }
    hub.bump();
    Ok(Json(serde_json::json!({ "removed": true })))
}

async fn approvals(State(hub): State<Arc<Hub>>, method: Method, uri: Uri, headers: HeaderMap) -> Res<Vec<ApprovalInfo>> {
    let device = authed(&hub, &method, &uri, &headers, b"")?;
    let store = store_for(&hub, &device)?;
    Ok(Json(store.approvals(50)?.iter().map(|row| hub.approval_info(&store, row)).collect()))
}

async fn approval_answer(State(hub): State<Arc<Hub>>, Path(id): Path<String>, method: Method, uri: Uri, headers: HeaderMap, body: Bytes) -> Res<ApprovalInfo> {
    let device = authed(&hub, &method, &uri, &headers, &body)?;
    let store = store_for(&hub, &device)?;
    let answer: ApprovalAnswer = parse(&body)?;
    let info = hub
        .approval_answer(&store, &id, answer.approve)
        .map_err(|e| ApiErr::new(StatusCode::CONFLICT, e.to_string()))?;
    let line = if info.about.is_empty() { &info.action } else { &info.about };
    store.answered_add(&id, line, if answer.approve { "yes" } else { "no" }, "", false)?;
    Ok(Json(info))
}

// ---- workflows and what the box tells its person ----

async fn workflows(State(hub): State<Arc<Hub>>, method: Method, uri: Uri, headers: HeaderMap) -> Res<Vec<WorkflowInfo>> {
    let device = authed(&hub, &method, &uri, &headers, b"")?;
    let mut all = store_for(&hub, &device)?.workflows()?;
    // In a list too, a workflow says whether it needs a model.
    for info in &mut all {
        if let Ok(w) = serde_json::from_value::<sprite_flow::Workflow>(info.def.clone()) {
            info.needs_model = w.needs_model();
            info.on_demand = crate::workflows::on_demand(&w);
        }
    }
    Ok(Json(all))
}

async fn workflow_add(State(hub): State<Arc<Hub>>, method: Method, uri: Uri, headers: HeaderMap, body: Bytes) -> Res<WorkflowInfo> {
    let device = authed(&hub, &method, &uri, &headers, &body)?;
    let store = store_for(&hub, &device)?;
    let def: serde_json::Value = parse(&body)?;
    Ok(Json(hub.workflow_add(&store, &def).map_err(|e| ApiErr::bad(e.to_string()))?))
}

/// The workflows that come with the box and this person does not have on.
async fn workflows_ready(State(hub): State<Arc<Hub>>, method: Method, uri: Uri, headers: HeaderMap) -> Res<Vec<ReadyWorkflow>> {
    let device = authed(&hub, &method, &uri, &headers, b"")?;
    Ok(Json(hub.workflows_ready(&*store_for(&hub, &device)?)?))
}

async fn workflow_ready_on(
    State(hub): State<Arc<Hub>>,
    Path(id): Path<String>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Res<WorkflowInfo> {
    let device = authed(&hub, &method, &uri, &headers, &body)?;
    let store = store_for(&hub, &device)?;
    Ok(Json(hub.workflow_ready_on(&store, &id).map_err(|e| ApiErr::bad(e.to_string()))?))
}

/// The workflows somebody other than the person made that the person
/// has not looked at yet.
async fn workflows_review(State(hub): State<Arc<Hub>>, method: Method, uri: Uri, headers: HeaderMap) -> Res<Vec<WorkflowInfo>> {
    let device = authed(&hub, &method, &uri, &headers, b"")?;
    let store = store_for(&hub, &device)?;
    let mut all = hub.workflows_to_review(&store)?;
    for info in &mut all {
        if let Ok(w) = serde_json::from_value::<sprite_flow::Workflow>(info.def.clone()) {
            info.needs_model = w.needs_model();
            info.on_demand = crate::workflows::on_demand(&w);
        }
    }
    Ok(Json(all))
}

/// The person marks one of them reviewed, or switches it off.
async fn workflow_review(State(hub): State<Arc<Hub>>, method: Method, uri: Uri, headers: HeaderMap, body: Bytes) -> Res<WorkflowInfo> {
    let device = authed(&hub, &method, &uri, &headers, &body)?;
    let store = store_for(&hub, &device)?;
    let review: sprite_proto::WorkflowReview = parse(&body)?;
    hub.workflow_review(&store, &review.id, review.off)
        .map_err(|e| ApiErr::bad(e.to_string()))?
        .map(Json)
        .ok_or_else(no_workflow)
}

fn no_workflow() -> ApiErr {
    ApiErr::new(StatusCode::NOT_FOUND, "no such workflow")
}

/// One workflow with its latest runs.
async fn workflow(State(hub): State<Arc<Hub>>, Path(id): Path<String>, method: Method, uri: Uri, headers: HeaderMap) -> Res<WorkflowInfo> {
    let device = authed(&hub, &method, &uri, &headers, b"")?;
    let store = store_for(&hub, &device)?;
    hub.workflow_info(&store, &id)?.map(Json).ok_or_else(no_workflow)
}

async fn workflow_change(State(hub): State<Arc<Hub>>, Path(id): Path<String>, method: Method, uri: Uri, headers: HeaderMap, body: Bytes) -> Res<WorkflowInfo> {
    let device = authed(&hub, &method, &uri, &headers, &body)?;
    let store = store_for(&hub, &device)?;
    let change: WorkflowChange = parse(&body)?;
    // Its name before any rewrite, for the log of the review below.
    let name = store.workflows()?.into_iter().find(|w| w.id == id).map(|w| w.name);
    let changed = hub.workflow_change(&store, &id, &change).map_err(|e| ApiErr::bad(e.to_string()))?;
    // Switching it on or off, or rewriting it, is the person's own look
    // at a workflow somebody else made.
    match changed {
        Some(info) if info.made_by != "person" && info.reviewed_at == 0 && (change.enabled.is_some() || change.def.is_some()) => {
            store.workflow_reviewed(&id)?;
            let said = if change.enabled == Some(false) {
                "You looked at it and switched it off."
            } else {
                "You marked it reviewed."
            };
            let _ = store.decision_add("review", &format!("Workflow: {}", name.unwrap_or(info.name)), said, &[], "", "", 0);
            hub.workflow_info(&store, &id)?.map(Json).ok_or_else(no_workflow)
        }
        other => other.map(Json).ok_or_else(no_workflow),
    }
}

async fn workflow_remove(
    State(hub): State<Arc<Hub>>,
    Path(id): Path<String>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Res<serde_json::Value> {
    let device = authed(&hub, &method, &uri, &headers, &body)?;
    let store = store_for(&hub, &device)?;
    if !hub.workflow_remove(&store, &id)? {
        return Err(no_workflow());
    }
    Ok(Json(serde_json::json!({ "removed": true })))
}

/// A phone says what time zone its person is in.
async fn zone(State(hub): State<Arc<Hub>>, method: Method, uri: Uri, headers: HeaderMap, body: Bytes) -> Res<Zone> {
    let device = authed(&hub, &method, &uri, &headers, &body)?;
    let zone: Zone = parse(&body)?;
    if zone.utc_offset_min.abs() > 16 * 60 {
        return Err(ApiErr::bad("no time zone is that far from UTC".to_string()));
    }
    store_for(&hub, &device)?.set_meta("utc_offset_min", &zone.utc_offset_min.to_string())?;
    Ok(Json(zone))
}

/// The kinds of record this person's workflows keep, or would once
/// switched on: what there is to share with an assistant.
async fn records(State(hub): State<Arc<Hub>>, method: Method, uri: Uri, headers: HeaderMap) -> Res<Vec<RecordKind>> {
    let device = authed(&hub, &method, &uri, &headers, b"")?;
    let store = store_for(&hub, &device)?;
    let mut kinds: Vec<RecordKind> = store
        .record_counts()?
        .into_iter()
        .map(|(kind, count)| RecordKind {
            kind,
            count,
            kept_by: Vec::new(),
        })
        .collect();
    for info in store.workflows()? {
        let Ok(w) = serde_json::from_value::<sprite_flow::Workflow>(info.def.clone()) else {
            continue;
        };
        for kind in w.records() {
            let at = kinds.iter().position(|k| k.kind == kind).unwrap_or_else(|| {
                kinds.push(RecordKind {
                    kind: kind.clone(),
                    ..Default::default()
                });
                kinds.len() - 1
            });
            if !kinds[at].kept_by.contains(&w.name) {
                kinds[at].kept_by.push(w.name.clone());
            }
        }
    }
    kinds.iter_mut().for_each(|k| k.kept_by.sort());
    kinds.sort_by(|a, b| a.kind.cmp(&b.kind));
    Ok(Json(kinds))
}

/// Whether this person's box has a model to ask.
async fn model(State(hub): State<Arc<Hub>>, method: Method, uri: Uri, headers: HeaderMap, body: Bytes) -> Res<ModelInfo> {
    let device = authed(&hub, &method, &uri, &headers, &body)?;
    Ok(Json(hub.model_info(&*store_for(&hub, &device)?)))
}

/// The person asks their box something; its model answers from what the
/// box holds.
async fn ask(State(hub): State<Arc<Hub>>, method: Method, uri: Uri, headers: HeaderMap, body: Bytes) -> Res<Answer> {
    let device = authed(&hub, &method, &uri, &headers, &body)?;
    let store = store_for(&hub, &device)?;
    let asked: Ask = parse(&body)?;
    let answer = crate::mcp::ask(hub.clone(), &device.person_id, store, &asked.question)
        .await
        .map_err(ApiErr::bad)?;
    Ok(Json(Answer { answer }))
}

/// The person asks, from a form in another app, for what goes into it.
async fn fill(State(hub): State<Arc<Hub>>, method: Method, uri: Uri, headers: HeaderMap, body: Bytes) -> Res<FillAnswer> {
    let device = authed(&hub, &method, &uri, &headers, &body)?;
    let store = store_for(&hub, &device)?;
    let asked: Fill = parse(&body)?;
    let answer = crate::mcp::fill(hub.clone(), &device.person_id, store, &asked.said)
        .await
        .map_err(ApiErr::bad)?;
    Ok(Json(answer))
}

#[derive(Deserialize)]
struct ChatQuery {
    /// Only messages before this one; none: the latest.
    #[serde(default)]
    before: u64,
    limit: Option<usize>,
    /// The thread; none: the main conversation.
    #[serde(default)]
    thread: String,
}

/// The person's conversation with their box, oldest first. Asking for a
/// thread's latest messages is reading it.
async fn chat(State(hub): State<Arc<Hub>>, Query(q): Query<ChatQuery>, method: Method, uri: Uri, headers: HeaderMap) -> Res<Chat> {
    let device = authed(&hub, &method, &uri, &headers, b"")?;
    let store = store_for(&hub, &device)?;
    // The number first: a message that lands meanwhile is then asked for again.
    let seq = store.last_seq()?;
    let messages = store.chat(&q.thread, q.before, q.limit.unwrap_or(50).min(200))?;
    if q.before == 0 {
        store.thread_seen(&q.thread)?;
    }
    Ok(Json(Chat {
        messages,
        model: crate::model::has(&store),
        seq,
    }))
}

/// The person says something: it comes back as kept, with the place
/// where the box's answer will go. The answer arrives as a change.
async fn chat_say(State(hub): State<Arc<Hub>>, method: Method, uri: Uri, headers: HeaderMap, body: Bytes) -> Res<Chat> {
    let device = authed(&hub, &method, &uri, &headers, &body)?;
    let store = store_for(&hub, &device)?;
    let said: ChatSay = parse(&body)?;
    let messages = crate::chat::say(&hub, &device.person_id, &store, &said.thread, &said.text, &said.files).map_err(ApiErr::bad)?;
    Ok(Json(Chat { messages, model: true, seq: 0 }))
}

fn voice_now(store: &Store) -> VoiceInfo {
    use crate::voice::openai;
    VoiceInfo {
        provider: if openai::chosen(store) { "openai" } else { "mistral" }.into(),
        openai: openai::key(store).is_ok(),
    }
}

/// Which voice service this person's calls go through.
async fn voice_info(State(hub): State<Arc<Hub>>, method: Method, uri: Uri, headers: HeaderMap) -> Res<VoiceInfo> {
    let device = authed(&hub, &method, &uri, &headers, b"")?;
    let store = store_for(&hub, &device)?;
    Ok(Json(voice_now(&store)))
}

/// Choose the voice service, or give or take away the key for OpenAI's.
/// The next call uses it; a call that is on goes on as it is.
async fn voice_set(State(hub): State<Arc<Hub>>, method: Method, uri: Uri, headers: HeaderMap, body: Bytes) -> Res<VoiceInfo> {
    use crate::voice::openai;
    let device = authed(&hub, &method, &uri, &headers, &body)?;
    let store = store_for(&hub, &device)?;
    let set: VoiceSet = parse(&body)?;
    // A key is kept only if OpenAI takes it; an empty one takes the key away.
    if let Some(key) = &set.openai_key {
        let key = key.trim();
        if !key.is_empty() {
            openai::accepts(&hub.http, key).await.map_err(ApiErr::bad)?;
        }
        store.set_meta(openai::KEY, key)?;
    }
    let has = openai::key(&store).is_ok();
    match set.provider.as_deref() {
        Some("openai") if !has => return Err(ApiErr::bad("add an OpenAI key first")),
        Some(provider @ ("openai" | "mistral")) => store.set_meta(openai::PROVIDER, provider)?,
        Some(_) => return Err(ApiErr::bad("the voice is mistral or openai")),
        None => {}
    }
    // Without its key, calls go back to Mistral's voice.
    if !has && openai::chosen(&store) {
        store.set_meta(openai::PROVIDER, "mistral")?;
    }
    Ok(Json(voice_now(&store)))
}

#[derive(serde::Deserialize)]
struct VoiceQuery {
    #[serde(default)]
    thread: String,
}

/// A call in one conversation: the request is signed like any other, and
/// what follows on the connection is described in `sprite_proto::voice`.
async fn voice(
    State(hub): State<Arc<Hub>>,
    Query(q): Query<VoiceQuery>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    upgrade: axum::extract::ws::WebSocketUpgrade,
) -> Result<axum::response::Response, ApiErr> {
    let device = authed(&hub, &method, &uri, &headers, b"")?;
    let store = store_for(&hub, &device)?;
    if !store.thread_exists(&q.thread) {
        return Err(ApiErr::bad("that conversation is gone"));
    }
    crate::voice::call::ready(&store).map_err(ApiErr::bad)?;
    Ok(upgrade
        .max_message_size(256 * 1024)
        .on_upgrade(move |socket| crate::voice::call::run(hub, device, store, q.thread, socket)))
}

/// The person hands their box a file, to say something with next. It is
/// read here, on the box, and comes back with what the box made of it.
async fn file_add(State(hub): State<Arc<Hub>>, method: Method, uri: Uri, headers: HeaderMap, body: Bytes) -> Res<ChatFile> {
    let device = authed(&hub, &method, &uri, &headers, &body)?;
    let store = store_for(&hub, &device)?;
    let up: FileUp = parse(&body)?;
    let bytes = decode("data", &up.data)?;
    if bytes.is_empty() {
        return Err(ApiErr::bad("the file is empty"));
    }
    if bytes.len() > crate::files::MOST {
        return Err(ApiErr::bad("the file is too large: at most 8 MB"));
    }
    // Only the last part of a name, and no more of it than fits a line.
    let name: String = up.name.rsplit(['/', '\\']).next().unwrap_or("").trim().chars().take(120).collect();
    let name = if name.is_empty() { "file".to_string() } else { name };
    let kept = tokio::task::spawn_blocking(move || {
        let read = crate::files::read(&name, &bytes, &up.heard);
        store.file_add(&name, &read.kind, &bytes, &read.text, &read.about)
    })
    .await
    .map_err(|e| ApiErr::bad(e.to_string()))??;
    Ok(Json(kept))
}

/// A file as it was handed over: the app shows a photo and plays a
/// voice note from it, on any of the person's phones.
async fn file_get(State(hub): State<Arc<Hub>>, Path(id): Path<String>, method: Method, uri: Uri, headers: HeaderMap) -> Res<FileDown> {
    let device = authed(&hub, &method, &uri, &headers, b"")?;
    let store = store_for(&hub, &device)?;
    let Some((name, kind, body)) = store.file_body(&id)? else {
        return Err(ApiErr::new(StatusCode::NOT_FOUND, "there is no such file"));
    };
    Ok(Json(FileDown { name, kind, data: b64(&body) }))
}

/// Stop the answer being worked on in a conversation. What was said
/// after it began is answered next.
async fn chat_stop(
    State(hub): State<Arc<Hub>>,
    Query(q): Query<ChatQuery>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Res<serde_json::Value> {
    let device = authed(&hub, &method, &uri, &headers, &body)?;
    let store = store_for(&hub, &device)?;
    let stopped = store.chat_stop(&q.thread)?;
    hub.bump();
    Ok(Json(serde_json::json!({ "stopped": stopped })))
}

/// Forget a conversation; a thread goes with its words.
async fn chat_clear(State(hub): State<Arc<Hub>>, Query(q): Query<ChatQuery>, method: Method, uri: Uri, headers: HeaderMap) -> Res<Chat> {
    let device = authed(&hub, &method, &uri, &headers, b"")?;
    let store = store_for(&hub, &device)?;
    store.chat_clear(&q.thread)?;
    hub.bump();
    Ok(Json(Chat {
        messages: Vec::new(),
        model: crate::model::has(&store),
        seq: store.last_seq()?,
    }))
}

#[derive(Deserialize)]
struct ThreadsQuery {
    /// Every conversation: the first one, archived ones and those on a
    /// card too. Without it, what apps from before the archive expect.
    #[serde(default)]
    all: bool,
    /// Only those where this was said.
    #[serde(default)]
    q: String,
}

/// The person's conversations, the latest spoken in first.
async fn threads(State(hub): State<Arc<Hub>>, Query(q): Query<ThreadsQuery>, method: Method, uri: Uri, headers: HeaderMap) -> Res<Vec<ChatThread>> {
    let device = authed(&hub, &method, &uri, &headers, b"")?;
    let store = store_for(&hub, &device)?;
    Ok(Json(if q.all { store.conversations(&q.q)? } else { store.threads()? }))
}

/// Archive a conversation or bring it back, or make one of what went on
/// on a card.
async fn thread_set(State(hub): State<Arc<Hub>>, method: Method, uri: Uri, headers: HeaderMap, body: Bytes) -> Res<ChatThread> {
    let device = authed(&hub, &method, &uri, &headers, &body)?;
    let store = store_for(&hub, &device)?;
    let set: ThreadSet = parse(&body)?;
    store.thread_set(&set)?;
    hub.bump();
    let now = store.conversations("")?.into_iter().find(|t| t.id == set.id);
    now.map(Json).ok_or_else(|| ApiErr::new(StatusCode::NOT_FOUND, "no such conversation"))
}

/// What the person answered or put away today.
async fn done(State(hub): State<Arc<Hub>>, method: Method, uri: Uri, headers: HeaderMap) -> Res<Vec<DoneThing>> {
    let device = authed(&hub, &method, &uri, &headers, b"")?;
    let store = store_for(&hub, &device)?;
    Ok(Json(crate::mind::done(&store).map_err(ApiErr::bad)?))
}

/// Take one of those back, where that can be.
async fn done_undo(State(hub): State<Arc<Hub>>, Path(id): Path<String>, method: Method, uri: Uri, headers: HeaderMap, body: Bytes) -> Res<Vec<DoneThing>> {
    let device = authed(&hub, &method, &uri, &headers, &body)?;
    let store = store_for(&hub, &device)?;
    crate::mind::undo(&hub, &store, &id).map_err(ApiErr::bad)?;
    Ok(Json(crate::mind::done(&store).map_err(ApiErr::bad)?))
}

/// Open a thread to talk about one thing in.
async fn thread_new(State(hub): State<Arc<Hub>>, method: Method, uri: Uri, headers: HeaderMap, body: Bytes) -> Res<ChatThread> {
    let device = authed(&hub, &method, &uri, &headers, &body)?;
    let store = store_for(&hub, &device)?;
    let new: ThreadNew = parse(&body)?;
    let id = store.thread_add(&new.title, "you")?;
    hub.bump();
    let made = store.threads()?.into_iter().find(|t| t.id == id);
    made.map(Json).ok_or_else(|| ApiErr::new(StatusCode::NOT_FOUND, "no such thread"))
}

/// How the box works by itself, and where that stands today.
async fn rounds(State(hub): State<Arc<Hub>>, method: Method, uri: Uri, headers: HeaderMap) -> Res<RoundsInfo> {
    let device = authed(&hub, &method, &uri, &headers, b"")?;
    // Locked as any data call is, and saying so as a reason beside it.
    let Some(store) = hub.store(&device.person_id) else {
        let (reason, text) = crate::rounds::locked();
        return Err(ApiErr(
            StatusCode::LOCKED,
            serde_json::json!({ "state": "locked", "reason": reason, "reason_text": text }),
        ));
    };
    Ok(Json(crate::rounds::info(&store)))
}

async fn rounds_set(State(hub): State<Arc<Hub>>, method: Method, uri: Uri, headers: HeaderMap, body: Bytes) -> Res<RoundsInfo> {
    let device = authed(&hub, &method, &uri, &headers, &body)?;
    let store = store_for(&hub, &device)?;
    crate::rounds::set(&store, &parse::<Rounds>(&body)?).map_err(ApiErr::bad)?;
    hub.bump();
    Ok(Json(crate::rounds::info(&store)))
}

/// Make a round now, because the person asked: what it came to.
async fn round_now(State(hub): State<Arc<Hub>>, method: Method, uri: Uri, headers: HeaderMap, body: Bytes) -> Res<Decision> {
    let device = authed(&hub, &method, &uri, &headers, &body)?;
    let store = store_for(&hub, &device)?;
    if !crate::model::has(&store) {
        return Err(ApiErr::bad("this box has no model key yet. Add one under Box, Model."));
    }
    let made = crate::rounds::run(hub.clone(), device.person_id.clone(), store, "asked")
        .await
        .map_err(ApiErr::bad)?;
    made.map(Json).ok_or_else(|| ApiErr::bad("the round was not kept"))
}

/// What the box did by itself, newest first.
async fn decisions(State(hub): State<Arc<Hub>>, Query(q): Query<LogQuery>, method: Method, uri: Uri, headers: HeaderMap) -> Res<Vec<Decision>> {
    let device = authed(&hub, &method, &uri, &headers, b"")?;
    Ok(Json(store_for(&hub, &device)?.decisions(q.limit.unwrap_or(50).min(500))?))
}

/// What Sprite has on its mind for this person.
async fn people(
    State(hub): State<Arc<Hub>>,
    Query(q): Query<std::collections::HashMap<String, String>>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
) -> Res<Vec<PersonRow>> {
    let device = authed(&hub, &method, &uri, &headers, b"")?;
    let store = store_for(&hub, &device)?;
    Ok(Json(crate::people::list(&store, q.get("find").map(String::as_str).unwrap_or(""))?))
}

async fn person(State(hub): State<Arc<Hub>>, Path(id): Path<String>, method: Method, uri: Uri, headers: HeaderMap) -> Res<PersonPage> {
    let device = authed(&hub, &method, &uri, &headers, b"")?;
    let page = crate::people::page(&*store_for(&hub, &device)?, &id)?;
    Ok(Json(page.ok_or_else(|| ApiErr::bad("nobody is kept under that name any more"))?))
}

/// The person wants to write about them: the note is there to write in.
async fn person_note(State(hub): State<Arc<Hub>>, Path(id): Path<String>, method: Method, uri: Uri, headers: HeaderMap, body: Bytes) -> Res<PersonPage> {
    let device = authed(&hub, &method, &uri, &headers, &body)?;
    let store = store_for(&hub, &device)?;
    let gone = || ApiErr::bad("nobody is kept under that name any more");
    let mut page = crate::people::page(&store, &id)?.ok_or_else(gone)?;
    if page.note.is_empty() {
        crate::people::note(&store, id.parse().unwrap_or_default(), "")?;
        hub.bump();
        page = crate::people::page(&store, &id)?.ok_or_else(gone)?;
    }
    Ok(Json(page))
}

async fn mind(State(hub): State<Arc<Hub>>, method: Method, uri: Uri, headers: HeaderMap) -> Res<Mind> {
    let device = authed(&hub, &method, &uri, &headers, b"")?;
    Ok(Json(crate::mind::page(&*store_for(&hub, &device)?).map_err(ApiErr::bad)?))
}

/// The person's word on something that is on its mind.
async fn mind_answer(State(hub): State<Arc<Hub>>, Path(id): Path<String>, method: Method, uri: Uri, headers: HeaderMap, body: Bytes) -> Res<MindAnswer> {
    let device = authed(&hub, &method, &uri, &headers, &body)?;
    let store = store_for(&hub, &device)?;
    let reply: RunReply = parse(&body)?;
    Ok(Json(
        crate::mind::answer(&hub, &device.person_id, &store, &id, &reply.word, &reply.picked).map_err(ApiErr::bad)?,
    ))
}

/// Not now: it is back on the page tomorrow morning.
async fn mind_later(State(hub): State<Arc<Hub>>, Path(id): Path<String>, method: Method, uri: Uri, headers: HeaderMap, body: Bytes) -> Res<Mind> {
    let device = authed(&hub, &method, &uri, &headers, &body)?;
    let store = store_for(&hub, &device)?;
    crate::mind::later(&hub, &store, &id).map_err(ApiErr::bad)?;
    Ok(Json(crate::mind::page(&store).map_err(ApiErr::bad)?))
}

/// The person wants it off its mind.
async fn mind_put_away(State(hub): State<Arc<Hub>>, Path(id): Path<String>, method: Method, uri: Uri, headers: HeaderMap) -> Res<Mind> {
    let device = authed(&hub, &method, &uri, &headers, b"")?;
    let store = store_for(&hub, &device)?;
    crate::mind::put_away(&hub, &store, &id).map_err(ApiErr::bad)?;
    Ok(Json(crate::mind::page(&store).map_err(ApiErr::bad)?))
}

/// The person's open goals, as the box last counted them.
async fn goals(State(hub): State<Arc<Hub>>, method: Method, uri: Uri, headers: HeaderMap) -> Res<Vec<Goal>> {
    let device = authed(&hub, &method, &uri, &headers, b"")?;
    let store = store_for(&hub, &device)?;
    let mut out = Vec::new();
    for (id, title, _, fields) in store.notes_of("goal")? {
        let fields: serde_json::Value = serde_json::from_str(&fields).unwrap_or_default();
        if fields["status"] != "done" {
            out.push(crate::goals::shown(&id, &title, &fields));
        }
    }
    out.sort_by(|a, b| a.title.cmp(&b.title));
    Ok(Json(out))
}

/// Why a goal stands as it does.
async fn goal(State(hub): State<Arc<Hub>>, Path(id): Path<String>, method: Method, uri: Uri, headers: HeaderMap) -> Res<GoalDetail> {
    let device = authed(&hub, &method, &uri, &headers, b"")?;
    let store = store_for(&hub, &device)?;
    let now = crate::goals::here(&store);
    let found = crate::goals::detail(&hub, &device.person_id, &store, &id, now)?;
    found.map(Json).ok_or_else(|| ApiErr::new(StatusCode::NOT_FOUND, "no such goal"))
}

/// The person sets another number to hold to.
async fn goal_change(State(hub): State<Arc<Hub>>, Path(id): Path<String>, method: Method, uri: Uri, headers: HeaderMap, body: Bytes) -> Res<GoalDetail> {
    let device = authed(&hub, &method, &uri, &headers, &body)?;
    let store = store_for(&hub, &device)?;
    let change: GoalChange = serde_json::from_slice(&body).map_err(|e| ApiErr::bad(e.to_string()))?;
    if !crate::goals::change(&store, &id, change.target).map_err(|e| ApiErr::bad(e.to_string()))? {
        return Err(ApiErr::new(StatusCode::NOT_FOUND, "no such goal"));
    }
    let now = crate::goals::here(&store);
    crate::goals::count(&hub, &device.person_id, &store, now)?;
    hub.bump();
    let found = crate::goals::detail(&hub, &device.person_id, &store, &id, now)?;
    found.map(Json).ok_or_else(|| ApiErr::new(StatusCode::NOT_FOUND, "no such goal"))
}

/// The person no longer holds to it.
async fn goal_stop(State(hub): State<Arc<Hub>>, Path(id): Path<String>, method: Method, uri: Uri, headers: HeaderMap) -> Res<serde_json::Value> {
    let device = authed(&hub, &method, &uri, &headers, b"")?;
    let store = store_for(&hub, &device)?;
    if !crate::goals::stop(&store, &id)? {
        return Err(ApiErr::new(StatusCode::NOT_FOUND, "no such goal"));
    }
    hub.bump();
    Ok(Json(serde_json::json!({ "ok": true })))
}

/// The reminders and chores still to do: the dated ones soonest first,
/// then those for no day in particular.
async fn todo(State(hub): State<Arc<Hub>>, method: Method, uri: Uri, headers: HeaderMap) -> Res<Vec<Todo>> {
    let device = authed(&hub, &method, &uri, &headers, b"")?;
    let store = store_for(&hub, &device)?;
    Ok(Json(crate::day::todo(&store)?))
}

/// What the box read out of the mail for the calendar and the phone has not put there yet.
async fn calendar_adds(State(hub): State<Arc<Hub>>, method: Method, uri: Uri, headers: HeaderMap) -> Res<Vec<CalendarAdd>> {
    let device = authed(&hub, &method, &uri, &headers, b"")?;
    let store = store_for(&hub, &device)?;
    Ok(Json(crate::calendar::waiting(&store)?))
}

/// The phone put one in the calendar, or left it out.
async fn calendar_added(State(hub): State<Arc<Hub>>, method: Method, uri: Uri, headers: HeaderMap, body: Bytes) -> Res<serde_json::Value> {
    let device = authed(&hub, &method, &uri, &headers, &body)?;
    let store = store_for(&hub, &device)?;
    let added: CalendarAdded = parse(&body)?;
    crate::calendar::done(&store, &added).map_err(|_| ApiErr::new(StatusCode::NOT_FOUND, "there is no such thing waiting for the calendar"))?;
    hub.bump();
    Ok(Json(serde_json::json!({ "ok": true })))
}

/// The person did it. One that repeats comes due again by itself.
async fn todo_done(State(hub): State<Arc<Hub>>, Path(id): Path<String>, method: Method, uri: Uri, headers: HeaderMap, body: Bytes) -> Res<serde_json::Value> {
    let device = authed(&hub, &method, &uri, &headers, &body)?;
    let store = store_for(&hub, &device)?;
    match store.own(&id)? {
        Some((kind, ..)) if crate::store::OWN_EVENTS.contains(&kind.as_str()) => {}
        _ => return Err(ApiErr::new(StatusCode::NOT_FOUND, "no such reminder or chore")),
    }
    store.own_set(&id, &[("status", "done".to_string())], &format!("device:{}", device.device_id))?;
    hub.bump();
    Ok(Json(serde_json::json!({ "ok": true })))
}

/// How many contacts the box holds.
async fn contacts(State(hub): State<Arc<Hub>>, method: Method, uri: Uri, headers: HeaderMap) -> Res<ContactsInfo> {
    let device = authed(&hub, &method, &uri, &headers, b"")?;
    Ok(Json(store_for(&hub, &device)?.contacts_info()?))
}

/// The phone gives the person's address book, whole; an empty one takes
/// it away again.
async fn contacts_set(State(hub): State<Arc<Hub>>, method: Method, uri: Uri, headers: HeaderMap, body: Bytes) -> Res<ContactsInfo> {
    let device = authed(&hub, &method, &uri, &headers, &body)?;
    let store = store_for(&hub, &device)?;
    let all: Vec<Contact> = parse(&body)?;
    if all.len() > 20_000 {
        return Err(ApiErr::bad("that is more contacts than a box takes"));
    }
    store.contacts_set(&all)?;
    Ok(Json(store.contacts_info()?))
}

/// The views the person can open.
async fn views(State(hub): State<Arc<Hub>>, method: Method, uri: Uri, headers: HeaderMap) -> Res<Vec<ViewInfo>> {
    let device = authed(&hub, &method, &uri, &headers, b"")?;
    let store = store_for(&hub, &device)?;
    crate::day::drop_saved(&store);
    Ok(Json(crate::views::list(store.as_ref()).map_err(ApiErr::bad)?))
}

/// One view, drawn now.
async fn view(State(hub): State<Arc<Hub>>, Path(id): Path<String>, method: Method, uri: Uri, headers: HeaderMap) -> Res<ViewPage> {
    let device = authed(&hub, &method, &uri, &headers, b"")?;
    let store = store_for(&hub, &device)?;
    let (hub2, person) = (hub.clone(), device.person_id.clone());
    let page = tokio::task::spawn_blocking(move || crate::views::page(&hub2, &person, &store, &id))
        .await
        .map_err(|e| ApiErr::bad(e.to_string()))?
        .map_err(ApiErr::bad)?;
    page.map(Json).ok_or_else(|| ApiErr::new(StatusCode::NOT_FOUND, "no such view"))
}

async fn view_remove(State(hub): State<Arc<Hub>>, Path(id): Path<String>, method: Method, uri: Uri, headers: HeaderMap) -> Res<serde_json::Value> {
    let device = authed(&hub, &method, &uri, &headers, b"")?;
    let removed = store_for(&hub, &device)?.view_remove(&id)?;
    hub.bump();
    Ok(Json(serde_json::json!({ "removed": removed })))
}

/// Give the box a model key, tried first, or choose the model.
async fn model_set(State(hub): State<Arc<Hub>>, method: Method, uri: Uri, headers: HeaderMap, body: Bytes) -> Res<ModelInfo> {
    let device = authed(&hub, &method, &uri, &headers, &body)?;
    let store = store_for(&hub, &device)?;
    let set: ModelSet = parse(&body)?;
    hub.model_set(&store, &set).await.map_err(ApiErr::bad)?;
    Ok(Json(hub.model_info(&store)))
}

/// Take the model key away. Workflows that need it are switched off.
async fn model_clear(State(hub): State<Arc<Hub>>, method: Method, uri: Uri, headers: HeaderMap, body: Bytes) -> Res<ModelInfo> {
    let device = authed(&hub, &method, &uri, &headers, &body)?;
    let store = store_for(&hub, &device)?;
    hub.model_clear(&store)?;
    Ok(Json(hub.model_info(&store)))
}

/// The person's answer to a run that waits for one: yes or no to its
/// question, or one of the words its message offered.
async fn run_reply(State(hub): State<Arc<Hub>>, Path(id): Path<String>, method: Method, uri: Uri, headers: HeaderMap, body: Bytes) -> Res<WfRun> {
    let device = authed(&hub, &method, &uri, &headers, &body)?;
    let store = store_for(&hub, &device)?;
    let reply: RunReply = parse(&body)?;
    // A suggestion the box made by itself is answered as a run's question is.
    if crate::suggestions::is(&id) {
        return Ok(Json(
            crate::suggestions::answer(&hub, &device.person_id, &store, &id, &reply.word).map_err(ApiErr::bad)?,
        ));
    }
    Ok(Json(
        hub.workflow_reply(&device.person_id, &store, &id, &reply.word, &reply.picked)
            .map_err(|e| ApiErr::bad(e.to_string()))?,
    ))
}

/// What this person's workflows show on the dashboard now.
async fn cards(State(hub): State<Arc<Hub>>, method: Method, uri: Uri, headers: HeaderMap) -> Res<Vec<Card>> {
    let device = authed(&hub, &method, &uri, &headers, b"")?;
    let store = store_for(&hub, &device)?;
    let mut cards = store.cards()?;
    // What the box suggested by itself waits among them for a yes or no.
    cards.extend(crate::suggestions::cards(&store));
    cards.sort_by_key(|c| !c.urgent);
    Ok(Json(cards))
}

/// The latest things the box told this person, newest first.
async fn notices(State(hub): State<Arc<Hub>>, Query(q): Query<LogQuery>, method: Method, uri: Uri, headers: HeaderMap) -> Res<Vec<Notice>> {
    let device = authed(&hub, &method, &uri, &headers, b"")?;
    Ok(Json(store_for(&hub, &device)?.notices(q.limit.unwrap_or(30).min(500))?))
}

/// One notice by number: what a phone asks for when a push names it.
async fn notice(State(hub): State<Arc<Hub>>, Path(seq): Path<u64>, method: Method, uri: Uri, headers: HeaderMap) -> Res<Notice> {
    let device = signed(&hub, &method, &uri, &headers, b"")?;
    let all = store_for(&hub, &device)?.notices_all(500)?;
    all.into_iter()
        .find(|(n, _)| n.seq == seq)
        .map(|(n, _)| Json(n))
        .ok_or_else(|| ApiErr::new(StatusCode::NOT_FOUND, "no such notice"))
}

/// The person says how useful something the box told them was.
async fn notice_answer(State(hub): State<Arc<Hub>>, Path(seq): Path<u64>, method: Method, uri: Uri, headers: HeaderMap, body: Bytes) -> Res<serde_json::Value> {
    let device = authed(&hub, &method, &uri, &headers, &body)?;
    let store = store_for(&hub, &device)?;
    let said: sprite_proto::NoticeAnswer = parse(&body)?;
    if !["useful", "later", "less"].contains(&said.answer.as_str()) {
        return Err(ApiErr::bad("the answer is useful, later or less"));
    }
    let back_at = crate::rounds::tomorrow(&store, crate::now());
    if !store.notice_judge(seq, &said.answer, back_at)? {
        return Err(ApiErr::new(StatusCode::NOT_FOUND, "no such notice, or it asks for another answer"));
    }
    hub.bump();
    Ok(Json(serde_json::json!({ "answer": said.answer })))
}

/// The person is done with a notice: it leaves their dashboard.
async fn notice_done(State(hub): State<Arc<Hub>>, Path(seq): Path<u64>, method: Method, uri: Uri, headers: HeaderMap) -> Res<serde_json::Value> {
    let device = authed(&hub, &method, &uri, &headers, b"")?;
    store_for(&hub, &device)?.notice_done(seq)?;
    Ok(Json(serde_json::json!({})))
}

#[derive(Deserialize)]
struct LogQuery {
    #[serde(default)]
    limit: Option<usize>,
}

#[derive(Deserialize)]
struct CallsQuery {
    #[serde(default)]
    limit: Option<usize>,
    /// Only this kind of work: `chat`, `workflow:<id>`.
    #[serde(default)]
    task: Option<String>,
}

/// The latest requests to the model and how each went, newest first.
async fn model_calls(State(hub): State<Arc<Hub>>, Query(q): Query<CallsQuery>, method: Method, uri: Uri, headers: HeaderMap) -> Res<Vec<ModelCall>> {
    let device = authed(&hub, &method, &uri, &headers, b"")?;
    Ok(Json(
        store_for(&hub, &device)?.model_calls(q.limit.unwrap_or(100).min(1000), q.task.as_deref())?,
    ))
}

/// One request to the model, with what the model answered.
async fn model_call(State(hub): State<Arc<Hub>>, Path(id): Path<u64>, method: Method, uri: Uri, headers: HeaderMap) -> Res<ModelCallFull> {
    let device = authed(&hub, &method, &uri, &headers, b"")?;
    store_for(&hub, &device)?
        .model_call(id)?
        .map(Json)
        .ok_or_else(|| ApiErr::new(StatusCode::NOT_FOUND, "no such request"))
}

#[derive(Deserialize)]
struct UseQuery {
    /// How many days back, today included; 30 when not given.
    #[serde(default)]
    days: Option<u64>,
}

/// What the model was used for, day by day.
async fn model_use(State(hub): State<Arc<Hub>>, Query(q): Query<UseQuery>, method: Method, uri: Uri, headers: HeaderMap) -> Res<Vec<ModelUse>> {
    let device = authed(&hub, &method, &uri, &headers, b"")?;
    let days = q.days.unwrap_or(30).clamp(1, 3660);
    let from = chrono::DateTime::from_timestamp((now() - (days - 1) * 86400) as i64, 0)
        .unwrap_or_default()
        .format("%Y-%m-%d")
        .to_string();
    Ok(Json(store_for(&hub, &device)?.model_use(&from)?))
}

/// The machine the box runs on.
async fn machine(State(hub): State<Arc<Hub>>, method: Method, uri: Uri, headers: HeaderMap) -> Res<Machine> {
    authed(&hub, &method, &uri, &headers, b"")?;
    Ok(Json(crate::machine::look(&hub.dir)))
}

/// The experiments, each on or off.
async fn experiments(State(hub): State<Arc<Hub>>, method: Method, uri: Uri, headers: HeaderMap) -> Res<Vec<Experiment>> {
    let device = authed(&hub, &method, &uri, &headers, b"")?;
    Ok(Json(crate::problems::experiments(store_for(&hub, &device)?.as_ref())))
}

/// Switch an experiment on or off: the list as it is then.
async fn experiment_set(State(hub): State<Arc<Hub>>, method: Method, uri: Uri, headers: HeaderMap, body: Bytes) -> Res<Vec<Experiment>> {
    let device = authed(&hub, &method, &uri, &headers, &body)?;
    let store = store_for(&hub, &device)?;
    let set: ExperimentSet = parse(&body)?;
    if !crate::problems::set(&store, &set.name, set.on)? {
        return Err(ApiErr::new(StatusCode::NOT_FOUND, "no such experiment"));
    }
    hub.bump();
    Ok(Json(crate::problems::experiments(&store)))
}

/// The person says something went wrong: kept with the experiments that are on now.
async fn problem_add(State(hub): State<Arc<Hub>>, method: Method, uri: Uri, headers: HeaderMap, body: Bytes) -> Res<ProblemReport> {
    let device = authed(&hub, &method, &uri, &headers, &body)?;
    let store = store_for(&hub, &device)?;
    let report = crate::problems::add(&store, parse(&body)?)?;
    hub.bump();
    Ok(Json(report))
}

/// The latest reports of something going wrong, newest first.
async fn problems(State(hub): State<Arc<Hub>>, Query(q): Query<LogQuery>, method: Method, uri: Uri, headers: HeaderMap) -> Res<Vec<ProblemReport>> {
    let device = authed(&hub, &method, &uri, &headers, b"")?;
    Ok(Json(store_for(&hub, &device)?.problems(q.limit.unwrap_or(100).min(1000))?))
}

/// The reports counted by experiment and kind.
async fn problem_groups(State(hub): State<Arc<Hub>>, method: Method, uri: Uri, headers: HeaderMap) -> Res<Vec<ProblemGroup>> {
    let device = authed(&hub, &method, &uri, &headers, b"")?;
    Ok(Json(crate::problems::groups(store_for(&hub, &device)?.as_ref())?))
}

/// Somebody looked at a report.
async fn problem_seen(State(hub): State<Arc<Hub>>, Path(id): Path<u64>, method: Method, uri: Uri, headers: HeaderMap, body: Bytes) -> Res<serde_json::Value> {
    let device = authed(&hub, &method, &uri, &headers, &body)?;
    if !store_for(&hub, &device)?.problem_seen(id)? {
        return Err(ApiErr::new(StatusCode::NOT_FOUND, "no such report"));
    }
    hub.bump();
    Ok(Json(serde_json::json!({})))
}

/// One call of an assistant, with everything it was sent.
async fn access_sent(State(hub): State<Arc<Hub>>, Path(id): Path<u64>, method: Method, uri: Uri, headers: HeaderMap) -> Res<AccessSent> {
    let device = authed(&hub, &method, &uri, &headers, b"")?;
    store_for(&hub, &device)?
        .access_sent(id)?
        .map(Json)
        .ok_or_else(|| ApiErr::new(StatusCode::NOT_FOUND, "no such entry"))
}

async fn access_log(State(hub): State<Arc<Hub>>, Query(q): Query<LogQuery>, method: Method, uri: Uri, headers: HeaderMap) -> Res<Vec<AccessEntry>> {
    let device = authed(&hub, &method, &uri, &headers, b"")?;
    Ok(Json(store_for(&hub, &device)?.access_log(q.limit.unwrap_or(100).min(1000))?))
}

async fn connect_state(State(hub): State<Arc<Hub>>, method: Method, uri: Uri, headers: HeaderMap) -> Res<ConnectState> {
    let device = authed(&hub, &method, &uri, &headers, b"")?;
    Ok(Json(hub.connect_state(&device.person_id)))
}

/// "Connect an assistant" was tapped: for a few minutes, an assistant may ask.
async fn connect_open(State(hub): State<Arc<Hub>>, method: Method, uri: Uri, headers: HeaderMap, body: Bytes) -> Res<ConnectState> {
    let device = authed(&hub, &method, &uri, &headers, &body)?;
    store_for(&hub, &device)?;
    if hub.public_url.is_empty() {
        return Err(ApiErr::new(
            StatusCode::CONFLICT,
            "this Sprite has no public address, so an assistant in the cloud cannot reach it",
        ));
    }
    Ok(Json(hub.connect_open(&device.person_id)))
}

async fn connect_answer(State(hub): State<Arc<Hub>>, Path(id): Path<String>, method: Method, uri: Uri, headers: HeaderMap, body: Bytes) -> Res<ConnectDone> {
    let device = authed(&hub, &method, &uri, &headers, &body)?;
    store_for(&hub, &device)?;
    let answer: ConnectAnswer = parse(&body)?;
    match hub.connect_answer(&device.person_id, &id, answer.approve, answer.write)? {
        Some(agent_id) => Ok(Json(ConnectDone { agent_id })),
        None => Err(ApiErr::new(StatusCode::NOT_FOUND, "that request is no longer waiting")),
    }
}

#[derive(Deserialize)]
struct BrowserQuery {
    #[serde(default)]
    wait: u64,
    executor: Option<String>,
    session: Option<String>,
    limit: Option<usize>,
    /// The app can work on a page behind its own screens, out of sight.
    #[serde(default)]
    behind: bool,
}
async fn browser_next(
    State(hub): State<Arc<Hub>>,
    Query(q): Query<BrowserQuery>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
) -> Res<Option<BrowserDelivery>> {
    let device = authed(&hub, &method, &uri, &headers, b"")?;
    let store = store_for(&hub, &device)?;
    if q.behind {
        crate::parcels::follow(&hub, &device.person_id, &store);
    }
    Ok(Json(
        crate::browser::next(
            &hub,
            &device.person_id,
            &device.device_id,
            &store,
            q.executor.as_deref().unwrap_or("in_app"),
            q.wait,
        )
        .await?,
    ))
}
async fn browser_done(State(hub): State<Arc<Hub>>, method: Method, uri: Uri, headers: HeaderMap, body: Bytes) -> Res<serde_json::Value> {
    let device = authed(&hub, &method, &uri, &headers, &body)?;
    if body.len() > 128_000 {
        return Err(ApiErr::bad("browser result is too large"));
    }
    crate::browser::done(store_for(&hub, &device)?.as_ref(), &device.device_id, parse(&body)?)?;
    hub.bump();
    Ok(Json(serde_json::json!({"ok":true})))
}
async fn browser_control(State(hub): State<Arc<Hub>>, method: Method, uri: Uri, headers: HeaderMap, body: Bytes) -> Res<serde_json::Value> {
    let device = authed(&hub, &method, &uri, &headers, &body)?;
    crate::browser::control(store_for(&hub, &device)?.as_ref(), &device.device_id, parse(&body)?)?;
    hub.bump();
    Ok(Json(serde_json::json!({"ok":true})))
}
async fn browser_sites(State(hub): State<Arc<Hub>>, method: Method, uri: Uri, headers: HeaderMap) -> Res<Vec<String>> {
    let device = authed(&hub, &method, &uri, &headers, b"")?;
    Ok(Json(crate::browser::sites(store_for(&hub, &device)?.as_ref())?))
}
async fn browser_sites_set(State(hub): State<Arc<Hub>>, method: Method, uri: Uri, headers: HeaderMap, body: Bytes) -> Res<Vec<String>> {
    let device = authed(&hub, &method, &uri, &headers, &body)?;
    if body.len() > 32_000 {
        return Err(ApiErr::bad("too many websites"));
    }
    Ok(Json(crate::browser::set_sites(store_for(&hub, &device)?.as_ref(), parse(&body)?)?))
}
async fn browser_steps(State(hub): State<Arc<Hub>>, Query(q): Query<BrowserQuery>, method: Method, uri: Uri, headers: HeaderMap) -> Res<Vec<BrowserRecord>> {
    let device = authed(&hub, &method, &uri, &headers, b"")?;
    Ok(Json(crate::browser::history(
        store_for(&hub, &device)?.as_ref(),
        q.session.as_deref().unwrap_or(""),
        q.limit.unwrap_or(100),
    )?))
}
async fn browser_shot(State(hub): State<Arc<Hub>>, Path(_id): Path<String>, method: Method, uri: Uri, headers: HeaderMap) -> Result<Response, ApiErr> {
    let device = authed(&hub, &method, &uri, &headers, b"")?;
    store_for(&hub, &device)?;
    Err(ApiErr::new(StatusCode::NOT_FOUND, "pictures are not captured by this browser"))
}

async fn measurements(State(hub): State<Arc<Hub>>, Query(q): Query<UseQuery>, method: Method, uri: Uri, headers: HeaderMap) -> Res<serde_json::Value> {
    let device = authed(&hub, &method, &uri, &headers, b"")?;
    let store = store_for(&hub, &device)?;
    let days = q.days.unwrap_or(7).clamp(1, 3660);
    Ok(Json(crate::measurement::summary(&store, (now() / 86400 + 1 - days) * 86400)?))
}
async fn recording(State(hub): State<Arc<Hub>>, method: Method, uri: Uri, headers: HeaderMap) -> Res<bool> {
    let device = authed(&hub, &method, &uri, &headers, b"")?;
    let store = store_for(&hub, &device)?;
    Ok(Json(crate::measurement::enabled(&store)))
}
async fn set_recording(State(hub): State<Arc<Hub>>, method: Method, uri: Uri, headers: HeaderMap, body: Bytes) -> Res<bool> {
    let device = authed(&hub, &method, &uri, &headers, &body)?;
    let store = store_for(&hub, &device)?;
    let enabled: bool = parse(&body)?;
    store.set_meta(crate::measurement::SETTING, &enabled.to_string())?;
    Ok(Json(crate::measurement::enabled(&store)))
}
