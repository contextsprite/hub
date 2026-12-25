//! Workflows from end to end: an item starts a run, the run remembers
//! things from it, tells the phone, fires a timer, takes the person's
//! answer, waits for their yes at a gate, and gives up in time; a set
//! moment starts one; a change makes a new version while runs under way
//! keep theirs; an assistant writes one and the person says yes.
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

fn gym(left: &str) -> Value {
    json!({
        "name": "At the gym",
        "events": {
            "ARRIVE": { "item": "location", "where": { "field": "arrived", "value": "gym" } },
            "LEFT": { "item": "location", "where": { "field": "left", "value": "{place}" } },
            "DONE": { "reply": "done" },
            "LATER": { "reply": "later" },
        },
        "start": { "on": ["ARRIVE"] },
        "capture": { "place": { "field": "arrived" }, "word": { "field": "title", "pattern": "at (\\w+)" }, "leave_by": { "from": "started", "add": "2h" } },
        "initial": "THERE",
        "states": {
            "THERE": {
                "entry": [{ "tell": "You're at {place}", "text": "{event}", "choices": ["done", "later"] }],
                "on": [
                    { "event": "LEFT", "target": "GONE" },
                    { "event": "DONE", "target": "LOG" },
                    { "event": "LATER", "do": [{ "snooze": "1h" }] },
                ],
                "after": [{ "delay": "2s", "do": [{ "tell": "Still at {place}" }] }],
                "stale": { "after": "1h", "target": "END" },
            },
            "GONE": { "entry": [{ "tell": left }], "always": [{ "target": "END" }] },
            "LOG": { "entry": [{ "note": "Gym visit", "text": "Started by {event} ({word})." }], "always": [{ "target": "END" }] },
            "END": { "final": true },
        },
    })
}

async fn titles(phone: &Phone) -> Vec<String> {
    phone.get::<Vec<Notice>>("/v1/notices").await.into_iter().map(|n| n.title).collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_run_remembers_waits_and_takes_answers() {
    let dir = tempfile::tempdir().unwrap();
    let (relay, pushes) = push_relay().await;
    let env = [("SPRITE_CONNECTORS", connectors(&dir.path().join("connectors"))), ("SPRITE_PUSH_URL", relay)];
    let sprite = BoxProc::start_with(SPRITED, &dir.path().join("data"), &env).await;
    let phone = Phone::claim(sprite.addr, &sprite.claim_link(), "Noor").await;
    let token = json!({ "platform": "apns", "token": "token-1", "environment": "sandbox" });
    assert_eq!(phone.send("PUT", "/v1/push", Some(token)).await.0, 200);
    let source: SourceInfo = phone.post("/v1/sources", json!({ "connector": "location", "name": "", "settings": {} })).await;
    let items = format!("/v1/sources/{}/items", source.id);
    let feed = async |id: &str, at: u64, title: &str, fields: Value| assert_eq!(phone.send("POST", &items, Some(fix(id, at, title, fields))).await.0, 200);

    // A fix from before there was any workflow: it must never start one.
    feed("fix-0", now(), "Arrived at Gym", json!({ "arrived": "Gym" })).await;

    // ---- what the box refuses, saying everything that is wrong at once ----
    let mut wrong = gym("x");
    wrong["states"]["THERE"]["on"][0]["target"] = json!("NOWHERE");
    wrong["events"]["ARRIVE"]["item"] = json!("fax");
    let (status, said) = phone.send("POST", "/v1/workflows", Some(wrong)).await;
    let said = said["error"].as_str().unwrap().to_string();
    assert_eq!(status, 400);
    assert!(
        said.contains("there is no state \"NOWHERE\"") && said.contains("no source on this box brings in \"fax\""),
        "{said}"
    );
    let mut polls = gym("x");
    polls["states"]["GONE"]["entry"] = json!([{ "call": "home.lights_off" }]);
    let (status, said) = phone.send("POST", "/v1/workflows", Some(polls)).await;
    assert!(
        status == 400 && said["error"].as_str().unwrap().contains("no plugin on this box has the tool"),
        "{said}"
    );
    let mut thinks = gym("x");
    thinks["events"]["ARRIVE"]["judge"] = json!("Is this really the gym?");
    let (status, said) = phone.send("POST", "/v1/workflows", Some(thinks)).await;
    assert!(
        status == 400 && said["error"].as_str().unwrap().contains("this box has no model key yet"),
        "{said}"
    );

    // ---- arrive, be told, be told again by a timer, answer, write a note ----
    let made: WorkflowInfo = phone.post("/v1/workflows", gym("You left {place}")).await;
    assert!(made.enabled && made.runs == 0);
    assert_eq!(
        (made.name.as_str(), made.version, made.graph["nodes"].as_array().unwrap().len()),
        ("At the gym", 1, 4)
    );
    assert!(made.lines.iter().any(|l| l.text == "When you answer “done”: → Log"), "{:?}", made.lines);
    let one = format!("/v1/workflows/{}", made.id);

    // Neither somewhere else, nor a fix the phone held back for hours, starts it.
    feed("fix-1", now(), "Arrived at Office", json!({ "arrived": "Office" })).await;
    feed("fix-2", now() - 7200, "Arrived at Gym", json!({ "arrived": "Gym" })).await;
    feed("fix-3", now(), "Arrived at Gym", json!({ "arrived": "Gym", "lat": 52.01 })).await;

    let seen: WorkflowInfo = until("the run to start", async || phone.get::<WorkflowInfo>(&one).await, |w| w.runs > 0).await;
    assert_eq!((seen.runs, seen.active), (1, 1));
    let run = seen.recent[0].clone();
    assert_eq!((run.state.as_str(), run.started_by.as_str(), run.version), ("THERE", "Arrived at Gym", 1));
    assert_eq!((run.vars["place"].as_str(), run.vars["word"].as_str()), (Some("Gym"), Some("Gym")));
    assert!(run.vars["leave_by"].as_str().unwrap() > run.vars["started"].as_str().unwrap());
    assert_eq!(run.choices, ["done", "later"]);
    assert!(run.wake_at > 0);
    assert_eq!(seen.graph["nodes"].as_array().unwrap().iter().find(|n| n["id"] == "THERE").unwrap()["live"], 1);
    let notices: Vec<Notice> = phone.get("/v1/notices").await;
    assert_eq!(notices.len(), 1);
    assert_eq!((notices[0].title.as_str(), notices[0].text.as_str()), ("You're at Gym", "Arrived at Gym"));
    assert_eq!(
        (notices[0].run.as_str(), notices[0].choices.clone()),
        (run.id.as_str(), vec!["done".to_string(), "later".to_string()])
    );

    // The push names the notice by number and carries none of its words.
    until("the push", async || pushes.lock().unwrap().len(), |n| *n > 0).await;
    let push = pushes.lock().unwrap()[0].clone();
    assert_eq!((push.kind.as_str(), push.token.as_str(), push.r#ref), ("news", "token-1", Some(notices[0].seq)));
    assert!(!serde_json::to_string(&push).unwrap().contains("Gym"));

    // Two seconds on the timer speaks, once; the run stays where it is.
    until("the timer", async || titles(&phone).await, |t| t[0] == "Still at Gym").await;
    let reply = format!("/v1/runs/{}/reply", run.id);
    let (status, said) = phone.send("POST", &reply, Some(json!({ "word": "maybe" }))).await;
    assert!(status == 400 && said["error"].as_str().unwrap().contains("not waiting for “maybe”"), "{said}");

    // The person answers done: the note is written and the run ends.
    let after: WfRun = phone.post(&reply, json!({ "word": "done" })).await;
    assert_eq!((after.outcome.as_str(), after.state.as_str()), ("done", ""));
    assert!(after.steps.iter().any(|s| s.text == "Wrote the note “Gym visit”."), "{:?}", after.steps);
    let notes: NoteList = phone.get("/v1/notes").await;
    assert_eq!(notes.notes.iter().filter(|n| n.title == "Gym visit").count(), 1);
    assert_eq!(phone.send("POST", &reply, Some(json!({ "word": "done" }))).await.0, 400);
    // What it asked can no longer be answered, so nothing offers the words.
    let notices: Vec<Notice> = phone.get("/v1/notices").await;
    assert!(notices.iter().all(|n| n.run != after.id || n.choices.is_empty()), "{notices:?}");

    // ---- "later" puts the timer off; a change makes version 2; the run under way keeps version 1 ----
    feed("fix-4", now(), "Arrived at Gym", json!({ "arrived": "Gym" })).await;
    let second: WorkflowInfo = until("the second run", async || phone.get::<WorkflowInfo>(&one).await, |w| w.active == 1).await;
    let reply = format!("/v1/runs/{}/reply", second.recent[0].id);
    let later: WfRun = phone.post(&reply, json!({ "word": "later" })).await;
    assert_eq!(later.state, "THERE");
    assert!(later.wake_at >= now() + 3500, "the timer was put off an hour");
    let changed: WorkflowInfo = phone.post(&one, json!({ "def": gym("Bye {place}") })).await;
    assert_eq!((changed.version, changed.active), (2, 1));
    tokio::time::sleep(Duration::from_millis(2500)).await;
    assert_eq!(
        titles(&phone).await.iter().filter(|t| *t == "Still at Gym").count(),
        0,
        "answered, so it is done with, and the snoozed timer kept quiet"
    );
    // Leaving the place the run remembers moves it on, by the old version's words.
    feed("fix-5", now(), "Left Office", json!({ "left": "Office" })).await;
    feed("fix-6", now(), "Left Gym", json!({ "left": "Gym" })).await;
    until("the second run to end", async || phone.get::<WorkflowInfo>(&one).await, |w| w.active == 0).await;
    assert_eq!(titles(&phone).await[0], "You left Gym");
    // A new run follows version 2.
    feed("fix-7", now(), "Arrived at Gym", json!({ "arrived": "Gym" })).await;
    until("the third run", async || phone.get::<WorkflowInfo>(&one).await, |w| w.active == 1).await;
    feed("fix-8", now(), "Left Gym", json!({ "left": "Gym" })).await;
    let third: WorkflowInfo = until("the third run to end", async || phone.get::<WorkflowInfo>(&one).await, |w| w.active == 0).await;
    assert_eq!((third.recent[0].version, titles(&phone).await[0].as_str()), (2, "Bye Gym"));

    // ---- a gate: the person's yes or no is an input like any other ----
    let office = json!({
        "name": "Office",
        "events": { "IN": { "item": "location", "where": { "field": "arrived", "value": "Office" } } },
        "start": { "on": ["IN"], "mode": "single" },
        "initial": "ASK",
        "states": {
            "ASK": { "ask": { "question": "Log the office?", "yes": "COUNT", "no": "END", "within": "2s", "no_answer": "MISSED" } },
            "COUNT": { "entry": [{ "set": { "n": 3 } }], "checks": [{ "if": { "field": "n", "op": "gt", "value": 2 }, "target": "BIG" }], "stale": { "after": "1h", "target": "END" } },
            "BIG": { "entry": [{ "tell": "Logged {n}" }], "always": [{ "target": "END" }] },
            "MISSED": { "entry": [{ "tell": "No answer" }], "always": [{ "target": "END" }] },
            "END": { "final": true },
        },
    });
    let office: WorkflowInfo = phone.post("/v1/workflows", office).await;
    let two = format!("/v1/workflows/{}", office.id);
    feed("fix-9", now(), "Arrived at Office", json!({ "arrived": "Office" })).await;
    let asked: WorkflowInfo = until("the question", async || phone.get::<WorkflowInfo>(&two).await, |w| w.active == 1).await;
    assert_eq!(
        (asked.recent[0].question.as_str(), asked.recent[0].choices.clone()),
        ("Log the office?", vec!["yes".to_string(), "no".to_string()])
    );
    assert_eq!(titles(&phone).await[0], "Log the office?");
    // One at a time: arriving again while it waits starts nothing.
    feed("fix-10", now(), "Arrived at Office", json!({ "arrived": "Office" })).await;
    let reply = format!("/v1/runs/{}/reply", asked.recent[0].id);
    assert_eq!(phone.send("POST", &reply, Some(json!({ "word": "done" }))).await.0, 400);
    let yes: WfRun = phone.post(&reply, json!({ "word": "Yes" })).await;
    assert_eq!(yes.outcome, "done");
    assert_eq!(titles(&phone).await[0], "Logged 3");
    assert_eq!(phone.get::<WorkflowInfo>(&two).await.runs, 1);
    // And with no answer in time, the run takes the third way out.
    feed("fix-11", now(), "Arrived at Office", json!({ "arrived": "Office" })).await;
    until("no answer", async || titles(&phone).await, |t| t[0] == "No answer").await;

    // ---- the phone says what zone its person is in; runs started after that tell time in it ----
    assert_eq!(phone.send("PUT", "/v1/zone", Some(json!({ "utc_offset_min": 330 }))).await.0, 200);
    assert_eq!(phone.send("PUT", "/v1/zone", Some(json!({ "utc_offset_min": 5000 }))).await.0, 400);
    feed("fix-zone", now(), "Arrived at Office", json!({ "arrived": "Office" })).await;
    let zoned: WorkflowInfo = until("a run in the new zone", async || phone.get::<WorkflowInfo>(&two).await, |w| w.active == 1).await;
    assert!(
        zoned.recent[0].vars["started"].as_str().unwrap().ends_with("+05:30"),
        "{:?}",
        zoned.recent[0].vars
    );
    let _: WfRun = phone.post(&format!("/v1/runs/{}/reply", zoned.recent[0].id), json!({ "word": "no" })).await;

    // ---- a set moment starts a run ----
    let at = (chrono::Local::now() + chrono::Duration::seconds(2)).to_rfc3339();
    let once = json!({ "name": "Once", "start": { "at": at }, "initial": "SAY",
        "states": { "SAY": { "entry": [{ "tell": "It is time" }], "always": [{ "target": "END" }] }, "END": { "final": true } } });
    let once: WorkflowInfo = phone.post("/v1/workflows", once).await;
    until("the set time", async || titles(&phone).await, |t| t[0] == "It is time").await;
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(
        phone.get::<WorkflowInfo>(&format!("/v1/workflows/{}", once.id)).await.runs,
        1,
        "once means once"
    );

    // ---- switched off, a workflow starts nothing and its runs stop ----
    feed("fix-12", now(), "Arrived at Gym", json!({ "arrived": "Gym" })).await;
    until("a gym run", async || phone.get::<WorkflowInfo>(&one).await, |w| w.active == 1).await;
    let off: WorkflowInfo = phone.post(&one, json!({ "enabled": false })).await;
    assert_eq!((off.enabled, off.active, off.recent[0].outcome.as_str()), (false, 0, "stopped"));
    feed("fix-13", now(), "Arrived at Gym", json!({ "arrived": "Gym" })).await;
    // Wait for a later item to be processed by the same sequential pass,
    // proving fix-13 was already seen and ignored by the disabled workflow.
    feed("fix-14", now(), "Arrived at Office", json!({ "arrived": "Office" })).await;
    let checkpoint: WorkflowInfo = until(
        "checkpoint run after disabled fix",
        async || phone.get::<WorkflowInfo>(&two).await,
        |w| w.active == 1,
    )
    .await;
    let _: WfRun = phone
        .post(&format!("/v1/runs/{}/reply", checkpoint.recent[0].id), json!({ "word": "no" }))
        .await;
    assert_eq!(phone.get::<WorkflowInfo>(&one).await.runs, 4);

    // ---- removed ----
    assert_eq!(phone.send("DELETE", &one, None).await.0, 200);
    assert_eq!(phone.send("GET", &one, None).await.0, 404);
    assert_eq!(phone.get::<Vec<WorkflowInfo>>("/v1/workflows").await.len(), 2);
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
        json!({
            "name": "At the gym",
            "events": { "ARRIVE": { "item": "location", "where": { "field": "arrived", "value": "gym" } } },
            "start": { "on": ["ARRIVE"] },
            "capture": { "arrived": { "field": "arrived" } },
            "initial": "TELL",
            "states": { "TELL": { "entry": [{ "tell": title }], "always": [{ "target": "END" }] }, "END": { "final": true } },
        })
    };

    // Positions are not shared with the assistant yet: it can build nothing on them.
    let said = agent.refused("workflow_propose", json!({ "workflow": gym("At {arrived}") })).await;
    assert!(said.contains("no `location`"), "{said}");
    let grants = json!({ "grants": [{ "type": "plugin:location", "access": "read" }, { "type": "note", "access": "read" }] });
    assert_eq!(phone.send("PUT", &format!("/v1/agents/{}", created.agent_id), Some(grants)).await.0, 200);

    // What the box cannot run, and what would copy positions into notes, is refused.
    let mut wrong = gym("x");
    wrong["states"]["TELL"]["always"][0]["target"] = json!("NOWHERE");
    wrong["start"]["mode"] = json!("twice");
    let said = agent.refused("workflow_propose", json!({ "workflow": wrong })).await;
    assert!(
        said.contains("there is no state \"NOWHERE\"") && said.contains("start mode: each or single"),
        "{said}"
    );
    let mut copies = gym("x");
    copies["states"]["TELL"]["entry"] = json!([{ "note": "{event}", "text": "{arrived}" }]);
    let said = agent.refused("workflow_propose", json!({ "workflow": copies })).await;
    assert!(said.contains("may not write notes"), "{said}");

    // The assistant proposes; it is told what the checks would have caught.
    let proposed = agent.call("workflow_propose", json!({ "workflow": gym("At {arrived}") })).await;
    // Nothing in this one calls for the person's yes: it is on at once.
    assert_eq!(proposed["state"], "on", "{proposed}");
    assert!(
        proposed["in_words"]
            .as_str()
            .unwrap()
            .contains("Starts when a location item where arrived is gym comes in"),
        "{proposed}"
    );
    assert_eq!(
        proposed["would_have_started"],
        json!({ "of_the_latest": 2, "items": 1, "such_as": ["Arrived at Gym"], "note": proposed["would_have_started"]["note"] })
    );
    let id = proposed["id"].as_str().unwrap().to_string();
    let one = format!("/v1/workflows/{id}");

    // The person hears of it, and sees it on, with the same preview.
    until("the push", async || pushes.lock().unwrap().len(), |n| *n == 1).await;
    let notices: Vec<Notice> = phone.get("/v1/notices").await;
    assert_eq!(notices[0].title, "claude started a workflow for you");
    let on: WorkflowInfo = phone.get(&one).await;
    assert!(on.enabled && !on.waiting && on.needs_yes.is_empty());
    assert_eq!((on.written_by.as_str(), on.would_start_count, on.looked_at), ("claude", 1, 2));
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
    // The one that runs first, whichever the box lists first.
    let mut all: Vec<WorkflowInfo> = phone.get("/v1/workflows").await;
    all.sort_by_key(|w| w.waiting);
    assert_eq!(
        all.iter().map(|w| (w.enabled, w.waiting, w.replaces.as_str())).collect::<Vec<_>>(),
        [(true, false, ""), (false, true, id.as_str())]
    );

    // Before the person has said yes, the assistant puts its own change
    // right: the earlier one goes, the new one waits to replace the same.
    let again = agent
        .call("workflow_propose", json!({ "workflow": gym("Gym time"), "replaces": changed["id"] }))
        .await;
    assert_eq!(phone.send("GET", &next, None).await.0, 404);
    let next = format!("/v1/workflows/{}", again["id"].as_str().unwrap());
    // The one that runs first, whichever the box lists first.
    let mut all: Vec<WorkflowInfo> = phone.get("/v1/workflows").await;
    all.sort_by_key(|w| w.waiting);
    assert_eq!(
        all.iter().map(|w| (w.enabled, w.waiting, w.replaces.as_str())).collect::<Vec<_>>(),
        [(true, false, ""), (false, true, id.as_str())]
    );
    // One that starts on an item cannot be run when asked, and one that waits cannot at all.
    assert!(!all[0].on_demand);
    assert_eq!(phone.send("POST", &one, Some(json!({ "run": true }))).await.0, 400);
    assert_eq!(phone.send("POST", &next, Some(json!({ "run": true }))).await.0, 400);

    // Yes to the change: it takes the old one's place.
    let on: WorkflowInfo = phone.post(&next, json!({ "enabled": true })).await;
    assert!(on.enabled && on.replaces.is_empty());
    assert_eq!(phone.send("GET", &one, None).await.0, 404);
    phone
        .send("POST", &items, Some(fix("fix-5", now(), "Arrived at Gym", json!({ "arrived": "Gym" }))))
        .await;
    until("the changed run", async || phone.get::<WorkflowInfo>(&next).await, |w| w.runs == 1).await;
    assert_eq!(phone.get::<Vec<Notice>>("/v1/notices").await[0].title, "Gym time");

    // Everything the assistant was sent is on record, word for word.
    let log: Vec<AccessEntry> = phone.get("/v1/access_log").await;
    let listing = log.iter().find(|e| e.tool == "workflows").expect("the listing is logged");
    assert_eq!(listing.gave, ["At the gym"]);
    let sent: AccessSent = phone.get(&format!("/v1/access_log/{}", listing.id)).await;
    assert_eq!(serde_json::from_str::<Value>(&sent.sent).unwrap(), listed);
    assert_eq!(listing.bytes as usize, sent.sent.len());
    let refused = log.iter().find(|e| e.tool == "workflow_propose" && !e.ok).unwrap();
    assert!(
        phone
            .get::<AccessSent>(&format!("/v1/access_log/{}", refused.id))
            .await
            .sent
            .contains("no workflow with id")
    );
    assert_eq!(phone.send("GET", "/v1/access_log/999999", None).await.0, 404);

    // Declining is removing: a proposal the person removes is gone for the assistant too.
    let third = agent.call("workflow_propose", json!({ "workflow": gym("Third") })).await;
    assert_eq!(
        phone.send("DELETE", &format!("/v1/workflows/{}", third["id"].as_str().unwrap()), None).await.0,
        200
    );
    assert_eq!(agent.call("workflows", json!({})).await["workflows"].as_array().unwrap().len(), 1);
}

/// No hidden workflows, over the wire: the list has every one with who
/// made it, and what the person did not make waits under review until
/// they mark it or switch it off.
#[tokio::test(flavor = "multi_thread")]
async fn every_workflow_is_listed_with_its_maker_and_others_wait_for_review() {
    let dir = tempfile::tempdir().unwrap();
    let sprite = BoxProc::start(SPRITED, &dir.path().join("data")).await;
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
    let weekly = |name: &str| {
        json!({
            "name": name,
            "start": { "every": { "freq": "weekly", "weekday": "monday", "at": "08:30" } },
            "initial": "TELL",
            "states": { "TELL": { "entry": [{ "tell": "A new week" }], "final": true } },
        })
    };
    let mine: WorkflowInfo = phone.post("/v1/workflows", weekly("Mine")).await;
    assert_eq!((mine.made_by.as_str(), mine.maker.as_str()), ("person", "you"));
    let theirs = agent.call("workflow_propose", json!({ "workflow": weekly("Theirs") })).await;
    assert_eq!(theirs["state"], "on", "{theirs}");
    let id = theirs["id"].as_str().unwrap().to_string();

    let all: Vec<WorkflowInfo> = phone.get("/v1/workflows").await;
    let who: Vec<(&str, &str, &str)> = all.iter().map(|w| (w.name.as_str(), w.made_by.as_str(), w.maker.as_str())).collect();
    assert_eq!(who.len(), 2);
    assert!(
        who.contains(&("Mine", "person", "you")) && who.contains(&("Theirs", "assistant", "the assistant claude")),
        "{who:?}"
    );
    let one: WorkflowInfo = phone.get(&format!("/v1/workflows/{id}")).await;
    assert_eq!(one.lines[0].kind, "made");
    assert!(one.lines[0].text.starts_with("Made by the assistant claude on "), "{:?}", one.lines[0]);

    // Under review: the assistant's, not the person's own.
    let review: Vec<WorkflowInfo> = phone.get("/v1/workflows/review").await;
    assert_eq!(review.iter().map(|w| w.id.as_str()).collect::<Vec<_>>(), [id.as_str()]);
    let (status, _) = phone.send("POST", "/v1/workflows/review", Some(json!({ "id": mine.id }))).await;
    assert_eq!(status, 400);
    let (status, _) = phone.send("POST", "/v1/workflows/review", Some(json!({ "id": "wf_none" }))).await;
    assert_eq!(status, 404);
    let off: WorkflowInfo = phone.post("/v1/workflows/review", json!({ "id": id, "off": true })).await;
    assert!(!off.enabled && off.reviewed_at > 0);
    let review: Vec<WorkflowInfo> = phone.get("/v1/workflows/review").await;
    assert!(review.is_empty());
    let log: Vec<Decision> = phone.get("/v1/decisions").await;
    assert_eq!((log[0].why.as_str(), log[0].found.as_str()), ("review", "Workflow: Theirs"));

    // Switching one on or off under Workflows is a review as well.
    let again = agent.call("workflow_propose", json!({ "workflow": weekly("Theirs too") })).await;
    let id = again["id"].as_str().unwrap().to_string();
    let review: Vec<WorkflowInfo> = phone.get("/v1/workflows/review").await;
    assert_eq!(review.len(), 1);
    let changed: WorkflowInfo = phone.post(&format!("/v1/workflows/{id}"), json!({ "enabled": false })).await;
    assert!(changed.reviewed_at > 0);
    // The review is on the decisions log too, as with POST /v1/workflows/review.
    let log: Vec<Decision> = phone.get("/v1/decisions").await;
    let entry = log.iter().find(|d| d.found == "Workflow: Theirs too").expect("the review is on the log");
    assert_eq!(
        (entry.why.as_str(), entry.said.as_str()),
        ("review", "You looked at it and switched it off.")
    );
    let review: Vec<WorkflowInfo> = phone.get("/v1/workflows/review").await;
    assert!(review.is_empty());
    let all: Vec<WorkflowInfo> = phone.get("/v1/workflows").await;
    assert_eq!(all.len(), 3);
    sprite.stop();
}
