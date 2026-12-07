//! A workflow from end to end: arriving somewhere starts a run, the box
//! tells the phone through a push that carries no words, the run waits and
//! then writes a note; a run that waits for a second item takes it or gives
//! up in time; what is old, or does not pass the checks, starts nothing; a
//! workflow that is switched off stops.
//!
//! Fetch the plugins first: scripts/fetch-plugins.sh

use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::State;
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{Value, json};
use sprite_proto::*;
use sprite_testkit::*;

const SPRITED: &str = env!("CARGO_BIN_EXE_sprited");

fn connectors(dir: &std::path::Path) -> String {
    let from = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/connectors");
    std::fs::create_dir_all(dir).unwrap();
    for file in ["location.wasm", "location.json"] {
        std::fs::copy(from.join(file), dir.join(file)).expect("fetch the plugins first: scripts/fetch-plugins.sh");
    }
    dir.to_str().unwrap().to_string()
}

async fn push_relay() -> (String, Arc<Mutex<Vec<PushRequest>>>) {
    let seen: Arc<Mutex<Vec<PushRequest>>> = Arc::default();
    let app = Router::new()
        .route("/v1/net", get(|| async { Json(PushSent { net: "net-home".into() }) }))
        .route(
            "/v1/push",
            post(|State(seen): State<Arc<Mutex<Vec<PushRequest>>>>, Json(req): Json<PushRequest>| async move {
                seen.lock().unwrap().push(req);
                Json(PushSent { net: "net-home".into() })
            }),
        )
        .with_state(seen.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (url, seen)
}

async fn until<T, F: AsyncFnMut() -> T>(what: &str, mut ask: F, done: impl Fn(&T) -> bool) -> T {
    for _ in 0..150 {
        let answer = ask().await;
        if done(&answer) {
            return answer;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("waited 15 seconds for {what}");
}

fn now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs()
}

fn fix(id: &str, at: u64, title: &str, fields: Value) -> Value {
    json!({ "kind": "location", "items": [{ "id": id, "at": at, "title": title, "fields": fields }] })
}

#[tokio::test(flavor = "multi_thread")]
async fn arriving_somewhere_runs_a_workflow() {
    let dir = tempfile::tempdir().unwrap();
    let (relay, pushes) = push_relay().await;
    let env = [("SPRITE_CONNECTORS", connectors(&dir.path().join("connectors"))), ("SPRITE_PUSH_URL", relay)];
    let sprite = BoxProc::start_with(SPRITED, &dir.path().join("data"), &env).await;
    let phone = Phone::claim(sprite.addr, &sprite.claim_link(), "Noor").await;
    let (status, _) = phone
        .send(
            "PUT",
            "/v1/push",
            Some(json!({ "platform": "apns", "token": "token-1", "environment": "sandbox" })),
        )
        .await;
    assert_eq!(status, 200);
    let source: SourceInfo = phone.post("/v1/sources", json!({ "connector": "location", "name": "", "settings": {} })).await;
    let items = format!("/v1/sources/{}/items", source.id);

    // A fix from before there was any workflow: it must never start one.
    assert_eq!(
        phone
            .send("POST", &items, Some(fix("fix-0", now(), "Arrived at Gym", json!({ "arrived": "Gym" }))))
            .await
            .0,
        200
    );

    // ---- what the box refuses ----
    let no_trigger = json!({ "name": "Wrong", "start": "a", "states": [{ "id": "a", "waits": { "on": "time", "after_secs": 5 } }] });
    let (status, said) = phone.send("POST", "/v1/workflows", Some(no_trigger)).await;
    assert_eq!(status, 400);
    assert!(said["error"].as_str().unwrap().contains("first state waits for an item"), "{said}");
    let nowhere = json!({ "name": "Wrong", "start": "a", "states": [{ "id": "a", "waits": { "on": "item", "kind": "location" }, "then": "b" }] });
    assert_eq!(phone.send("POST", "/v1/workflows", Some(nowhere)).await.0, 400);

    // ---- arrive, be told, wait, write a note ----
    let gym = json!({ "name": "At the gym", "start": "arrive", "states": [
        { "id": "arrive", "waits": { "on": "item", "kind": "location", "checks": [{ "field": "arrived", "op": "is", "value": "Gym" }] }, "then": "tell" },
        { "id": "tell", "does": { "act": "notify", "title": "You're at {arrived}", "text": "{title}" }, "waits": { "on": "time", "after_secs": 2 }, "then": "log" },
        { "id": "log", "does": { "act": "note", "title": "Gym visit", "text": "Started by {title}." } },
    ] });
    let made: WorkflowInfo = phone.post("/v1/workflows", gym).await;
    assert!(made.enabled && made.def.states.len() == 3 && made.runs == 0);
    let one = format!("/v1/workflows/{}", made.id);

    // Neither somewhere else, nor a fix the phone held back for hours, starts it.
    phone
        .send("POST", &items, Some(fix("fix-1", now(), "Arrived at Office", json!({ "arrived": "Office" }))))
        .await;
    phone
        .send("POST", &items, Some(fix("fix-2", now() - 7200, "Arrived at Gym", json!({ "arrived": "Gym" }))))
        .await;
    phone
        .send(
            "POST",
            &items,
            Some(fix("fix-3", now(), "Arrived at Gym", json!({ "arrived": "Gym", "lat": 52.01 }))),
        )
        .await;

    let seen: WorkflowInfo = until("the run to start", async || phone.get::<WorkflowInfo>(&one).await, |w| w.runs > 0).await;
    assert_eq!((seen.runs, seen.active), (1, 1));
    assert_eq!((seen.recent[0].state.as_str(), seen.recent[0].started_by.as_str()), ("tell", "Arrived at Gym"));
    assert!(seen.recent[0].wake_at > 0);
    let notices: Vec<Notice> = phone.get("/v1/notices").await;
    assert_eq!(notices.len(), 1);
    assert_eq!((notices[0].title.as_str(), notices[0].text.as_str()), ("You're at Gym", "Arrived at Gym"));

    // The push names the notice by number and carries none of its words.
    until("the push", async || pushes.lock().unwrap().len(), |n| *n > 0).await;
    let push = pushes.lock().unwrap()[0].clone();
    assert_eq!((push.kind.as_str(), push.token.as_str(), push.r#ref), ("news", "token-1", Some(notices[0].seq)));
    assert!(!serde_json::to_string(&push).unwrap().contains("Gym"));
    let fetched: Notice = phone.get(&format!("/v1/notices/{}", notices[0].seq)).await;
    assert_eq!(fetched, notices[0]);

    // Two seconds on, the run writes its note and is done.
    let done: WorkflowInfo = until("the run to end", async || phone.get::<WorkflowInfo>(&one).await, |w| w.active == 0).await;
    let run = &done.recent[0];
    assert_eq!((run.outcome.as_str(), run.state.as_str()), ("done", ""));
    assert!(run.ended_at >= run.started_at + 2, "the run waited");
    assert!(run.steps.iter().any(|s| s.text == "Wrote the note \"Gym visit\"."), "{:?}", run.steps);
    let notes: NoteList = phone.get("/v1/notes").await;
    assert_eq!(notes.notes.iter().filter(|n| n.title == "Gym visit").count(), 1);

    // ---- a run that waits for a second item, with a time limit ----
    let office = json!({ "name": "Office", "start": "in", "states": [
        { "id": "in", "waits": { "on": "item", "kind": "location", "checks": [{ "field": "arrived", "op": "is", "value": "Office" }] }, "then": "out" },
        { "id": "out", "waits": { "on": "item", "kind": "location", "checks": [{ "field": "left", "op": "is", "value": "Office" }], "within_secs": 2 }, "then": "left", "otherwise": "still" },
        { "id": "left", "does": { "act": "notify", "title": "You left the office" } },
        { "id": "still", "does": { "act": "notify", "title": "Still at the office" } },
    ] });
    let office: WorkflowInfo = phone.post("/v1/workflows", office).await;
    let two = format!("/v1/workflows/{}", office.id);
    phone
        .send("POST", &items, Some(fix("fix-4", now(), "Arrived at Office", json!({ "arrived": "Office" }))))
        .await;
    until("the office run", async || phone.get::<WorkflowInfo>(&two).await, |w| w.active == 1).await;
    phone
        .send("POST", &items, Some(fix("fix-5", now(), "Left Office", json!({ "left": "Office" }))))
        .await;
    until(
        "the office run to end",
        async || phone.get::<WorkflowInfo>(&two).await,
        |w| w.runs == 1 && w.active == 0,
    )
    .await;
    // And once more, with nothing coming in time.
    phone
        .send("POST", &items, Some(fix("fix-6", now(), "Arrived at Office", json!({ "arrived": "Office" }))))
        .await;
    until(
        "the second office run to end",
        async || phone.get::<WorkflowInfo>(&two).await,
        |w| w.runs == 2 && w.active == 0,
    )
    .await;
    let titles: Vec<String> = phone.get::<Vec<Notice>>("/v1/notices").await.into_iter().map(|n| n.title).collect();
    assert_eq!(titles, ["Still at the office", "You left the office", "You're at Gym"]);

    // ---- switched off, a workflow starts nothing and its runs stop ----
    phone
        .send("POST", &items, Some(fix("fix-7", now(), "Arrived at Gym", json!({ "arrived": "Gym" }))))
        .await;
    until("the second gym run", async || phone.get::<WorkflowInfo>(&one).await, |w| w.active == 1).await;
    let off: WorkflowInfo = phone.post(&one, json!({ "enabled": false })).await;
    assert_eq!((off.enabled, off.active, off.recent[0].outcome.as_str()), (false, 0, "stopped"));
    phone
        .send("POST", &items, Some(fix("fix-8", now(), "Arrived at Gym", json!({ "arrived": "Gym" }))))
        .await;
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let still: WorkflowInfo = phone.get(&one).await;
    assert_eq!(still.runs, 2);
    assert_eq!(phone.get::<Vec<WorkflowInfo>>("/v1/workflows").await.len(), 2);

    // ---- removed ----
    assert_eq!(phone.send("DELETE", &one, None).await.0, 200);
    assert_eq!(phone.send("GET", &one, None).await.0, 404);
    assert_eq!(phone.get::<Vec<WorkflowInfo>>("/v1/workflows").await.len(), 1);
}

/// An assistant writes the workflow; the person reads it and switches it on.
#[tokio::test(flavor = "multi_thread")]
async fn an_assistant_writes_a_workflow_and_the_person_says_yes() {
    let dir = tempfile::tempdir().unwrap();
    let (relay, pushes) = push_relay().await;
    let env = [("SPRITE_CONNECTORS", connectors(&dir.path().join("connectors"))), ("SPRITE_PUSH_URL", relay)];
    let sprite = BoxProc::start_with(SPRITED, &dir.path().join("data"), &env).await;
    let phone = Phone::claim(sprite.addr, &sprite.claim_link(), "Noor").await;
    phone
        .send(
            "PUT",
            "/v1/push",
            Some(json!({ "platform": "apns", "token": "token-1", "environment": "sandbox" })),
        )
        .await;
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
    let source: SourceInfo = phone.post("/v1/sources", json!({ "connector": "location", "name": "", "settings": {} })).await;
    let items = format!("/v1/sources/{}/items", source.id);
    phone
        .send(
            "POST",
            &items,
            Some(fix("fix-1", now() - 90_000, "Arrived at Gym", json!({ "arrived": "Gym" }))),
        )
        .await;
    phone
        .send("POST", &items, Some(fix("fix-2", now() - 80_000, "Left Gym", json!({ "left": "Gym" }))))
        .await;

    let gym = |title: &str| {
        json!({ "name": "At the gym", "start": "arrive", "states": [
            { "id": "arrive", "waits": { "on": "item", "kind": "location", "checks": [{ "field": "arrived", "op": "is", "value": "gym" }] }, "then": "tell" },
            { "id": "tell", "does": { "act": "notify", "title": title } },
        ] })
    };

    // Positions are not shared with the assistant yet: it can build nothing on them.
    let said = agent.refused("workflow_propose", json!({ "workflow": gym("At {arrived}") })).await;
    assert!(said.contains("no `location`"), "{said}");
    let grants = json!({ "grants": [{ "type": "plugin:location", "access": "read" }, { "type": "note", "access": "read" }] });
    assert_eq!(phone.send("PUT", &format!("/v1/agents/{}", created.agent_id), Some(grants)).await.0, 200);

    // What the box cannot run, and what would copy positions into notes, is refused.
    let said = agent
        .refused("workflow_propose", json!({ "workflow": { "name": "x", "start": "a", "states": [] } }))
        .await;
    assert!(said.contains("1 to 30 states"), "{said}");
    let copies = json!({ "name": "Log", "start": "a", "states": [
        { "id": "a", "waits": { "on": "item", "kind": "location" }, "then": "b" },
        { "id": "b", "does": { "act": "note", "title": "{title}" } },
    ] });
    let said = agent.refused("workflow_propose", json!({ "workflow": copies })).await;
    assert!(said.contains("may not write notes"), "{said}");

    // The assistant proposes; it is told what the checks would have caught.
    let proposed = agent.call("workflow_propose", json!({ "workflow": gym("At {arrived}") })).await;
    assert!(proposed["state"].as_str().unwrap().starts_with("waiting"), "{proposed}");
    assert_eq!(
        proposed["would_have_started"],
        json!({ "of_the_latest": 2, "items": 1, "such_as": ["Arrived at Gym"], "note": proposed["would_have_started"]["note"] })
    );
    let id = proposed["id"].as_str().unwrap().to_string();
    let one = format!("/v1/workflows/{id}");

    // The person hears of it, and sees it waiting, off, with the same preview.
    until("the push", async || pushes.lock().unwrap().len(), |n| *n == 1).await;
    let notices: Vec<Notice> = phone.get("/v1/notices").await;
    assert_eq!(notices[0].title, "claude wrote a workflow for you");
    let waiting: WorkflowInfo = phone.get(&one).await;
    assert!(waiting.waiting && !waiting.enabled);
    assert_eq!((waiting.written_by.as_str(), waiting.would_start_count, waiting.looked_at), ("claude", 1, 2));

    // Until they say yes, nothing starts it.
    phone
        .send("POST", &items, Some(fix("fix-3", now(), "Arrived at Gym", json!({ "arrived": "Gym" }))))
        .await;
    tokio::time::sleep(Duration::from_millis(1200)).await;
    assert_eq!(phone.get::<WorkflowInfo>(&one).await.runs, 0);
    let on: WorkflowInfo = phone.post(&one, json!({ "enabled": true })).await;
    assert!(on.enabled && !on.waiting);
    phone
        .send("POST", &items, Some(fix("fix-4", now(), "Arrived at Gym", json!({ "arrived": "Gym" }))))
        .await;
    until("the run", async || phone.get::<WorkflowInfo>(&one).await, |w| w.runs == 1 && w.active == 0).await;
    assert_eq!(phone.get::<Vec<Notice>>("/v1/notices").await[0].title, "At Gym");

    // The assistant sees it running, and changes it: the new one waits, the old one runs on.
    let listed = agent.call("workflows", json!({})).await;
    assert_eq!(
        (listed["workflows"][0]["state"].as_str(), listed["workflows"][0]["runs"].as_u64()),
        (Some("on"), Some(1))
    );
    let said = agent
        .refused("workflow_propose", json!({ "workflow": gym("x"), "replaces": "wf_nothing" }))
        .await;
    assert!(said.contains("no workflow with id"), "{said}");
    let changed = agent.call("workflow_propose", json!({ "workflow": gym("Gym time"), "replaces": id })).await;
    let next = format!("/v1/workflows/{}", changed["id"].as_str().unwrap());
    let all: Vec<WorkflowInfo> = phone.get("/v1/workflows").await;
    assert_eq!(
        all.iter().map(|w| (w.enabled, w.waiting, w.replaces.as_str())).collect::<Vec<_>>(),
        [(true, false, ""), (false, true, id.as_str())]
    );

    // Yes to the change: it takes the old one's place.
    let on: WorkflowInfo = phone.post(&next, json!({ "enabled": true })).await;
    assert!(on.enabled && on.replaces.is_empty());
    assert_eq!(phone.send("GET", &one, None).await.0, 404);
    phone
        .send("POST", &items, Some(fix("fix-5", now(), "Arrived at Gym", json!({ "arrived": "Gym" }))))
        .await;
    until("the changed run", async || phone.get::<WorkflowInfo>(&next).await, |w| w.runs == 1).await;
    assert_eq!(phone.get::<Vec<Notice>>("/v1/notices").await[0].title, "Gym time");

    // Declining is removing: a proposal the person removes is gone for the assistant too.
    let third = agent.call("workflow_propose", json!({ "workflow": gym("Third") })).await;
    assert_eq!(
        phone.send("DELETE", &format!("/v1/workflows/{}", third["id"].as_str().unwrap()), None).await.0,
        200
    );
    assert_eq!(agent.call("workflows", json!({})).await["workflows"].as_array().unwrap().len(), 1);
}
