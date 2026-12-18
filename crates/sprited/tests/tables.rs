//! Tables: an assistant the person lets makes a table, fills it, and
//! asks it in SQL. A question can read the person's types as tables and
//! nothing else in the store, and can change nothing. Rows can also be
//! handed to the box as a file, to move them from another program.

use std::time::Duration;

use serde_json::{Value, json};
use sprite_proto::*;
use sprite_testkit::*;

const SPRITED: &str = env!("CARGO_BIN_EXE_sprited");

#[tokio::test(flavor = "multi_thread")]
async fn a_table_is_made_filled_and_asked() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    let sprite = BoxProc::start(SPRITED, &data).await;
    let phone = Phone::claim(sprite.addr, &sprite.claim_link(), "Noor").await;
    let info: Info = phone.http.get(format!("{}/v1/info", phone.base)).send().await.unwrap().json().await.unwrap();
    let grants = vec![
        Grant {
            kind: "transaction".into(),
            access: "write".into(),
        },
        Grant {
            kind: "note".into(),
            access: "write".into(),
        },
    ];
    let created: AgentCreated = phone.post("/v1/agents", NewAgent { name: "claude".into(), grants }).await;
    let agent = Agent::connect(sprite.addr, &info.cert_pem, &created.token).await;

    // A table is made only where the person lets it be, under a name that is free.
    let columns = json!([{ "name": "amount", "type": "number" }, { "name": "counterparty", "type": "text" }]);
    let said = agent.refused("table_define", json!({ "name": "book", "columns": columns })).await;
    assert!(said.contains("not let you keep tables"), "{said}");
    let said = agent.refused("table_define", json!({ "name": "note", "columns": columns })).await;
    assert!(said.contains("already a type"), "{said}");
    let said = agent
        .refused(
            "table_define",
            json!({ "name": "transaction", "columns": [{ "name": "title", "type": "text" }] }),
        )
        .await;
    assert!(said.contains("cannot be a column"), "{said}");
    let made = agent
        .call(
            "table_define",
            json!({ "name": "transaction", "about": "A payment in or out.", "columns": columns }),
        )
        .await;
    assert_eq!((made["table"].as_str(), made["rows"].as_u64()), (Some("transaction"), Some(0)));

    // Rows go in by key; the same key again changes the row.
    let rows = json!([
        { "key": "a1", "at": "2026-11-03", "title": "Greengrocer", "amount": -12.5, "counterparty": "Greengrocer" },
        { "key": "a2", "at": "2026-11-20", "title": "Greengrocer", "amount": "-7.25", "counterparty": "Greengrocer" },
        { "key": "a3", "at": "2026-12-01", "title": "Salary", "amount": 2000, "counterparty": "Work" },
    ]);
    let put = agent.call("table_put", json!({ "table": "transaction", "rows": rows })).await;
    assert_eq!((put["added"].as_u64(), put["changed"].as_u64()), (Some(3), Some(0)));
    let put = agent
        .call("table_put", json!({ "table": "transaction", "rows": [{ "key": "a1", "amount": -13 }] }))
        .await;
    assert_eq!(
        (put["added"].as_u64(), put["changed"].as_u64(), put["rows"].as_u64()),
        (Some(0), Some(1), Some(3))
    );
    let said = agent
        .refused("table_put", json!({ "table": "transaction", "rows": [{ "key": "a4", "shop": "x" }] }))
        .await;
    assert!(said.contains("no column `shop`"), "{said}");

    // The table is in the schema with its columns, and answers in SQL.
    let schema = agent.call("schema", json!({})).await;
    let listed = schema["types"].as_array().unwrap().iter().find(|t| t["type"] == "transaction").unwrap().clone();
    assert_eq!(listed["columns"], json!(["id", "title", "at", "amount (number)", "counterparty (text)", "key"]));
    let sql = "SELECT counterparty, count(*) AS n, sum(amount) AS total FROM \"transaction\" WHERE at >= '2026-11-01' GROUP BY counterparty ORDER BY total";
    let answer = agent.call("query", json!({ "sql": sql })).await;
    assert_eq!(answer["columns"], json!(["counterparty", "n", "total"]));
    assert_eq!(answer["rows"], json!([["Greengrocer", 2, -20.25], ["Work", 1, 2000.0]]));
    let answer = agent
        .call("query", json!({ "sql": "SELECT title, at FROM \"transaction\" WHERE title = 'Salary'" }))
        .await;
    assert_eq!(answer["rows"], json!([["Salary", "2026-12-01 12:00:00"]]));

    // What the person writes themselves is a table too.
    agent.call("save", json!({ "type": "note", "title": "Shopping" })).await;
    let answer = agent.call("query", json!({ "sql": "SELECT title FROM note" })).await;
    assert_eq!(answer["rows"], json!([["Shopping"]]));

    // Nothing else in the store can be read, and nothing changed.
    for sql in [
        "SELECT * FROM meta",
        "SELECT payload FROM items",
        "SELECT name FROM sqlite_master",
        "SELECT * FROM task",
        "DELETE FROM \"transaction\"",
        "UPDATE items SET title = ''",
        "PRAGMA table_info(items)",
        "ATTACH DATABASE '/tmp/x.db' AS x",
    ] {
        let said = agent.refused("query", json!({ "sql": sql })).await;
        assert!(!said.is_empty(), "{sql}");
    }
    let answer = agent.call("query", json!({ "sql": "SELECT count(*) FROM \"transaction\"" })).await;
    assert_eq!(answer["rows"], json!([[3]]));
    // A question that would never end is stopped.
    let endless = "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n) SELECT count(*) FROM n";
    let said = agent.refused("query", json!({ "sql": endless })).await;
    assert!(said.contains("took too long"), "{said}");

    // Rows handed over as a file land in the table and the file goes.
    std::fs::create_dir_all(data.join("import")).unwrap();
    let file = data.join("import/rows.json");
    let moved = json!({
        "table": "transaction",
        "columns": [{ "name": "amount", "type": "number" }, { "name": "bank", "type": "text" }],
        "rows": [
            { "key": "a3", "bank": "A bank" },
            { "key": "b1", "at": "2026-12-02", "title": "Baker", "amount": -3.1, "bank": "A bank" },
        ],
    });
    std::fs::write(&file, moved.to_string()).unwrap();
    for _ in 0..600 {
        if !file.exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(!file.exists(), "the file was not taken");
    let answer: Value = agent
        .call(
            "query",
            json!({ "sql": "SELECT title, amount, bank FROM \"transaction\" WHERE bank IS NOT NULL ORDER BY at" }),
        )
        .await;
    assert_eq!(answer["rows"], json!([["Salary", 2000.0, "A bank"], ["Baker", -3.1, "A bank"]]));
}
