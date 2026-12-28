//! Something that goes back to the shop: a reminder to send it, and then
//! an eye on the money until it is there.

use std::time::Duration;

use axum::Json;
use axum::Router;
use axum::routing::{get, post};
use serde_json::{Value, json};
use sprite_proto::*;
use sprite_testkit::*;

use sprite_wasm::standin::MailServer;

const SPRITED: &str = env!("CARGO_BIN_EXE_sprited");
const MONEY: &str = include_str!("../../../../workflows/money-on-its-way.json");
const RETURNS: &str = include_str!("../../../../workflows/returns.json");
const USER: &str = "noor@example.org";
const PASSWORD: &str = "app-password-for-tests";

fn mail(from: &str, subject: &str, extra: &str, body: &str) -> String {
    format!(
        "From: <{from}>\r\nTo: Noor <{USER}>\r\nSubject: {subject}\r\nDate: {}\r\nMessage-ID: <{}@example.org>\r\n{extra}MIME-Version: 1.0\r\nContent-Type: text/plain; charset=utf-8\r\n\r\n{body}\r\n",
        chrono::Utc::now().to_rfc2822(),
        subject.to_lowercase().replace([' ', ':'], "-")
    )
}

/// Reads the mails about the returns; the last day for each is tomorrow.
/// A question of the other workflow, about money, it answers with no.
async fn model() -> std::net::SocketAddr {
    let day = (chrono::Utc::now().date_naive() + chrono::Duration::days(1)).format("%Y-%m-%d").to_string();
    let answer = move |Json(body): Json<Value>| {
        let day = day.clone();
        async move {
            let prompt = body["messages"][0]["content"].as_str().unwrap_or("").to_string();
            let (who, word, item, order) = if prompt.contains("lamp") {
                ("Lamp shop", "lamp", "a lamp", "L-1")
            } else {
                ("Shoe store", "shoe", "red shoes", "S-9")
            };
            let read = json!({ "fits": prompt.contains("sending back"), "who": who, "word": word, "item": item, "order": order, "by": day,
                "how": "Hand it in at a parcel shop and show the code.", "language": "en" });
            Json(json!({ "stop_reason": "end_turn", "content": [{ "type": "text", "text": read.to_string() }] }))
        }
    };
    let app = Router::new()
        .route("/v1/models/{id}", get(|| async { Json(json!({ "id": "a-model" })) }))
        .route("/v1/messages", post(answer));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    addr
}

#[tokio::test(flavor = "multi_thread")]
async fn a_return_is_sent_in_time_and_its_money_is_asked_for() {
    let dir = tempfile::tempdir().unwrap();
    let from = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/connectors");
    let plugins = dir.path().join("connectors");
    std::fs::create_dir_all(&plugins).unwrap();
    for file in ["mail.wasm", "mail.json"] {
        std::fs::copy(from.join(file), plugins.join(file)).expect("fetch the plugins first: scripts/fetch-plugins.sh");
    }
    let server = MailServer::start(USER, PASSWORD, &[]).await;
    let env = [
        ("SPRITE_CONNECTORS", plugins.to_str().unwrap().to_string()),
        ("SPRITE_TEST_PLAIN_CONNECTIONS", "1".to_string()),
        ("SPRITE_MODEL_URL", format!("http://{}", model().await)),
    ];
    let sprite = BoxProc::start_with(SPRITED, &dir.path().join("data"), &env).await;
    let phone = Phone::claim(sprite.addr, &sprite.claim_link(), "Noor").await;
    assert_eq!(phone.send("PUT", "/v1/zone", Some(json!({ "utc_offset_min": 0 }))).await.0, 200);
    let _: SourceInfo = phone
        .post(
            "/v1/sources",
            json!({ "connector": "mail", "settings": { "user": USER, "password": PASSWORD, "imap_host": "127.0.0.1", "imap_port": server.imap_port.to_string(), "smtp_host": "127.0.0.1", "smtp_port": server.smtp_port.to_string(), "name": "Noor", "list_days": "0" } }),
        )
        .await;
    assert_eq!(phone.send("PUT", "/v1/model", Some(json!({ "key": "a-key" }))).await.0, 200);
    let info: Info = phone.get("/v1/info").await;
    let grants = vec![Grant {
        kind: "transaction".into(),
        access: "write".into(),
    }];
    let created: AgentCreated = phone.post("/v1/agents", NewAgent { name: "bank".into(), grants }).await;
    let bank = Agent::connect(sprite.addr, &info.cert_pem, &created.token).await;
    let columns = json!([{ "name": "amount", "type": "number" }, { "name": "counterparty", "type": "text" }]);
    bank.call(
        "table_define",
        json!({ "name": "transaction", "about": "A payment in or out.", "columns": columns }),
    )
    .await;
    // It leans on the one that follows promised money, which comes first.
    let returns: Value = serde_json::from_str(RETURNS).unwrap();
    assert_eq!(phone.send("POST", "/v1/workflows", Some(returns.clone())).await.0, 400);
    let _: WorkflowInfo = phone.post("/v1/workflows", serde_json::from_str::<Value>(MONEY).unwrap()).await;
    // As shipped it gives the shop eighteen days.
    let mut returns = returns;
    returns["states"]["WAIT"]["after"][0]["delay"] = json!("2s");
    let on: WorkflowInfo = phone.post("/v1/workflows", returns).await;
    let state = async || phone.get::<WorkflowInfo>(&format!("/v1/workflows/{}", on.id)).await;
    let until = async |what: &str, done: &dyn Fn(&WorkflowInfo, &[Notice]) -> bool| {
        for _ in 0..300 {
            let all: Vec<Notice> = phone.get("/v1/notices").await;
            if done(&state().await, &all) {
                return all;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        panic!("waited for {what}: {:?} {:?}", state().await, phone.get::<Vec<Notice>>("/v1/notices").await);
    };
    let of = |all: &[Notice], word: &str| all.iter().find(|n| n.title.contains(word)).cloned();

    let inbox = &server.mailbox;
    inbox.deliver(&mail("lamps@example.org", "Your return label", "", "The return label for your lamp."));
    inbox.deliver(&mail("shoes@example.org", "Your return", "", "The return code for your shoes."));
    let all = until("both reminders", &|_, n| n.len() == 2).await;
    let (lamp, shoes) = (of(&all, "a lamp").unwrap(), of(&all, "red shoes").unwrap());
    assert_eq!(lamp.title, "Send back: a lamp, to Lamp shop");
    assert!(
        lamp.text.starts_with("The last day is ") && lamp.text.ends_with("show the code."),
        "{}",
        lamp.text
    );
    assert_eq!(lamp.choices, ["sent", "keep"]);
    // A second mail about the same return does not start it again.
    inbox.deliver(&mail(
        "lamps@example.org",
        "Your return is registered",
        "",
        "The return label for your lamp, again.",
    ));
    until("the second mail to be set aside", &|w, _| w.recent.iter().any(|r| r.outcome == "done")).await;
    assert_eq!(phone.get::<Vec<Notice>>("/v1/notices").await.len(), 2);

    let answer = async |run: &str, word: &str| phone.send("POST", &format!("/v1/mind/{run}"), Some(json!({ "word": word }))).await;
    assert_eq!(answer(&shoes.run, "keep").await.0, 200);
    assert_eq!(answer(&lamp.run, "sent").await.0, 200);
    let all = until("the question", &|_, n| of(n, "No money back yet").is_some()).await;
    let ask = of(&all, "No money back yet").unwrap();
    assert_eq!(ask.title, "No money back yet for a lamp from Lamp shop. Ask them?");
    assert!(ask.text.contains("To lamps@example.org:") && ask.text.contains("(order L-1)"), "{}", ask.text);
    assert!(inbox.sent.lock().unwrap().is_empty(), "asking sends nothing");
    assert_eq!(answer(&ask.run, "yes").await.0, 200);
    for _ in 0..100 {
        if !inbox.sent.lock().unwrap().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    {
        let sent = inbox.sent.lock().unwrap();
        assert_eq!((sent.len(), sent[0].to.as_slice()), (1, ["lamps@example.org".to_string()].as_slice()));
        assert!(sent[0].data.contains("Re: Your return label"), "{}", sent[0].data);
    }
    let today = chrono::Utc::now().date_naive().to_string();
    let row = json!([{ "key": "t1", "at": today, "title": "t1", "amount": 64, "counterparty": "LAMP SHOP BV" }]);
    bank.call("table_put", json!({ "table": "transaction", "rows": row })).await;
    until("every run to end", &|w, _| w.recent.len() == 3 && w.recent.iter().all(|r| r.outcome == "done")).await;
}
