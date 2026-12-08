//! Home Assistant: the person's own, on their network. A wrong token is
//! refused when connecting; an assistant reads what the home is doing; a
//! workflow switches a light with the person's yes. Without the test
//! setting, a plugin's thing at home must be on a home network: not this
//! machine, and not out on the internet. Home Assistant is a stand-in.
//!
//! Fetch the plugins first: scripts/fetch-plugins.sh

use std::sync::{Arc, Mutex};

use axum::{Json, Router, extract::Path, extract::State, http::HeaderMap, http::StatusCode, routing::get, routing::post};
use serde_json::{Value, json};
use sprite_proto::*;
use sprite_testkit::*;

const SPRITED: &str = env!("CARGO_BIN_EXE_sprited");
const TOKEN: &str = "a-long-lived-token";

fn connectors(dir: &std::path::Path) -> String {
    let from = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/connectors");
    std::fs::create_dir_all(dir).unwrap();
    for file in ["home-assistant.wasm", "home-assistant.json"] {
        std::fs::copy(from.join(file), dir.join(file)).expect("fetch the plugins first: scripts/fetch-plugins.sh");
    }
    dir.to_str().unwrap().to_string()
}

type Called = Arc<Mutex<Vec<String>>>;

/// A home with a kitchen light and a thermostat, which knows one token.
async fn home(called: Called) -> std::net::SocketAddr {
    fn known(headers: &HeaderMap) -> Result<(), StatusCode> {
        let good = headers.get("authorization").is_some_and(|v| v == format!("Bearer {TOKEN}").as_str());
        if good { Ok(()) } else { Err(StatusCode::UNAUTHORIZED) }
    }
    let app = Router::new()
        .route(
            "/api/",
            get(|headers: HeaderMap| async move { known(&headers).map(|_| Json(json!({ "message": "API running." }))) }),
        )
        .route(
            "/api/states",
            get(|headers: HeaderMap| async move {
                known(&headers).map(|_| {
                    Json(json!([
                        { "entity_id": "light.kitchen", "state": "off", "attributes": { "friendly_name": "Kitchen light" } },
                        { "entity_id": "climate.living_room", "state": "heat", "attributes": { "friendly_name": "Thermostat", "current_temperature": 19.5 } },
                        { "entity_id": "device_tracker.phone", "state": "home", "attributes": { "latitude": 52.0, "longitude": 5.0 } }
                    ]))
                })
            }),
        )
        .route(
            "/api/template",
            post(|headers: HeaderMap| async move { known(&headers).map(|_| "light.kitchen\tKitchen\nclimate.living_room\tLiving room\n") }),
        )
        .route(
            "/api/services/{domain}/{service}",
            post(
                |State(called): State<Called>, Path((domain, service)): Path<(String, String)>, headers: HeaderMap, Json(body): Json<Value>| async move {
                    known(&headers)?;
                    called.lock().unwrap().push(format!("{domain}.{service} {body}"));
                    Ok::<_, StatusCode>(Json(json!([{ "entity_id": body["entity_id"], "state": "on" }])))
                },
            ),
        )
        .with_state(called);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    addr
}

async fn until<T, F: AsyncFnMut() -> T>(what: &str, mut ask: F, done: impl Fn(&T) -> bool) -> T {
    for _ in 0..200 {
        let answer = ask().await;
        if done(&answer) {
            return answer;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    panic!("waited 20 seconds for {what}");
}

#[tokio::test(flavor = "multi_thread")]
async fn the_home_is_read_and_a_light_goes_on_with_a_yes() {
    let dir = tempfile::tempdir().unwrap();
    let called: Called = Default::default();
    let addr = home(called.clone()).await;
    let env = [
        ("SPRITE_CONNECTORS", connectors(&dir.path().join("connectors"))),
        ("SPRITE_TEST_PLAIN_CONNECTIONS", "1".to_string()),
    ];
    let sprite = BoxProc::start_with(SPRITED, &dir.path().join("data"), &env).await;
    let phone = Phone::claim(sprite.addr, &sprite.claim_link(), "Noor").await;
    let with = |token: &str| json!({ "connector": "home-assistant", "settings": { "address": format!("http://{addr}"), "token": token } });

    // A wrong token: said so, and nothing stays connected.
    let (status, said) = phone.send("POST", "/v1/sources", Some(with("wrong"))).await;
    assert_eq!(status, 400, "{said}");
    assert!(said.to_string().contains("did not accept the access token"), "{said}");
    assert!(phone.get::<Vec<SourceInfo>>("/v1/sources").await.is_empty());
    let _: SourceInfo = phone.post("/v1/sources", with(TOKEN)).await;

    // An assistant it is shared with reads the home: rooms, no positions.
    let info: Info = phone.http.get(format!("{}/v1/info", phone.base)).send().await.unwrap().json().await.unwrap();
    let grants = vec![Grant {
        kind: "plugin:home-assistant".into(),
        access: "read".into(),
    }];
    let created: AgentCreated = phone.post("/v1/agents", NewAgent { name: "claude".into(), grants }).await;
    let agent = Agent::connect(sprite.addr, &info.cert_pem, &created.token).await;
    let all = agent.call("home-assistant_status", json!({})).await;
    let things = all["things"].as_array().unwrap();
    assert_eq!(things.len(), 2, "{all}");
    assert_eq!((things[0]["id"].as_str(), things[0]["area"].as_str()), (Some("light.kitchen"), Some("Kitchen")));
    assert!(!all.to_string().contains("latitude") && !all.to_string().contains("tracker"), "{all}");
    let warm = agent.call("home-assistant_status", json!({ "kind": "climate" })).await;
    assert_eq!(warm["things"][0]["current_temperature"], 19.5);

    // A workflow switches the light: the box asks first, and does it on a yes.
    let evening = json!({
        "name": "Kitchen light",
        "start": { "now": true },
        "initial": "ON",
        "states": {
            "ON": { "entry": [{ "call": "home-assistant.control", "args": { "entity": "light.kitchen", "action": "on" }, "save": "did" }], "always": [{ "target": "END" }] },
            "END": { "entry": [{ "tell": "Kitchen light is {did.state}" }], "final": true },
        },
    });
    let made: WorkflowInfo = phone.post("/v1/workflows", evening).await;
    let one = format!("/v1/workflows/{}", made.id);
    let asking: WorkflowInfo = until(
        "the question",
        async || phone.get::<WorkflowInfo>(&one).await,
        |w| w.recent.first().is_some_and(|r| !r.question.is_empty()),
    )
    .await;
    assert!(called.lock().unwrap().is_empty(), "nothing is done before the yes");
    let _: WfRun = phone.post(&format!("/v1/runs/{}/reply", asking.recent[0].id), json!({ "word": "yes" })).await;
    let notices = until(
        "the light",
        async || phone.get::<Vec<Notice>>("/v1/notices").await,
        |n| n.iter().any(|n| n.title.starts_with("Kitchen light is")),
    )
    .await;
    assert!(notices.iter().any(|n| n.title == "Kitchen light is on"), "{notices:?}");
    assert_eq!(*called.lock().unwrap(), [r#"light.turn_on {"entity_id":"light.kitchen"}"#]);
}

/// As a box really runs: a thing at home is reached only on a home
/// network. This machine itself is not one.
#[tokio::test(flavor = "multi_thread")]
async fn a_thing_at_home_must_be_on_a_home_network() {
    let dir = tempfile::tempdir().unwrap();
    let addr = home(Default::default()).await;
    let env = [("SPRITE_CONNECTORS", connectors(&dir.path().join("connectors")))];
    let sprite = BoxProc::start_with(SPRITED, &dir.path().join("data"), &env).await;
    let phone = Phone::claim(sprite.addr, &sprite.claim_link(), "Noor").await;
    for address in [format!("http://{addr}"), "http://example.org:8123".to_string()] {
        let (status, said) = phone
            .send(
                "POST",
                "/v1/sources",
                Some(json!({ "connector": "home-assistant", "settings": { "address": address, "token": TOKEN } })),
            )
            .await;
        assert_eq!(status, 400, "{said}");
        assert!(said.to_string().contains("not on your home network"), "{said}");
    }
    assert!(phone.get::<Vec<SourceInfo>>("/v1/sources").await.is_empty());
}
