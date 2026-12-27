//! The credit card: the bank shows that its bill was paid and not what the
//! card was used for, so the box asks for the statement, and stops asking
//! once lines of one are there.

use std::time::Duration;

use serde_json::{Value, json};
use sprite_proto::*;
use sprite_testkit::*;

const SPRITED: &str = env!("CARGO_BIN_EXE_sprited");
const CARD: &str = include_str!("../../../../workflows/card-statement.json");

/// A workflow that writes down one transaction, `days` ago, as a bank or a statement would.
fn payment(name: &str, days: i64, about: &str, amount: f64, more: Value) -> Value {
    let day = (chrono::Utc::now() - chrono::Duration::days(days)).format("%Y-%m-%d").to_string();
    let mut fields = json!({ "day": day, "amount": amount, "currency": "EUR", "description": about, "counterparty": "Example" });
    fields.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
    json!({ "name": name, "start": { "now": true }, "initial": "KEEP", "states": { "KEEP": {
        "entry": [{ "record": "transaction", "key": name, "title": about, "at": day, "fields": fields }], "final": true } } })
}

async fn boxed() -> (tempfile::TempDir, BoxProc, Phone, Value) {
    let dir = tempfile::tempdir().unwrap();
    let sprite = BoxProc::start(SPRITED, dir.path()).await;
    let phone = Phone::claim(sprite.addr, &sprite.claim_link(), "Noor").await;
    assert_eq!(phone.send("PUT", "/v1/zone", Some(json!({ "utc_offset_min": 0 }))).await.0, 200);
    // Something has to bring in transactions before a workflow can wait for one.
    let _: WorkflowInfo = phone
        .post("/v1/workflows", payment("groceries", 1, "Betaling supermarkt", -20.0, json!({})))
        .await;
    // As shipped it looks again every hour.
    let mut card: Value = serde_json::from_str(CARD).unwrap();
    card["states"]["ASK"]["after"][0]["delay"] = json!("2s");
    (dir, sprite, phone, card)
}

async fn outcome(phone: &Phone, id: &str) -> WorkflowInfo {
    for _ in 0..200 {
        let info: WorkflowInfo = phone.get(&format!("/v1/workflows/{id}")).await;
        if info.recent.first().is_some_and(|r| r.outcome == "done") {
            return info;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("the run did not end");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_paid_card_bill_asks_for_the_statement_until_it_is_there() {
    let (_dir, _sprite, phone, card) = boxed().await;
    let card: WorkflowInfo = phone.post("/v1/workflows", card).await;
    // Paid with the card in a shop, or money back to it: not the bill.
    let _: WorkflowInfo = phone.post("/v1/workflows", payment("shop", 1, "Shop with creditcard", -9.0, json!({}))).await;
    let _: WorkflowInfo = phone
        .post("/v1/workflows", payment("back", 1, "Incasso creditcard storno", 9.0, json!({})))
        .await;
    // An older statement is there already: it is not this month's.
    let old = payment("old", 45, "Books", -12.0, json!({ "from_file": "last-month.pdf" }));
    let _: WorkflowInfo = phone.post("/v1/workflows", old).await;
    let bill = payment("bill", 2, "Incasso EXAMPLE creditcard Accountnr 000 Periode oktober 2030", -512.34, json!({}));
    let _: WorkflowInfo = phone.post("/v1/workflows", bill).await;

    let mut asked: Vec<Notice> = Vec::new();
    for _ in 0..100 {
        asked = phone.get("/v1/notices").await;
        if !asked.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(asked.len(), 1, "{asked:?}");
    assert_eq!(asked[0].title, "Your credit card bill was paid: 512.34 EUR");
    assert_eq!(asked[0].choices, ["skip"]);

    // A line of the new statement is there: nothing is left to ask.
    let line = payment("line", 12, "Train", -31.0, json!({ "from_file": "october.pdf" }));
    let _: WorkflowInfo = phone.post("/v1/workflows", line).await;
    let ended = outcome(&phone, &card.id).await;
    assert_eq!(ended.recent.len(), 1, "one bill, one question");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_statement_that_came_first_is_not_asked_for() {
    let (_dir, _sprite, phone, card) = boxed().await;
    let line = payment("line", 12, "Train", -31.0, json!({ "from_file": "october.pdf" }));
    let _: WorkflowInfo = phone.post("/v1/workflows", line).await;
    let card: WorkflowInfo = phone.post("/v1/workflows", card).await;
    let bill = payment("bill", 0, "International Card Services", -80.0, json!({}));
    let _: WorkflowInfo = phone.post("/v1/workflows", bill).await;
    outcome(&phone, &card.id).await;
    assert!(phone.get::<Vec<Notice>>("/v1/notices").await.is_empty());
}
