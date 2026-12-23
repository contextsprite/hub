//! NS trains needs a key from the person. Its manifest says how to get
//! one, and the box tries the key when they connect: a wrong one is told
//! there and then, and nothing is kept. NS is a stand-in here.
//!
//! Fetch the plugins first: scripts/fetch-plugins.sh

use std::sync::{Arc, Mutex};

use axum::{
    Json, Router,
    extract::{RawQuery, Request},
    http::StatusCode,
    middleware::{self, Next},
    response::Response,
    routing::get,
};
use serde_json::{Value, json};
use sprite_proto::*;
use sprite_testkit::*;

const SPRITED: &str = env!("CARGO_BIN_EXE_sprited");

fn connectors(dir: &std::path::Path) -> String {
    let from = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/connectors");
    std::fs::create_dir_all(dir).unwrap();
    std::fs::copy(from.join("train-ns.wasm"), dir.join("train-ns.wasm")).expect("fetch the plugins first: scripts/fetch-plugins.sh");
    let mut manifest: Value = serde_json::from_str(&std::fs::read_to_string(from.join("train-ns.json")).unwrap()).unwrap();
    manifest["hosts"] = json!(["{host}"]);
    let settings = manifest["settings"].as_array_mut().unwrap();
    settings.push(json!({ "name": "host", "label": "Host", "default": "" }));
    settings.push(json!({ "name": "base_url", "label": "NS", "default": "" }));
    std::fs::write(dir.join("train-ns.json"), manifest.to_string()).unwrap();
    dir.to_str().unwrap().to_string()
}

async fn keyed(request: Request, next: Next) -> Result<Response, StatusCode> {
    match request.headers().get("ocp-apim-subscription-key").and_then(|k| k.to_str().ok()) {
        Some("good-key") => Ok(next.run(request).await),
        _ => Err(StatusCode::UNAUTHORIZED),
    }
}

/// A stand-in for NS that takes one key and remembers what it was asked.
async fn service(asked: Arc<Mutex<Vec<String>>>) -> std::net::SocketAddr {
    let (a, b, c) = (asked.clone(), asked.clone(), asked);
    let app = Router::new()
        .route(
            "/v2/stations",
            get(move || async move {
                a.lock().unwrap().push("stations".into());
                Json(json!({ "payload": [
                    { "code": "UTO", "namen": { "lang": "Utrecht Overvecht", "middel": "Utrecht Overvecht", "kort": "Overvecht" } },
                    { "code": "UT", "namen": { "lang": "Utrecht Centraal", "middel": "Utrecht C.", "kort": "Utrecht C" } },
                    { "code": "ASD", "namen": { "lang": "Amsterdam Centraal", "middel": "Amsterdam C.", "kort": "Amsterdam C" }, "synoniemen": ["Amsterdam CS"] },
                ] }))
            }),
        )
        .route(
            "/v2/departures",
            get(move |RawQuery(q): RawQuery| async move {
                b.lock().unwrap().push(format!("departures?{}", q.unwrap_or_default()));
                Json(json!({ "payload": { "departures": [
                    { "direction": "Amsterdam Centraal", "plannedDateTime": "2030-01-05T12:41:00+0100", "actualDateTime": "2030-01-05T12:44:00+0100",
                      "plannedTrack": "5", "actualTrack": "7", "product": { "longCategoryName": "Intercity" }, "cancelled": false },
                ] } }))
            }),
        )
        .route(
            "/v3/trips",
            get(move |RawQuery(q): RawQuery| async move {
                c.lock().unwrap().push(format!("trips?{}", q.unwrap_or_default()));
                Json(json!({ "trips": [{ "plannedDurationInMinutes": 27, "transfers": 0, "status": "NORMAL",
                    "legs": [{ "origin": { "name": "Utrecht Centraal", "plannedDateTime": "2030-01-05T12:41:00+0100", "plannedTrack": "5" },
                               "destination": { "name": "Amsterdam Centraal", "plannedDateTime": "2030-01-05T13:08:00+0100" },
                               "product": { "displayName": "NS Intercity" } }] }] }))
            }),
        )
        .layer(middleware::from_fn(keyed));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    addr
}

#[tokio::test(flavor = "multi_thread")]
async fn a_key_is_explained_and_tried_when_connecting() {
    let dir = tempfile::tempdir().unwrap();
    let asked = Arc::new(Mutex::new(Vec::new()));
    let addr = service(asked.clone()).await;
    let env = [
        ("SPRITE_CONNECTORS", connectors(&dir.path().join("connectors"))),
        ("SPRITE_TEST_PLAIN_CONNECTIONS", "1".to_string()),
    ];
    let sprite = BoxProc::start_with(SPRITED, &dir.path().join("data"), &env).await;
    let phone = Phone::claim(sprite.addr, &sprite.claim_link(), "Noor").await;
    let info: Info = phone.http.get(format!("{}/v1/info", phone.base)).send().await.unwrap().json().await.unwrap();
    let created: AgentCreated = phone
        .post(
            "/v1/agents",
            NewAgent {
                name: "claude".into(),
                grants: vec![],
            },
        )
        .await;
    let agent = Agent::connect(sprite.addr, &info.cert_pem, &created.token).await;
    let grants = json!({ "grants": [{ "type": "plugin:train-ns", "access": "read" }] });
    let (status, _) = phone.send("PUT", &format!("/v1/agents/{}", created.agent_id), Some(grants)).await;
    assert_eq!(status, 200);

    // The app is told how the person gets what is asked for, and where.
    let plugins: Vec<ConnectorInfo> = phone.get("/v1/connectors").await;
    let trains = plugins.iter().find(|p| p.id == "train-ns").unwrap();
    let key = trains.settings.iter().find(|f| f.name == "key").unwrap();
    assert!(key.secret && key.help.contains("Free") && key.help.contains("primary key"), "{}", key.help);
    assert_eq!(key.link, "https://apiportal.ns.nl");
    // What the box tries on connecting is not a tool for assistants.
    assert_eq!(trains.check, "check");
    assert!(trains.actions.iter().all(|a| a.name != "check"));

    // A wrong key is told at once, in words that say what to do, and nothing is kept.
    let with =
        |key: &str| json!({ "connector": "train-ns", "name": "", "settings": { "key": key, "host": addr.to_string(), "base_url": format!("http://{addr}") } });
    let (status, said) = phone.send("POST", "/v1/sources", Some(with("wrong-key"))).await;
    assert_eq!(status, 400);
    let said = said["error"].as_str().unwrap();
    assert!(said.contains("NS did not accept the key") && said.contains("apiportal.ns.nl"), "{said}");
    let sources: Vec<SourceInfo> = phone.get("/v1/sources").await;
    assert!(sources.is_empty());
    // Without one there is nothing to try.
    let (status, said) = phone.send("POST", "/v1/sources", Some(with(""))).await;
    assert_eq!(status, 400);
    assert_eq!(said["error"], "NS key is needed");

    // The right key connects, and is not shown again.
    let source: SourceInfo = phone.post("/v1/sources", with(" good-key\n")).await;
    assert!(!serde_json::to_string(&source).unwrap().contains("good-key"));

    let trips = agent
        .call(
            "train-ns_trips",
            json!({ "from": "utrecht", "to": "Amsterdam CS", "at": "2030-01-05T12:30:00+01:00" }),
        )
        .await;
    assert_eq!(
        (trips["from"].as_str(), trips["to"].as_str()),
        (Some("Utrecht Centraal"), Some("Amsterdam Centraal"))
    );
    assert_eq!(trips["trips"][0]["depart"], "12:41");
    assert_eq!(trips["trips"][0]["arrive"], "13:08");
    assert_eq!(trips["trips"][0]["minutes"], 27);
    let next = agent.call("train-ns_departures", json!({ "station": "UT", "max": 3 })).await;
    assert_eq!(next["departures"][0]["delay_min"], 3);
    assert_eq!(next["departures"][0]["track"], "7");
    let said = agent.refused("train-ns_departures", json!({ "station": "Atlantis" })).await;
    assert!(said.contains("no station like “Atlantis”"), "{said}");

    let asked = asked.lock().unwrap().clone();
    // The list of stations was fetched when the key was tried, and kept.
    assert_eq!(asked.iter().filter(|a| *a == "stations").count(), 1, "{asked:?}");
    assert!(
        asked
            .iter()
            .any(|a| a.starts_with("trips?fromStation=UT&toStation=ASD&dateTime=2030-01-05T12%3A30%3A00%2B01%3A00")),
        "{asked:?}"
    );
    assert!(asked.iter().any(|a| a == "departures?station=UT&maxJourneys=3"), "{asked:?}");
}

/// The same against NS itself, with the plugin as shipped and a real key:
///   NS_KEY=<key> cargo test -p sprited --test all train_ns_source:: -- --ignored --nocapture
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a key from NS, see above"]
async fn the_real_ns_answers() {
    let key = std::env::var("NS_KEY").expect("set NS_KEY");
    let dir = tempfile::tempdir().unwrap();
    let from = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/connectors");
    let env = [("SPRITE_CONNECTORS", from.to_str().unwrap().to_string())];
    let sprite = BoxProc::start_with(SPRITED, &dir.path().join("data"), &env).await;
    let phone = Phone::claim(sprite.addr, &sprite.claim_link(), "Noor").await;
    let info: Info = phone.http.get(format!("{}/v1/info", phone.base)).send().await.unwrap().json().await.unwrap();
    let created: AgentCreated = phone
        .post(
            "/v1/agents",
            NewAgent {
                name: "claude".into(),
                grants: vec![],
            },
        )
        .await;
    let agent = Agent::connect(sprite.addr, &info.cert_pem, &created.token).await;
    let grants = json!({ "grants": [{ "type": "plugin:train-ns", "access": "read" }] });
    phone.send("PUT", &format!("/v1/agents/{}", created.agent_id), Some(grants)).await;

    let with = |key: &str| json!({ "connector": "train-ns", "name": "", "settings": { "key": key } });
    let (status, said) = phone.send("POST", "/v1/sources", Some(with("0123456789abcdef0123456789abcdef"))).await;
    println!("a made-up key: {status} {}", said["error"]);
    assert_eq!(status, 400);
    assert!(said["error"].as_str().unwrap().contains("NS did not accept the key"), "{said}");

    let (status, said) = phone.send("POST", "/v1/sources", Some(with(&key))).await;
    assert_eq!(status, 200, "{}", said["error"]);

    let trips = agent.call("train-ns_trips", json!({ "from": "Amsterdam Centraal", "to": "utrecht" })).await;
    println!("trips: {trips}");
    assert_eq!(trips["to"], "Utrecht Centraal");
    assert!(!trips["trips"].as_array().unwrap().is_empty());
    assert!(trips["trips"][0]["depart"].as_str().unwrap().len() == 5);
    let next = agent.call("train-ns_departures", json!({ "station": "Schiphol", "max": 3 })).await;
    println!("departures: {next}");
    assert_eq!(next["departures"].as_array().unwrap().len(), 3);
    let works = agent.call("train-ns_disruptions", json!({})).await;
    println!("disruptions: {}", works["disruptions"].as_array().unwrap().len());
    let near = agent.call("train-ns_disruptions", json!({ "station": "Amsterdam Centraal" })).await;
    println!("near Amsterdam Centraal: {near}");
}

/// Whoever runs the box can hand it a source as a file, to move a key
/// from another program on the machine: it is tried like any other,
/// connected for the person who has unlocked, and the file is removed.
#[tokio::test(flavor = "multi_thread")]
async fn a_source_is_taken_from_a_file_in_the_data_folder() {
    let dir = tempfile::tempdir().unwrap();
    let addr = service(Arc::new(Mutex::new(Vec::new()))).await;
    let env = [
        ("SPRITE_CONNECTORS", connectors(&dir.path().join("connectors"))),
        ("SPRITE_TEST_PLAIN_CONNECTIONS", "1".to_string()),
    ];
    let data = dir.path().join("data");
    let sprite = BoxProc::start_with(SPRITED, &data, &env).await;
    let phone = Phone::claim(sprite.addr, &sprite.claim_link(), "Noor").await;

    let import = data.join("import");
    std::fs::create_dir_all(&import).unwrap();
    let with =
        |key: &str| json!({ "connector": "train-ns", "settings": { "key": key, "host": addr.to_string(), "base_url": format!("http://{addr}") } }).to_string();
    std::fs::write(import.join("notes.txt"), "left alone").unwrap();

    // A wrong key: the file goes, and nothing stays connected.
    std::fs::write(import.join("wrong.json"), with("wrong-key")).unwrap();
    let mut sources: Vec<SourceInfo> = Vec::new();
    for _ in 0..300 {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        sources = phone.get("/v1/sources").await;
        if sources.is_empty() && !import.join("wrong.json").exists() {
            break;
        }
    }
    assert!(sources.is_empty() && !import.join("wrong.json").exists(), "{sources:?}");
    tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    let sources: Vec<SourceInfo> = phone.get("/v1/sources").await;
    assert!(sources.is_empty(), "{sources:?}");

    std::fs::write(import.join("ns.json"), with("good-key")).unwrap();
    let mut sources: Vec<SourceInfo> = Vec::new();
    for _ in 0..300 {
        sources = phone.get("/v1/sources").await;
        // The box removes the file a moment after it has taken the source.
        if !sources.is_empty() && !import.join("ns.json").exists() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    assert_eq!(sources.len(), 1, "{sources:?}");
    assert_eq!(sources[0].connector, "train-ns");
    assert!(!import.join("ns.json").exists() && !import.join("wrong.json").exists());
    assert!(import.join("notes.txt").exists());
}
