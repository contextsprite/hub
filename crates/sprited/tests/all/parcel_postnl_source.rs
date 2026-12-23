//! PostNL parcels, a plugin that uses another: it reads PostNL's track
//! and trace through the Browser plugin. Connecting it sets the Browser
//! up too, the Browser cannot be removed from under it, and a plugin
//! reaches only the plugins its manifest names. PostNL is a stand-in.
//!
//! Fetch the plugins first: scripts/fetch-plugins.sh

use std::sync::{Arc, Mutex};

use axum::{Json, Router, extract::Path, http::HeaderMap, http::StatusCode, routing::get};
use serde_json::{Value, json};
use sprite_proto::*;
use sprite_testkit::*;

const SPRITED: &str = env!("CARGO_BIN_EXE_sprited");

/// The two plugins; with a stand-in, the Browser is let reach it, plainly.
fn connectors(dir: &std::path::Path, standin: Option<std::net::SocketAddr>) -> String {
    let from = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/connectors");
    std::fs::create_dir_all(dir).unwrap();
    for id in ["browser", "parcel-postnl"] {
        std::fs::copy(from.join(format!("{id}.wasm")), dir.join(format!("{id}.wasm"))).expect("fetch the plugins first: scripts/fetch-plugins.sh");
        let mut manifest: Value = serde_json::from_str(&std::fs::read_to_string(from.join(format!("{id}.json"))).unwrap()).unwrap();
        if let Some(addr) = standin {
            let settings = manifest["settings"].as_array_mut().unwrap();
            if id == "browser" {
                settings.push(json!({ "name": "plain", "label": "Plain", "default": "yes" }));
                manifest["hosts"] = json!([addr.to_string()]);
            } else {
                settings.push(json!({ "name": "track_url", "label": "PostNL", "default": format!("http://{addr}/track/") }));
            }
        }
        std::fs::write(dir.join(format!("{id}.json")), manifest.to_string()).unwrap();
    }
    dir.to_str().unwrap().to_string()
}

async fn setup(dir: &std::path::Path, standin: Option<std::net::SocketAddr>) -> (BoxProc, Phone, Agent) {
    let mut env = vec![("SPRITE_CONNECTORS", connectors(&dir.join("connectors"), standin))];
    if standin.is_some() {
        env.push(("SPRITE_TEST_PLAIN_CONNECTIONS", "1".to_string()));
    }
    let sprite = BoxProc::start_with(SPRITED, &dir.join("data"), &env).await;
    let phone = Phone::claim(sprite.addr, &sprite.claim_link(), "Noor").await;
    let info: Info = phone.http.get(format!("{}/v1/info", phone.base)).send().await.unwrap().json().await.unwrap();
    let grants = ["parcel-postnl", "browser"].map(|id| Grant {
        kind: format!("plugin:{id}"),
        access: "read".into(),
    });
    let created: AgentCreated = phone
        .post(
            "/v1/agents",
            NewAgent {
                name: "claude".into(),
                grants: grants.to_vec(),
            },
        )
        .await;
    let agent = Agent::connect(sprite.addr, &info.cert_pem, &created.token).await;
    (sprite, phone, agent)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_plugin_uses_another_and_says_so() {
    let dir = tempfile::tempdir().unwrap();
    let asked = Arc::new(Mutex::new(Vec::new()));
    let seen = asked.clone();
    let app = Router::new().route(
        "/track/{parcel}",
        get(move |Path(parcel): Path<String>, headers: HeaderMap| async move {
            let agent = headers.get("user-agent").and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
            seen.lock().unwrap().push((parcel.clone(), agent));
            match parcel.as_str() {
                "3SYX1234-NL-1011AB" => Ok(Json(json!({ "colli": { "3SYX1234": {
                    "isDelivered": false, "statusPhase": { "message": "Driver is en route" }, "recipient": { "names": { "personName": "Noor" } },
                    "eta": { "start": "2030-01-09T09:40:00+01:00", "end": "2030-01-09T11:40:00+01:00" },
                    "observations": [{ "observationDate": "2030-01-09T08:49:35+01:00", "description": "Driver is en route" }] } } }))),
                _ => Err(StatusCode::NOT_FOUND),
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let (_sprite, phone, agent) = setup(dir.path(), Some(addr)).await;

    // The app is told what it uses, to show it.
    let all: Vec<ConnectorInfo> = phone.get("/v1/connectors").await;
    assert_eq!(all.iter().find(|c| c.id == "parcel-postnl").unwrap().uses, ["browser"]);
    let offers: PluginList = phone.get("/v1/plugins").await;
    assert_eq!(offers.plugins.iter().find(|p| p.id == "parcel-postnl").unwrap().uses, ["Browser"]);
    // What it needs filled in is asked for, in its own words.
    let (status, said) = phone
        .send("POST", "/v1/sources", Some(json!({ "connector": "parcel-postnl", "settings": {} })))
        .await;
    assert!(status == 400 && said["error"].as_str().unwrap().contains("Your postcode is needed"), "{said}");
    // Connecting it sets the Browser up too.
    let postnl: SourceInfo = phone
        .post("/v1/sources", json!({ "connector": "parcel-postnl", "settings": { "postcode": "1011 ab" } }))
        .await;
    let sources: Vec<SourceInfo> = phone.get("/v1/sources").await;
    let browser = sources.iter().find(|s| s.connector == "browser").expect("the Browser was set up with it");
    // And the Browser stays while it is leaned on.
    let (status, said) = phone.send("DELETE", &format!("/v1/sources/{}", browser.id), None).await;
    assert!(status == 400 && said["error"].as_str().unwrap().contains("PostNL parcels uses it"), "{said}");

    let out = agent.call("parcel-postnl_track", json!({ "code": "3syx 1234" })).await;
    assert_eq!((out["status"].as_str(), out["delivered"].as_bool()), (Some("Driver is en route"), Some(false)));
    assert_eq!(
        (out["window"]["from_time"].as_str(), out["window"]["to_time"].as_str()),
        (Some("09:40"), Some("11:40"))
    );
    assert!(!out.to_string().contains("Noor"));
    let out = agent.call("parcel-postnl_track", json!({ "code": "3SYX9999", "postcode": "2000 zz" })).await;
    assert_eq!(out["found"], false);
    // PostNL was asked as a browser asks.
    let asked = asked.lock().unwrap().clone();
    assert_eq!(
        asked.iter().map(|(p, _)| p.as_str()).collect::<Vec<_>>(),
        ["3SYX1234-NL-1011AB", "3SYX9999-NL-2000ZZ"]
    );
    assert!(asked.iter().all(|(_, agent)| agent.starts_with("Mozilla/5.0")), "{asked:?}");

    // The Browser itself reads a page for whoever it is shared with, and reaches only what it may.
    let page = agent
        .call("browser_open", json!({ "url": format!("http://{addr}/track/3SYX1234-NL-1011AB") }))
        .await;
    assert_eq!(page["status"], 200);
    assert!(page["json"]["colli"].is_object());
    let said = agent.refused("browser_open", json!({ "url": "http://127.0.0.1:9/" })).await;
    assert!(said.contains("not allowed to reach"), "{said}");

    // With PostNL gone, the Browser can go.
    assert_eq!(phone.send("DELETE", &format!("/v1/sources/{}", postnl.id), None).await.0, 200);
    assert_eq!(phone.send("DELETE", &format!("/v1/sources/{}", browser.id), None).await.0, 200);
}

/// The same against PostNL itself, with both plugins as shipped: the
/// Browser reaches a public site, and nothing on this machine.
///   cargo test -p sprited --test all parcel_postnl_source:: -- --ignored --nocapture
#[tokio::test(flavor = "multi_thread")]
#[ignore = "asks PostNL itself"]
async fn the_real_postnl_answers() {
    let dir = tempfile::tempdir().unwrap();
    let (_sprite, phone, agent) = setup(dir.path(), None).await;
    let _: SourceInfo = phone
        .post("/v1/sources", json!({ "connector": "parcel-postnl", "settings": { "postcode": "1011AB" } }))
        .await;
    let out = agent.call_raw("parcel-postnl_track", json!({ "code": "3SYXSL0000000000" })).await;
    println!("{}", text_of(&out));
    for inside in [
        "https://127.0.0.1/",
        "https://localhost/",
        "https://192.168.1.1/",
        "https://169.254.169.254/latest/meta-data",
    ] {
        let said = agent.refused("browser_open", json!({ "url": inside })).await;
        assert!(said.contains("not a public website") || said.contains("no website called"), "{inside}: {said}");
    }
    let page = agent.call("browser_open", json!({ "url": "https://example.org/" })).await;
    println!("{page}");
    assert_eq!(page["status"], 200);
    assert_eq!(page["title"], "Example Domain");
}
