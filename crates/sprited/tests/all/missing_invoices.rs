//! An invoice that did not come: paid to a company whose invoices reach
//! the mail as a rule, with none for this payment. Companies that never
//! sent one are not asked about.

use std::time::Duration;

use serde_json::{Value, json};
use sprite_proto::*;
use sprite_testkit::*;

const SPRITED: &str = env!("CARGO_BIN_EXE_sprited");
const MISSING: &str = include_str!("../../../../workflows/missing-invoices.json");

/// A workflow that writes these down, each `(kind, key, days from now, fields)`.
fn keep(name: &str, records: &[(&str, &str, i64, Value)]) -> Value {
    let entry: Vec<Value> = records
        .iter()
        .map(|(kind, key, days, fields)| {
            let day = (chrono::Utc::now() + chrono::Duration::days(*days)).format("%Y-%m-%d").to_string();
            json!({ "record": kind, "key": key, "title": key, "at": day, "fields": fields })
        })
        .collect();
    json!({ "name": name, "start": { "now": true }, "initial": "KEEP", "states": { "KEEP": { "entry": entry, "final": true } } })
}

#[tokio::test(flavor = "multi_thread")]
async fn only_a_company_that_sends_invoices_is_asked_about_and_only_when_one_is_missing() {
    let dir = tempfile::tempdir().unwrap();
    let sprite = BoxProc::start(SPRITED, dir.path()).await;
    let phone = Phone::claim(sprite.addr, &sprite.claim_link(), "Noor").await;
    assert_eq!(phone.send("PUT", "/v1/zone", Some(json!({ "utc_offset_min": 0 }))).await.0, 200);
    let bill = |payee: &str| json!({ "payee": payee, "amount": "20" });
    let paid = |to: &str, amount: f64| json!({ "counterparty": to, "amount": amount, "currency": "EUR" });
    let before = [
        ("bill", "host 1", -70, bill("Example Hosting")),
        ("bill", "host 2", -40, bill("Example Hosting")),
        ("bill", "power 1", -70, bill("Voltage")),
        ("bill", "power 2", -40, bill("Voltage")),
        // This one's invoice for now is there.
        ("bill", "power 3", 5, bill("Voltage")),
        ("transaction", "older", -60, paid("Somebody", -1.0)),
    ];
    let _: WorkflowInfo = phone.post("/v1/workflows", keep("Before", &before)).await;
    // As shipped it waits four days for the invoice to come by itself.
    let mut missing: Value = serde_json::from_str(MISSING).unwrap();
    missing["states"]["WAIT"]["after"][0]["delay"] = json!("2s");
    missing["states"]["ASK"]["after"][0]["delay"] = json!("2s");
    let missing: WorkflowInfo = phone.post("/v1/workflows", missing).await;
    let now = [
        ("transaction", "a", -1, paid("EXAMPLE Hosting Online GmbH", -23.5)),
        ("transaction", "b", -1, paid("Voltage B.V.", -80.0)),
        ("transaction", "c", -1, paid("Supermarket 12", -31.0)),
        ("transaction", "d", -1, paid("Example Hosting", 5.0)),
    ];
    let _: WorkflowInfo = phone.post("/v1/workflows", keep("Now", &now)).await;

    let until = async |what: &str, done: &dyn Fn(&WorkflowInfo, &[Notice]) -> bool| {
        for _ in 0..200 {
            let info: WorkflowInfo = phone.get(&format!("/v1/workflows/{}", missing.id)).await;
            let notices: Vec<Notice> = phone.get("/v1/notices").await;
            if done(&info, &notices) {
                return notices;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        panic!("waited for {what}");
    };
    let asked = until("the question", &|_, n| !n.is_empty()).await;
    assert_eq!(asked.len(), 1, "{asked:?}");
    assert_eq!(asked[0].title, "No invoice yet: EXAMPLE Hosting Online GmbH, 23.5 EUR");
    // The Mind page has it under what Sprite is missing.
    let mind: Mind = phone.get("/v1/mind").await;
    assert_eq!((mind.missing.len(), mind.things.len()), (1, 0), "{mind:?}");
    assert_eq!(mind.missing[0].line, asked[0].title);
    assert!(mind.missing[0].think.contains("send it to me in our chat"), "{mind:?}");
    // It comes after all: the question is closed.
    let late = [("bill", "host 3", 7, bill("Example Hosting"))];
    let _: WorkflowInfo = phone.post("/v1/workflows", keep("Late", &late)).await;
    until("every run to end", &|w, _| w.recent.len() == 3 && w.recent.iter().all(|r| r.outcome == "done")).await;
}
