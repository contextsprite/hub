//! Home Assistant: the person's own, on their network. A wrong token is
//! refused when connecting; an assistant reads what the home is doing,
//! and one that may also do things switches a light at once, while
//! unlocking the door waits for the person's yes. Without the test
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
                        { "entity_id": "lock.front_door", "state": "locked", "attributes": { "friendly_name": "Front door" } },
                        { "entity_id": "climate.living_room", "state": "heat", "attributes": { "friendly_name": "Thermostat", "current_temperature": 19.5 } },
                        { "entity_id": "device_tracker.phone", "state": "home", "attributes": { "latitude": 52.0, "longitude": 5.0 } }
                    ]))
                })
            }),
        )
        .route(
            "/api/states/{id}",
            get(|Path(id): Path<String>, headers: HeaderMap| async move {
                known(&headers).map(|_| Json(json!({ "entity_id": id, "state": "x", "attributes": { "friendly_name": if id.starts_with("lock") { "Front door" } else { "Kitchen light" } } })))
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
async fn the_home_is_read_a_light_goes_on_and_the_door_waits_for_a_yes() {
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
    // It is listed as a source though it brings nothing in, with its tool.
    let listed = agent.call("sources", json!({})).await;
    assert_eq!(listed["sources"][0]["kind"], "Home Assistant", "{listed}");
    let tools = listed["sources"][0]["tools"].as_array().unwrap();
    assert!(tools.contains(&json!("home-assistant_status")), "{listed}");
    // What does things is not shared with one that may only read.
    assert!(!tools.contains(&json!("home-assistant_control")), "{listed}");
    let all = agent.call("home-assistant_status", json!({})).await;
    let things = all["things"].as_array().unwrap();
    assert_eq!(things.len(), 3, "{all}");
    assert_eq!((things[0]["id"].as_str(), things[0]["area"].as_str()), (Some("light.kitchen"), Some("Kitchen")));
    assert!(!all.to_string().contains("latitude") && !all.to_string().contains("tracker"), "{all}");
    let warm = agent.call("home-assistant_status", json!({ "kind": "climate" })).await;
    assert_eq!(warm["things"][0]["current_temperature"], 19.5);

    // An assistant whose list of tools is older than this source still
    // reaches it: by name, with the same answer and the same limits.
    let about = agent.call("schema", json!({})).await;
    let mut tools = about["tools_from_sources"].as_array().unwrap().iter();
    let status = tools.find(|t| t["tool"] == "home-assistant_status").expect("the status tool");
    assert!(status["takes"]["properties"]["area"].is_object(), "{about}");
    assert!(about["tools_note"].as_str().unwrap().contains("use_tool"), "{about}");
    let by_name = agent
        .call("use_tool", json!({ "tool": "home-assistant_status", "args": { "kind": "climate" } }))
        .await;
    assert_eq!(by_name, warm);
    // Not what it may not use, and not the box's own tools.
    let no = agent
        .refused(
            "use_tool",
            json!({ "tool": "home-assistant_control", "args": { "entity": "light.kitchen", "action": "on" } }),
        )
        .await;
    assert!(no.contains("no tool called") && no.contains("home-assistant_status"), "{no}");
    assert!(agent.refused("use_tool", json!({ "tool": "search" })).await.contains("directly"));
    assert!(called.lock().unwrap().is_empty());

    // Sharing it to read is not letting it do things: so far the tool
    // does not exist for this assistant. Now it may.
    let may_act = json!({ "grants": [{ "type": "plugin:home-assistant", "access": "write" }] });
    assert_eq!(phone.send("PUT", &format!("/v1/agents/{}", created.agent_id), Some(may_act)).await.0, 200);

    // An everyday thing happens at once.
    let lit = agent.call("home-assistant_control", json!({ "entity": "light.kitchen", "action": "on" })).await;
    assert_eq!((lit["done"].as_bool(), lit["state"].as_str()), (Some(true), Some("on")), "{lit}");
    assert_eq!(*called.lock().unwrap(), [r#"light.turn_on {"entity_id":"light.kitchen"}"#]);
    // By name too, once it may.
    let lit = agent
        .call(
            "use_tool",
            json!({ "tool": "home-assistant_control", "args": { "entity": "light.kitchen", "action": "off" } }),
        )
        .await;
    assert_eq!(lit["done"], true, "{lit}");
    assert_eq!(called.lock().unwrap().len(), 2);
    called.lock().unwrap().pop();
    // What makes no sense is refused, and nobody is asked.
    assert!(
        agent
            .refused(
                "home-assistant_control",
                json!({ "entity": "lock.front_door", "action": "brightness", "value": 5 })
            )
            .await
            .contains("cannot")
    );

    // Unlocking waits for the person; locking does not.
    let asked = agent
        .call("home-assistant_control", json!({ "entity": "lock.front_door", "action": "unlock" }))
        .await;
    assert_eq!(
        (asked["state"].as_str(), asked["why"].as_str()),
        (Some("waiting"), Some("unlock: Front door")),
        "{asked}"
    );
    assert_eq!(called.lock().unwrap().len(), 1, "nothing is done before the yes");
    let waiting: Vec<ApprovalInfo> = phone.get("/v1/approvals").await;
    assert_eq!(waiting.iter().filter(|a| a.state == "waiting").count(), 1);
    let request = asked["request_id"].as_str().unwrap().to_string();
    let _: ApprovalInfo = phone.post(&format!("/v1/approvals/{request}"), json!({ "approve": true })).await;
    until("the door", async || called.lock().unwrap().len(), |n| *n == 2).await;
    assert_eq!(called.lock().unwrap()[1], r#"lock.unlock {"entity_id":"lock.front_door"}"#);
    let then = until(
        "the request to be done",
        async || agent.call("request_status", json!({ "id": request })).await,
        |r| r["state"] == "done",
    )
    .await;
    assert_eq!(then["state"], "done");
    let locked = agent
        .call("home-assistant_control", json!({ "entity": "lock.front_door", "action": "lock" }))
        .await;
    assert_eq!(locked["done"], true, "{locked}");

    // A workflow the person switched on does everyday things by itself too.
    let evening = json!({
        "name": "Kitchen light",
        "start": { "now": true },
        "initial": "ON",
        "states": {
            "ON": { "entry": [{ "call": "home-assistant.control", "args": { "entity": "light.kitchen", "action": "off" }, "save": "did" }], "always": [{ "target": "END" }] },
            "END": { "entry": [{ "tell": "Kitchen light: {did.done}" }], "final": true },
        },
    });
    let _: WorkflowInfo = phone.post("/v1/workflows", evening).await;
    let notices = until(
        "the light",
        async || phone.get::<Vec<Notice>>("/v1/notices").await,
        |n| n.iter().any(|n| n.title.starts_with("Kitchen light:")),
    )
    .await;
    assert!(notices.iter().any(|n| n.title == "Kitchen light: true"), "{notices:?}");
    assert_eq!(called.lock().unwrap().last().unwrap(), r#"light.turn_off {"entity_id":"light.kitchen"}"#);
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
        assert!(said.to_string().contains("not on your home network or your VPN"), "{said}");
    }
    assert!(phone.get::<Vec<SourceInfo>>("/v1/sources").await.is_empty());
}
