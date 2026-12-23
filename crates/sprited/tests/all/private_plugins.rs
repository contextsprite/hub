//! Private plugins: a person installs their own from two files handed to
//! the box. Its id starts with `own-`, which no plugin of the index's or
//! the box's may, and it lives in a folder of its own: that is what says
//! it is theirs, not checked by Sprite, and the plugin cannot change it.
//! Any other id is refused, so theirs never takes the place of an index's;
//! updating is installing a newer file, and the index's update check leaves
//! it alone. A newer file that asks for something else, and any file
//! under the id of one that was removed, waits for the person's approval
//! of that very pair; the pair is put in place and taken away as one, and
//! what a cut-short install left is settled when the box starts. Also
//! confirmed: files copied into the plugin folder by hand load today, but
//! are not marked as theirs.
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

/// What the person approves: one revision, a hash over the manifest's
/// bytes and the component's, the manifest's length first.
fn revision(manifest: &[u8], component: &[u8]) -> String {
    let mut all = (manifest.len() as u64).to_le_bytes().to_vec();
    all.extend_from_slice(manifest);
    all.extend_from_slice(component);
    hash(&all)
}

/// The same component with a note at its end: other bytes, and still a
/// plugin the box can run.
fn noted(mut wasm: Vec<u8>) -> Vec<u8> {
    wasm.extend_from_slice(&[0, 5, 4, b'n', b'o', b't', b'e']);
    wasm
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
    let files = PluginFiles::new(&weather_with(|_| ()), &built("weather.wasm"));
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

    // A component that does not compile is refused, and the old files stay.
    let files = PluginFiles::new(&weather_with(|_| ()), b"this is not a component");
    let (status, said) = phone.send("PUT", "/v1/plugins/own-weather", Some(json!(files))).await;
    assert_eq!(status, 400);
    assert!(said["error"].as_str().unwrap().contains("not a plugin this box can run"), "{said}");

    // A manifest that names another plugin is refused.
    let files = PluginFiles::new(&built("mail.json"), &built("weather.wasm"));
    let (status, said) = phone.send("PUT", "/v1/plugins/own-weather", Some(json!(files))).await;
    assert_eq!(status, 400);
    assert!(said["error"].as_str().unwrap().contains("the plugin mail, not own-weather"), "{said}");
    // So is the weather plugin's own manifest: its id is not theirs.
    let files = PluginFiles::new(&built("weather.json"), &built("weather.wasm"));
    let (status, said) = phone.send("PUT", "/v1/plugins/own-weather", Some(json!(files))).await;
    assert_eq!(status, 400);
    assert!(said["error"].as_str().unwrap().contains("the plugin weather, not own-weather"), "{said}");

    // Update is installing a newer file: the mark stays, the warning comes
    // once more.
    let files = PluginFiles::new(&weather_with(|m| m["version"] = json!("0.2.0")), &built("weather.wasm"));
    let (status, got) = phone.send("PUT", "/v1/plugins/own-weather", Some(json!(files))).await;
    assert_eq!(
        (status, got["version"].as_str(), got["private"].as_bool()),
        (200, Some("0.2.0"), Some(true)),
        "{got}"
    );
    let list: PluginList = phone.get("/v1/plugins").await;
    let weather = list.plugins.iter().find(|p| p.id == "own-weather").unwrap();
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
    let (status, said) = phone.send("PUT", "/v1/plugins/own-weather", Some(json!(files))).await;
    assert_eq!(status, 409, "{said}");
    assert!(said["error"].as_str().unwrap().contains("nothing was replaced"), "{said}");
    assert!(
        said["asks"]["hosts"].as_array().unwrap().contains(&json!("elsewhere.example:443")),
        "the person is shown what it asks for: {said}"
    );
    let on_box: Value = serde_json::from_slice(&std::fs::read(own.join("weather/manifest.json")).unwrap()).unwrap();
    assert_eq!(on_box["version"], "0.2.0", "the file on the box is the one that was approved");
    assert_eq!(names_in(&own), ["weather"]);
    let sources: Vec<SourceInfo> = phone.get("/v1/sources").await;
    assert_eq!(sources[0].state, "working", "the one on the box keeps running");
    let (_, all) = phone.send("GET", "/v1/notices", None).await;
    assert_eq!(all.as_array().unwrap().iter().filter(|n| n["by"] == "plugins").count(), 2, "{all}");
    // An approval of some other file is no approval of this one, and
    // neither is one of its manifest alone: the yes is to the revision,
    // manifest and component.
    files.approve = revision(&weather_with(|_| ()), &built("weather.wasm"));
    assert_eq!(phone.send("PUT", "/v1/plugins/own-weather", Some(json!(files))).await.0, 409);
    files.approve = hash(&wider);
    assert_eq!(phone.send("PUT", "/v1/plugins/own-weather", Some(json!(files))).await.0, 409);
    assert_eq!(said["approve"], revision(&wider, &built("weather.wasm")));
    // The approved manifest with another component is not what was approved.
    let mut swapped = PluginFiles::new(&wider, &noted(built("weather.wasm")));
    swapped.approve = said["approve"].as_str().unwrap().to_string();
    let (status, other) = phone.send("PUT", "/v1/plugins/own-weather", Some(json!(swapped))).await;
    assert_eq!(status, 409, "{other}");
    assert_ne!(other["approve"], said["approve"]);
    files.approve = said["approve"].as_str().unwrap().to_string();
    let (status, got) = phone.send("PUT", "/v1/plugins/own-weather", Some(json!(files))).await;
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
        json!({ "manifest": a.manifest, "component": a.component, "approve": revision(&weather_with(|m| m["version"] = json!("0.4.0")), &built("weather.wasm")) }),
        json!({ "manifest": b.manifest, "component": b.component, "approve": revision(&weather_with(|m| m["version"] = json!("0.5.0")), &built("weather.wasm")) }),
    );
    let done = tokio::join!(
        phone.send("PUT", "/v1/plugins/own-weather", Some(a.clone())),
        phone.send("PUT", "/v1/plugins/own-weather", Some(b.clone())),
        phone.send("PUT", "/v1/plugins/own-weather", Some(a.clone())),
        phone.send("PUT", "/v1/plugins/own-weather", Some(b.clone())),
    );
    assert_eq!((done.0.0, done.1.0, done.2.0, done.3.0), (200, 200, 200, 200), "{done:?}");
    assert_eq!(names_in(&own), ["weather"]);
    assert_eq!(names_in(&own.join("weather")), ["component.wasm", "manifest.json"]);
    let list: PluginList = phone.get("/v1/plugins").await;
    let weather = list.plugins.iter().find(|p| p.id == "own-weather").unwrap();
    assert!(weather.private && ["0.4.0", "0.5.0"].contains(&weather.installed.as_str()), "{weather:?}");
    let was = weather.installed.clone();

    let failing = shutting_works(dir.path());
    if failing {
        // An install that fails on the way leaves what was there, whole
        // and marked, and nothing half done beside it.
        shut(&own, true);
        let files = PluginFiles::new(&weather_with(|m| m["version"] = json!("0.6.0")), &built("weather.wasm"));
        let (status, said) = phone.send("PUT", "/v1/plugins/own-weather", Some(json!(files))).await;
        shut(&own, false);
        assert_eq!(status, 400, "{said}");
        assert!(said["error"].as_str().unwrap().contains("what was there is as it was"), "{said}");
        assert_eq!(names_in(&own), ["weather"]);
        assert_eq!(names_in(&own.join("weather")), ["component.wasm", "manifest.json"]);
        let list: PluginList = phone.get("/v1/plugins").await;
        let weather = list.plugins.iter().find(|p| p.id == "own-weather").unwrap();
        assert!(weather.private && weather.installed == was, "{weather:?}");
    }

    // Remove works as today, mark and all.
    let (status, _) = phone.send("DELETE", "/v1/plugins/own-weather", None).await;
    assert_eq!(status, 409, "what is set up with it is removed first");
    let (status, _) = phone.send("DELETE", &format!("/v1/sources/{}", source.id), None).await;
    assert_eq!(status, 200);
    if failing {
        // The box cannot look at where it is kept: that is an error, never
        // read as "not there". Removing does not say there was nothing,
        // and installing does not take it for a first install.
        std::fs::set_permissions(&own, std::fs::Permissions::from_mode(0o000)).unwrap();
        let (status, said) = phone.send("DELETE", "/v1/plugins/own-weather", None).await;
        let wider = weather_with(|m| m["hosts"].as_array_mut().unwrap().push(json!("other.example:443")));
        let (put, put_said) = phone
            .send("PUT", "/v1/plugins/own-weather", Some(json!(PluginFiles::new(&wider, &built("weather.wasm")))))
            .await;
        shut(&own, false);
        assert_eq!(status, 500, "{said}");
        assert!(said["error"].as_str().unwrap().contains("remove it again to finish"), "{said}");
        assert_eq!(put, 400, "{put_said}");
        assert!(put_said["error"].as_str().unwrap().contains("what was there is as it was"), "{put_said}");
        assert_eq!(names_in(&own), ["weather"]);
        let list: PluginList = phone.get("/v1/plugins").await;
        let weather = list.plugins.iter().find(|p| p.id == "own-weather").unwrap();
        assert!(weather.private && weather.installed == was, "{weather:?}");

        // Its files cannot be deleted: the person is told, it is not
        // called removed, and it no longer loads.
        shut(&own.join("weather"), true);
        let (status, said) = phone.send("DELETE", "/v1/plugins/own-weather", None).await;
        assert_eq!(status, 500, "{said}");
        assert!(said["error"].as_str().unwrap().contains("remove it again to finish"), "{said}");
        let have: Vec<ConnectorInfo> = phone.get("/v1/connectors").await;
        assert!(have.is_empty(), "half removed, it does not load");
        assert_eq!(names_in(&own), [".weather.gone", ".weather.was"]);
        // Removing it again finishes, and says it removed it, not that
        // there was nothing.
        shut(&own.join(".weather.gone"), false);
    }
    let (status, gone) = phone.send("DELETE", "/v1/plugins/own-weather", None).await;
    assert_eq!((status, gone["removed"].as_bool()), (200, Some(true)), "{gone}");
    assert_eq!(names_in(&own), [".weather.was"], "nothing of it is left but what it asked for");
    assert_eq!(names_in(&data.join("plugins")), ["own"], "nothing of it among the index's plugins");
    let have: Vec<ConnectorInfo> = phone.get("/v1/connectors").await;
    assert!(have.is_empty());
    let (status, gone) = phone.send("DELETE", "/v1/plugins/own-weather", None).await;
    assert_eq!((status, gone["removed"].as_bool()), (200, Some(false)), "{gone}");

    // Removed is not forgotten. Sources set up with it may still be on the
    // box, in the data of someone who is locked too, and start again with
    // whatever is installed under its id. So nothing is installed under it
    // without the person's approval, and there is no exception: not for
    // one that asks for just what the removed one did, not for the very
    // files that were removed.
    let same = weather_with(|m| m["version"] = json!("0.7.0"));
    let mut files = PluginFiles::new(&same, &built("weather.wasm"));
    let (status, said) = phone.send("PUT", "/v1/plugins/own-weather", Some(json!(files))).await;
    assert_eq!(status, 409, "one that asks for the same still needs the person's yes: {said}");
    assert!(said["error"].as_str().unwrap().contains("nothing was replaced"), "{said}");
    assert_eq!(said["asks"]["version"], "0.7.0", "the person is shown what it asks for: {said}");
    assert_eq!(names_in(&own), [".weather.was"], "nothing was installed");
    let have: Vec<ConnectorInfo> = phone.get("/v1/connectors").await;
    assert!(have.is_empty());
    // A yes to some other file, or to this manifest with another
    // component, is no yes to this.
    files.approve = revision(&weather_with(|_| ()), &built("weather.wasm"));
    assert_eq!(phone.send("PUT", "/v1/plugins/own-weather", Some(json!(files))).await.0, 409);
    let mut swapped = PluginFiles::new(&same, &noted(built("weather.wasm")));
    swapped.approve = said["approve"].as_str().unwrap().to_string();
    assert_eq!(phone.send("PUT", "/v1/plugins/own-weather", Some(json!(swapped))).await.0, 409);
    assert_eq!(names_in(&own), [".weather.was"], "nothing was installed");
    // Approved, it is installed, and from then on it updates as before.
    files.approve = said["approve"].as_str().unwrap().to_string();
    let (status, got) = phone.send("PUT", "/v1/plugins/own-weather", Some(json!(files))).await;
    assert_eq!((status, got["version"].as_str()), (200, Some("0.7.0")), "{got}");
    assert_eq!(names_in(&own), ["weather"]);
    let newer = PluginFiles::new(&weather_with(|m| m["version"] = json!("0.8.0")), &built("weather.wasm"));
    let (status, got) = phone.send("PUT", "/v1/plugins/own-weather", Some(json!(newer))).await;
    assert_eq!((status, got["version"].as_str()), (200, Some("0.8.0")), "{got}");
    // Removed again, one that asks for more waits for the same yes.
    let (status, gone) = phone.send("DELETE", "/v1/plugins/own-weather", None).await;
    assert_eq!((status, gone["removed"].as_bool()), (200, Some(true)), "{gone}");
    let wider = weather_with(|m| m["hosts"].as_array_mut().unwrap().push(json!("elsewhere.example:443")));
    let mut files = PluginFiles::new(&wider, &built("weather.wasm"));
    let (status, said) = phone.send("PUT", "/v1/plugins/own-weather", Some(json!(files))).await;
    assert_eq!(status, 409, "{said}");
    assert!(
        said["asks"]["hosts"].as_array().unwrap().contains(&json!("elsewhere.example:443")),
        "the person is shown what it asks for: {said}"
    );
    files.approve = said["approve"].as_str().unwrap().to_string();
    let (status, got) = phone.send("PUT", "/v1/plugins/own-weather", Some(json!(files))).await;
    assert_eq!((status, got["private"].as_bool()), (200, Some(true)), "{got}");
    assert_eq!(names_in(&own), ["weather"]);
    // An id the box never had a plugin under has nothing set up with it,
    // and is installed without the question.
    let files = PluginFiles::new(&own_with("mail", |_| ()), &built("mail.wasm"));
    let (status, got) = phone.send("PUT", "/v1/plugins/own-mail", Some(json!(files))).await;
    assert_eq!((status, got["id"].as_str()), (200, Some("own-mail")), "{got}");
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

    // The index cannot be read and the box has never read it. Whose an id
    // is does not hang on the index: one of their own is installed, and
    // one without `own-` is refused, whatever the index would say.
    let (status, got) = phone
        .send("PUT", "/v1/plugins/own-weather", Some(json!(PluginFiles::new(&theirs, &built("weather.wasm")))))
        .await;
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

    // A second one of their own, then the box stops as if in the middle of
    // two updates. Weather's was cut between its two steps: the one that
    // was there is moved aside and the new one never got into place.
    // Calendar's got into place, with the old one not yet deleted. A
    // removal of a third was cut short too.
    let files = PluginFiles::new(&own_with("calendar", |_| ()), &built("calendar.wasm"));
    assert_eq!(phone.send("PUT", "/v1/plugins/own-calendar", Some(json!(files))).await.0, 200);
    sprite.stop();
    std::fs::rename(own.join("weather"), own.join(".weather.old")).unwrap();
    std::fs::create_dir(own.join(".weather.new")).unwrap();
    std::fs::write(own.join(".weather.new/component.wasm"), b"half a file").unwrap();
    std::fs::create_dir(own.join(".calendar.old")).unwrap();
    std::fs::write(own.join(".calendar.old/manifest.json"), own_with("calendar", |m| m["version"] = json!("0.0.1"))).unwrap();
    std::fs::write(own.join(".calendar.old/component.wasm"), built("calendar.wasm")).unwrap();
    std::fs::create_dir(own.join(".mail.gone")).unwrap();
    std::fs::write(own.join(".mail.gone/manifest.json"), own_with("mail", |_| ())).unwrap();

    // When it starts, before anything is listed or run, each is settled by
    // the one rule: weather's old one is back, whole and still theirs;
    // calendar's new one stays; the litter is gone.
    up.store(false, Ordering::SeqCst);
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
    assert_eq!(names_in(&own), ["calendar", "weather"]);
    assert_eq!(names_in(&own.join("weather")), ["component.wasm", "manifest.json"]);
    assert_eq!(std::fs::read(own.join("weather/manifest.json")).unwrap(), on_box);
    let have: Vec<ConnectorInfo> = phone.get("/v1/connectors").await;
    let of = |id: &str| have.iter().find(|c| c.id == id).unwrap();
    assert!(of("own-weather").private && of("own-weather").version == "0.1.0");
    assert!(of("own-calendar").private && of("own-calendar").version != "0.0.1");
    assert!(!have.iter().any(|c| c.id == "own-mail"));
    // The index's plugin of the like name could not take the id meanwhile:
    // it is not the same id.
    assert!(!of("weather").private);
    // It runs again, and can be updated and removed as before.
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
    let newer = own_with("weather", |m| m["version"] = json!("0.2.0"));
    let (status, got) = phone
        .send("PUT", "/v1/plugins/own-weather", Some(json!(PluginFiles::new(&newer, &built("weather.wasm")))))
        .await;
    assert_eq!((status, got["version"].as_str()), (200, Some("0.2.0")), "{got}");
    assert_eq!(phone.send("DELETE", &format!("/v1/sources/{}", source.id), None).await.0, 200);
    let (status, gone) = phone.send("DELETE", "/v1/plugins/own-weather", None).await;
    assert_eq!((status, gone["removed"].as_bool()), (200, Some(true)), "{gone}");
    assert_eq!(
        names_in(&own),
        [".weather.was", "calendar"],
        "what it asked for is kept, and nothing else of it"
    );
    assert!(plugins.join("weather.json").exists(), "removing theirs leaves the index's of the like name");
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
