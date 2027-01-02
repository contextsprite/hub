//! What the person keeps themselves starts workflows: a reminder coming
//! due starts a run, the run marks it done when the person says so, and
//! its being done is an event in turn; a chore that repeats comes due
//! again once it is done.

use std::time::Duration;

use serde_json::{Value, json};
use sprite_proto::*;
use sprite_testkit::*;

const SPRITED: &str = env!("CARGO_BIN_EXE_sprited");

async fn until<T, F: AsyncFnMut() -> T>(what: &str, mut ask: F, done: impl Fn(&T) -> bool) -> T {
    for _ in 0..200 {
        let answer = ask().await;
        if done(&answer) {
            return answer;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("waited 20 seconds for {what}");
}

fn iso(at: u64) -> String {
    chrono::DateTime::from_timestamp(at as i64, 0).unwrap().format("%Y-%m-%dT%H:%M:%SZ").to_string()
}

fn now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs()
}

async fn titles(phone: &Phone) -> Vec<String> {
    phone.get::<Vec<Notice>>("/v1/notices").await.into_iter().map(|n| n.title).collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn reminders_and_chores_start_workflows() {
    let dir = tempfile::tempdir().unwrap();
    let sprite = BoxProc::start(SPRITED, &dir.path().join("data")).await;
    let phone = Phone::claim(sprite.addr, &sprite.claim_link(), "Noor").await;
    let info: Info = phone.http.get(format!("{}/v1/info", phone.base)).send().await.unwrap().json().await.unwrap();
    let grants = ["reminder", "chore", "task"]
        .map(|kind| Grant {
            kind: kind.into(),
            access: "write".into(),
        })
        .to_vec();
    let created: AgentCreated = phone.post("/v1/agents", NewAgent { name: "claude".into(), grants }).await;
    let agent = Agent::connect(sprite.addr, &info.cert_pem, &created.token).await;

    // A reminder from before the workflow that is already due starts nothing.
    agent
        .call(
            "save",
            json!({ "type": "reminder", "title": "Old one", "fields": { "due_at": iso(now() - 60) } }),
        )
        .await;

    // When a reminder comes due the person is told; saying "did" marks it
    // done, and its being done ends the run.
    let due = json!({
        "name": "A reminder is due",
        "events": {
            "DUE": { "item": "reminder", "ahead": "0m" },
            "DID": { "reply": "did" },
            "DONE": { "item": "reminder", "where": [{ "field": "id", "value": "{rid}" }, { "field": "status", "value": "done" }] },
        },
        "start": { "on": ["DUE"] },
        "capture": { "rid": { "field": "id" }, "what": { "field": "title" } },
        "initial": "TOLD",
        "states": {
            "TOLD": {
                "entry": [{ "tell": "Due: {what}", "choices": ["did"] }],
                "on": [{ "event": "DID", "do": [{ "done": "{rid}" }] }, { "event": "DONE", "target": "END" }],
                "stale": { "after": "1h", "target": "END" },
            },
            "END": { "entry": [{ "tell": "Ticked off: {what}" }], "final": true },
        },
    });
    let (status, said) = phone.send("POST", "/v1/workflows", Some(due)).await;
    assert_eq!(status, 200, "{said}");
    // And whenever a chore is done, whoever marked it.
    let chored = json!({
        "name": "A chore was done",
        "events": { "CHORED": { "item": "chore", "where": { "field": "status", "value": "done" } } },
        "start": { "on": ["CHORED"] },
        "capture": { "what": { "field": "title" } },
        "initial": "SAID",
        "states": { "SAID": { "entry": [{ "tell": "Chore done: {what}" }], "final": true } },
    });
    let (status, said) = phone.send("POST", "/v1/workflows", Some(chored)).await;
    assert_eq!(status, 200, "{said}");
    // An event on something nobody keeps is still refused.
    let wrong = json!({ "name": "x", "events": { "E": { "item": "fax" } }, "start": { "on": ["E"] }, "initial": "S", "states": { "S": { "final": true } } });
    assert_eq!(phone.send("POST", "/v1/workflows", Some(wrong)).await.0, 400);

    let kept = agent
        .call(
            "save",
            json!({ "type": "reminder", "title": "Call mum", "fields": { "due_at": iso(now() + 3) } }),
        )
        .await;
    let reminder = kept["id"].as_str().unwrap().to_string();
    assert!(titles(&phone).await.is_empty());
    until(
        "the reminder to come due",
        async || titles(&phone).await,
        |t| t.contains(&"Due: Call mum".to_string()),
    )
    .await;
    assert!(!titles(&phone).await.contains(&"Due: Old one".to_string()));
    let runs: Vec<WorkflowInfo> = phone.get("/v1/workflows").await;
    let id = runs.iter().find(|w| w.name == "A reminder is due").unwrap().id.clone();
    let run = phone.get::<WorkflowInfo>(&format!("/v1/workflows/{id}")).await.recent[0].clone();
    let _: WfRun = phone.post(&format!("/v1/runs/{}/reply", run.id), json!({ "word": "did" })).await;
    until(
        "the run to end on the reminder being done",
        async || titles(&phone).await,
        |t| t.contains(&"Ticked off: Call mum".to_string()),
    )
    .await;
    // When it was done is written just after that it was.
    let read = until(
        "the moment it was done",
        async || agent.call("get", json!({ "id": reminder })).await,
        |r| r["fields"]["done_at"].as_str().is_some_and(|d| !d.is_empty()),
    )
    .await;
    assert_eq!(read["fields"]["status"], "done", "{read}");

    // What is still to do, as the phone lists it: done things are not in it.
    let open: Vec<Todo> = phone.get("/v1/todo").await;
    // A workflow can read one reminder by its id, to see whether it is still open.
    let one = json!({
        "name": "Is it open", "start": { "now": true },
        "connections": { "open": { "items": "reminder", "where": { "all": [
            { "field": "id", "op": "eq", "value": open[0].id }, { "field": "status", "op": "ne", "value": "done" }] } } },
        "initial": "LOOK",
        "states": { "LOOK": { "entry": [{ "read": ["open"] }, { "tell": "Open: {open.count}, {open.0.title}" }], "final": true } },
    });
    let _: WorkflowInfo = phone.post("/v1/workflows", one).await;
    until(
        "the one reminder to be read",
        async || titles(&phone).await,
        |t| t.contains(&"Open: 1, Old one".to_string()),
    )
    .await;
    assert_eq!(open.iter().map(|t| t.title.as_str()).collect::<Vec<_>>(), ["Old one"]);
    assert_eq!(phone.send("POST", "/v1/todo/nothing/done", Some(json!({}))).await.0, 404);
    assert_eq!(phone.send("POST", &format!("/v1/todo/{}/done", open[0].id), Some(json!({}))).await.0, 200);
    assert!(phone.get::<Vec<Todo>>("/v1/todo").await.is_empty());

    // A goal shows on the phone as the box last counted it; before that, how it stands is not known.
    let grant = json!({ "grants": [{ "type": "goal", "access": "write" }, { "type": "reminder", "access": "write" }, { "type": "chore", "access": "write" }, { "type": "task", "access": "write" }] });
    assert_eq!(phone.send("PUT", &format!("/v1/agents/{}", created.agent_id), Some(grant)).await.0, 200);

    // A task is something to do as well: it is in the list with the reminders and chores,
    // the one for a day before the one for no day, and is ticked off the same way.
    agent.call("save", json!({ "type": "task", "title": "Buy stamps" })).await;
    agent
        .call(
            "save",
            json!({ "type": "task", "title": "Post the letter", "fields": { "due_at": iso(now() + 3600), "link": "https://post.example/send" } }),
        )
        .await;
    // A link that goes with one is passed on when it is a web address, and only then.
    agent
        .call(
            "save",
            json!({ "type": "reminder", "title": "Odd link", "fields": { "link": "javascript:alert(1)" } }),
        )
        .await;
    let open: Vec<Todo> = phone.get("/v1/todo").await;
    assert_eq!(
        open.iter()
            .map(|t| (t.kind.as_str(), t.title.as_str(), t.due_at > 0, t.link.as_str()))
            .collect::<Vec<_>>(),
        [
            ("task", "Post the letter", true, "https://post.example/send"),
            ("reminder", "Odd link", false, ""),
            ("task", "Buy stamps", false, "")
        ]
    );
    for task in &open {
        assert_eq!(phone.send("POST", &format!("/v1/todo/{}/done", task.id), Some(json!({}))).await.0, 200);
    }
    assert!(phone.get::<Vec<Todo>>("/v1/todo").await.is_empty());

    agent
        .call(
            "save",
            json!({ "type": "goal", "title": "Read", "fields": { "per": "week", "at_least": "3", "counts": "SELECT 0" } }),
        )
        .await;
    let goals: Vec<Goal> = phone.get("/v1/goals").await;
    assert_eq!(
        (goals.len(), goals[0].title.as_str(), goals[0].target, goals[0].at_most, goals[0].state.as_str()),
        (1, "Read", 3.0, false, "unknown")
    );

    // The weekly review that ships is a workflow this box takes.
    let review: WorkflowInfo = phone
        .post(
            "/v1/workflows",
            serde_json::from_str::<Value>(include_str!("../../../../workflows/weekly-review.json")).unwrap(),
        )
        .await;
    assert!(
        review.lines.iter().any(|l| l.text.contains("Sunday")),
        "{:?}",
        review.lines.iter().map(|l| &l.text).collect::<Vec<_>>()
    );
    // Each time something was done is a row to count: the reminder marked done above is one.
    let grant = json!({ "grants": [{ "type": "done", "access": "read" }, { "type": "reminder", "access": "write" }, { "type": "chore", "access": "write" }, { "type": "task", "access": "write" }, { "type": "goal", "access": "write" }] });
    assert_eq!(phone.send("PUT", &format!("/v1/agents/{}", created.agent_id), Some(grant)).await.0, 200);
    let counted = agent.call("query", json!({ "sql": "SELECT title, what FROM done" })).await;
    assert!(counted.to_string().contains("Old one") && counted.to_string().contains("reminder"), "{counted}");

    // An assistant can write such a workflow too: what the person keeps needs no source to start one.
    let simple = json!({
        "name": "Chore done", "events": { "DONE": { "item": "chore", "where": { "field": "status", "value": "done", "op": "eq" } } },
        "start": { "on": ["DONE"] }, "initial": "END", "states": { "END": { "final": true } },
    });
    // A plain one like this is on at once; the person can switch it off.
    let said = agent.call("workflow_propose", json!({ "workflow": simple })).await;
    assert!(said.to_string().contains("Chore done") && said["state"] == "on", "{said}");
    let plain = said["id"].as_str().unwrap().to_string();
    // One that has the model read things waits for the person's yes.
    let mut simple = simple;
    simple["name"] = json!("Big chore done");
    simple["events"]["DONE"]["judge"] = json!("Is this a big chore?");
    let said = agent.call("workflow_propose", json!({ "workflow": simple })).await;
    assert!(
        said["state"].as_str().unwrap().starts_with("waiting") && said["note"].as_str().unwrap().contains("model"),
        "{said}"
    );
    // A second one is not put beside one that still waits, unless it is
    // said to be another; a new try takes the first one's place.
    let first = said["id"].as_str().unwrap().to_string();
    let no = agent.refused("workflow_propose", json!({ "workflow": simple })).await;
    assert!(no.contains(&first) && no.contains("replaces") && no.contains("separate: true"), "{no}");
    let again = agent.call("workflow_propose", json!({ "workflow": simple, "replaces": first })).await;
    let other = agent.call("workflow_propose", json!({ "workflow": simple, "separate": true })).await;
    let listed = agent.call("workflows", json!({})).await.to_string();
    assert!(!listed.contains(&first) && listed.contains(&plain), "{listed}");
    assert!(
        listed.contains(again["id"].as_str().unwrap()) && listed.contains(other["id"].as_str().unwrap()),
        "{listed}"
    );

    // A chore every week, due an hour ago. Done, it is open again and due
    // a week after it was due; when and how often it was done is kept.
    let was_due = now() - 3600;
    let kept = agent
        .call(
            "save",
            json!({ "type": "chore", "title": "Bins out", "fields": { "every": "7d", "due_at": iso(was_due) } }),
        )
        .await;
    let chore = kept["id"].as_str().unwrap().to_string();
    let read = agent.call("get", json!({ "id": chore })).await;
    agent
        .call(
            "update",
            json!({ "id": chore, "version": read["version"], "edits": [{ "op": "set_field", "key": "status", "value": "done" }] }),
        )
        .await;
    until(
        "the chore's being done to be told",
        async || titles(&phone).await,
        |t| t.contains(&"Chore done: Bins out".to_string()),
    )
    .await;
    let again: Value = until(
        "the chore to come due again",
        async || agent.call("get", json!({ "id": chore })).await,
        |c| c["fields"]["status"] == "open",
    )
    .await;
    let next = chrono::DateTime::parse_from_rfc3339(again["fields"]["due_at"].as_str().unwrap())
        .unwrap()
        .timestamp() as u64;
    assert_eq!(next, was_due + 7 * 86_400, "{again}");
    assert_eq!(again["fields"]["times"], "1", "{again}");
    // Done once is told once: coming due again is not being done again.
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(titles(&phone).await.iter().filter(|t| t.as_str() == "Chore done: Bins out").count(), 1);
}
