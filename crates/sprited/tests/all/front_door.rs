//! The front door: Home Assistant says on its live connection that the
//! doorbell rang, and with a parcel due the person is asked whether it
//! came, with the doorbell's picture. With none due nobody is bothered.
//! Home Assistant is a stand-in.
//!
//! Fetch the plugins first: scripts/fetch-plugins.sh

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::Duration;

use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::{Json, Router, extract::Path, http::HeaderMap, http::StatusCode, routing::get, routing::post};
use serde_json::{Value, json};
use sprite_proto::*;
use sprite_testkit::*;
use tokio::sync::broadcast;

const SPRITED: &str = env!("CARGO_BIN_EXE_sprited");
const FRONT_DOOR: &str = include_str!("../../../../workflows/front-door.json");
const TRACKING: &str = include_str!("../../../../workflows/parcel-tracking.json");
const TOKEN: &str = "a-long-lived-token";
const HOUSE: &str = include_str!("../../../../workflows/house-check.json");
const SINK: &str = "binary_sensor.sink";
const BELL: &str = "event.front_door_chime";
const GIF: &[u8] =
    b"GIF89a\x01\x00\x01\x00\x80\x00\x00\x00\x00\x00\xff\xff\xff!\xf9\x04\x01\x00\x00\x00\x00,\x00\x00\x00\x00\x01\x00\x01\x00\x00\x02\x02D\x01\x00;";

/// The plugins, or none when the pinned Home Assistant plugin is one from
/// before it listened to doorbells.
fn connectors(dir: &std::path::Path) -> Option<String> {
    let from = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/connectors");
    let manifest = std::fs::read_to_string(from.join("home-assistant.json")).expect("fetch the plugins first: scripts/fetch-plugins.sh");
    if !manifest.contains("house_alert") {
        eprintln!("SKIPPED: the pinned home-assistant plugin does not listen yet");
        return None;
    }
    std::fs::create_dir_all(dir).unwrap();
    for id in ["home-assistant", "parcel-dhl-nl", "parcel-postnl"] {
        for file in [format!("{id}.wasm"), format!("{id}.json")] {
            std::fs::copy(from.join(&file), dir.join(&file)).unwrap();
        }
    }
    Some(dir.to_str().unwrap().to_string())
}

fn stamp(at: chrono::DateTime<chrono::Utc>) -> String {
    at.format("%Y-%m-%dT%H:%M:%S%.3f+00:00").to_string()
}

/// A ring: what Google knows it by, and how many seconds ago it was.
type Rung = (&'static str, i64);

/// One phone or plugin on the live connection, as Home Assistant treats it.
async fn live(mut socket: WebSocket, mut rings: broadcast::Receiver<Rung>, listening: Arc<AtomicU32>, wet: Arc<AtomicBool>) {
    let say = |v: Value| Message::Text(v.to_string().into());
    socket.send(say(json!({ "type": "auth_required", "ha_version": "2030.1.0" }))).await.unwrap();
    let Some(Ok(Message::Text(auth))) = socket.recv().await else { return };
    let auth: Value = serde_json::from_str(&auth).unwrap();
    assert_eq!((auth["type"].as_str(), auth["access_token"].as_str()), (Some("auth"), Some(TOKEN)));
    socket.send(say(json!({ "type": "auth_ok" }))).await.unwrap();
    let Some(Ok(Message::Text(follow))) = socket.recv().await else { return };
    let follow: Value = serde_json::from_str(&follow).unwrap();
    assert_eq!(
        (follow["type"].as_str(), &follow["entity_ids"]),
        (Some("subscribe_entities"), &json!([BELL, SINK]))
    );
    socket
        .send(say(json!({ "id": 1, "type": "result", "success": true, "result": null })))
        .await
        .unwrap();
    let first = json!({ "a": { BELL: { "s": "unknown", "a": { "device_class": "doorbell", "friendly_name": "Front door Chime" }, "c": "x", "lc": 1.0 } } });
    socket.send(say(json!({ "id": 1, "type": "event", "event": first }))).await.unwrap();
    listening.fetch_add(1, Ordering::SeqCst);
    while let Ok((event, ago)) = rings.recv().await {
        if event == "leak" {
            wet.store(true, Ordering::SeqCst);
            let change = json!({ "c": { SINK: { "+": { "s": "on", "lc": 2.0 } } } });
            socket.send(say(json!({ "id": 1, "type": "event", "event": change }))).await.unwrap();
            continue;
        }
        let at = stamp(chrono::Utc::now() - chrono::Duration::seconds(ago));
        let change = json!({ "c": { BELL: { "+": { "s": at, "lc": 2.0, "a": { "event_type": "ring", "nest_event_id": event } } } } });
        socket.send(say(json!({ "id": 1, "type": "event", "event": change }))).await.unwrap();
    }
}

async fn home(rings: broadcast::Sender<Rung>, listening: Arc<AtomicU32>) -> std::net::SocketAddr {
    fn known(headers: &HeaderMap) -> Result<(), StatusCode> {
        let good = headers.get("authorization").is_some_and(|v| v == format!("Bearer {TOKEN}").as_str());
        if good { Ok(()) } else { Err(StatusCode::UNAUTHORIZED) }
    }
    let wet = Arc::new(AtomicBool::new(false));
    let sink = wet.clone();
    let app = Router::new()
        .route("/api/", get(|| async { Json(json!({ "message": "API running." })) }))
        .route(
            "/api/states",
            get(move |headers: HeaderMap| async move {
                let sink = if sink.load(Ordering::SeqCst) { "on" } else { "off" };
                known(&headers).map(|_| {
                    Json(json!([
                        { "entity_id": SINK, "state": sink, "attributes": { "device_class": "moisture", "friendly_name": "Under the sink" } },
                        { "entity_id": BELL, "state": "unknown", "attributes": { "device_class": "doorbell", "friendly_name": "Front door Chime" } },
                        { "entity_id": "event.front_door_motion", "state": stamp(chrono::Utc::now() - chrono::Duration::hours(9)), "attributes": { "device_class": "motion", "event_type": "camera_person", "friendly_name": "Front door Motion" } }
                    ]))
                })
            }),
        )
        .route(
            "/api/template",
            post(|headers: HeaderMap, Json(asked): Json<Value>| async move {
                known(&headers).map(|_| {
                    if asked["template"].as_str().unwrap().contains("states.event") {
                        format!("{BELL}\tdevice1\nevent.front_door_motion\tdevice1\n")
                    } else {
                        "device1".to_string()
                    }
                })
            }),
        )
        .route(
            "/api/nest/event_media/{device}/{event}/thumbnail",
            get(|Path((device, event)): Path<(String, String)>, headers: HeaderMap| async move {
                known(&headers)?;
                if (device.as_str(), event.as_str()) == ("device1", "Wy/+=") { Ok(GIF.to_vec()) } else { Err(StatusCode::NOT_FOUND) }
            }),
        )
        .route(
            "/api/websocket",
            get(move |up: WebSocketUpgrade| {
                let (rings, listening, wet) = (rings.subscribe(), listening.clone(), wet.clone());
                async move { up.on_upgrade(move |socket| live(socket, rings, listening, wet)) }
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    addr
}

async fn until<T, F: AsyncFnMut() -> T>(what: &str, mut ask: F, done: impl Fn(&T) -> bool) -> T {
    for _ in 0..600 {
        let answer = ask().await;
        if done(&answer) {
            return answer;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("waited a minute for {what}");
}

/// A claimed box connected to the home, once it listens to the doorbell.
async fn connected(dir: &std::path::Path, plugins: String, rings: &broadcast::Sender<Rung>) -> (BoxProc, Phone, SourceInfo) {
    let listening = Arc::new(AtomicU32::new(0));
    let addr = home(rings.clone(), listening.clone()).await;
    let env = [("SPRITE_CONNECTORS", plugins), ("SPRITE_TEST_PLAIN_CONNECTIONS", "1".to_string())];
    let sprite = BoxProc::start_with(SPRITED, &dir.join("data"), &env).await;
    let phone = Phone::claim(sprite.addr, &sprite.claim_link(), "Noor").await;
    assert_eq!(phone.send("PUT", "/v1/zone", Some(json!({ "utc_offset_min": 0 }))).await.0, 200);
    let source: SourceInfo = phone
        .post(
            "/v1/sources",
            json!({ "connector": "home-assistant", "settings": { "address": format!("http://{addr}"), "token": TOKEN } }),
        )
        .await;
    until("the plugin to listen", async || listening.load(Ordering::SeqCst), |n| *n >= 1).await;
    (sprite, phone, source)
}

/// A workflow that writes this down about one parcel, once.
fn parcel(name: &str, fields: Value) -> Value {
    json!({ "name": name, "start": { "now": true }, "initial": "KEEP", "states": { "KEEP": {
        "entry": [{ "record": "parcel", "key": "bell", "title": "The Bike Shop: a bell", "fields": fields }], "final": true } } })
}

/// Have it written down, and wait until it is: the box answers before a
/// workflow that starts now has run.
async fn written(phone: &Phone, note: Value) {
    let note: WorkflowInfo = phone.post("/v1/workflows", note).await;
    let runs = async || phone.get::<WorkflowInfo>(&format!("/v1/workflows/{}", note.id)).await.recent;
    until("the parcel to be written down", runs, |r| r.iter().any(|r| r.outcome == "done")).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_ring_with_a_parcel_due_asks_whether_it_came_and_shows_who_rang() {
    let dir = tempfile::tempdir().unwrap();
    let Some(plugins) = connectors(&dir.path().join("connectors")) else { return };
    let (rings, _) = broadcast::channel(8);
    let (_sprite, phone, source) = connected(dir.path(), plugins, &rings).await;
    let door: WorkflowInfo = phone.post("/v1/workflows", serde_json::from_str::<Value>(FRONT_DOOR).unwrap()).await;
    let runs = async || phone.get::<WorkflowInfo>(&format!("/v1/workflows/{}", door.id)).await.recent;

    // Nothing is due: it ends without a word.
    rings.send(("none", 120)).unwrap();
    until("the first ring", runs, |r| r.len() == 1 && r[0].outcome == "done").await;
    assert!(phone.get::<Vec<Notice>>("/v1/notices").await.is_empty());

    // Now a parcel is out for delivery.
    let out = json!({ "delivered": "no", "status": "Out for delivery" });
    written(&phone, parcel("Shipped", out)).await;

    // The same visitor rings again within the minute: that is not another ring.
    // Then somebody rings now.
    rings.send(("again", 90)).unwrap();
    rings.send(("Wy/+=", 0)).unwrap();
    until("the second ring", runs, |r| r.len() == 2).await;
    let second = runs().await.remove(0);
    assert_ne!(second.outcome, "done", "it ended without asking: {second:?}");
    let asked = until("the question", async || phone.get::<Vec<Notice>>("/v1/notices").await, |n| !n.is_empty()).await;
    assert_eq!(asked[0].title, "Did it arrive? The Bike Shop: a bell");
    assert!(asked[0].text.starts_with("Someone rang at "), "{}", asked[0].text);
    assert_eq!(asked[0].choices, ["yes", "no"]);
    assert!(!asked[0].picture.is_empty(), "the doorbell's picture is not with it");
    let (status, file) = phone.send("GET", &format!("/v1/files/{}", asked[0].picture), None).await;
    assert_eq!(status, 200, "{file}");

    // Yes: it is written down.
    let _: WfRun = phone.post(&format!("/v1/runs/{}/reply", asked[0].run), json!({ "word": "yes" })).await;
    until("the answer", runs, |r| r.len() == 2 && r.iter().all(|r| r.outcome == "done")).await;
    // Only the rings are kept, and of the two only what they were.
    let source: SourceInfo = phone.get(&format!("/v1/sources/{}", source.id)).await;
    assert_eq!(source.items, 2);
}

/// Several due: the one expected nearest to the ring comes first, and only
/// the ones picked are written down as here. The doorbell gave no picture,
/// and the question says so.
#[tokio::test(flavor = "multi_thread")]
async fn a_ring_with_several_parcels_due_asks_which_came() {
    let dir = tempfile::tempdir().unwrap();
    let Some(plugins) = connectors(&dir.path().join("connectors")) else { return };
    let (rings, _) = broadcast::channel(8);
    let (_sprite, phone, _) = connected(dir.path(), plugins, &rings).await;
    // As shipped it tries for the picture for three quarters of a minute.
    let mut def: Value = serde_json::from_str(FRONT_DOOR).unwrap();
    for state in ["SOON", "LATER"] {
        def["states"][state]["after"][0]["delay"] = json!("1s");
    }
    let door: WorkflowInfo = phone.post("/v1/workflows", def).await;
    let runs = async || phone.get::<WorkflowInfo>(&format!("/v1/workflows/{}", door.id)).await.recent;
    let at = |hours: i64| (chrono::Utc::now() - chrono::Duration::hours(hours)).to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    let one = |name: &str, hours: i64| json!({ "record": "parcel", "key": name, "title": name, "at": at(hours), "fields": { "delivered": "no" } });
    let all = json!({ "name": "Shipped", "start": { "now": true }, "initial": "KEEP", "states": { "KEEP": {
        "entry": [one("lamp", 30), one("bell", 1), one("book", 40), one("soap", 50), one("tea", 60)], "final": true } } });
    written(&phone, all).await;

    rings.send(("nothing", 120)).unwrap();
    let asked = until("the question", async || phone.get::<Vec<Notice>>("/v1/notices").await, |n| !n.is_empty()).await;
    assert_eq!(asked[0].title, "Which parcels arrived?");
    let names: Vec<&str> = asked[0].picks.iter().map(|p| p.name.as_str()).collect();
    assert_eq!(names, ["bell", "lamp", "book", "soap", "tea"]);
    assert_eq!(asked[0].choices, ["all", "none"]);
    assert!(asked[0].picture.is_empty());
    assert!(
        asked[0].text.contains("No picture came with it: the picture is not there, or not yet."),
        "{}",
        asked[0].text
    );

    // The Mind page has the same to pick from. Nothing picked is no answer.
    let mind: sprite_proto::Mind = phone.get("/v1/mind").await;
    assert_eq!(mind.things[0].picks, asked[0].picks);
    let path = format!("/v1/mind/{}", asked[0].run);
    assert_eq!(phone.send("POST", &path, Some(json!({ "word": "picked", "picked": [] }))).await.0, 400);
    let _: Value = phone.post(&path, json!({ "word": "picked", "picked": ["0", "2"] })).await;
    until("the answer", runs, |r| r.iter().all(|r| r.outcome == "done")).await;

    // The next ring asks about the ones that did not come.
    rings.send(("later", 0)).unwrap();
    let again = until(
        "the next question",
        async || phone.get::<Vec<Notice>>("/v1/notices").await,
        |n| !n.is_empty() && n[0].run != asked[0].run,
    )
    .await;
    let names: Vec<&str> = again[0].picks.iter().map(|p| p.name.as_str()).collect();
    assert_eq!(names, ["lamp", "soap", "tea"]);
    // Put off until tomorrow, it leaves the page and the dashboard.
    let mind: sprite_proto::Mind = phone.post(&format!("/v1/mind/{}/later", again[0].run), json!({})).await;
    assert!(mind.things.is_empty(), "{:?}", mind.things);
    assert!(phone.get::<Vec<Notice>>("/v1/notices").await.iter().all(|n| n.run != again[0].run));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_parcel_said_to_be_delivered_is_held_against_what_the_door_saw() {
    let dir = tempfile::tempdir().unwrap();
    let Some(plugins) = connectors(&dir.path().join("connectors")) else { return };
    let (rings, _) = broadcast::channel(8);
    let (_sprite, phone, _) = connected(dir.path(), plugins, &rings).await;
    // As shipped the record is looked at after half an hour.
    let mut tracking: Value = serde_json::from_str(TRACKING).unwrap();
    tracking["states"]["BY_MAIL"]["after"][0]["delay"] = json!("3s");
    let _: WorkflowInfo = phone.post("/v1/workflows", tracking).await;
    let out = json!({ "delivered": "no", "status": "shipped", "carrier": "other", "shop": "The Bike Shop", "item": "a bell" });
    written(&phone, parcel("Shipped", out)).await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    written(&phone, parcel("Came", json!({ "delivered": "yes" }))).await;

    let asked = until("the question", async || phone.get::<Vec<Notice>>("/v1/notices").await, |n| !n.is_empty()).await;
    assert!(asked[0].title.starts_with("Delivered: "), "{asked:?}");
    assert!(
        asked[0]
            .text
            .ends_with("Nobody was seen at the front door in the last 6 hours. Do you have it?"),
        "{}",
        asked[0].text
    );
    // No: where to look, and it is asked again tomorrow.
    let _: WfRun = phone.post(&format!("/v1/runs/{}/reply", asked[0].run), json!({ "word": "no" })).await;
    let told = until(
        "where to look",
        async || phone.get::<Vec<Notice>>("/v1/notices").await,
        |n| n.iter().any(|n| n.title.starts_with("Not here yet")),
    )
    .await;
    assert!(told[0].text.contains("neighbour"), "{told:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_leak_is_told_the_moment_it_is_sensed() {
    let dir = tempfile::tempdir().unwrap();
    let Some(plugins) = connectors(&dir.path().join("connectors")) else { return };
    let (rings, _) = broadcast::channel(8);
    let (_sprite, phone, _) = connected(dir.path(), plugins, &rings).await;
    let _: WorkflowInfo = phone.post("/v1/workflows", serde_json::from_str::<Value>(HOUSE).unwrap()).await;
    assert!(phone.get::<Vec<Notice>>("/v1/notices").await.is_empty());
    rings.send(("leak", 0)).unwrap();
    let told = until("the leak", async || phone.get::<Vec<Notice>>("/v1/notices").await, |n| !n.is_empty()).await;
    assert_eq!(told[0].title, "Under the sink is wet");
    assert_eq!(told[0].text, "");
}
