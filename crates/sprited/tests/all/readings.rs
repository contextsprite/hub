//! Use the actual pinned manifests and a real rain component against
//! invented local radar data. No model key or external services.
use serde_json::{Value, json};
use sprited::{Config, hub::Hub, store::Store};
use std::sync::Arc;

#[tokio::test(flavor = "multi_thread")]
async fn a_look_asks_the_radar_without_a_workflow() {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let dir = tempfile::tempdir().unwrap();
    let from = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/connectors");
    let mut config = Config::new(dir.path(), "127.0.0.1:0".parse().unwrap());
    config.plain_connections = true;
    config.connectors = dir.path().join("shipped");
    std::fs::create_dir(&config.connectors).unwrap();
    let docs = include_str!("../../../../docs/readings.md");
    for id in ["weather", "rain-nl", "traffic-nl", "train-ns", "home-assistant"] {
        let body = docs.split_once(&format!("### {id}\n")).unwrap().1;
        let example: Value = serde_json::from_str(body.split_once("```json").unwrap().1.split("```").next().unwrap()).unwrap();
        let file = format!("{id}.json");
        let mut manifest: Value = serde_json::from_slice(&std::fs::read(from.join(&file)).unwrap()).unwrap();
        manifest["reading"] = example["reading"].clone();
        if id == "rain-nl" {
            manifest["hosts"] = json!(["{host}"]);
            std::fs::copy(from.join("rain-nl.wasm"), config.connectors.join("rain-nl.wasm")).unwrap();
        }
        std::fs::write(config.connectors.join(file), manifest.to_string()).unwrap();
    }
    let hub = Hub::open(&config, None).unwrap();
    let plugins = hub.connectors.list();
    assert_eq!(plugins.iter().filter(|p| p.reading.is_some()).count(), 5);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = axum::Router::new().route("/rain", axum::routing::get(|| async { "120|12:00\r\n100|12:05\r\n000|12:10\r\n" }));
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let store = Arc::new(Store::open(&dir.path().join("test.db"), &[8; 32], true).unwrap());
    let settings = json!({"host":addr.to_string(),"rain_url":format!("http://{addr}/rain")});
    store.source_add("radar", "rain-nl", "Radar", &settings.to_string(), "").unwrap();
    store
        .item_put("fix", "", "location", "1", 1, "Hill", "", r#"{"lat":52.1234,"lon":5.9876}"#)
        .unwrap();
    let decision = sprited::rounds::run(hub, "test".into(), store.clone(), "time").await.unwrap().unwrap();
    assert!(decision.found.contains("rain-nl"), "{decision:?}");
    let entry = store.access_log(10).unwrap().into_iter().find(|e| e.tool == "rain-nl.next_hours").unwrap();
    let cached = store.meta("reading:rain-nl").unwrap().unwrap();
    assert!(
        entry.ok && cached.contains("peak_mm_per_hour=") && cached.contains("steps.0.mm_per_hour="),
        "{entry:?} {cached}"
    );
}
