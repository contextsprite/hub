//! A proof for docs/show-without-reading.md: the model is given the
//! shape of the data and the question, and returns a query and a caption
//! with placeholders. The box runs the query and fills the caption. No
//! row value is in anything the model was sent. The model here is a
//! stand-in, and the fixture is made up.

use serde_json::{Value, json};
use sprite_proto::*;
use sprite_testkit::*;

const SPRITED: &str = env!("CARGO_BIN_EXE_sprited");

/// What a "show" call carries: rows for the table, one row of totals,
/// and a caption whose `{name}` is a column of the totals.
struct Plan {
    rows_sql: String,
    totals_sql: String,
    caption: String,
}

/// A stand-in for the model. It keeps everything it was sent.
#[derive(Default)]
struct FakeModel {
    seen: Vec<String>,
}

impl FakeModel {
    /// One turn: the shape, what was said so far and the question go in;
    /// a plan comes out. The month is taken from the question, or from
    /// the model's own earlier plan when the question is a follow-up.
    fn turn(&mut self, shape: &Value, before: &[Value], question: &str) -> Plan {
        self.seen.push(json!({ "shape": shape, "before": before, "question": question }).to_string());
        let (from, to) = if question.contains("December") {
            ("2026-12-01", "2027-01-01")
        } else {
            ("2026-11-01", "2026-12-01")
        };
        let filter = format!("category = 'energy' AND at >= '{from}' AND at < '{to}'");
        Plan {
            rows_sql: format!("SELECT at, title, amount FROM \"transaction\" WHERE {filter} ORDER BY at"),
            totals_sql: format!("SELECT round(-sum(amount), 2) AS paid, count(*) AS n FROM \"transaction\" WHERE {filter}"),
            caption: "You paid {paid} in {n} payments.".into(),
        }
    }
}

/// The box's side: run both queries with the person's rights, fill the
/// caption from the totals. Returns what the app would draw and the one
/// word that goes back to the model.
async fn show(agent: &Agent, plan: &Plan) -> (Value, String, &'static str) {
    let table = agent.call("query", json!({ "sql": plan.rows_sql })).await;
    let totals = agent.call("query", json!({ "sql": plan.totals_sql })).await;
    let mut caption = plan.caption.clone();
    let names = totals["columns"].as_array().unwrap();
    let values = totals["rows"][0].as_array().unwrap();
    for (name, value) in names.iter().zip(values) {
        let text = value.as_str().map(str::to_string).unwrap_or_else(|| value.to_string());
        caption = caption.replace(&format!("{{{}}}", name.as_str().unwrap()), &text);
    }
    let outcome = if table["rows"].as_array().unwrap().is_empty() {
        "nothing matched"
    } else {
        "shown"
    };
    (table, caption, outcome)
}

#[tokio::test(flavor = "multi_thread")]
async fn the_box_answers_and_no_row_goes_to_the_model() {
    let dir = tempfile::tempdir().unwrap();
    let sprite = BoxProc::start(SPRITED, &dir.path().join("data")).await;
    let phone = Phone::claim(sprite.addr, &sprite.claim_link(), "Noor").await;
    let info: Info = phone.http.get(format!("{}/v1/info", phone.base)).send().await.unwrap().json().await.unwrap();
    let grants = vec![Grant {
        kind: "transaction".into(),
        access: "write".into(),
    }];
    let created: AgentCreated = phone.post("/v1/agents", NewAgent { name: "show".into(), grants }).await;
    let agent = Agent::connect(sprite.addr, &info.cert_pem, &created.token).await;

    let columns = json!([{ "name": "amount", "type": "number" }, { "name": "counterparty", "type": "text" }, { "name": "category", "type": "text" }]);
    agent
        .call(
            "table_define",
            json!({ "name": "transaction", "about": "A payment in or out.", "columns": columns }),
        )
        .await;
    let rows = json!([
        { "key": "f1", "at": "2026-11-04", "title": "Northwind Energy", "amount": -84.5, "counterparty": "NL00FAKE0123456789", "category": "energy" },
        { "key": "f2", "at": "2026-11-27", "title": "Northwind Energy", "amount": -91.25, "counterparty": "NL00FAKE0123456789", "category": "energy" },
        { "key": "f3", "at": "2026-11-09", "title": "Corner Greengrocer", "amount": -12.4, "counterparty": "NL00FAKE0987654321", "category": "groceries" },
        { "key": "f4", "at": "2026-12-05", "title": "Northwind Energy", "amount": -102.75, "counterparty": "NL00FAKE0123456789", "category": "energy" },
    ]);
    agent.call("table_put", json!({ "table": "transaction", "rows": rows })).await;

    // The shape: what `schema` gives today for the type, and the values
    // of the one column the design lets through, the category.
    let schema = agent.call("schema", json!({})).await;
    let listed = schema["types"].as_array().unwrap().iter().find(|t| t["type"] == "transaction").unwrap().clone();
    let kinds = agent
        .call("query", json!({ "sql": "SELECT DISTINCT category FROM \"transaction\" ORDER BY category" }))
        .await;
    let shape = json!({ "type": "transaction", "about": listed["about"], "columns": listed["columns"], "values": { "category": kinds["rows"] } });

    let mut model = FakeModel::default();
    let question = "What did I pay the energy company in November?";
    let plan = model.turn(&shape, &[], question);
    let (table, caption, outcome) = show(&agent, &plan).await;
    assert_eq!(caption, "You paid 175.75 in 2 payments.");
    assert_eq!(table["rows"].as_array().unwrap().len(), 2);
    assert_eq!(table["rows"][0][1], "Northwind Energy");
    assert_eq!(outcome, "shown");

    // The follow-up: the model has its own earlier plan and the one word
    // from the box, not the result.
    let before = [
        json!({ "person": question }),
        json!({ "show": { "rows": plan.rows_sql, "totals": plan.totals_sql, "caption": plan.caption } }),
        json!({ "box": outcome }),
    ];
    let plan = model.turn(&shape, &before, "And in December?");
    let (table, caption, _) = show(&agent, &plan).await;
    assert_eq!(caption, "You paid 102.75 in 1 payments.");
    assert_eq!(table["rows"], json!([["2026-12-05 12:00:00", "Northwind Energy", -102.75]]));

    // Nothing from a row is in what the model was sent: no name, account,
    // amount, day, key or total.
    assert_eq!(model.seen.len(), 2);
    let sent = model.seen.join("\n");
    for value in [
        "Northwind",
        "Greengrocer",
        "NL00FAKE",
        "84.5",
        "91.25",
        "12.4",
        "102.75",
        "175.75",
        "2026-11-04",
        "2026-11-27",
        "2026-11-09",
        "2026-12-05",
        "f1",
        "f4",
    ] {
        assert!(!sent.contains(value), "{value} went to the model: {sent}");
    }
    // What did go, and is meant to: field names and the category list.
    assert!(sent.contains("counterparty (text)") && sent.contains("groceries"), "{sent}");

    // A plan cannot change anything or read outside the person's types.
    for sql in ["DELETE FROM \"transaction\"", "SELECT * FROM meta"] {
        agent.refused("query", json!({ "sql": sql })).await;
    }
}
