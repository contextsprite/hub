//! Plugins are installed while the box runs: a fresh box has none, lists
//! what its index offers, installs one after checking it against the
//! index's hashes, refuses a file that does not match, removes one, and
//! fetches again a plugin that a person's source needs and the box lacks.
//!
//! Fetch the plugins first: scripts/fetch-plugins.sh

use std::time::Duration;

use axum::{Router, extract::Path, http::StatusCode, routing::get};
use serde_json::{Value, json};
use sha2::Digest;
use sprite_proto::*;
use sprite_testkit::*;

const SPRITED: &str = env!("CARGO_BIN_EXE_sprited");

fn built(file: &str) -> Vec<u8> {
    let from = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/connectors");
    std::fs::read(from.join(file)).expect("fetch the plugins first: scripts/fetch-plugins.sh")
}

fn hash(bytes: &[u8]) -> String {
    hex::encode(sha2::Sha256::digest(bytes))
}

#[tokio::test(flavor = "multi_thread")]
async fn a_plugin_is_installed_checked_removed_and_fetched_again() {
    let dir = tempfile::tempdir().unwrap();
    // A stand-in for the index and the releases it points at.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let index = json!([
        { "id": "weather", "name": "Weather", "about": "Forecasts.", "tag": "v0.1.0", "from": format!("http://{addr}/files"),
          "wasm_sha256": hash(&built("weather.wasm")), "json_sha256": hash(&built("weather.json")) },
        // Its hash is of some other file.
        { "id": "mail", "name": "Mail", "about": "Mail.", "tag": "v0.1.0", "from": format!("http://{addr}/files"),
          "wasm_sha256": hash(b"something else"), "json_sha256": hash(&built("mail.json")) },
    ])
    .to_string();
    let app = Router::new().route("/index.json", get(move || async move { index })).route(
        "/files/{name}",
        get(|Path(name): Path<String>| async move {
            match name.as_str() {
                "weather.wasm" | "weather.json" | "mail.wasm" | "mail.json" => Ok(built(&name)),
                _ => Err(StatusCode::NOT_FOUND),
            }
        }),
    );
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let env = [
        ("SPRITE_CONNECTORS", dir.path().join("none").to_str().unwrap().to_string()),
        ("SPRITE_PLUGIN_INDEX", format!("http://{addr}/index.json")),
        ("SPRITE_TEST_PLAIN_CONNECTIONS", "1".to_string()),
    ];
    let data = dir.path().join("data");
    let sprite = BoxProc::start_with(SPRITED, &data, &env).await;
    let phone = Phone::claim(sprite.addr, &sprite.claim_link(), "Noor").await;

    // A fresh box has no plugins but its own; the index offers two.
    let have: Vec<ConnectorInfo> = phone.get("/v1/connectors").await;
    assert!(have.iter().all(|c| c.id == "health"), "only what the box has itself");
    let list: PluginList = phone.get("/v1/plugins").await;
    assert_eq!(list.problem, "");
    let offered: Vec<(&str, &str, &str)> = list
        .plugins
        .iter()
        .map(|p| (p.id.as_str(), p.installed.as_str(), p.available.as_str()))
        .collect();
    assert_eq!(offered, [("health", "1", ""), ("mail", "", "0.1.0"), ("weather", "", "0.1.0")]);

    // Installed: checked, kept in the data folder, usable at once.
    let (status, got) = phone.send("POST", "/v1/plugins/weather", Some(json!({}))).await;
    assert_eq!((status, got["id"].as_str()), (200, Some("weather")), "{got}");
    assert!(data.join("plugins/weather.wasm").exists());
    let list: PluginList = phone.get("/v1/plugins").await;
    let weather = list.plugins.iter().find(|p| p.id == "weather").unwrap();
    assert_eq!((weather.installed.as_str(), weather.removable), ("0.1.0", true));
    let source: SourceInfo = phone.post("/v1/sources", json!({ "connector": "weather", "name": "", "settings": {} })).await;
    assert_eq!(source.state, "working");

    // A file that is not the one the index names is refused, and nothing is kept.
    let (status, said) = phone.send("POST", "/v1/plugins/mail", Some(json!({}))).await;
    assert_eq!(status, 502);
    assert!(said["error"].as_str().unwrap().contains("not the file the index names"), "{said}");
    assert!(!data.join("plugins/mail.wasm").exists() && !data.join("plugins/mail.json").exists());
    let (status, _) = phone.send("POST", "/v1/plugins/nothing", Some(json!({}))).await;
    assert_eq!(status, 502);

    // The box lost the plugin (a new box, a restored backup) while a source
    // still needs it: the box fetches it again by itself.
    std::fs::remove_file(data.join("plugins/weather.wasm")).unwrap();
    std::fs::remove_file(data.join("plugins/weather.json")).unwrap();
    phone
        .send("POST", &format!("/v1/sources/{}", source.id), Some(json!({ "refresh": true })))
        .await;
    for _ in 0..300 {
        if data.join("plugins/weather.json").exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(data.join("plugins/weather.json").exists(), "the plugin a source needs is fetched again");

    // Removing waits until nothing of yours uses it.
    let (status, _) = phone.send("DELETE", "/v1/plugins/weather", None).await;
    assert_eq!(status, 409);
    let (status, _) = phone.send("DELETE", &format!("/v1/sources/{}", source.id), None).await;
    assert_eq!(status, 200);
    let (status, gone): (u16, Value) = phone.send("DELETE", "/v1/plugins/weather", None).await;
    assert_eq!((status, gone["removed"].as_bool()), (200, Some(true)));
    let have: Vec<ConnectorInfo> = phone.get("/v1/connectors").await;
    assert!(have.iter().all(|c| c.id == "health"), "only what the box has itself");
}

#[tokio::test(flavor = "multi_thread")]
async fn the_person_is_told_once_when_a_plugin_has_a_newer_version() {
    let dir = tempfile::tempdir().unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    // The index names a newer version than the files it has say they are.
    let index = json!([
        { "id": "weather", "name": "Weather", "about": "Forecasts.", "tag": "v9.0.0", "from": format!("http://{addr}/files"),
          "wasm_sha256": hash(&built("weather.wasm")), "json_sha256": hash(&built("weather.json")) },
        { "id": "mail", "name": "Mail", "about": "Mail.", "tag": "v9.0.0", "from": format!("http://{addr}/files"),
          "wasm_sha256": hash(&built("mail.wasm")), "json_sha256": hash(&built("mail.json")) },
    ])
    .to_string();
    let app = Router::new()
        .route("/index.json", get(move || async move { index }))
        .route("/files/{name}", get(|Path(name): Path<String>| async move { built(&name) }));
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let env = [
        ("SPRITE_CONNECTORS", dir.path().join("none").to_str().unwrap().to_string()),
        ("SPRITE_PLUGIN_INDEX", format!("http://{addr}/index.json")),
        ("SPRITE_TEST_PLAIN_CONNECTIONS", "1".to_string()),
        ("SPRITE_TEST_UPDATE_MS", "200".to_string()),
    ];
    let sprite = BoxProc::start_with(SPRITED, &dir.path().join("data"), &env).await;
    let phone = Phone::claim(sprite.addr, &sprite.claim_link(), "Noor").await;
    let about_plugins = async || {
        let (_, all) = phone.send("GET", "/v1/notices", None).await;
        let all: Vec<Value> = all.as_array().unwrap().iter().filter(|n| n["by"] == "update").cloned().collect();
        all
    };

    // Only what is installed counts: the index offering a plugin is no update.
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert!(about_plugins().await.is_empty());

    assert_eq!(phone.send("POST", "/v1/plugins/weather", Some(json!({}))).await.0, 200);
    let mut told = Vec::new();
    for _ in 0..100 {
        told = about_plugins().await;
        if !told.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(told.len(), 1, "{told:?}");
    assert_eq!(told[0]["title"], "A plugin update is ready");
    assert_eq!(told[0]["text"], "Weather 9.0.0. Start it under Box, Updates.");

    // Later looks say nothing more about the same version.
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert_eq!(about_plugins().await.len(), 1);
}
