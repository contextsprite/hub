//! YouTube history: the plugin signs in with what the person allowed, asks
//! Google for an export, waits for it, and brings in what was watched and
//! the channels they keep coming back to. Google is a stand-in.
//!
//! Needs the youtube plugin beside the fetched ones; without it, skipped.

use std::io::Write;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use axum::{Json, Router, extract::Path, http::HeaderMap, http::StatusCode, routing::get, routing::post};
use serde_json::{Value, json};
use sprite_proto::*;
use sprite_testkit::*;

const SPRITED: &str = env!("CARGO_BIN_EXE_sprited");
const LOCAL: &str = "http://127.0.0.1";

/// One file, stored without packing, as a zip.
fn zip(name: &str, body: &[u8]) -> Vec<u8> {
    let mut crc = flate2::Crc::new();
    crc.update(body);
    let common = |out: &mut Vec<u8>| {
        out.extend([20, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        out.extend(crc.sum().to_le_bytes());
        out.extend((body.len() as u32).to_le_bytes());
        out.extend((body.len() as u32).to_le_bytes());
        out.extend((name.len() as u16).to_le_bytes());
        out.extend([0, 0]);
    };
    let mut out = b"PK\x03\x04".to_vec();
    common(&mut out);
    out.write_all(name.as_bytes()).unwrap();
    out.write_all(body).unwrap();
    let start = out.len() as u32;
    out.extend(b"PK\x01\x02\x14\x00");
    common(&mut out);
    out.extend([0; 14]);
    out.write_all(name.as_bytes()).unwrap();
    let size = out.len() as u32 - start;
    out.extend(b"PK\x05\x06\x00\x00\x00\x00\x01\x00\x01\x00");
    out.extend(size.to_le_bytes());
    out.extend(start.to_le_bytes());
    out.extend([0, 0]);
    out
}

fn history() -> Vec<u8> {
    let ago = |days: i64| (chrono::Utc::now() - chrono::Duration::days(days)).to_rfc3339();
    let mut all: Vec<Value> = [2, 5, 9, 14]
        .iter()
        .map(|d| json!({ "title": format!("Watched Bending wood {d}"), "subtitles": [{ "name": "The Workshop" }], "time": ago(*d), "products": ["YouTube"] }))
        .collect();
    all.push(json!({ "title": "Watched Once", "subtitles": [{ "name": "Somebody" }], "time": ago(3), "products": ["YouTube"] }));
    zip("Portability/My Activity/YouTube/MyActivity.json", json!(all).to_string().as_bytes())
}

/// Google: one sign-in, and an export that is ready the second time.
async fn google(asked: Arc<AtomicU32>) -> std::net::SocketAddr {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    fn known(headers: &HeaderMap) -> Result<(), StatusCode> {
        let good = headers.get("authorization").is_some_and(|v| v == "Bearer a-key");
        if good { Ok(()) } else { Err(StatusCode::UNAUTHORIZED) }
    }
    let looks = Arc::new(AtomicU32::new(0));
    let app = Router::new()
        .route(
            "/token",
            post(|body: String| async move {
                if body.contains("refresh_token=good") {
                    (StatusCode::OK, Json(json!({ "access_token": "a-key", "expires_in": 3600 })))
                } else {
                    (StatusCode::BAD_REQUEST, Json(json!({ "error": "invalid_grant" })))
                }
            }),
        )
        .route(
            "/v1/accessType:check",
            post(|headers: HeaderMap| async move { known(&headers).map(|_| Json(json!({ "timeBasedResources": ["myactivity.youtube"] }))) }),
        )
        .route(
            "/v1/portabilityArchive:initiate",
            post(move |headers: HeaderMap, Json(body): Json<Value>| async move {
                known(&headers)?;
                assert_eq!(body["resources"], json!(["myactivity.youtube"]));
                asked.fetch_add(1, Ordering::SeqCst);
                Ok::<_, StatusCode>(Json(json!({ "archiveJobId": "job-1" })))
            }),
        )
        .route(
            "/v1/archiveJobs/{job}/portabilityArchiveState",
            get(move |Path(job): Path<String>, headers: HeaderMap| async move {
                known(&headers)?;
                assert_eq!(job, "job-1");
                Ok::<_, StatusCode>(Json(if looks.fetch_add(1, Ordering::SeqCst) == 0 {
                    json!({ "state": "IN_PROGRESS" })
                } else {
                    json!({ "state": "COMPLETE", "exportTime": chrono::Utc::now().to_rfc3339(), "urls": [format!("{LOCAL}:{}/file.zip", addr.port())] })
                }))
            }),
        )
        // The address is enough: a key sent along would be given away.
        .route(
            "/file.zip",
            get(|headers: HeaderMap| async move {
                if headers.contains_key("authorization") {
                    Err(StatusCode::BAD_REQUEST)
                } else {
                    Ok(history())
                }
            }),
        );
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    addr
}

#[tokio::test(flavor = "multi_thread")]
async fn what_was_watched_comes_in_with_what_is_come_back_to() {
    let from = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/connectors");
    let Ok(manifest) = std::fs::read_to_string(from.join("youtube.json")) else {
        eprintln!("SKIPPED: the youtube plugin is not among the fetched plugins yet");
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let asked = Arc::new(AtomicU32::new(0));
    let addr = google(asked.clone()).await;
    let plugins = dir.path().join("connectors");
    std::fs::create_dir_all(&plugins).unwrap();
    std::fs::copy(from.join("youtube.wasm"), plugins.join("youtube.wasm")).unwrap();
    let mut manifest: Value = serde_json::from_str(&manifest).unwrap();
    manifest["hosts"] = json!([addr.to_string()]);
    for (name, value) in [
        ("token_url", format!("http://{addr}/token")),
        ("api_url", format!("http://{addr}/v1")),
        ("look_ms", "200".into()),
    ] {
        let setting = json!({ "name": name, "label": name, "default": value });
        manifest["settings"].as_array_mut().unwrap().push(setting);
    }
    std::fs::write(plugins.join("youtube.json"), manifest.to_string()).unwrap();
    let env = [
        ("SPRITE_CONNECTORS", plugins.to_str().unwrap().to_string()),
        ("SPRITE_TEST_PLAIN_CONNECTIONS", "1".to_string()),
    ];
    let sprite = BoxProc::start_with(SPRITED, &dir.path().join("data"), &env).await;
    let phone = Phone::claim(sprite.addr, &sprite.claim_link(), "Noor").await;
    let with = |token: &str| {
        json!({ "connector": "youtube", "settings": { "client_id": "id", "client_secret": "secret", "refresh_token": token },
            "room": manifest["room"].clone() })
    };
    let (status, said) = phone.send("POST", "/v1/sources", Some(with("old"))).await;
    assert_eq!(status, 400, "{said}");
    assert!(said.to_string().contains("sign in again"), "{said}");
    let source: SourceInfo = phone.post("/v1/sources", with("good")).await;

    let mut items = 0;
    for _ in 0..200 {
        items = phone.get::<SourceInfo>(&format!("/v1/sources/{}", source.id)).await.items;
        if items >= 6 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(items, 6, "five videos and one interest");
    let info: Info = phone.http.get(format!("{}/v1/info", phone.base)).send().await.unwrap().json().await.unwrap();
    let created: AgentCreated = phone
        .post(
            "/v1/agents",
            NewAgent {
                name: "claude".into(),
                grants: vec![Grant {
                    kind: "interest".into(),
                    access: "read".into(),
                }],
            },
        )
        .await;
    let agent = Agent::connect(sprite.addr, &info.cert_pem, &created.token).await;
    let found = agent.call("search", json!({ "types": ["interest"] })).await;
    assert!(found.to_string().contains("The Workshop") && !found.to_string().contains("Somebody"), "{found}");
    // It has what there is: another export is for tomorrow.
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert_eq!(asked.load(Ordering::SeqCst), 1);
}
