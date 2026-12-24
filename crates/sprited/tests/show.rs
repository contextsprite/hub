//! The proof for docs/show-without-reading.md, over the whole exchange:
//! in a conversation the model asks for the shape of the data, writes a
//! query and a caption, and the box runs the query and fills a card for
//! the app. Everything the box sends to the model is kept here, and no
//! value of any row is in it: not in a tool's answer, not in the value
//! lists, not in what is recalled in later turns; for a hit, a miss, a
//! query that is wrong and a model that keeps trying. The model is a
//! stand-in, and the fixture is made up.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::{Json, Router, extract::State, routing::get, routing::post};

use serde_json::{Value, json};
use sprite_proto::*;
use sprite_testkit::*;

const SPRITED: &str = env!("CARGO_BIN_EXE_sprited");

type Sent = Arc<Mutex<Vec<Value>>>;

fn uses(name: &str, input: Value) -> Value {
    json!({ "stop_reason": "tool_use", "content": [
        { "type": "text", "text": "Looking that up" },
        { "type": "tool_use", "id": "use_1", "name": name, "input": input }] })
}

fn says(text: &str) -> Value {
    json!({ "stop_reason": "end_turn", "content": [{ "type": "text", "text": text }] })
}

/// The `show` call for one month of one category.
fn plan(category: &str, from: &str, to: &str) -> Value {
    let filter = format!("category = '{category}' AND at >= '{from}' AND at < '{to}'");
    json!({
        "title": format!("{category}, from {from}"),
        "rows": format!("SELECT at, title, amount FROM \"transaction\" WHERE {filter} ORDER BY at"),
        "totals": format!("SELECT round(-sum(amount), 2) AS paid, count(*) AS n FROM \"transaction\" WHERE {filter}"),
        "caption": "You paid {paid} in {n} payments.",
    })
}

/// A stand-in for the model. It keeps every request it was sent, and
/// answers by what the person said last and what the box said back.
async fn model(sent: Sent) -> std::net::SocketAddr {
    let app = Router::new()
        .route("/v1/models/{id}", get(|| async { Json(json!({ "id": "a-model" })) }))
        .route(
            "/v1/messages",
            post(|State(sent): State<Sent>, Json(body): Json<Value>| async move {
                sent.lock().unwrap().push(body.clone());
                let messages = body["messages"].as_array().cloned().unwrap_or_default();
                let said = messages.iter().rev().find(|m| m["role"] == "user" && m["content"].is_string());
                let said = said.and_then(|m| m["content"].as_str()).unwrap_or("").to_string();
                // What the box gave for the last tool, if this turn follows one.
                let back = messages.last().and_then(|m| m["content"][0]["content"].as_str()).map(str::to_string);
                // How many tools this question has used so far.
                let used = messages.iter().rev().take_while(|m| !m["content"].is_string()).filter(|m| m["role"] == "assistant").count();
                Json(match (said.as_str(), back.as_deref()) {
("find fixes",None)=>uses("search",json!({"types":["location"]})),
("read fixes",None)=>uses("query",json!({"sql":"WITH fixes AS (SELECT title FROM location) SELECT * FROM fixes"})),
("display fixes",None)=>uses("show",json!({"title":"Visits","rows":"SELECT title FROM location"})),
(q,None) if q.starts_with("fetch ")=>uses("get",json!({"id":q.trim_start_matches("fetch ")})),
                    (q, None) if q.contains("in November") => uses("shape", json!({})),
                    (q, Some(shape)) if q.contains("in November") && used == 1 => {
                        // It writes the query from the shape: the column and the category are in it.
                        assert!(shape.contains("amount (number)") && shape.contains("\"energy\""), "{shape}");
                        uses("show", plan("energy", "2026-11-01", "2026-12-01"))
                    }
                    (q, None) if q.contains("in December") => {
                        // Its own earlier call is recalled to it, not the card.
                        assert!(body.to_string().contains("Your call was:") && body.to_string().contains("2026-11-01"), "{body}");
                        uses("show", plan("energy", "2026-12-01", "2027-01-01"))
                    }
                    (q, None) if q.contains("water") => uses("show", plan("water", "2026-11-01", "2026-12-01")),
                    (q, None) if q.contains("misspelt") => uses("show", json!({ "title": "Energy", "rows": "SELECT at, title, amout FROM \"transaction\"" })),
                    (q, None) if q.contains("two rows") => uses(
                        "show",
                        json!({ "title": "Energy", "rows": "SELECT title FROM \"transaction\"", "totals": "SELECT category, count(*) FROM \"transaction\" GROUP BY category" }),
                    ),
                    // A row's text used as a JSON path: SQLite quotes it in what it says is wrong.
                    (q, None) if q.contains("as a path") => uses(
                        "show",
                        json!({ "title": "Energy", "rows": "SELECT json_extract('{}', title) FROM \"transaction\" WHERE category = 'energy'" }),
                    ),
                    (q, None) if q.contains("path in the totals") => uses(
                        "show",
                        json!({ "title": "Energy", "rows": "SELECT title FROM \"transaction\"", "totals": "SELECT max(json_extract('{}', counterparty)) AS m FROM \"transaction\"" }),
                    ),
                    // It guesses at a name until the box stops it.
                    (q, back) if q.contains("keep trying") && !back.is_some_and(|b| b.contains("the most")) => uses(
                        "show",
                        json!({ "title": "Guess", "rows": format!("SELECT title FROM \"transaction\" WHERE title LIKE 'Guess{used}%'") }),
                    ),
                    (q, None) if q.contains("Why") => uses("show", plan("energy", "2026-12-01", "2027-01-01")),
                    (q, Some("shown")) if q.contains("Why") => uses("query", json!({ "sql": "SELECT title, amount FROM \"transaction\" WHERE category = 'energy'" })),
                    (_, Some("shown")) => says("Here is what went to energy."),
                    (_, Some("nothing matched")) => says("I found nothing for that."),
                    (_, Some(back)) if back.contains("the most") => says("I could not find it."),
                    (_, Some(back)) if back.contains("failed while it ran") => says("My query failed."),
                    (_, Some(back)) if back.contains("no such column: amout") || back.contains("exactly one row") => says("My query was wrong."),
                    (_, Some(_)) => says("It was higher."),
                    (_, None) => says("Hello."),
                })
            }),
        )
        .with_state(sent);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    addr
}

async fn say(phone: &Phone, text: &str) -> ChatMessage {
    let _: Chat = phone.post("/v1/chat", json!({ "text": text })).await;
    for _ in 0..400 {
        let chat: Chat = phone.get("/v1/chat").await;
        let last = chat.messages.last().unwrap().clone();
        if last.from == "sprite" && last.state != "thinking" {
            return last;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("no answer to {text:?}");
}

/// All the model is told of a query that failed over the rows.
fn sprited_failed() -> &'static str {
    "the query failed while it ran; why is not told, as that could quote a row. Check each function and what it is given."
}

/// What of the fixture's rows must never reach the model: names,
/// accounts, amounts, days, keys, totals, as kept and as the box writes them.
const ROW_VALUES: [&str; 22] = [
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
    "4 Nov",
    "27 Nov",
    "5 Dec",
    "fixkey",
    "long delay",
    "2 payments",
    "1 payments",
    "more are not shown",
    "\"n\"",
    "itm_",
];

#[tokio::test(flavor = "multi_thread")]
async fn the_box_answers_and_no_row_goes_to_the_model() {
    let dir = tempfile::tempdir().unwrap();
    let sent: Sent = Default::default();
    let addr = model(sent.clone()).await;
    let env = [("SPRITE_MODEL_URL", format!("http://{addr}"))];
    let sprite = BoxProc::start_with(SPRITED, &dir.path().join("data"), &env).await;
    let phone = Phone::claim(sprite.addr, &sprite.claim_link(), "Noor").await;
    assert_eq!(phone.send("PUT", "/v1/model", Some(json!({ "key": "a-key" }))).await.0, 200);
    let info: Info = phone.http.get(format!("{}/v1/info", phone.base)).send().await.unwrap().json().await.unwrap();
    let grants = vec![Grant {
        kind: "transaction".into(),
        access: "write".into(),
    }];
    let created: AgentCreated = phone.post("/v1/agents", NewAgent { name: "show".into(), grants }).await;
    let agent = Agent::connect(sprite.addr, &info.cert_pem, &created.token).await;

    // `category` is a kind with few short values: it may be listed.
    // `state` is one too, but a value of it is long: it is not.
    let columns = json!([
        { "name": "amount", "type": "number" }, { "name": "counterparty", "type": "text" },
        { "name": "category", "type": "text" }, { "name": "state", "type": "text" }]);
    agent
        .call(
            "table_define",
            json!({ "name": "transaction", "about": "A payment in or out.", "columns": columns }),
        )
        .await;
    let rows = json!([
        { "key": "fixkey1", "at": "2026-11-04", "title": "Northwind Energy", "amount": -84.5, "counterparty": "NL00FAKE0123456789", "category": "energy", "state": "booked after a long delay at the bank" },
        { "key": "fixkey2", "at": "2026-11-27", "title": "Northwind Energy", "amount": -91.25, "counterparty": "NL00FAKE0123456789", "category": "energy" },
        { "key": "fixkey3", "at": "2026-11-09", "title": "Corner Greengrocer", "amount": -12.4, "counterparty": "NL00FAKE0987654321", "category": "groceries" },
        { "key": "fixkey4", "at": "2026-12-05", "title": "Northwind Energy", "amount": -102.75, "counterparty": "NL00FAKE0123456789", "category": "energy" },
    ]);
    agent.call("table_put", json!({ "table": "transaction", "rows": rows })).await;

    // ---- a hit: the card is filled by the box, the model gets one word ----
    let answer = say(&phone, "What did I pay the energy company in November?").await;
    assert_eq!(
        (answer.text.as_str(), answer.steps.clone()),
        ("Here is what went to energy.", vec!["shape".to_string(), "show".to_string()])
    );
    assert_eq!(answer.cards.len(), 1);
    let card = &answer.cards[0];
    assert_eq!(card.headline, "You paid 175.75 in 2 payments.");
    let lines = &card.sections[0].rows;
    assert_eq!(lines.len(), 2);
    assert!(lines[0].lead.starts_with("4 Nov") && lines[1].lead.starts_with("27 Nov"), "{lines:?}");
    assert_eq!(
        (lines[0].title.as_str(), lines[0].figure.as_str(), lines[0].detail.as_str()),
        ("Northwind Energy", "-84.50", "")
    );
    // What the model got back for the `show`.
    let after = sent.lock().unwrap().last().cloned().unwrap();
    assert_eq!(after["messages"].as_array().unwrap().last().unwrap()["content"][0]["content"], "shown");

    // ---- the follow-up: it has its own earlier call, not the result ----
    let answer = say(&phone, "And in December?").await;
    assert_eq!(answer.steps, ["show"]);
    assert_eq!(answer.cards[0].headline, "You paid 102.75 in 1 payments.");
    assert_eq!(
        (answer.cards[0].sections[0].rows.len(), answer.cards[0].sections[0].rows[0].figure.as_str()),
        (1, "-102.75")
    );

    // ---- a miss: no card, and the model is told only that ----
    let answer = say(&phone, "And what went to water?").await;
    assert_eq!((answer.text.as_str(), answer.cards.len()), ("I found nothing for that.", 0));

    // ---- a query that is wrong: what is wrong with it, and no card ----
    let answer = say(&phone, "Show energy with a misspelt column").await;
    assert_eq!((answer.text.as_str(), answer.cards.len()), ("My query was wrong.", 0));
    let answer = say(&phone, "Show energy with two rows of totals").await;
    assert_eq!((answer.text.as_str(), answer.cards.len()), ("My query was wrong.", 0));

    // ---- a query that fails over the rows: SQLite would quote the row, the box does not ----
    for (text, part) in [
        ("Show energy with the title as a path", "`rows`"),
        ("Show energy with a path in the totals", "`totals`"),
    ] {
        let answer = say(&phone, text).await;
        assert_eq!((answer.text.as_str(), answer.cards.len()), ("My query failed.", 0));
        let failed = sent.lock().unwrap().last().cloned().unwrap();
        let failed = failed["messages"].as_array().unwrap().last().unwrap()["content"][0].clone();
        assert_eq!(
            (failed["is_error"].clone(), failed["content"].as_str().unwrap()),
            (json!(true), format!("{part}: {}", sprited_failed()).as_str()),
        );
    }
    // The same query through `query`, which may read rows, says it as before.
    let said = agent
        .refused("query", json!({ "sql": "SELECT json_extract('{}', title) FROM \"transaction\"" }))
        .await;
    assert!(said.contains("Northwind"), "{said}");

    // ---- at most three for one question: the fourth is not run ----
    let answer = say(&phone, "Find it, keep trying").await;
    assert_eq!((answer.text.as_str(), answer.steps.len(), answer.cards.len()), ("I could not find it.", 4, 0));
    let refused = sent.lock().unwrap().last().cloned().unwrap();
    let refused = refused["messages"].as_array().unwrap().last().unwrap()["content"][0].clone();
    assert!(
        refused["is_error"] == true && refused["content"].as_str().unwrap().contains("the most"),
        "{refused}"
    );

    // Nothing from a row is in anything the model was sent, in any of
    // the requests so far: the system prompt, the tools, the shape, the
    // tools' answers and the earlier turns as they are recalled.
    let all = sent.lock().unwrap().clone();
    assert!(all.len() >= 18, "{}", all.len());
    let whole = all.iter().map(Value::to_string).collect::<Vec<_>>().join("\n");
    for value in ROW_VALUES {
        assert!(!whole.contains(value), "{value} went to the model");
    }
    // What did go, and is meant to: column names and kinds, what the type
    // is about, and the category list. No counts of rows.
    for meant in ["counterparty (text)", "A payment in or out.", "\\\"groceries\\\"", "\\\"values\\\""] {
        assert!(whole.contains(meant), "{meant} did not go to the model");
    }
    let shape = all[1]["messages"].as_array().unwrap().last().unwrap()["content"][0]["content"]
        .as_str()
        .unwrap()
        .to_string();
    let shape: Value = serde_json::from_str(&shape).unwrap();
    let listed = shape["types"].as_array().unwrap().iter().find(|t| t["type"] == "transaction").unwrap();
    assert_eq!(listed["values"], json!({ "category": ["energy", "groceries"] }));
    assert!(
        shape["types"]
            .as_array()
            .unwrap()
            .iter()
            .all(|t| t.get("count").is_none() && t.get("source").is_none()),
        "{shape}"
    );

    // ---- a question that needs the rows read goes on to `query`, as before ----
    let answer = say(&phone, "Why was energy higher in December?").await;
    assert_eq!(
        (answer.text.as_str(), answer.steps.clone()),
        ("It was higher.", vec!["show".to_string(), "query".to_string()])
    );
    // That path does send rows: the check above would have seen them.
    assert!(sent.lock().unwrap().last().unwrap().to_string().contains("Northwind"));

    // ---- the trial's counts: how each question went, and nothing of the rows ----
    let counts: Value = phone.get("/v1/model/show-trial").await;
    let went = |show: &str, read: bool| {
        counts
            .as_array()
            .unwrap()
            .iter()
            .filter(|c| c["show"] == show && c["read"] == read)
            .map(|c| c["questions"].as_i64().unwrap())
            .sum::<i64>()
    };
    assert_eq!(
        (went("shown", false), went("nothing", false), went("error", false), went("shown", true)),
        (2, 2, 4, 1),
        "{counts}"
    );
    for value in ROW_VALUES {
        assert!(!counts.to_string().contains(value), "{value} is in the counts");
    }

    // A plan cannot change anything or read outside the person's types.
    for sql in ["DELETE FROM \"transaction\"", "SELECT * FROM meta"] {
        agent.refused("query", json!({ "sql": sql })).await;
    }
}

fn connectors(dir: &std::path::Path) -> String {
    let from = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/connectors");
    std::fs::create_dir_all(dir).unwrap();
    for file in ["location.wasm", "location.json"] {
        std::fs::copy(from.join(file), dir.join(file)).expect("fetch the plugins first: scripts/fetch-plugins.sh");
    }
    dir.to_str().unwrap().to_string()
}

#[tokio::test(flavor = "multi_thread")]
async fn private_reads_wait_for_one_signed_answer() {
    let dir = tempfile::tempdir().unwrap();
    let sent: Sent = Default::default();
    let addr = model(sent.clone()).await;
    let env = [
        ("SPRITE_MODEL_URL", format!("http://{addr}")),
        ("SPRITE_CONNECTORS", connectors(&dir.path().join("plugins"))),
    ];
    let sprite = BoxProc::start_with(SPRITED, &dir.path().join("data"), &env).await;
    let phone = Phone::claim(sprite.addr, &sprite.claim_link(), "Noor").await;
    assert_eq!(phone.send("PUT", "/v1/model", Some(json!({"key":"a-key"}))).await.0, 200);
    let src: SourceInfo = phone.post("/v1/sources", json!({"connector":"location","name":"Travel","settings":{}})).await;
    assert!(!src.privacy);
    let path = format!("/v1/sources/{}", src.id);
    assert_eq!(
        phone
            .send(
                "POST",
                &format!("{path}/items"),
                Some(json!({"kind":"location","items":[{"id":"fix","at":1790000000,"title":"Hidden Plaza","fields":{"arrived":"Plaza"}}]}))
            )
            .await
            .0,
        200
    );
    say(&phone, "find fixes").await;
    let body = sent.lock().unwrap().pop().unwrap();
    let data: Value = serde_json::from_str(body["messages"].as_array().unwrap().last().unwrap()["content"][0]["content"].as_str().unwrap()).unwrap();
    let fetch = format!("fetch {}", data["results"][0]["id"].as_str().unwrap());
    sent.lock().unwrap().clear();
    let updated: SourceInfo = phone.post(&path, json!({"privacy":true})).await;
    assert!(updated.privacy && phone.get::<SourceInfo>(&path).await.privacy);
    assert_eq!(phone.send("POST", "/v1/rounds/now", Some(json!({}))).await.0, 400);
    assert!(sent.lock().unwrap().is_empty());
    assert!(say(&phone, "display fixes").await.cards[0].sections[0].rows[0].title.contains("Hidden Plaza"));
    for (question, send) in [("read fixes", false), ("find fixes", false), (fetch.as_str(), true), ("read fixes", false)] {
        let answering = say(&phone, question);
        let decide = async {
            for _ in 0..200 {
                let chat: Chat = phone.get("/v1/chat").await;
                let m = chat.messages.last().unwrap();
                if let Some(q) = &m.privacy {
                    assert!(q.text.contains("about 1") && q.text.contains("Travel"));
                    assert!(!format!("{:?}", sent.lock().unwrap()).contains("Hidden Plaza"));
                    let url = format!("/v1/chat/privacy/{}", m.seq);
                    let answer = json!({"id":q.id,"send":send});
                    assert_eq!(phone.send("POST", &url, Some(answer.clone())).await.0, 200);
                    assert_eq!(phone.send("POST", &url, Some(answer)).await.0, 409);
                    return;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            panic!("no privacy question for {question}");
        };
        let (reply, ()) = tokio::join!(answering, decide);
        assert_eq!(format!("{:?}", reply.cards).contains("Hidden Plaza"), !send);
        let mut log = sent.lock().unwrap();
        assert_eq!(format!("{log:?}").contains("Hidden Plaza"), send);
        log.clear();
    }

    let wf: WorkflowInfo = phone
        .post(
            "/v1/workflows",
            json!({
            "name":"Private visit","events":{"ARRIVE":{"item":"location","judge":"A visit?"}},
            "start":{"on":["ARRIVE"]},"initial":"VISIT","states":{"VISIT":{"entry":[{"tell":"Visit"}],"always":[{"target":"END"}]},"END":{"final":true}}
            }),
        )
        .await;
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
    assert_eq!(
        phone
            .send(
                "POST",
                &format!("{path}/items"),
                Some(json!({"kind":"location","items":[{"id":"second","at":now,"title":"Hidden Plaza","fields":{"arrived":"Plaza"}}]}))
            )
            .await
            .0,
        200
    );
    let mut failed = false;
    for _ in 0..100 {
        let state: WorkflowInfo = phone.get(&format!("/v1/workflows/{}", wf.id)).await;
        if state
            .recent
            .iter()
            .any(|r| r.outcome == "failed" && r.steps.iter().any(|s| s.text.contains("source privacy")))
        {
            failed = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(failed && sent.lock().unwrap().is_empty());
    assert_eq!(phone.get::<Value>("/v1/model/privacy-trial").await, json!({"asked":4,"send":1,"show":3}));
}
