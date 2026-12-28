//! Private plugins: a person installs their own from two files handed to
//! the box. Its id starts with `own-`, which no plugin of the index's or
//! the box's may, and it lives in a folder of its own: that is what says
//! it is theirs, not checked by Sprite, and the plugin cannot change it.
//! Any other id is refused, so theirs never takes the place of an index's,
//! and the index's update check leaves it alone. Every install waits for
//! the person's approval of the two files. There is no update in place:
//! one that is installed is removed first. The pair is put in place and
//! taken away as one, and what a cut-short install or removal left is
//! deleted when the box starts. Also confirmed: files copied into the
//! plugin folder by hand load today, but are not marked as theirs.
//!
//! Fetch the plugins first: scripts/fetch-plugins.sh

use std::os::unix::fs::PermissionsExt;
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

/// A built plugin's manifest as a person's own: under an id that starts
/// with `own-`, with some of it changed.
fn own_with(of: &str, change: impl FnOnce(&mut Value)) -> Vec<u8> {
    let mut manifest: Value = serde_json::from_slice(&built(&format!("{of}.json"))).unwrap();
    manifest["id"] = json!(format!("own-{of}"));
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

/// The weather plugin as a person's own, `own-weather`.
fn weather_with(change: impl FnOnce(&mut Value)) -> Vec<u8> {
    own_with("weather", change)
}

/// Install one of the person's own as the app does: the first answer is
/// the question, and the same files sent again with its `approve` are
/// installed. Any other first answer is given back as it is.
async fn install(phone: &Phone, id: &str, manifest: &[u8], component: &[u8]) -> (u16, Value) {
    let mut files = PluginFiles::new(manifest, component);
    let (status, said) = phone.send("PUT", &format!("/v1/plugins/{id}"), Some(json!(files))).await;
    let Some(approve) = said["approve"].as_str().filter(|_| status == 409) else {
        return (status, said);
    };
    files.approve = approve.to_string();
    phone.send("PUT", &format!("/v1/plugins/{id}"), Some(json!(files))).await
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
async fn a_private_plugin_is_installed_from_files_once_approved_marked_and_removed() {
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

    // One whose line for the picture of now names a field its manifest does
    // not mark as fit for a model is refused before anything else, with the reason.
    let leaky = weather_with(|m| {
        m["now"] = json!([{ "items": "reading", "row": "{title}: {station}", "fields": [{ "name": "station" }] }]);
    });
    let (status, said) = install(&phone, "own-weather", &leaky, &built("weather.wasm")).await;
    assert!(status >= 400 && status != 409, "{status} {said}");
    let why = said["error"].as_str().unwrap();
    assert!(
        why.contains("was not installed") && why.contains("`{station}`") && why.contains("\"model\": true"),
        "{said}"
    );
    let (_, list) = phone.send("GET", "/v1/plugins", None).await;
    assert!(!list.to_string().contains("own-weather"), "{list}");

    // Handed the two files, the box installs nothing and runs nothing of
    // them: it answers with what the plugin asks for, for the person to see.
    let mut files = PluginFiles::new(&weather_with(|_| ()), &built("weather.wasm"));
    let (status, said) = phone.send("PUT", "/v1/plugins/own-weather", Some(json!(files))).await;
    assert_eq!(status, 409, "{said}");
    assert!(said["error"].as_str().unwrap().contains("nothing was installed"), "{said}");
    assert!(
        said["asks"]["hosts"].as_array().unwrap().contains(&json!("api.open-meteo.com:443")),
        "the person is shown what it asks for: {said}"
    );
    let approve = said["approve"].as_str().unwrap().to_string();
    assert!(!data.join("plugins/own/weather").exists(), "nothing was kept");
    let have: Vec<ConnectorInfo> = phone.get("/v1/connectors").await;
    assert!(have.iter().all(|c| c.id == "health"), "only what the box has itself");
    let (_, all) = phone.send("GET", "/v1/notices", None).await;
    assert!(!all.as_array().unwrap().iter().any(|n| n["by"] == "plugins"), "{all}");
    // The approval is of these two files. It is none of another component
    // under the same manifest, and a hash of the manifest alone is none.
    let mut swapped = PluginFiles::new(&weather_with(|_| ()), &built("calendar.wasm"));
    swapped.approve = approve.clone();
    let (status, other) = phone.send("PUT", "/v1/plugins/own-weather", Some(json!(swapped))).await;
    assert_eq!(status, 409, "{other}");
    assert_ne!(other["approve"], said["approve"]);
    files.approve = hash(&weather_with(|_| ()));
    assert_eq!(phone.send("PUT", "/v1/plugins/own-weather", Some(json!(files))).await.0, 409);
    assert!(!data.join("plugins/own/weather").exists(), "nothing was kept");

    // Approved: checked as far as a file can be, kept, marked as theirs,
    // and the person told once what the mark means.
    files.approve = approve.clone();
    let (status, got) = phone.send("PUT", "/v1/plugins/own-weather", Some(json!(files))).await;
    assert_eq!(
        (status, got["id"].as_str(), got["private"].as_bool()),
        (200, Some("own-weather"), Some(true)),
        "{got}"
    );
    // The mark is where the box keeps it: a folder of its own, put in
    // place whole, with nothing of it among the index's plugins.
    let own = data.join("plugins/own");
    assert_eq!(names_in(&own), ["weather"]);
    assert_eq!(names_in(&own.join("weather")), ["component.wasm", "manifest.json"]);
    assert_eq!(names_in(&data.join("plugins")), ["own"]);

    // Listed with the mark everywhere it is listed, and no index version.
    let list: PluginList = phone.get("/v1/plugins").await;
    let weather = list.plugins.iter().find(|p| p.id == "own-weather").unwrap();
    assert!(weather.private && weather.removable);
    assert_eq!((weather.installed.as_str(), weather.available.as_str()), ("0.1.0", ""));
    let have: Vec<ConnectorInfo> = phone.get("/v1/connectors").await;
    assert!(have.iter().find(|c| c.id == "own-weather").unwrap().private);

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
    let source: SourceInfo = phone
        .post("/v1/sources", json!({ "connector": "own-weather", "name": "", "settings": {} }))
        .await;
    assert_eq!(source.state, "working");

    // The plugin cannot take its own mark off: a word in its manifest is
    // not the mark, where the box keeps it is.
    std::fs::write(own.join("weather/manifest.json"), weather_with(|m| m["private"] = json!(false))).unwrap();
    let have: Vec<ConnectorInfo> = phone.get("/v1/connectors").await;
    assert!(
        have.iter().find(|c| c.id == "own-weather").unwrap().private,
        "the manifest's word is not the mark"
    );

    // An id the index offers is refused, as is any id that does not start
    // with `own-`, and nothing is kept.
    for id in ["mail", "weather", "own-", "own.weather"] {
        let files = PluginFiles::new(&built("mail.json"), &built("mail.wasm"));
        let (status, said) = phone.send("PUT", &format!("/v1/plugins/{id}"), Some(json!(files))).await;
        assert_eq!(status, 400, "{id}: {said}");
        assert!(said["error"].as_str().unwrap().contains("has an id that starts with own-"), "{said}");
    }
    assert_eq!(names_in(&data.join("plugins")), ["own"]);
    assert_eq!(names_in(&own), ["weather"]);

    // A component that does not compile is refused, before the person is
    // asked anything.
    let files = PluginFiles::new(&own_with("calendar", |_| ()), b"this is not a component");
    let (status, said) = phone.send("PUT", "/v1/plugins/own-calendar", Some(json!(files))).await;
    assert_eq!(status, 400);
    assert!(said["error"].as_str().unwrap().contains("not a plugin this box can run"), "{said}");

    // A manifest that names another plugin is refused.
    let files = PluginFiles::new(&built("mail.json"), &built("calendar.wasm"));
    let (status, said) = phone.send("PUT", "/v1/plugins/own-calendar", Some(json!(files))).await;
    assert_eq!(status, 400);
    assert!(said["error"].as_str().unwrap().contains("the plugin mail, not own-calendar"), "{said}");
    // So is the calendar plugin's own manifest: its id is not theirs.
    let files = PluginFiles::new(&built("calendar.json"), &built("calendar.wasm"));
    let (status, said) = phone.send("PUT", "/v1/plugins/own-calendar", Some(json!(files))).await;
    assert_eq!(status, 400);
    assert!(said["error"].as_str().unwrap().contains("the plugin calendar, not own-calendar"), "{said}");
    assert_eq!(names_in(&own), ["weather"]);

    // There is no update in place. A second install of an id that is
    // installed is refused, the same files or newer ones, approved or not:
    // it is removed first. What is on the box is untouched and runs on.
    let newer = weather_with(|m| m["version"] = json!("0.2.0"));
    for (manifest, approve) in [(weather_with(|_| ()), approve.clone()), (newer.clone(), String::new())] {
        let mut files = PluginFiles::new(&manifest, &built("weather.wasm"));
        files.approve = approve;
        let (status, said) = phone.send("PUT", "/v1/plugins/own-weather", Some(json!(files))).await;
        assert_eq!(status, 400, "{said}");
        let said = said["error"].as_str().unwrap();
        assert!(said.contains("already installed") && said.contains("Remove it first"), "{said}");
    }
    let on_box: Value = serde_json::from_slice(&std::fs::read(own.join("weather/manifest.json")).unwrap()).unwrap();
    assert_eq!(on_box["version"], "0.1.0");
    assert_eq!(names_in(&own), ["weather"]);
    assert_eq!(names_in(&own.join("weather")), ["component.wasm", "manifest.json"]);
    let sources: Vec<SourceInfo> = phone.get("/v1/sources").await;
    assert_eq!(sources[0].state, "working", "the one on the box keeps running");
    let (_, all) = phone.send("GET", "/v1/notices", None).await;
    assert_eq!(
        all.as_array().unwrap().iter().filter(|n| n["by"] == "plugins").count(),
        1,
        "once per install: {all}"
    );

    let failing = shutting_works(dir.path());
    if failing {
        // An install that fails on the way leaves nothing half done.
        shut(&own, true);
        let (status, said) = install(&phone, "own-calendar", &own_with("calendar", |_| ()), &built("calendar.wasm")).await;
        shut(&own, false);
        assert_eq!(status, 400, "{said}");
        assert!(said["error"].as_str().unwrap().contains("could not be installed"), "{said}");
        assert_eq!(names_in(&own), ["weather"]);
        let have: Vec<ConnectorInfo> = phone.get("/v1/connectors").await;
        assert!(!have.iter().any(|c| c.id == "own-calendar"));
    }

    // Remove works as today, mark and all.
    let (status, _) = phone.send("DELETE", "/v1/plugins/own-weather", None).await;
    assert_eq!(status, 409, "what is set up with it is removed first");
    let (status, _) = phone.send("DELETE", &format!("/v1/sources/{}", source.id), None).await;
    assert_eq!(status, 200);
    if failing {
        // The box cannot look at where it is kept: that is an error, never
        // read as "not there". Removing does not say there was nothing,
        // and installing does not take the id for a free one.
        std::fs::set_permissions(&own, std::fs::Permissions::from_mode(0o000)).unwrap();
        let (status, said) = phone.send("DELETE", "/v1/plugins/own-weather", None).await;
        let (put, put_said) = install(&phone, "own-weather", &newer, &built("weather.wasm")).await;
        shut(&own, false);
        assert_eq!(status, 500, "{said}");
        assert!(said["error"].as_str().unwrap().contains("remove it again to finish"), "{said}");
        assert_eq!(put, 400, "{put_said}");
        assert!(put_said["error"].as_str().unwrap().contains("could not be looked up"), "{put_said}");
        assert_eq!(names_in(&own), ["weather"]);
        let list: PluginList = phone.get("/v1/plugins").await;
        let weather = list.plugins.iter().find(|p| p.id == "own-weather").unwrap();
        assert!(weather.private && weather.installed == "0.1.0", "{weather:?}");

        // Its files cannot be deleted: the person is told, it is not
        // called removed, and it no longer loads.
        shut(&own.join("weather"), true);
        let (status, said) = phone.send("DELETE", "/v1/plugins/own-weather", None).await;
        assert_eq!(status, 500, "{said}");
        assert!(said["error"].as_str().unwrap().contains("remove it again to finish"), "{said}");
        let have: Vec<ConnectorInfo> = phone.get("/v1/connectors").await;
        assert!(have.iter().all(|c| c.id == "health"), "half removed, it does not load");
        assert_eq!(names_in(&own), [".weather.gone"]);
        // Removing it again finishes, and says it removed it, not that
        // there was nothing.
        shut(&own.join(".weather.gone"), false);
    }
    let (status, gone) = phone.send("DELETE", "/v1/plugins/own-weather", None).await;
    assert_eq!((status, gone["removed"].as_bool()), (200, Some(true)), "{gone}");
    assert!(names_in(&own).is_empty(), "nothing of it is left");
    assert_eq!(names_in(&data.join("plugins")), ["own"], "nothing of it among the index's plugins");
    let have: Vec<ConnectorInfo> = phone.get("/v1/connectors").await;
    assert!(have.iter().all(|c| c.id == "health"), "only what the box has itself");
    let (status, gone) = phone.send("DELETE", "/v1/plugins/own-weather", None).await;
    assert_eq!((status, gone["removed"].as_bool()), (200, Some(false)), "{gone}");

    // A change is remove, then install, and the install needs the person's
    // approval again: the very files that were approved and installed
    // before are a question once more, and so are newer ones.
    for manifest in [weather_with(|_| ()), newer.clone()] {
        let files = PluginFiles::new(&manifest, &built("weather.wasm"));
        let (status, said) = phone.send("PUT", "/v1/plugins/own-weather", Some(json!(files))).await;
        assert_eq!(status, 409, "{said}");
        assert!(said["asks"]["hosts"].is_array(), "the person is shown what it asks for: {said}");
    }
    assert!(names_in(&own).is_empty(), "nothing was installed");
    let have: Vec<ConnectorInfo> = phone.get("/v1/connectors").await;
    assert!(have.iter().all(|c| c.id == "health"), "only what the box has itself");
    // An approval of the earlier files is none of the newer ones.
    let mut files = PluginFiles::new(&newer, &built("weather.wasm"));
    files.approve = approve;
    assert_eq!(phone.send("PUT", "/v1/plugins/own-weather", Some(json!(files))).await.0, 409);
    let (status, got) = install(&phone, "own-weather", &newer, &built("weather.wasm")).await;
    assert_eq!(
        (status, got["version"].as_str(), got["private"].as_bool()),
        (200, Some("0.2.0"), Some(true)),
        "{got}"
    );
    assert_eq!(names_in(&own), ["weather"]);
    let (_, all) = phone.send("GET", "/v1/notices", None).await;
    assert_eq!(
        all.as_array().unwrap().iter().filter(|n| n["by"] == "plugins").count(),
        2,
        "once per install: {all}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn the_index_and_a_private_plugin_never_share_an_id_or_a_folder() {
    let dir = tempfile::tempdir().unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    // The index is down at first. When it is up it offers mail and
    // weather at v9.0.0, newer than the files say, and one it may not: an
    // id that starts with `own-`, with files that would pass its checks.
    let up = Arc::new(AtomicBool::new(false));
    let theirs = own_with("weather", |m| m["name"] = json!("Rain at home"));
    let entry = |id: &str, name: &str, manifest: &[u8], of: &str| {
        json!({ "id": id, "name": name, "about": "", "tag": "v9.0.0", "from": format!("http://{addr}/files"),
          "wasm_sha256": hash(&built(&format!("{of}.wasm"))), "json_sha256": hash(manifest) })
    };
    let index = json!([
        entry("mail", "Mail", &built("mail.json"), "mail"),
        entry("weather", "Weather", &built("weather.json"), "weather"),
        entry("own-weather", "Rain at home", &theirs, "weather"),
    ])
    .to_string();
    let app = Router::new()
        .route(
            "/index.json",
            get({
                let up = up.clone();
                move || {
                    let answer = if up.load(Ordering::SeqCst) {
                        Ok(index.clone())
                    } else {
                        Err(StatusCode::SERVICE_UNAVAILABLE)
                    };
                    async move { answer }
                }
            }),
        )
        .route(
            "/files/{name}",
            get({
                let theirs = theirs.clone();
                move |Path(name): Path<String>| async move {
                    match name.as_str() {
                        "own-weather.json" => theirs,
                        "own-weather.wasm" => built("weather.wasm"),
                        name => built(name),
                    }
                }
            }),
        );
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let env = [
        ("SPRITE_CONNECTORS", dir.path().join("none").to_str().unwrap().to_string()),
        ("SPRITE_PLUGIN_INDEX", format!("http://{addr}/index.json")),
        ("SPRITE_TEST_PLAIN_CONNECTIONS", "1".to_string()),
        ("SPRITE_UPDATE_EVERY", "1".to_string()),
    ];
    let data = dir.path().join("data");
    let (plugins, own) = (data.join("plugins"), data.join("plugins/own"));
    let socket = test_listener();
    let at = socket.local_addr().unwrap();
    let sprite = BoxProc::start_on(SPRITED, &data, &socket, None, &env).await;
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

    // The index cannot be read and the box has never read it. Whose an id
    // is does not hang on the index: one of their own is installed, and
    // one without `own-` is refused, whatever the index would say.
    let (status, got) = install(&phone, "own-weather", &theirs, &built("weather.wasm")).await;
    assert_eq!((status, got["private"].as_bool()), (200, Some(true)), "{got}");
    let files = PluginFiles::new(&built("mail.json"), &built("mail.wasm"));
    assert_eq!(phone.send("PUT", "/v1/plugins/mail", Some(json!(files))).await.0, 400);
    // The box keeps no list of the index's ids to go by.
    assert_eq!(names_in(&plugins), ["own"]);
    let source: SourceInfo = phone
        .post("/v1/sources", json!({ "connector": "own-weather", "name": "", "settings": {} }))
        .await;
    assert_eq!(source.state, "working");

    // The index comes up. Its `own-` entry is not offered and cannot be
    // installed, so nothing of the index's reaches the person's own.
    up.store(true, Ordering::SeqCst);
    let on_box = std::fs::read(own.join("weather/manifest.json")).unwrap();
    let list: PluginList = phone.get("/v1/plugins").await;
    assert_eq!(list.problem, "");
    let mine = list.plugins.iter().find(|p| p.id == "own-weather").unwrap();
    assert!(mine.private);
    assert_eq!((mine.installed.as_str(), mine.available.as_str()), ("0.1.0", ""), "the index has no say on it");
    let (status, said) = phone.send("POST", "/v1/plugins/own-weather", Some(json!({}))).await;
    assert_eq!(status, 502, "{said}");
    assert!(said["error"].as_str().unwrap().contains("the index has none"), "{said}");
    assert_eq!(names_in(&plugins), ["own"]);

    // The index's weather and mail are installed beside it: other ids,
    // another folder. Theirs is untouched and still theirs.
    for id in ["weather", "mail"] {
        let (status, got) = phone.send("POST", &format!("/v1/plugins/{id}"), Some(json!({}))).await;
        assert_eq!((status, got["private"].as_bool()), (200, None), "{got}");
    }
    assert_eq!(names_in(&plugins), ["mail.json", "mail.wasm", "own", "weather.json", "weather.wasm"]);
    assert_eq!(names_in(&own.join("weather")), ["component.wasm", "manifest.json"]);
    assert_eq!(std::fs::read(own.join("weather/manifest.json")).unwrap(), on_box);
    let have: Vec<ConnectorInfo> = phone.get("/v1/connectors").await;
    assert!(have.iter().find(|c| c.id == "own-weather").unwrap().private);
    assert!(!have.iter().find(|c| c.id == "weather").unwrap().private);

    // Files with one of their ids among the index's plugins, as a failed
    // install or a hand copy could leave, are not listed and never run in
    // its place: the component is taken from the folder of the manifest.
    std::fs::write(plugins.join("own-weather.wasm"), b"not the person's component").unwrap();
    std::fs::write(plugins.join("own-weather.json"), own_with("weather", |m| m["name"] = json!("Not theirs"))).unwrap();
    // And a component with no manifest beside it is not a plugin at all.
    std::fs::write(plugins.join("calendar.wasm"), built("calendar.wasm")).unwrap();
    std::fs::create_dir(own.join("calendar")).unwrap();
    std::fs::write(own.join("calendar/manifest.json"), own_with("calendar", |_| ())).unwrap();
    let have: Vec<ConnectorInfo> = phone.get("/v1/connectors").await;
    let mine: Vec<&ConnectorInfo> = have.iter().filter(|c| c.id == "own-weather").collect();
    assert_eq!(mine.len(), 1);
    assert!(mine[0].private && mine[0].name == "Rain at home", "{:?}", mine[0]);
    assert!(!have.iter().any(|c| c.id == "calendar"));
    let (status, _) = phone
        .send("POST", "/v1/sources", Some(json!({ "connector": "calendar", "name": "", "settings": {} })))
        .await;
    assert_ne!(status, 200, "a loose component is not run");
    let (status, made) = phone
        .send("POST", "/v1/sources", Some(json!({ "connector": "own-calendar", "name": "", "settings": {} })))
        .await;
    assert!(
        status != 200 || made["state"] != "working",
        "a manifest of theirs does not run the index's loose component: {made}"
    );
    if status == 200 {
        assert_eq!(
            phone.send("DELETE", &format!("/v1/sources/{}", made["id"].as_str().unwrap()), None).await.0,
            200
        );
    }
    std::fs::remove_dir_all(own.join("calendar")).unwrap();
    std::fs::remove_file(plugins.join("calendar.wasm")).unwrap();
    std::fs::remove_file(plugins.join("own-weather.wasm")).unwrap();
    std::fs::remove_file(plugins.join("own-weather.json")).unwrap();

    // The update check tells about the index's Mail and Weather, and never
    // names the person's own, though the index lists its id as newer.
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
            !told.iter().any(|n| n["text"].as_str().unwrap_or("").contains("Rain at home")),
            "the index update check must leave a private plugin alone: {told:?}"
        );
    }

    // A second one of their own, then the box stops as if an install of a
    // third was cut short before it got into place, and a removal of a
    // fourth before it was deleted.
    let (status, got) = install(&phone, "own-calendar", &own_with("calendar", |_| ()), &built("calendar.wasm")).await;
    assert_eq!(status, 200, "{got}");
    sprite.stop();
    std::fs::create_dir(own.join(".bank.new")).unwrap();
    std::fs::write(own.join(".bank.new/component.wasm"), b"half a file").unwrap();
    std::fs::create_dir(own.join(".mail.gone")).unwrap();
    std::fs::write(own.join(".mail.gone/manifest.json"), own_with("mail", |_| ())).unwrap();

    // When it starts, before anything is listed or run, the litter is
    // deleted and the two that were installed are as they were.
    up.store(false, Ordering::SeqCst);
    let sprite = BoxProc::start_on(SPRITED, &data, &socket, None, &env).await;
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
    assert_eq!(names_in(&own), ["calendar", "weather"]);
    assert_eq!(names_in(&own.join("weather")), ["component.wasm", "manifest.json"]);
    assert_eq!(std::fs::read(own.join("weather/manifest.json")).unwrap(), on_box);
    let have: Vec<ConnectorInfo> = phone.get("/v1/connectors").await;
    let of = |id: &str| have.iter().find(|c| c.id == id).unwrap();
    assert!(of("own-weather").private && of("own-weather").version == "0.1.0");
    assert!(of("own-calendar").private);
    assert!(!have.iter().any(|c| c.id == "own-mail" || c.id == "own-bank"));
    // The index's plugin of the like name could not take the id meanwhile:
    // it is not the same id.
    assert!(!of("weather").private);
    // It runs again, and can be removed as before.
    let mut working = String::new();
    for _ in 0..100 {
        let sources: Vec<SourceInfo> = phone.get("/v1/sources").await;
        working = sources.iter().find(|s| s.id == source.id).unwrap().state.clone();
        if working == "working" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(working, "working");
    assert_eq!(phone.send("DELETE", &format!("/v1/sources/{}", source.id), None).await.0, 200);
    let (status, gone) = phone.send("DELETE", "/v1/plugins/own-weather", None).await;
    assert_eq!((status, gone["removed"].as_bool()), (200, Some(true)), "{gone}");
    assert_eq!(names_in(&own), ["calendar"], "nothing of it is left");
    assert!(plugins.join("weather.json").exists(), "removing theirs leaves the index's of the like name");
    drop(sprite);
}

#[tokio::test(flavor = "multi_thread")]
async fn files_copied_by_hand_load_but_carry_no_mark() {
    // What happens today when <id>.wasm and <id>.json are copied into the
    // plugin folder by hand, confirmed before building on it: they load and
    // run, but carry no mark and no warning, and have no update path.
    let dir = tempfile::tempdir().unwrap();
    let offline = non_listening_socket();
    let unavailable = offline.local_addr().unwrap();
    let env = [
        ("SPRITE_CONNECTORS", dir.path().join("none").to_str().unwrap().to_string()),
        ("SPRITE_PLUGIN_INDEX", format!("http://{unavailable}/index.json")),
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

/// Removing a plugin while sources set up with it survive, as those of
/// another person of the household do: what runs of it is stopped, the
/// sources rest, and whatever is installed under its id afterwards does
/// not start with them until the person has approved it.
#[tokio::test(flavor = "multi_thread")]
async fn removing_stops_what_runs_and_surviving_sources_wait_for_the_next_approval() {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let dir = tempfile::tempdir().unwrap();
    let socket = test_listener();
    let addr = socket.local_addr().unwrap();
    let mut config = sprited::Config::new(dir.path(), addr);
    config.connectors = dir.path().join("none");
    config.plain_connections = true;
    config.wasm_cache = Some(wasm_cache(SPRITED));
    let hub = sprited::hub::Hub::open(&config, None).unwrap();
    let tls = axum_server::tls_rustls::RustlsConfig::from_pem(hub.cert_pem.clone().into_bytes(), hub.key_pem.clone().into_bytes())
        .await
        .unwrap();
    let app = sprited::api::router(hub.clone());
    let serving = tokio::spawn(async move {
        axum_server::from_tcp_rustls(socket, tls).unwrap().serve(app.into_make_service()).await.unwrap();
    });
    sprited::sources::spawn(hub.clone());
    wait_until_up(addr).await;
    let link = ClaimLink::parse(std::fs::read_to_string(dir.path().join("claim.txt")).unwrap().lines().nth(1).unwrap()).unwrap();
    let phone = Phone::claim(addr, &link, "Noor").await;
    let own = dir.path().join("plugins/own");

    // The calendar plugin as their own: it runs for as long as it has a
    // source. Its calendar is at an address nothing answers on, so each
    // run ends in trouble of its own and then waits half a minute.
    let (manifest, component) = (own_with("calendar", |_| ()), built("calendar.wasm"));
    let (status, got) = install(&phone, "own-calendar", &manifest, &component).await;
    assert_eq!(status, 200, "{got}");
    let offline = non_listening_socket();
    let unavailable = offline.local_addr().unwrap();
    let (status, source) = phone
        .send(
            "POST",
            "/v1/sources",
            Some(json!({ "connector": "own-calendar", "name": "", "settings": { "url": format!("http://{unavailable}/home.ics") } })),
        )
        .await;
    assert_eq!(status, 200, "{source}");
    let id = source["id"].as_str().unwrap().to_string();
    let trouble = async |want: &dyn Fn(&str) -> bool| {
        let mut error = String::new();
        for _ in 0..150 {
            let source: SourceInfo = phone.get(&format!("/v1/sources/{id}")).await;
            error = source.error;
            if want(&error) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        error
    };
    let gone = |error: &str| error.contains("does not have the own-calendar plugin");
    let ran = trouble(&|error| !error.is_empty()).await;
    assert!(!ran.is_empty() && !gone(&ran), "the plugin ran and could not reach the calendar: {ran}");

    // Removed with the source still there, as the box does when the source
    // is another person's. Its run, waiting to try again, is stopped
    // there and then; the next one finds no plugin, and nothing of the
    // removed one is left on the disk or runs.
    assert!(hub.plugin_remove("own-calendar").unwrap());
    assert!(names_in(&own).is_empty());
    let rests = trouble(&gone).await;
    assert!(gone(&rests), "the run was stopped and the source rests: {rests}");
    let have: Vec<ConnectorInfo> = phone.get("/v1/connectors").await;
    assert!(have.iter().all(|c| c.id == "health"), "only what the box has itself");
    let sources: Vec<SourceInfo> = phone.get("/v1/sources").await;
    assert_eq!(sources.len(), 1, "the source survives");
    // Removing again: there is nothing more to remove, and that is no error.
    assert!(!hub.plugin_remove("own-calendar").unwrap());

    // Installed again under the id the source waits on: a question first,
    // and the source goes on resting, whatever the files are.
    let files = PluginFiles::new(&manifest, &component);
    let (status, said) = phone.send("PUT", "/v1/plugins/own-calendar", Some(json!(files))).await;
    assert_eq!(status, 409, "{said}");
    assert!(names_in(&own).is_empty(), "nothing was installed");
    tokio::time::sleep(Duration::from_secs(2)).await;
    let source: SourceInfo = phone.get(&format!("/v1/sources/{id}")).await;
    assert!(gone(&source.error), "nothing runs before the approval: {}", source.error);

    // Approved, the source starts again with it.
    let (status, got) = install(&phone, "own-calendar", &manifest, &component).await;
    assert_eq!((status, got["private"].as_bool()), (200, Some(true)), "{got}");
    let again = trouble(&|error| !gone(error)).await;
    assert!(!gone(&again), "the source runs again: {again}");
    serving.abort();
}
