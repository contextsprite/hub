//! Private plugins: a person installs their own from two files handed to
//! the box, marked as theirs and not checked by Sprite; an id the index
//! offers is refused, the mark cannot be taken off by the plugin, updating
//! is installing a newer file, and the index's update check leaves them
//! alone. Also confirmed: files copied into the plugin folder by hand load
//! today, but carry no mark.
//!
//! Fetch the plugins first: scripts/fetch-plugins.sh

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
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
async fn a_private_plugin_is_installed_from_files_marked_updated_and_removed() {
    let dir = tempfile::tempdir().unwrap();
    // A stand-in for the index: it offers mail only, not weather.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let index = json!([
        { "id": "mail", "name": "Mail", "about": "Mail.", "tag": "v0.3.0", "from": format!("http://{addr}/files"),
          "wasm_sha256": hash(&built("mail.wasm")), "json_sha256": hash(&built("mail.json")) },
    ])
    .to_string();
    let app = Router::new().route("/index.json", get(move || async move { index })).route(
        "/files/{name}",
        get(|Path(name): Path<String>| async move {
            match name.as_str() {
                "mail.wasm" | "mail.json" => Ok(built(&name)),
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

    // Install from the two files: checked as far as a file can be, kept,
    // marked as theirs, and the person told once what the mark means.
    let files = PluginFiles::new(&built("weather.json"), &built("weather.wasm"));
    let (status, got) = phone.send("PUT", "/v1/plugins/weather", Some(json!(files))).await;
    assert_eq!(
        (status, got["id"].as_str(), got["private"].as_bool()),
        (200, Some("weather"), Some(true)),
        "{got}"
    );
    assert!(data.join("plugins/weather.wasm").exists() && data.join("plugins/weather.json").exists());
    assert!(data.join("plugins/weather.private").exists(), "the mark is the box's own file");

    // Listed with the mark everywhere it is listed, and no index version.
    let list: PluginList = phone.get("/v1/plugins").await;
    let weather = list.plugins.iter().find(|p| p.id == "weather").unwrap();
    assert!(weather.private && weather.removable);
    assert_eq!((weather.installed.as_str(), weather.available.as_str()), ("0.1.0", ""));
    let have: Vec<ConnectorInfo> = phone.get("/v1/connectors").await;
    assert!(have.iter().find(|c| c.id == "weather").unwrap().private);

    // The warning, once for this install.
    let (_, all) = phone.send("GET", "/v1/notices", None).await;
    let warned: Vec<&Value> = all.as_array().unwrap().iter().filter(|n| n["by"] == "plugins").collect();
    assert_eq!(warned.len(), 1, "{all}");
    let text = warned[0]["text"].as_str().unwrap();
    assert!(
        text.contains("yours, not checked by Sprite") && text.contains("Review the code or trust who made it"),
        "{text}"
    );

    // It runs like any plugin.
    let source: SourceInfo = phone.post("/v1/sources", json!({ "connector": "weather", "name": "", "settings": {} })).await;
    assert_eq!(source.state, "working");

    // The plugin cannot take its own mark off: a word in its manifest is
    // not the mark, the box's file is.
    let mut manifest: Value = serde_json::from_slice(&built("weather.json")).unwrap();
    manifest["private"] = json!(false);
    std::fs::write(data.join("plugins/weather.json"), serde_json::to_vec(&manifest).unwrap()).unwrap();
    let have: Vec<ConnectorInfo> = phone.get("/v1/connectors").await;
    assert!(have.iter().find(|c| c.id == "weather").unwrap().private, "the manifest's word is not the mark");

    // An id the index offers is refused, and nothing is kept.
    let files = PluginFiles::new(&built("mail.json"), &built("mail.wasm"));
    let (status, said) = phone.send("PUT", "/v1/plugins/mail", Some(json!(files))).await;
    assert_eq!(status, 400);
    assert!(said["error"].as_str().unwrap().contains("the index offers"), "{said}");
    assert!(!data.join("plugins/mail.wasm").exists() && !data.join("plugins/mail.json").exists() && !data.join("plugins/mail.private").exists());

    // A component that does not compile is refused, and the old files stay.
    let files = PluginFiles::new(&built("weather.json"), b"this is not a component");
    let (status, said) = phone.send("PUT", "/v1/plugins/weather", Some(json!(files))).await;
    assert_eq!(status, 400);
    assert!(said["error"].as_str().unwrap().contains("not a plugin this box can run"), "{said}");

    // A manifest that names another plugin is refused.
    let files = PluginFiles::new(&built("mail.json"), &built("weather.wasm"));
    let (status, said) = phone.send("PUT", "/v1/plugins/weather", Some(json!(files))).await;
    assert_eq!(status, 400);
    assert!(said["error"].as_str().unwrap().contains("the plugin mail, not weather"), "{said}");

    // Update is installing a newer file: the mark stays, the warning comes
    // once more.
    let mut newer: Value = serde_json::from_slice(&built("weather.json")).unwrap();
    newer["version"] = json!("0.2.0");
    let files = PluginFiles::new(&serde_json::to_vec(&newer).unwrap(), &built("weather.wasm"));
    let (status, got) = phone.send("PUT", "/v1/plugins/weather", Some(json!(files))).await;
    assert_eq!(
        (status, got["version"].as_str(), got["private"].as_bool()),
        (200, Some("0.2.0"), Some(true)),
        "{got}"
    );
    let list: PluginList = phone.get("/v1/plugins").await;
    let weather = list.plugins.iter().find(|p| p.id == "weather").unwrap();
    assert_eq!(weather.installed, "0.2.0");
    assert!(weather.private);
    let (_, all) = phone.send("GET", "/v1/notices", None).await;
    assert_eq!(
        all.as_array().unwrap().iter().filter(|n| n["by"] == "plugins").count(),
        2,
        "once per install: {all}"
    );

    // Remove works as today, mark and all.
    let (status, _) = phone.send("DELETE", "/v1/plugins/weather", None).await;
    assert_eq!(status, 409, "what is set up with it is removed first");
    let (status, _) = phone.send("DELETE", &format!("/v1/sources/{}", source.id), None).await;
    assert_eq!(status, 200);
    let (status, gone) = phone.send("DELETE", "/v1/plugins/weather", None).await;
    assert_eq!((status, gone["removed"].as_bool()), (200, Some(true)));
    assert!(!data.join("plugins/weather.wasm").exists() && !data.join("plugins/weather.json").exists() && !data.join("plugins/weather.private").exists());
    let have: Vec<ConnectorInfo> = phone.get("/v1/connectors").await;
    assert!(have.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn the_index_update_check_leaves_a_private_plugin_alone() {
    let dir = tempfile::tempdir().unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    // The index is down at first. When it comes up it offers mail and
    // weather at v9.0.0, newer than the files say they are.
    let up = Arc::new(AtomicBool::new(false));
    let index = json!([
        { "id": "mail", "name": "Mail", "about": "Mail.", "tag": "v9.0.0", "from": format!("http://{addr}/files"),
          "wasm_sha256": hash(&built("mail.wasm")), "json_sha256": hash(&built("mail.json")) },
        { "id": "weather", "name": "Weather", "about": "Forecasts.", "tag": "v9.0.0", "from": format!("http://{addr}/files"),
          "wasm_sha256": hash(&built("weather.wasm")), "json_sha256": hash(&built("weather.json")) },
    ])
    .to_string();
    let app = Router::new()
        .route(
            "/index.json",
            get({
                let up = up.clone();
                move || {
                    let (up, index) = (up.clone(), index.clone());
                    async move {
                        if up.load(Ordering::SeqCst) {
                            Ok::<String, StatusCode>(index)
                        } else {
                            Err(StatusCode::SERVICE_UNAVAILABLE)
                        }
                    }
                }
            }),
        )
        .route("/files/{name}", get(|Path(name): Path<String>| async move { built(&name) }));
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let env = [
        ("SPRITE_CONNECTORS", dir.path().join("none").to_str().unwrap().to_string()),
        ("SPRITE_PLUGIN_INDEX", format!("http://{addr}/index.json")),
        ("SPRITE_TEST_PLAIN_CONNECTIONS", "1".to_string()),
        ("SPRITE_UPDATE_EVERY", "1".to_string()),
    ];
    let sprite = BoxProc::start_with(SPRITED, &dir.path().join("data"), &env).await;
    let phone = Phone::claim(sprite.addr, &sprite.claim_link(), "Noor").await;

    // With the index down, a plugin of their own can still be installed.
    let files = PluginFiles::new(&built("weather.json"), &built("weather.wasm"));
    let (status, got) = phone.send("PUT", "/v1/plugins/weather", Some(json!(files))).await;
    assert_eq!(status, 200, "{got}");

    // The index comes up; mail is installed from it, weather stays private.
    up.store(true, Ordering::SeqCst);
    assert_eq!(phone.send("POST", "/v1/plugins/mail", Some(json!({}))).await.0, 200);
    let list: PluginList = phone.get("/v1/plugins").await;
    let weather = list.plugins.iter().find(|p| p.id == "weather").unwrap();
    assert!(weather.private);
    assert_eq!((weather.installed.as_str(), weather.available.as_str()), ("0.1.0", "9.0.0"));

    // The update check tells about Mail, and never names the private Weather.
    let about_plugins = async || {
        let (_, all) = phone.send("GET", "/v1/notices", None).await;
        all.as_array().unwrap().iter().filter(|n| n["by"] == "update").cloned().collect::<Vec<Value>>()
    };
    let mut told = Vec::new();
    for _ in 0..100 {
        told = about_plugins().await;
        if told.iter().any(|n| n["text"].as_str().unwrap_or("").contains("Mail")) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(told.iter().any(|n| n["text"].as_str().unwrap_or("").contains("Mail 9.0.0")), "{told:?}");
    for _ in 0..30 {
        tokio::time::sleep(Duration::from_millis(100)).await;
        told = about_plugins().await;
        assert!(
            !told.iter().any(|n| n["text"].as_str().unwrap_or("").contains("Weather")),
            "the index update check must leave a private plugin alone: {told:?}"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn files_copied_by_hand_load_but_carry_no_mark() {
    // What happens today when <id>.wasm and <id>.json are copied into the
    // plugin folder by hand, confirmed before building on it: they load and
    // run, but carry no mark and no warning, and have no update path.
    let dir = tempfile::tempdir().unwrap();
    let env = [
        ("SPRITE_CONNECTORS", dir.path().join("none").to_str().unwrap().to_string()),
        ("SPRITE_PLUGIN_INDEX", "http://127.0.0.1:1/index.json".to_string()),
        ("SPRITE_TEST_PLAIN_CONNECTIONS", "1".to_string()),
    ];
    let data = dir.path().join("data");
    let sprite = BoxProc::start_with(SPRITED, &data, &env).await;
    let phone = Phone::claim(sprite.addr, &sprite.claim_link(), "Noor").await;

    std::fs::create_dir_all(data.join("plugins")).unwrap();
    std::fs::write(data.join("plugins/weather.wasm"), built("weather.wasm")).unwrap();
    std::fs::write(data.join("plugins/weather.json"), built("weather.json")).unwrap();

    let have: Vec<ConnectorInfo> = phone.get("/v1/connectors").await;
    let weather = have.iter().find(|c| c.id == "weather").expect("copied files load");
    assert!(!weather.private, "copied by hand, it carries no mark");
    let source: SourceInfo = phone.post("/v1/sources", json!({ "connector": "weather", "name": "", "settings": {} })).await;
    assert_eq!(source.state, "working");
    let (_, all) = phone.send("GET", "/v1/notices", None).await;
    assert!(
        !all.as_array().unwrap().iter().any(|n| n["by"] == "plugins"),
        "no warning for a hand copy: {all}"
    );
}
