//! Private plugins: a person installs their own from two files handed to
//! the box, marked as theirs and not checked by Sprite; an id the index
//! offers is refused, the mark cannot be taken off by the plugin, updating
//! is installing a newer file, and the index's update check leaves them
//! alone. A newer file that asks for something else waits for the person's
//! approval; the pair and its mark are put in place and taken away as one;
//! and without a reading of the index, now or kept, nothing of their own is
//! installed. Also confirmed: files copied into the plugin folder by hand
//! load today, but carry no mark.
//!
//! Fetch the plugins first: scripts/fetch-plugins.sh

use std::os::unix::fs::PermissionsExt;
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};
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

/// The weather manifest with some of it changed.
fn weather_with(change: impl FnOnce(&mut Value)) -> Vec<u8> {
    let mut manifest: Value = serde_json::from_slice(&built("weather.json")).unwrap();
    change(&mut manifest);
    serde_json::to_vec(&manifest).unwrap()
}

/// Let nothing be added to or taken from a folder, or let it again.
fn shut(folder: &std::path::Path, shut: bool) {
    std::fs::set_permissions(folder, std::fs::Permissions::from_mode(if shut { 0o555 } else { 0o755 })).unwrap();
}

/// False when a shut folder does not stop this user, as for root: what
/// needs a failing disk is skipped then.
fn shutting_works(dir: &std::path::Path) -> bool {
    let probe = dir.join("probe");
    std::fs::create_dir(&probe).unwrap();
    shut(&probe, true);
    let stopped = std::fs::write(probe.join("file"), b"").is_err();
    shut(&probe, false);
    stopped
}

fn names_in(folder: &std::path::Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(folder)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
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
    // The mark is where the box keeps it: a folder of its own, put in
    // place whole, with nothing of it among the index's plugins.
    let own = data.join("plugins/own");
    assert_eq!(names_in(&own), ["weather"]);
    assert_eq!(names_in(&own.join("weather")), ["weather.json", "weather.wasm"]);
    assert!(!data.join("plugins/weather.wasm").exists() && !data.join("plugins/weather.json").exists());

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
    // not the mark, where the box keeps it is.
    std::fs::write(own.join("weather/weather.json"), weather_with(|m| m["private"] = json!(false))).unwrap();
    let have: Vec<ConnectorInfo> = phone.get("/v1/connectors").await;
    assert!(have.iter().find(|c| c.id == "weather").unwrap().private, "the manifest's word is not the mark");

    // An id the index offers is refused, and nothing is kept.
    let files = PluginFiles::new(&built("mail.json"), &built("mail.wasm"));
    let (status, said) = phone.send("PUT", "/v1/plugins/mail", Some(json!(files))).await;
    assert_eq!(status, 400);
    assert!(said["error"].as_str().unwrap().contains("the index offers"), "{said}");
    assert!(!data.join("plugins/mail.wasm").exists() && !data.join("plugins/mail.json").exists());
    assert_eq!(names_in(&own), ["weather"]);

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
    let files = PluginFiles::new(&weather_with(|m| m["version"] = json!("0.2.0")), &built("weather.wasm"));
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

    // A newer file that asks for something else, here another host to
    // reach, replaces nothing and does not run until the person has seen
    // what it asks for and approved it. The one on the box keeps running.
    let wider = weather_with(|m| {
        m["version"] = json!("0.3.0");
        m["hosts"].as_array_mut().unwrap().push(json!("elsewhere.example:443"));
    });
    let mut files = PluginFiles::new(&wider, &built("weather.wasm"));
    let (status, said) = phone.send("PUT", "/v1/plugins/weather", Some(json!(files))).await;
    assert_eq!(status, 409, "{said}");
    assert!(said["error"].as_str().unwrap().contains("nothing was replaced"), "{said}");
    assert!(
        said["asks"]["hosts"].as_array().unwrap().contains(&json!("elsewhere.example:443")),
        "the person is shown what it asks for: {said}"
    );
    let on_box: Value = serde_json::from_slice(&std::fs::read(own.join("weather/weather.json")).unwrap()).unwrap();
    assert_eq!(on_box["version"], "0.2.0", "the file on the box is the one that was approved");
    assert_eq!(names_in(&own), ["weather"]);
    let sources: Vec<SourceInfo> = phone.get("/v1/sources").await;
    assert_eq!(sources[0].state, "working", "the one on the box keeps running");
    let (_, all) = phone.send("GET", "/v1/notices", None).await;
    assert_eq!(all.as_array().unwrap().iter().filter(|n| n["by"] == "plugins").count(), 2, "{all}");
    // An approval of some other file is no approval of this one.
    files.approve = hash(&built("weather.json"));
    assert_eq!(phone.send("PUT", "/v1/plugins/weather", Some(json!(files))).await.0, 409);
    files.approve = said["approve"].as_str().unwrap().to_string();
    let (status, got) = phone.send("PUT", "/v1/plugins/weather", Some(json!(files))).await;
    assert_eq!(
        (status, got["version"].as_str(), got["private"].as_bool()),
        (200, Some("0.3.0"), Some(true)),
        "{got}"
    );

    // Several installs at once: one after the other, each whole. What is
    // left is one of them, both files and the mark, and no litter.
    let (a, b) = (
        PluginFiles::new(&weather_with(|m| m["version"] = json!("0.4.0")), &built("weather.wasm")),
        PluginFiles::new(&weather_with(|m| m["version"] = json!("0.5.0")), &built("weather.wasm")),
    );
    let (a, b) = (
        json!({ "manifest": a.manifest, "component": a.component, "approve": hash(&weather_with(|m| m["version"] = json!("0.4.0"))) }),
        json!({ "manifest": b.manifest, "component": b.component, "approve": hash(&weather_with(|m| m["version"] = json!("0.5.0"))) }),
    );
    let done = tokio::join!(
        phone.send("PUT", "/v1/plugins/weather", Some(a.clone())),
        phone.send("PUT", "/v1/plugins/weather", Some(b.clone())),
        phone.send("PUT", "/v1/plugins/weather", Some(a.clone())),
        phone.send("PUT", "/v1/plugins/weather", Some(b.clone())),
    );
    assert_eq!((done.0.0, done.1.0, done.2.0, done.3.0), (200, 200, 200, 200), "{done:?}");
    assert_eq!(names_in(&own), ["weather"]);
    assert_eq!(names_in(&own.join("weather")), ["weather.json", "weather.wasm"]);
    let list: PluginList = phone.get("/v1/plugins").await;
    let weather = list.plugins.iter().find(|p| p.id == "weather").unwrap();
    assert!(weather.private && ["0.4.0", "0.5.0"].contains(&weather.installed.as_str()), "{weather:?}");
    let was = weather.installed.clone();

    let failing = shutting_works(dir.path());
    if failing {
        // An install that fails on the way leaves what was there, whole
        // and marked, and nothing half done beside it.
        shut(&own, true);
        let files = PluginFiles::new(&weather_with(|m| m["version"] = json!("0.6.0")), &built("weather.wasm"));
        let (status, said) = phone.send("PUT", "/v1/plugins/weather", Some(json!(files))).await;
        shut(&own, false);
        assert_eq!(status, 400, "{said}");
        assert!(said["error"].as_str().unwrap().contains("what was there is as it was"), "{said}");
        assert_eq!(names_in(&own), ["weather"]);
        assert_eq!(names_in(&own.join("weather")), ["weather.json", "weather.wasm"]);
        let list: PluginList = phone.get("/v1/plugins").await;
        let weather = list.plugins.iter().find(|p| p.id == "weather").unwrap();
        assert!(weather.private && weather.installed == was, "{weather:?}");
    }

    // Remove works as today, mark and all.
    let (status, _) = phone.send("DELETE", "/v1/plugins/weather", None).await;
    assert_eq!(status, 409, "what is set up with it is removed first");
    let (status, _) = phone.send("DELETE", &format!("/v1/sources/{}", source.id), None).await;
    assert_eq!(status, 200);
    if failing {
        // Its files cannot be deleted: the person is told, it is not
        // called removed, and it no longer loads.
        shut(&own.join("weather"), true);
        let (status, said) = phone.send("DELETE", "/v1/plugins/weather", None).await;
        assert_eq!(status, 500, "{said}");
        assert!(said["error"].as_str().unwrap().contains("remove it again to finish"), "{said}");
        let have: Vec<ConnectorInfo> = phone.get("/v1/connectors").await;
        assert!(have.is_empty(), "half removed, it does not load");
        assert_eq!(names_in(&own), [".weather.gone"]);
        // Removing it again finishes, and says it removed it, not that
        // there was nothing.
        shut(&own.join(".weather.gone"), false);
    }
    let (status, gone) = phone.send("DELETE", "/v1/plugins/weather", None).await;
    assert_eq!((status, gone["removed"].as_bool()), (200, Some(true)), "{gone}");
    assert!(names_in(&own).is_empty(), "nothing of it is left");
    assert!(!data.join("plugins/weather.wasm").exists() && !data.join("plugins/weather.json").exists());
    let have: Vec<ConnectorInfo> = phone.get("/v1/connectors").await;
    assert!(have.is_empty());
    let (status, gone) = phone.send("DELETE", "/v1/plugins/weather", None).await;
    assert_eq!((status, gone["removed"].as_bool()), (200, Some(false)), "{gone}");
}

#[tokio::test(flavor = "multi_thread")]
async fn the_index_and_a_private_plugin_keep_to_their_own_ids() {
    let dir = tempfile::tempdir().unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    // The index is down at first (0). Then it offers mail (1), and later
    // weather as well (2), both at v9.0.0, newer than the files say.
    let offers = Arc::new(AtomicU8::new(0));
    let entry = |id: &str, name: &str| {
        json!({ "id": id, "name": name, "about": "", "tag": "v9.0.0", "from": format!("http://{addr}/files"),
          "wasm_sha256": hash(&built(&format!("{id}.wasm"))), "json_sha256": hash(&built(&format!("{id}.json"))) })
    };
    let (mail, weather) = (entry("mail", "Mail"), entry("weather", "Weather"));
    let app = Router::new()
        .route(
            "/index.json",
            get({
                let offers = offers.clone();
                move || {
                    let answer = match offers.load(Ordering::SeqCst) {
                        0 => Err(StatusCode::SERVICE_UNAVAILABLE),
                        1 => Ok(json!([mail]).to_string()),
                        _ => Ok(json!([mail, weather]).to_string()),
                    };
                    async move { answer }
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
    let data = dir.path().join("data");
    let own = data.join("plugins/own");
    let at = free_addr();
    let sprite = BoxProc::start_on(SPRITED, &data, at, &env).await;
    let probe = reqwest::Client::builder().danger_accept_invalid_certs(true).build().unwrap();
    let cert_pem = probe
        .get(format!("https://{at}/v1/info"))
        .send()
        .await
        .unwrap()
        .json::<Info>()
        .await
        .unwrap()
        .cert_pem;
    let phone = Phone::claim(sprite.addr, &sprite.claim_link(), "Noor").await;

    // The index cannot be read and the box has never read it: it cannot
    // tell whose the id is, so nothing is installed, and it says why. Mail
    // is one the index would offer.
    for id in ["weather", "mail"] {
        let files = PluginFiles::new(&built(&format!("{id}.json")), &built(&format!("{id}.wasm")));
        let (status, said) = phone.send("PUT", &format!("/v1/plugins/{id}"), Some(json!(files))).await;
        assert_eq!(status, 400, "{said}");
        let why = said["error"].as_str().unwrap();
        assert!(
            why.contains("cannot tell whether the index offers") && why.contains("no earlier reading of the index"),
            "{why}"
        );
    }
    assert!(!own.exists() && !data.join("plugins/mail.json").exists());

    // The index is read: weather is not one of its ids, and is installed.
    offers.store(1, Ordering::SeqCst);
    let files = PluginFiles::new(&built("weather.json"), &built("weather.wasm"));
    let (status, got) = phone.send("PUT", "/v1/plugins/weather", Some(json!(files))).await;
    assert_eq!(status, 200, "{got}");

    // The box restarts and the index is down again. It goes by its last
    // reading, which it kept: mail is the index's, the calendar is not.
    sprite.stop();
    offers.store(0, Ordering::SeqCst);
    let sprite = BoxProc::start_on(SPRITED, &data, at, &env).await;
    let phone = phone.at(at, &cert_pem);
    let _: Locked = phone
        .post(
            "/v1/unlock",
            UnlockRequest {
                data_key: phone.data_key.clone(),
                household_key: Some(phone.household_key.clone()),
            },
        )
        .await;
    let files = PluginFiles::new(&built("mail.json"), &built("mail.wasm"));
    let (status, said) = phone.send("PUT", "/v1/plugins/mail", Some(json!(files))).await;
    assert_eq!(status, 400);
    assert!(said["error"].as_str().unwrap().contains("the index offers a plugin called mail"), "{said}");
    let files = PluginFiles::new(&built("calendar.json"), &built("calendar.wasm"));
    let (status, got) = phone.send("PUT", "/v1/plugins/calendar", Some(json!(files))).await;
    assert_eq!((status, got["private"].as_bool()), (200, Some(true)), "{got}");
    assert_eq!(names_in(&own), ["calendar", "weather"]);

    // The index comes up and now offers weather too. Installing the
    // index's does not write over the person's own or take its mark off:
    // it is refused until they remove theirs.
    offers.store(2, Ordering::SeqCst);
    let theirs = std::fs::read(own.join("weather/weather.json")).unwrap();
    let (status, said) = phone.send("POST", "/v1/plugins/weather", Some(json!({}))).await;
    assert_eq!(status, 502, "{said}");
    assert!(said["error"].as_str().unwrap().contains("remove yours first"), "{said}");
    assert_eq!(std::fs::read(own.join("weather/weather.json")).unwrap(), theirs);
    assert_eq!(names_in(&own.join("weather")), ["weather.json", "weather.wasm"]);
    assert!(!data.join("plugins/weather.json").exists() && !data.join("plugins/weather.wasm").exists());
    // Nor is theirs updated under an id that is now the index's.
    let files = PluginFiles::new(&weather_with(|m| m["version"] = json!("0.2.0")), &built("weather.wasm"));
    let (status, said) = phone.send("PUT", "/v1/plugins/weather", Some(json!(files))).await;
    assert_eq!(status, 400);
    assert!(said["error"].as_str().unwrap().contains("the index offers a plugin called weather"), "{said}");

    // Mail is installed from the index; weather stays private.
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

    // Once the person removes theirs, the index's can be installed, and
    // then one of their own cannot take its place.
    let (status, gone) = phone.send("DELETE", "/v1/plugins/weather", None).await;
    assert_eq!((status, gone["removed"].as_bool()), (200, Some(true)), "{gone}");
    let (status, got) = phone.send("POST", "/v1/plugins/weather", Some(json!({}))).await;
    assert_eq!((status, got["private"].as_bool()), (200, None), "{got}");
    assert!(data.join("plugins/weather.json").exists() && names_in(&own) == ["calendar"]);
    let have: Vec<ConnectorInfo> = phone.get("/v1/connectors").await;
    assert!(!have.iter().find(|c| c.id == "weather").unwrap().private);
    drop(sprite);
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
