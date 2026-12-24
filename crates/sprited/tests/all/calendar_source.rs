//! A calendar from its private link: its events come in with repeating
//! ones laid out, an assistant the calendar is shared with lists a stretch
//! of days soonest first, and an event deleted in the calendar goes away.
//!
//! Fetch the plugins first: scripts/fetch-plugins.sh

use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::{Router, routing::get};
use serde_json::{Value, json};
use sprite_proto::*;
use sprite_testkit::*;

const SPRITED: &str = env!("CARGO_BIN_EXE_sprited");

fn connectors(dir: &std::path::Path) -> String {
    let from = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/connectors");
    std::fs::create_dir_all(dir).unwrap();
    std::fs::copy(from.join("calendar.wasm"), dir.join("calendar.wasm")).expect("fetch the plugins first: scripts/fetch-plugins.sh");
    // The shipped manifest looks every few minutes; the test looks more often.
    let mut manifest: Value = serde_json::from_str(&std::fs::read_to_string(from.join("calendar.json")).unwrap()).unwrap();
    manifest["settings"]
        .as_array_mut()
        .unwrap()
        .push(json!({ "name": "refresh_ms", "label": "Test pace", "default": "" }));
    std::fs::write(dir.join("calendar.json"), manifest.to_string()).unwrap();
    dir.to_str().unwrap().to_string()
}

fn day(offset: i64) -> chrono::DateTime<chrono::Utc> {
    chrono::Utc::now() + chrono::Duration::days(offset)
}

fn calendar(with_dentist: bool) -> String {
    let stamp = |d: chrono::DateTime<chrono::Utc>, time: &str| format!("{}T{time}Z", d.format("%Y%m%d"));
    let mut text = String::from("BEGIN:VCALENDAR\r\nVERSION:2.0\r\nX-WR-CALNAME:Home\r\n");
    text += &format!(
        "BEGIN:VEVENT\r\nUID:swim\r\nSUMMARY:Swimming\r\nDTSTART:{}\r\nDTEND:{}\r\nRRULE:FREQ=WEEKLY;COUNT=3\r\nLOCATION:The pool\r\nEND:VEVENT\r\n",
        stamp(day(1), "180000"),
        stamp(day(1), "190000")
    );
    if with_dentist {
        text += &format!(
            "BEGIN:VEVENT\r\nUID:dentist\r\nSUMMARY:Dentist\r\nDTSTART:{}\r\nDTEND:{}\r\nDESCRIPTION:Bring the insurance card\r\nEND:VEVENT\r\n",
            stamp(day(3), "093000"),
            stamp(day(3), "100000")
        );
    }
    text + "END:VCALENDAR\r\n"
}

async fn until<T, F: AsyncFnMut() -> T>(what: &str, mut ask: F, done: impl Fn(&T) -> bool) -> T {
    // Two minutes: the first look waits for the plugin to be compiled, and on a busy
    // machine (CI, with the other tests compiling theirs) that alone has passed 30 seconds.
    for _ in 0..1200 {
        let answer = ask().await;
        if done(&answer) {
            return answer;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("waited two minutes for {what}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_calendar_comes_in_is_listed_and_follows_deletions() {
    let dir = tempfile::tempdir().unwrap();
    let served = Arc::new(Mutex::new(calendar(true)));
    let file = served.clone();
    let app = Router::new().route("/secret/basic.ics", get(move || async move { file.lock().unwrap().clone() }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let env = [
        ("SPRITE_CONNECTORS", connectors(&dir.path().join("connectors"))),
        ("SPRITE_TEST_PLAIN_CONNECTIONS", "1".to_string()),
    ];
    let sprite = BoxProc::start_with(SPRITED, &dir.path().join("data"), &env).await;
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

    // Two calendars can be connected: each is its own link.
    let link = format!("http://{addr}/secret/basic.ics");
    let source: SourceInfo = phone
        .post(
            "/v1/sources",
            json!({ "connector": "calendar", "name": "Home", "settings": { "url": link, "refresh_ms": "300" } }),
        )
        .await;
    assert_eq!(source.name, "Home");
    let other: SourceInfo = phone
        .post(
            "/v1/sources",
            json!({ "connector": "calendar", "name": "Work", "settings": { "url": format!("http://{addr}/none.ics") } }),
        )
        .await;
    let (status, _) = phone.send("DELETE", &format!("/v1/sources/{}", other.id), None).await;
    assert_eq!(status, 200);

    // Three swims and the dentist.
    let path = format!("/v1/sources/{}", source.id);
    until("the events", async || phone.get::<SourceInfo>(&path).await, |s| s.items == 4).await;
    let shown: Value = phone.get(&path).await;
    assert!(!shown.to_string().contains("secret/basic.ics"), "the link is a secret and is never sent back");

    // Not shared: an assistant sees no events.
    let said = agent.refused("search", json!({ "types": ["event"] })).await;
    assert!(said.contains("no `event`"), "{said}");
    let grants = json!({ "grants": [{ "type": "note", "access": "write" }, { "type": "plugin:calendar", "access": "read" }] });
    let (status, _) = phone.send("PUT", &format!("/v1/agents/{}", created.agent_id), Some(grants)).await;
    assert_eq!(status, 200);

    // The coming week, soonest first.
    let ask = json!({ "types": ["event"], "since": day(0).format("%Y-%m-%d").to_string(), "until": day(8).format("%Y-%m-%d").to_string() });
    let week = agent.call("search", ask.clone()).await;
    let titles: Vec<&str> = week["results"].as_array().unwrap().iter().map(|r| r["title"].as_str().unwrap()).collect();
    assert_eq!(titles, ["Swimming", "Dentist", "Swimming"]);
    let dentist = agent.call("get", json!({ "id": week["results"][1]["id"] })).await;
    assert_eq!(
        (dentist["text"].as_str(), dentist["calendar"].as_str(), dentist["all_day"].as_bool()),
        (Some("Bring the insurance card"), Some("Home"), Some(false))
    );
    let found = agent.call("search", json!({ "query": "pool" })).await;
    assert_eq!(found["results"].as_array().unwrap().len(), 3);

    // The dentist is cancelled in the calendar: it goes away here.
    *served.lock().unwrap() = calendar(false);
    until("the deletion", async || phone.get::<SourceInfo>(&path).await, |s| s.items == 3).await;
    let week = agent.call("search", ask).await;
    assert!(week["results"].as_array().unwrap().iter().all(|r| r["title"] == "Swimming"));
}
