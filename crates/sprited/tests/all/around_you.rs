//! What is about to happen near the person's named places: the plugin
//! compares the public road file with them on the box, and the person is
//! told each thing once. NDW is a stand-in, which sees no place.
//!
//! Needs the around-nl plugin beside the fetched ones; without it, skipped.

use std::io::Write;
use std::time::Duration;

use axum::{Router, routing::get};
use serde_json::{Value, json};
use sprite_proto::*;
use sprite_testkit::*;

const SPRITED: &str = env!("CARGO_BIN_EXE_sprited");
const AROUND: &str = include_str!("../../../../workflows/around-you.json");

fn connectors(dir: &std::path::Path, ndw: std::net::SocketAddr) -> Option<String> {
    let from = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/connectors");
    let Ok(manifest) = std::fs::read_to_string(from.join("around-nl.json")) else {
        eprintln!("SKIPPED: the around-nl plugin is not among the fetched plugins yet");
        return None;
    };
    std::fs::create_dir_all(dir).unwrap();
    for file in ["around-nl.wasm", "location.wasm", "location.json"] {
        std::fs::copy(from.join(file), dir.join(file)).unwrap();
    }
    let mut manifest: Value = serde_json::from_str(&manifest).unwrap();
    manifest["hosts"] = json!([ndw.to_string()]);
    let setting = json!({ "name": "roads_url", "label": "NDW", "default": format!("http://{ndw}/roads") });
    manifest["settings"].as_array_mut().unwrap().push(setting);
    std::fs::write(dir.join("around-nl.json"), manifest.to_string()).unwrap();
    Some(dir.to_str().unwrap().to_string())
}

/// A road file made just now, with a market tomorrow by the example place.
async fn ndw() -> std::net::SocketAddr {
    let time = |hours: i64| (chrono::Utc::now() + chrono::Duration::hours(hours)).to_rfc3339();
    let file = format!(
        "<mc:payload><com:publicationTime>{}</com:publicationTime><sit:situation id=\"M1\"><sit:situationRecord id=\"M1_1\"><com:overallStartTime>{}</com:overallStartTime><com:overallEndTime>{}</com:overallEndTime><loc:latitude>52.0110</loc:latitude><loc:longitude>5.0200</loc:longitude><sit:publicEventType>market</sit:publicEventType></sit:situationRecord></sit:situation></mc:payload>",
        time(0),
        time(24),
        time(30)
    );
    let mut packed = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    packed.write_all(file.as_bytes()).unwrap();
    let packed = packed.finish().unwrap();
    let app = Router::new().route("/roads", get(move || async move { packed }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    addr
}

#[tokio::test(flavor = "multi_thread")]
async fn a_market_by_a_named_place_is_told_once() {
    let dir = tempfile::tempdir().unwrap();
    let Some(plugins) = connectors(&dir.path().join("connectors"), ndw().await) else {
        return;
    };
    let env = [("SPRITE_CONNECTORS", plugins), ("SPRITE_TEST_PLAIN_CONNECTIONS", "1".to_string())];
    let sprite = BoxProc::start_with(SPRITED, &dir.path().join("data"), &env).await;
    let phone = Phone::claim(sprite.addr, &sprite.claim_link(), "Noor").await;
    let source: SourceInfo = phone.post("/v1/sources", json!({ "connector": "location", "name": "", "settings": {} })).await;
    let place = json!({ "kind": "place", "items": [{ "id": "gym", "title": "Gym", "fields": { "lat": 52.01, "lon": 5.02, "radius_m": 150 } }] });
    assert_eq!(phone.send("POST", &format!("/v1/sources/{}/items", source.id), Some(place)).await.0, 200);
    let _: SourceInfo = phone
        .post(
            "/v1/sources",
            json!({ "connector": "around-nl", "settings": {}, "room": { "download_mb": 32, "keep_mb": 4, "memory_mb": 128 } }),
        )
        .await;

    // As shipped it looks every morning; here twice, now.
    let run = async || {
        let mut def: Value = serde_json::from_str(AROUND).unwrap();
        def["start"] = json!({ "now": true });
        let made: WorkflowInfo = phone.post("/v1/workflows", def).await;
        for _ in 0..200 {
            let info: WorkflowInfo = phone.get(&format!("/v1/workflows/{}", made.id)).await;
            if let Some(run) = info.recent.first().filter(|r| !r.outcome.is_empty()) {
                assert_eq!(run.outcome, "done", "{run:?}");
                return;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        panic!("the look did not end");
    };
    run().await;
    let told: Vec<Notice> = phone.get("/v1/notices").await;
    assert_eq!((told.len(), told[0].title.as_str()), (1, "Near you this week"));
    assert!(told[0].text.starts_with("Market, 111 m from Gym, "), "{}", told[0].text);
    run().await;
    assert_eq!(phone.get::<Vec<Notice>>("/v1/notices").await.len(), 1, "told once");
}
