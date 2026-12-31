//! A new device on the home network: the NetAlertX plugin brings it in and
//! the person is asked whether it is theirs. What was there when it was
//! connected is not asked about. NetAlertX is a stand-in.
//!
//! Fetch the plugins first: scripts/fetch-plugins.sh

use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::{Json, Router, http::HeaderMap, http::StatusCode, routing::get};
use serde_json::{Value, json};
use sprite_proto::*;
use sprite_testkit::*;

const SPRITED: &str = env!("CARGO_BIN_EXE_sprited");
const NEW_DEVICE: &str = include_str!("../../../../workflows/new-device.json");
const TOKEN: &str = "t_a-token";

fn connectors(dir: &std::path::Path) -> Option<String> {
    let from = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/connectors");
    if !from.join("netalertx.wasm").exists() {
        eprintln!("SKIPPED: the netalertx plugin is not among the pinned ones yet");
        return None;
    }
    std::fs::create_dir_all(dir).unwrap();
    for file in ["netalertx.wasm", "netalertx.json"] {
        std::fs::copy(from.join(file), dir.join(file)).unwrap();
    }
    Some(dir.to_str().unwrap().to_string())
}

type Devices = Arc<Mutex<Vec<Value>>>;

fn device(mac: &str, name: &str, ip: &str) -> Value {
    json!({ "devMac": mac, "devName": name, "devVendor": "Lamp Works", "devLastIP": ip, "devPresentLastScan": 1 })
}

async fn netalertx(devices: Devices) -> std::net::SocketAddr {
    let app = Router::new().route(
        "/devices",
        get(move |headers: HeaderMap| async move {
            if headers.get("authorization").is_some_and(|v| v == format!("Bearer {TOKEN}").as_str()) {
                Ok(Json(json!({ "success": true, "devices": *devices.lock().unwrap() })))
            } else {
                Err(StatusCode::FORBIDDEN)
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    addr
}

async fn until<T, F: AsyncFnMut() -> T>(what: &str, mut ask: F, done: impl Fn(&T) -> bool) -> T {
    for _ in 0..300 {
        let answer = ask().await;
        if done(&answer) {
            return answer;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("waited 30 seconds for {what}");
}

/// The plugin against the stand-in: a wrong token is refused in words, and
/// what the home already has starts nothing.
#[tokio::test(flavor = "multi_thread")]
async fn connecting_checks_the_token_and_asks_about_nothing_already_there() {
    let dir = tempfile::tempdir().unwrap();
    let Some(plugins) = connectors(&dir.path().join("connectors")) else { return };
    let devices: Devices = Arc::new(Mutex::new(vec![device("00:00:5E:00:53:01", "oven", "192.168.1.10")]));
    let addr = netalertx(devices).await;
    let env = [("SPRITE_CONNECTORS", plugins), ("SPRITE_TEST_PLAIN_CONNECTIONS", "1".to_string())];
    let sprite = BoxProc::start_with(SPRITED, &dir.path().join("data"), &env).await;
    let phone = Phone::claim(sprite.addr, &sprite.claim_link(), "Noor").await;
    let with = |token: &str| json!({ "connector": "netalertx", "settings": { "address": format!("http://{addr}"), "token": token } });
    let (status, said) = phone.send("POST", "/v1/sources", Some(with("wrong"))).await;
    assert_eq!(status, 400, "{said}");
    assert!(said.to_string().contains("did not accept the API token"), "{said}");
    let source: SourceInfo = phone.post("/v1/sources", with(TOKEN)).await;
    let _: WorkflowInfo = phone.post("/v1/workflows/ready/new-device", json!({})).await;
    tokio::time::sleep(Duration::from_secs(3)).await;
    let source: SourceInfo = phone.get(&format!("/v1/sources/{}", source.id)).await;
    assert_eq!(source.items, 0, "{source:?}");
    assert!(phone.get::<Vec<Notice>>("/v1/notices").await.is_empty());
}

/// The question and its answers, with the item written down by a workflow
/// in the plugin's place: the plugin looks only every five minutes.
#[tokio::test(flavor = "multi_thread")]
async fn a_new_device_is_asked_about_and_an_unknown_one_gets_steps() {
    let dir = tempfile::tempdir().unwrap();
    let sprite = BoxProc::start(SPRITED, &dir.path().join("data")).await;
    let phone = Phone::claim(sprite.addr, &sprite.claim_link(), "Noor").await;
    assert_eq!(phone.send("PUT", "/v1/zone", Some(json!({ "utc_offset_min": 0 }))).await.0, 200);
    let joins = |name: &str| {
        json!({ "name": format!("{name} joins"), "start": { "now": true }, "initial": "KEEP", "states": { "KEEP": {
            "entry": [{ "record": "network_device", "key": name, "title": format!("New device on your network: {name}"),
                "fields": { "about": "Made by Lamp Works. Address 192.168.1.11, 00:00:5e:00:53:02." } }], "final": true } } })
    };
    // The box takes a workflow only for a kind something on it brings in.
    // This one was there before, so nothing is asked about it.
    let oven: WorkflowInfo = phone.post("/v1/workflows", joins("oven")).await;
    let kept = async || phone.get::<WorkflowInfo>(&format!("/v1/workflows/{}", oven.id)).await.recent;
    until("the oven to be written down", kept, |r| r.iter().any(|r| r.outcome == "done")).await;
    let asks: WorkflowInfo = phone.post("/v1/workflows", serde_json::from_str::<Value>(NEW_DEVICE).unwrap()).await;
    let runs = async || phone.get::<WorkflowInfo>(&format!("/v1/workflows/{}", asks.id)).await.recent;
    let notices = async || phone.get::<Vec<Notice>>("/v1/notices").await;

    // Ours: nothing more is said.
    let _: WorkflowInfo = phone.post("/v1/workflows", joins("lamp")).await;
    let asked = until("the question", notices, |n| n.iter().any(|n| n.title.ends_with("lamp"))).await;
    let lamp = asked.iter().find(|n| n.title.ends_with("lamp")).unwrap();
    assert_eq!(lamp.title, "New device on your network: lamp");
    assert!(lamp.text.starts_with("Seen at ") && lamp.text.contains("192.168.1.11"), "{}", lamp.text);
    assert_eq!(lamp.choices, ["ours", "unknown"]);
    let _: WfRun = phone.post(&format!("/v1/runs/{}/reply", lamp.run), json!({ "word": "ours" })).await;
    until("the end", runs, |r| r.len() == 1 && r[0].outcome == "done").await;

    // Unknown: what to do, until it is done.
    let _: WorkflowInfo = phone.post("/v1/workflows", joins("thing")).await;
    let asked = until("the second question", notices, |n| n.iter().any(|n| n.title.ends_with("thing"))).await;
    let run = asked.iter().find(|n| n.title.ends_with("thing")).unwrap().run.clone();
    let _: WfRun = phone.post(&format!("/v1/runs/{run}/reply"), json!({ "word": "unknown" })).await;
    let steps = until("the steps", notices, |n| n.iter().any(|n| n.title.starts_with("What to do"))).await;
    let steps = steps.iter().find(|n| n.title.starts_with("What to do")).unwrap();
    assert!(steps.text.contains("192.168.1.11") && steps.text.contains("Wi-Fi password"), "{}", steps.text);
    let _: WfRun = phone.post(&format!("/v1/runs/{}/reply", steps.run), json!({ "word": "done" })).await;
    until("the end", runs, |r| r.len() == 2 && r.iter().all(|r| r.outcome == "done")).await;
}
