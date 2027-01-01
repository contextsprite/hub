//! Bills, from the mail to a reminder: with a model key, the box reads a
//! bill out of a mail and keeps it as a record; the record starts its
//! reminders and shows on the dashboard; "paid" closes it. Without a key
//! none of it can be switched on. The model and the mail server are
//! stand-ins.
//!
//! Fetch the plugins first: scripts/fetch-plugins.sh

use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::{Json, Router, extract::State, http::HeaderMap, http::StatusCode, routing::get, routing::post};
use serde_json::{Value, json};
use sprite_proto::*;
use sprite_testkit::*;
use sprite_wasm::standin::MailServer;

const SPRITED: &str = env!("CARGO_BIN_EXE_sprited");
const FROM_MAIL: &str = include_str!("../../../../workflows/bills-from-mail.json");
const REMINDERS: &str = include_str!("../../../../workflows/bill-reminders.json");
const USER: &str = "noor@example.org";
const PASSWORD: &str = "app-password-for-tests";

fn connectors(dir: &std::path::Path) -> String {
    let from = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/connectors");
    std::fs::create_dir_all(dir).unwrap();
    for file in ["mail.wasm", "mail.json"] {
        std::fs::copy(from.join(file), dir.join(file)).expect("fetch the plugins first: scripts/fetch-plugins.sh");
    }
    dir.to_str().unwrap().to_string()
}

fn mail(from: &str, subject: &str, body: &str) -> String {
    format!(
        "From: {from} <someone@example.org>\r\nTo: Noor <{USER}>\r\nSubject: {subject}\r\nDate: {}\r\nMessage-ID: <{}@example.org>\r\nMIME-Version: 1.0\r\nContent-Type: text/plain; charset=utf-8\r\n\r\n{body}\r\n",
        chrono::Utc::now().to_rfc2822(),
        subject.to_lowercase().replace(' ', "-")
    )
}

type Asked = Arc<Mutex<Vec<Value>>>;

/// A model: it knows one good key, calls anything from a shop an
/// advertisement, and reads the water bill as it is written.
async fn model(asked: Asked, due: String) -> std::net::SocketAddr {
    let good = |headers: &HeaderMap| headers.get("x-api-key").is_some_and(|k| k == "a-good-key");
    let app = Router::new()
        .route(
            "/v1/models/{id}",
            get(move |headers: HeaderMap| async move { if good(&headers) { Ok(Json(json!({ "id": "a-model" }))) } else { Err(StatusCode::UNAUTHORIZED) } }),
        )
        .route(
            "/v1/messages",
            post(move |State(asked): State<Asked>, headers: HeaderMap, Json(body): Json<Value>| {
                let due = due.clone();
                async move {
                    if !good(&headers) {
                        return Err(StatusCode::UNAUTHORIZED);
                    }
                    let prompt = body["messages"][0]["content"].as_str().unwrap_or("").to_string();
                    if !names_a_conversation(&body) {
                        asked.lock().unwrap().push(body.clone());
                    }
                    let answer = if prompt.contains("The Shop") {
                        json!({ "fits": false, "payee": null, "amount": null, "currency": null, "due": null, "reference": null, "link": null, "collected": null })
                    } else {
                        json!({ "fits": true, "payee": "Waterworks", "amount": 41.5, "currency": "EUR", "due": due, "reference": "W-2231", "link": null, "collected": "no" })
                    };
                    Ok(Json(json!({ "stop_reason": "end_turn", "content": [{ "type": "thinking", "thinking": "" }, { "type": "text", "text": answer.to_string() }] })))
                }
            }),
        )
        .with_state(asked);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    addr
}

async fn until<T, F: AsyncFnMut() -> T>(what: &str, mut ask: F, done: impl Fn(&T) -> bool) -> T {
    for _ in 0..400 {
        let answer = ask().await;
        if done(&answer) {
            return answer;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("waited 40 seconds for {what}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_bill_in_the_mail_becomes_a_record_a_card_and_a_reminder() {
    let dir = tempfile::tempdir().unwrap();
    let asked: Asked = Default::default();
    // Due the day after tomorrow: the reminder three days ahead is already owed.
    let due = (chrono::Utc::now().date_naive() + chrono::Duration::days(2)).format("%Y-%m-%d").to_string();
    let model = model(asked.clone(), due.clone()).await;
    let server = MailServer::start(USER, PASSWORD, &[]).await;
    let env = [
        ("SPRITE_CONNECTORS", connectors(&dir.path().join("connectors"))),
        ("SPRITE_TEST_PLAIN_CONNECTIONS", "1".to_string()),
        ("SPRITE_MODEL_URL", format!("http://{model}")),
    ];
    let sprite = BoxProc::start_with(SPRITED, &dir.path().join("data"), &env).await;
    let phone = Phone::claim(sprite.addr, &sprite.claim_link(), "Noor").await;
    assert_eq!(phone.send("PUT", "/v1/zone", Some(json!({ "utc_offset_min": 0 }))).await.0, 200);
    let post: SourceInfo = phone
        .post(
            "/v1/sources",
            json!({ "connector": "mail", "settings": { "user": USER, "password": PASSWORD, "imap_host": "127.0.0.1", "imap_port": server.imap_port.to_string(), "smtp_host": "127.0.0.1", "smtp_port": server.smtp_port.to_string(), "name": "Noor" } }),
        )
        .await;

    // No key: it says what is missing and where to give it.
    let info: ModelInfo = phone.get("/v1/model").await;
    assert!(!info.set && info.link.starts_with("https://"));
    let from_mail: Value = serde_json::from_str(FROM_MAIL).unwrap();
    let (status, said) = phone.send("POST", "/v1/workflows", Some(from_mail.clone())).await;
    assert_eq!(status, 400);
    assert!(said["error"].as_str().unwrap().contains("no model key yet"), "{said}");
    // A key the service does not know is not kept.
    let (status, said) = phone.send("PUT", "/v1/model", Some(json!({ "key": "a-wrong-key" }))).await;
    assert_eq!(status, 400);
    assert!(said["error"].as_str().unwrap().contains("does not accept this key"), "{said}");
    let (status, info) = phone.send("PUT", "/v1/model", Some(json!({ "key": "a-good-key" }))).await;
    assert_eq!((status, &info["set"]), (200, &json!(true)));
    assert!(!info.to_string().contains("a-good-key"));

    let reading: WorkflowInfo = phone.post("/v1/workflows", from_mail).await;
    let reminding: WorkflowInfo = phone.post("/v1/workflows", serde_json::from_str::<Value>(REMINDERS).unwrap()).await;

    let inbox = &server.mailbox;
    inbox.deliver(&mail("Samira Haddad", "Dinner on Friday", "Shall we?"));
    inbox.deliver(&mail("The Shop", "Your invoice could be lower", "Switch today and save."));
    inbox.deliver(&mail(
        "Waterworks",
        "Factuur W-2231",
        "Te betalen: EUR 41,50, binnen 14 dagen. Factuurnummer W-2231.",
    ));
    until(
        "the mail",
        async || phone.get::<SourceInfo>(&format!("/v1/sources/{}", post.id)).await,
        |s| s.items >= 3,
    )
    .await;

    // The bill is on the dashboard, and its reminder came.
    let cards = until("the card", async || phone.get::<Vec<Card>>("/v1/cards").await, |c| !c.is_empty()).await;
    assert_eq!((cards[0].name.as_str(), cards[0].headline.as_str()), ("Bills", "1 to pay"));
    assert!(cards[0].text.starts_with("- Waterworks: 41.5 EUR, by "), "{}", cards[0].text);
    let notices = until("the reminder", async || phone.get::<Vec<Notice>>("/v1/notices").await, |n| !n.is_empty()).await;
    assert_eq!(notices[0].title, "To pay in 3 days: Waterworks: 41.5 EUR");
    assert_eq!(notices[0].choices, ["paid", "hide"]);
    // Nobody by that address sent a bill before, which is worth a look.
    assert!(
        notices[0].text.contains("Their reference is W-2231.") && notices[0].text.contains("the first bill I have from someone@example.org"),
        "{}",
        notices[0].text
    );

    // The model was asked about the two that looked like bills, not the dinner.
    let asked = asked.lock().unwrap().clone();
    assert_eq!(asked.len(), 2, "{asked:?}");
    assert!(
        asked
            .iter()
            .all(|a| a["output_config"]["format"]["type"] == "json_schema" && a["model"] == "claude-opus-5-5")
    );
    assert!(
        asked
            .iter()
            .any(|a| a["messages"][0]["content"].as_str().unwrap().contains("Te betalen: EUR 41,50"))
    );
    // What was sent to it is in the access log, word for word.
    let log: Vec<AccessEntry> = phone.get("/v1/access_log").await;
    let entry = log.iter().find(|e| e.agent == "claude-opus-5-5").expect("the model's entry");
    assert_eq!(entry.tool, format!("workflow:{}", reading.id));
    let sent: AccessSent = phone.get(&format!("/v1/access_log/{}", entry.id)).await;
    assert!(
        sent.sent.contains("Factuurnummer W-2231") || sent.sent.contains("Switch today"),
        "{}",
        sent.sent
    );
    // The shop's was started and set aside.
    let reading: WorkflowInfo = phone.get(&format!("/v1/workflows/{}", reading.id)).await;
    let outcomes: Vec<&str> = reading.recent.iter().map(|r| r.outcome.as_str()).collect();
    assert!(outcomes.contains(&"skipped") && outcomes.contains(&"done"), "{outcomes:?}");

    // The app is told what kinds of record there are to share.
    let kinds: Vec<RecordKind> = phone.get("/v1/records").await;
    assert_eq!(kinds.len(), 1);
    assert_eq!((kinds[0].kind.as_str(), kinds[0].count), ("bill", 1));
    assert_eq!(kinds[0].kept_by, ["Bill reminders", "Bills from mail"]);

    // An assistant the bills are shared with finds it.
    let box_info: Info = phone.http.get(format!("{}/v1/info", phone.base)).send().await.unwrap().json().await.unwrap();
    let grants = vec![Grant {
        kind: "bill".into(),
        access: "read".into(),
    }];
    let created: AgentCreated = phone.post("/v1/agents", NewAgent { name: "claude".into(), grants }).await;
    let agent = Agent::connect(sprite.addr, &box_info.cert_pem, &created.token).await;
    let schema = agent.call("schema", json!({})).await;
    assert!(
        schema["types"].as_array().unwrap().iter().any(|t| t["type"] == "bill" && t["count"] == 1),
        "{schema}"
    );
    let found = agent.call("search", json!({ "query": "Waterworks" })).await;
    assert!(found.to_string().contains("Waterworks: 41.5 EUR"), "{found}");
    // It may write a workflow that starts on a bill: the person's workflows bring bills in.
    let proposed = agent
        .call(
            "workflow_propose",
            json!({ "workflow": {
                "name": "Say a bill came",
                "events": { "bill": { "item": "bill" } },
                "start": { "on": ["bill"] },
                "initial": "SAY",
                "states": { "SAY": { "entry": [{ "tell": "A bill came" }], "final": true } },
            } }),
        )
        .await;
    assert!(proposed["id"].as_str().is_some_and(|id| id.starts_with("wf_")), "{proposed}");

    // Paid: the record says so and the card is empty.
    let run = reminding.id.clone();
    let reminding: WorkflowInfo = phone.get(&format!("/v1/workflows/{run}")).await;
    let live = reminding.recent.iter().find(|r| r.ended_at == 0).expect("a reminder under way");
    let (status, _) = phone
        .send("POST", &format!("/v1/runs/{}/reply", live.id), Some(json!({ "word": "paid" })))
        .await;
    assert_eq!(status, 200);
    let cards = until(
        "the card to empty",
        async || phone.get::<Vec<Card>>("/v1/cards").await,
        |c| c[0].headline == "0 to pay",
    )
    .await;
    assert_eq!(cards[0].text.trim(), "Nothing to pay.");
    // Answered, so the reminder is done with: it no longer sits before the person.
    let left: Vec<Notice> = phone.get("/v1/notices").await;
    assert!(left.iter().all(|n| n.run.is_empty()), "{left:?}");

    // Taking the key away switches off what needs it, and only that.
    assert_eq!(phone.send("DELETE", "/v1/model", None).await.0, 200);
    let all: Vec<WorkflowInfo> = phone.get("/v1/workflows").await;
    let on = |name: &str| all.iter().find(|w| w.name == name).unwrap().enabled;
    assert!(!on("Bills from mail") && on("Bill reminders"));
}

/// Whoever runs the box can hand it the model key as a file, which is
/// tried, kept and removed; a wrong one is removed and not kept.
#[tokio::test(flavor = "multi_thread")]
async fn a_model_key_can_be_handed_over_as_a_file() {
    let dir = tempfile::tempdir().unwrap();
    let model = model(Default::default(), String::new()).await;
    let env = [("SPRITE_MODEL_URL", format!("http://{model}"))];
    let data = dir.path().join("data");
    let sprite = BoxProc::start_with(SPRITED, &data, &env).await;
    let phone = Phone::claim(sprite.addr, &sprite.claim_link(), "Noor").await;
    std::fs::create_dir_all(data.join("import")).unwrap();
    for (key, kept) in [("a-wrong-key", false), ("a-good-key", true)] {
        let file = data.join("import/model.json");
        std::fs::write(&file, json!({ "model_key": key }).to_string()).unwrap();
        until("the file to be taken", async || file.exists(), |there| !there).await;
        let info = until("the key to be tried", async || phone.get::<ModelInfo>("/v1/model").await, |i| i.set == kept).await;
        assert_eq!(info.set, kept);
    }
}

/// A workflow that keeps records of a kind at once: what it is, its key,
/// how many days from now, and its fields.
fn keep(name: &str, rows: &[(&str, &str, i64, Value)]) -> Value {
    let entry: Vec<Value> = rows
        .iter()
        .map(|(kind, key, days, fields)| {
            let day = (chrono::Utc::now() + chrono::Duration::days(*days)).format("%Y-%m-%d").to_string();
            json!({ "record": kind, "key": key, "title": key, "at": day, "fields": fields })
        })
        .collect();
    json!({ "name": name, "start": { "now": true }, "initial": "KEEP", "states": { "KEEP": { "entry": entry, "final": true } } })
}

/// A bill the bank shows as paid is not asked about, one paid later stops
/// being asked about, and one the person does not care about goes away.
#[tokio::test(flavor = "multi_thread")]
async fn a_bill_settles_by_its_payment_and_can_be_put_out_of_sight() {
    let dir = tempfile::tempdir().unwrap();
    let sprite = BoxProc::start(SPRITED, dir.path()).await;
    let phone = Phone::claim(sprite.addr, &sprite.claim_link(), "Noor").await;
    assert_eq!(phone.send("PUT", "/v1/zone", Some(json!({ "utc_offset_min": 0 }))).await.0, 200);
    let bill = |payee: &str, amount: f64| json!({ "payee": payee, "amount": amount, "currency": "EUR" });
    let paid = |to: &str, amount: f64| json!({ "counterparty": to, "amount": amount, "currency": "EUR" });
    let before = [
        ("transaction", "t1", -3, paid("VOLTAGE B.V. Amsterdam", -152.57)),
        // The same amount to somebody else, and another amount to the same company.
        ("transaction", "t2", -3, paid("Somebody", -41.5)),
        ("transaction", "t3", -3, paid("Waterworks", -40.0)),
    ];
    let _: WorkflowInfo = phone.post("/v1/workflows", keep("Before", &before)).await;
    // As shipped it looks for the payment every three hours; here once, when
    // what comes before it has been seen.
    let quick = REMINDERS
        .replace(r#""delay": "3h""#, r#""delay": "12s""#)
        .replace(r#""every": "3h""#, r#""every": "1m""#);
    let reminding: WorkflowInfo = phone.post("/v1/workflows", serde_json::from_str::<Value>(&quick).unwrap()).await;
    let bills = [
        ("bill", "Voltage bill", 2, bill("Voltage", 152.57)),
        ("bill", "Water bill", 2, bill("Waterworks", 41.5)),
        ("bill", "Phone bill", 2, bill("Phone company", 20.0)),
        ("bill", "Rent bill", 2, bill("Rental", 30.0)),
    ];
    let _: WorkflowInfo = phone.post("/v1/workflows", keep("Bills", &bills)).await;

    let on_mind = async |titles: &[&str]| {
        until(
            "what is on the Mind page",
            async || phone.get::<Mind>("/v1/mind").await.things,
            |things| {
                let mut lines: Vec<&str> = things.iter().map(|t| t.line.trim_start_matches("To pay in 3 days: ")).collect();
                lines.sort_unstable();
                lines == titles
            },
        )
        .await
    };
    let things = on_mind(&["Phone bill", "Rent bill", "Water bill"]).await;
    assert!(things.iter().all(|t| t.choices == ["paid", "hide"]), "{things:?}");
    let id = |name: &str| things.iter().find(|t| t.line.ends_with(name)).unwrap().id.clone();

    // Hidden with its button: the reminder is over, and the bill is not called paid.
    assert_eq!(
        phone
            .send("POST", &format!("/v1/mind/{}", id("Phone bill")), Some(json!({ "word": "hide" })))
            .await
            .0,
        200
    );
    on_mind(&["Rent bill", "Water bill"]).await;
    // Put away from the page, as any question can be.
    assert_eq!(phone.send("DELETE", &format!("/v1/mind/{}", id("Rent bill")), None).await.0, 200);
    on_mind(&["Water bill"]).await;
    // Paid after all: the bank shows it, and nobody has to say so.
    let _: WorkflowInfo = phone
        .post("/v1/workflows", keep("Later", &[("transaction", "t4", 0, paid("Waterworks NV", -41.5))]))
        .await;
    on_mind(&[]).await;
    let info: WorkflowInfo = phone.get(&format!("/v1/workflows/{}", reminding.id)).await;
    assert_eq!(
        info.recent.iter().filter(|r| r.ended_at == 0).count(),
        1,
        "only the one put away still waits for its payment"
    );
    let cards: Vec<Card> = phone.get("/v1/cards").await;
    assert_eq!(cards[0].headline, "2 to pay", "{cards:?}");
}

/// What is needed to pay comes with the reminder. A link to pay is only
/// given for a company that sent a bill from the same address before.
#[tokio::test(flavor = "multi_thread")]
async fn a_link_to_pay_is_given_only_for_a_sender_seen_before() {
    let dir = tempfile::tempdir().unwrap();
    let sprite = BoxProc::start(SPRITED, dir.path()).await;
    let phone = Phone::claim(sprite.addr, &sprite.claim_link(), "Noor").await;
    assert_eq!(phone.send("PUT", "/v1/zone", Some(json!({ "utc_offset_min": 0 }))).await.0, 200);
    let bill = |payee: &str, address: &str| json!({ "payee": payee, "amount": 12, "currency": "EUR", "reference": "R-7", "address": address, "link": "https://pay.example/7" });
    let before = [("bill", "Old water bill", -30, bill("Waterworks", "bills@example.org"))];
    let _: WorkflowInfo = phone.post("/v1/workflows", keep("Before", &before)).await;
    let _: WorkflowInfo = phone.post("/v1/workflows", serde_json::from_str::<Value>(REMINDERS).unwrap()).await;
    let now = [
        ("bill", "Water bill", 2, bill("Waterworks", "bills@example.org")),
        ("bill", "Odd bill", 2, bill("Waterworks", "bills@example.com")),
        ("bill", "Older record", 2, json!({ "payee": "Rental", "amount": 30, "currency": "EUR" })),
    ];
    let _: WorkflowInfo = phone.post("/v1/workflows", keep("Now", &now)).await;
    let all = until("the reminders", async || phone.get::<Vec<Notice>>("/v1/notices").await, |n| n.len() == 3).await;
    let text = |name: &str| all.iter().find(|n| n.title.ends_with(name)).unwrap().text.clone();
    assert!(
        text("Water bill").ends_with("Their reference is R-7.\nPay it here: https://pay.example/7"),
        "{all:?}"
    );
    let odd = text("Odd bill");
    assert!(
        !odd.contains("pay.example") && odd.contains("first bill I have from bills@example.com"),
        "{odd}"
    );
    let older = text("Older record");
    assert!(older.starts_with("By ") && !older.contains('\n') && !older.contains("reference"), "{older}");
}
