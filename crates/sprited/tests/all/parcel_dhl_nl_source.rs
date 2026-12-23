//! DHL parcels: where a parcel is by its code, with the delivery window
//! when the person's postcode is given, and without it when that
//! postcode is not the parcel's. DHL is a stand-in here.
//!
//! Fetch the plugins first: scripts/fetch-plugins.sh

use std::sync::{Arc, Mutex};

use axum::{Json, Router, extract::RawQuery, http::StatusCode, routing::get};
use serde_json::{Value, json};
use sprite_proto::*;
use sprite_testkit::*;

const SPRITED: &str = env!("CARGO_BIN_EXE_sprited");

fn connectors(dir: &std::path::Path, standin: bool) -> String {
    let from = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/connectors");
    std::fs::create_dir_all(dir).unwrap();
    std::fs::copy(from.join("parcel-dhl-nl.wasm"), dir.join("parcel-dhl-nl.wasm")).expect("fetch the plugins first: scripts/fetch-plugins.sh");
    let mut manifest: Value = serde_json::from_str(&std::fs::read_to_string(from.join("parcel-dhl-nl.json")).unwrap()).unwrap();
    if standin {
        manifest["hosts"] = json!(["{host}"]);
        let settings = manifest["settings"].as_array_mut().unwrap();
        settings.push(json!({ "name": "host", "label": "Host", "default": "" }));
        settings.push(json!({ "name": "track_url", "label": "DHL", "default": "" }));
    }
    std::fs::write(dir.join("parcel-dhl-nl.json"), manifest.to_string()).unwrap();
    dir.to_str().unwrap().to_string()
}

async fn setup(dir: &std::path::Path, standin: bool, settings: Value) -> (BoxProc, Agent) {
    let mut env = vec![("SPRITE_CONNECTORS", connectors(&dir.join("connectors"), standin))];
    if standin {
        env.push(("SPRITE_TEST_PLAIN_CONNECTIONS", "1".to_string()));
    }
    let sprite = BoxProc::start_with(SPRITED, &dir.join("data"), &env).await;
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
    let grants = json!({ "grants": [{ "type": "plugin:parcel-dhl-nl", "access": "read" }] });
    phone.send("PUT", &format!("/v1/agents/{}", created.agent_id), Some(grants)).await;
    let _: SourceInfo = phone
        .post("/v1/sources", json!({ "connector": "parcel-dhl-nl", "name": "", "settings": settings }))
        .await;
    (sprite, agent)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_parcel_is_found_with_and_without_the_postcode() {
    let dir = tempfile::tempdir().unwrap();
    let asked = Arc::new(Mutex::new(Vec::new()));
    let seen = asked.clone();
    let app = Router::new().route(
        "/track",
        get(move |RawQuery(q): RawQuery| async move {
            let q = q.unwrap_or_default();
            seen.lock().unwrap().push(q.clone());
            let parcel = json!([{ "barcode": "3SDGB1234", "receiver": { "name": "Noor" }, "events": [
                { "category": "IN_DELIVERY", "localTimestamp": "2030-01-04T11:09:58+01:00", "status": "OUT_FOR_DELIVERY",
                  "plannedDeliveryTimeframe": "2030-01-04T10:00:00+01:00/2030-01-04T18:00:00+01:00" }] }]);
            match q.as_str() {
                // This one's postcode is the person's own.
                "key=3SDGB1234%2B1011AB" | "key=JVGL5678" => Ok(Json(parcel)),
                _ => Err(StatusCode::NOT_FOUND),
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let settings = json!({ "host": addr.to_string(), "track_url": format!("http://{addr}/track"), "postcode": "1011 ab" });
    let (_sprite, agent) = setup(dir.path(), true, settings).await;

    let out = agent.call("parcel-dhl-nl_track", json!({ "code": "3sdgb 1234" })).await;
    assert_eq!(
        (out["tracking"].as_str(), out["status"].as_str()),
        (Some("3SDGB1234"), Some("out for delivery"))
    );
    assert_eq!(
        (out["window"]["from_time"].as_str(), out["window"]["to_time"].as_str()),
        (Some("10:00"), Some("18:00"))
    );
    assert!(!out.to_string().contains("Noor"));
    // Going somewhere else: found without the postcode.
    let out = agent.call("parcel-dhl-nl_track", json!({ "code": "JVGL5678" })).await;
    assert_eq!(out["stage"], "in delivery");
    // Unknown: said so, with where to look.
    let out = agent.call("parcel-dhl-nl_track", json!({ "code": "JVGL0000" })).await;
    assert_eq!(out["found"], false);
    assert!(out["link"].as_str().unwrap().contains("JVGL0000"));
    let said = agent.refused("parcel-dhl-nl_track", json!({ "code": "?" })).await;
    assert!(said.contains("tracking code"), "{said}");
    assert_eq!(
        *asked.lock().unwrap(),
        [
            "key=3SDGB1234%2B1011AB",
            "key=JVGL5678%2B1011AB",
            "key=JVGL5678",
            "key=JVGL0000%2B1011AB",
            "key=JVGL0000"
        ]
    );
}

/// The same against DHL itself, with the plugin as shipped:
///   cargo test -p sprited --test all parcel_dhl_nl_source:: -- --ignored --nocapture
#[tokio::test(flavor = "multi_thread")]
#[ignore = "asks DHL itself"]
async fn the_real_dhl_answers() {
    let dir = tempfile::tempdir().unwrap();
    let (_sprite, agent) = setup(dir.path(), false, json!({})).await;
    let out = agent.call("parcel-dhl-nl_track", json!({ "code": "JVGL0000000000000000" })).await;
    println!("{out}");
    assert_eq!(out["carrier"], "DHL");
    assert!(out.get("found").is_none() || out["found"] == false);
}
