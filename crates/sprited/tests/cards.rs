//! What a workflow shows on the dashboard: a card with a main line, a
//! text, a map and words to answer with. A workflow has one card; it is
//! replaced when shown again, can be answered while its run waits, goes
//! away when hidden or when its time is up, and is not shown while the
//! workflow is switched off.
//!
//! Fetch the plugins first: scripts/fetch-plugins.sh

use std::time::Duration;

use serde_json::json;
use sprite_proto::*;
use sprite_testkit::*;

const SPRITED: &str = env!("CARGO_BIN_EXE_sprited");

async fn until<T, F: AsyncFnMut() -> T>(what: &str, mut ask: F, done: impl Fn(&T) -> bool) -> T {
    for _ in 0..300 {
        let answer = ask().await;
        if done(&answer) {
            return answer;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("waited 30 seconds for {what}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_workflow_shows_a_card_on_the_dashboard() {
    let dir = tempfile::tempdir().unwrap();
    let sprite = BoxProc::start_with(SPRITED, &dir.path().join("data"), &[]).await;
    let phone = Phone::claim(sprite.addr, &sprite.claim_link(), "Noor").await;
    let cards = async || phone.get::<Vec<Card>>("/v1/cards").await;
    assert!(cards().await.is_empty());

    let leave = json!({
        "name": "Leave on time",
        "events": { "LEFT": { "reply": "left" } },
        "templates": { "facts": "{minutes} min by car to {to}" },
        "start": { "now": true },
        "initial": "SOON",
        "states": {
            "SOON": {
                "entry": [
                    { "set": { "minutes": "26", "to": "the dentist", "route.line": "abc", "slow.0.lat": "52.36", "slow.0.lon": "4.85", "slow.0.where": "A10", "slow.0.kind": "slow", "home.lat": "52.37", "home.lon": "4.9" } },
                    { "show": "Leave on time", "headline": "Leave in 13 minutes", "template": "facts", "choices": ["left"], "urgent": true,
                      "map": { "line": "{route.line}", "to": "{to}", "marks": ["slow", "home", "nothing"] } },
                ],
                "on": [{ "event": "LEFT", "target": "GONE" }],
                "after": [{ "delay": "2s", "do": [{ "show": "Leave on time", "headline": "Leave now", "until": "1h" }] }],
            },
            "GONE": { "entry": [{ "hide": true }], "final": true },
        },
    });

    // What the box refuses.
    let mut wrong = leave.clone();
    wrong["states"]["GONE"]["entry"] = json!([{ "hide": true, "headline": "x" }, { "tell": "x", "urgent": true }]);
    let (status, said) = phone.send("POST", "/v1/workflows", Some(wrong)).await;
    assert_eq!(status, 400);
    assert_eq!(
        said["error"].as_str().unwrap().matches("headline, map, until and urgent go with show").count(),
        2,
        "{said}"
    );

    // Shown: the card has its line, its text, its map and its answer.
    let made: WorkflowInfo = phone.post("/v1/workflows", leave).await;
    let words = format!("{:?}", made.lines);
    assert!(
        words.contains("Show “Leave on time” on your dashboard: “Leave in 13 minutes”, with a map · you can answer left"),
        "{words}"
    );
    let shown = until("the card", cards, |c| !c.is_empty()).await;
    let card = &shown[0];
    assert_eq!(
        (card.name.as_str(), card.headline.as_str(), card.text.as_str()),
        ("Leave on time", "Leave in 13 minutes", "26 min by car to the dentist")
    );
    assert!(card.urgent && card.until == 0 && card.choices == ["left"] && card.workflow_id == made.id);
    let map = card.map.as_ref().unwrap();
    assert_eq!((map.line.as_str(), map.precision, map.to.as_str()), ("abc", 7, "the dentist"));
    assert_eq!(map.marks.len(), 2, "{:?}", map.marks);
    assert_eq!(
        (map.marks[0].label.as_str(), map.marks[0].kind.as_str(), map.marks[0].lat),
        ("A10", "slow", 52.36)
    );
    assert_eq!(map.marks[1].label, "");

    // Shown again by the timer: the same card, replaced.
    let shown = until("the second showing", cards, |c| c[0].headline == "Leave now").await;
    assert_eq!(shown.len(), 1);
    assert!(shown[0].until > shown[0].at && shown[0].map.is_none() && !shown[0].urgent);

    // Answered from the card: the run goes on and takes the card away.
    let run = shown[0].run.clone();
    let after: WfRun = phone.post(&format!("/v1/runs/{run}/reply"), json!({ "word": "left" })).await;
    assert_eq!(after.outcome, "done");
    assert!(after.steps.iter().any(|s| s.text == "Took its card off your dashboard."), "{:?}", after.steps);
    assert!(cards().await.is_empty());

    // A card outlives the run that showed it: a workflow that looks now and then keeps its card up.
    let weather = json!({
        "name": "Weather",
        "start": { "now": true },
        "initial": "LOOK",
        "states": { "LOOK": { "entry": [{ "show": "Weather", "headline": "6° and dry" }], "final": true } },
    });
    let made: WorkflowInfo = phone.post("/v1/workflows", weather).await;
    let shown = until("the weather card", cards, |c| !c.is_empty()).await;
    assert!(shown[0].headline == "6° and dry" && shown[0].choices.is_empty());
    // Switched off, it is not shown; on again, it is back; removed, it is gone.
    let path = format!("/v1/workflows/{}", made.id);
    let _: WorkflowInfo = phone.post(&path, json!({ "enabled": false })).await;
    assert!(cards().await.is_empty());
    let _: WorkflowInfo = phone.post(&path, json!({ "enabled": true })).await;
    assert_eq!(cards().await.len(), 1);
    let (status, _) = phone.send("DELETE", &path, None).await;
    assert_eq!(status, 200);
    assert!(cards().await.is_empty());
}
