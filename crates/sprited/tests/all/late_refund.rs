//! A refund that does not come, from the mail that promised it to the
//! money on the account: the reminder is shown and goes out only on a yes,
//! and not at all once the money is there.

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
const USER: &str = "noor@example.org";
const PASSWORD: &str = "app-password-for-tests";

fn mail(from: &str, subject: &str, extra: &str, body: &str) -> String {
    format!(
        "From: <{from}>\r\nTo: Noor <{USER}>\r\nSubject: {subject}\r\nDate: {}\r\nMessage-ID: <{}@example.org>\r\n{extra}MIME-Version: 1.0\r\nContent-Type: text/plain; charset=utf-8\r\n\r\n{body}\r\n",
        chrono::Utc::now().to_rfc2822(),
        subject.to_lowercase().replace([' ', ':'], "-")
    )
}

/// Reads the promise in each of the three mails; all were due long ago.
async fn model() -> std::net::SocketAddr {
    let day = (chrono::Utc::now().date_naive() - chrono::Duration::days(9)).format("%Y-%m-%d").to_string();
    let answer = move |Json(body): Json<Value>| {
        let day = day.clone();
        async move {
            let prompt = body["messages"][0]["content"].as_str().unwrap_or("").to_string();
            let (who, amount, language) = if prompt.contains("lamp") {
                ("Lamp shop", 64, "en")
            } else if prompt.contains("jas") {
                ("Jassenwinkel", 80, "nl")
            } else if prompt.contains("vase") {
                ("Vase maker", 31, "en")
            } else {
                ("Airline", 210, "en")
            };
            let read = json!({ "fits": true, "who": who, "amount": amount, "currency": "EUR", "by": day, "about": "a return", "language": language });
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
async fn a_late_refund_is_chased_on_a_yes_and_closed_when_the_money_comes() {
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
    let source: SourceInfo = phone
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
    let on: WorkflowInfo = phone.post("/v1/workflows", serde_json::from_str::<Value>(MONEY).unwrap()).await;
    assert!(on.enabled, "switched on by the person, with its question in it: {on:?}");

    let inbox = &server.mailbox;
    inbox.deliver(&mail("help@lamps.example", "Refund for your lamp", "", "You will be refunded EUR 64."));
    inbox.deliver(&mail("info@jassen.example", "Terugbetaling jas", "", "De EUR 80 wordt teruggestort."));
    inbox.deliver(&mail("no-reply@airline.example", "Refund of your flight", "", "You will be refunded EUR 210."));
    let until = async |what: &str, done: &dyn Fn(&[Notice]) -> bool| {
        for _ in 0..300 {
            let all: Vec<Notice> = phone.get("/v1/notices").await;
            if done(&all) {
                return all;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let runs: WorkflowInfo = phone.get(&format!("/v1/workflows/{}", on.id)).await;
        panic!("waited for {what}: {:?} {runs:?}", phone.get::<Vec<Notice>>("/v1/notices").await);
    };
    let of = |all: &[Notice], word: &str| all.iter().find(|n| n.title.contains(word)).cloned();
    let all = until("the three", &|n| n.len() == 3).await;
    let (lamp, coat, flight) = (of(&all, "Lamp").unwrap(), of(&all, "Jassen").unwrap(), of(&all, "Airline").unwrap());
    // Nobody reads what is sent to a no-reply address: they are only told.
    assert!(flight.choices.is_empty() && flight.title.starts_with("Not arrived yet: 210 EUR"), "{flight:?}");
    assert_eq!(lamp.title, "64 EUR from Lamp shop is late. Send a reminder?");
    assert_eq!(lamp.choices, ["yes", "no"]);
    assert!(
        lamp.text.contains("To help@lamps.example:") && lamp.text.contains("said that you would pay me 64 EUR"),
        "{}",
        lamp.text
    );
    assert!(
        coat.text.contains("To info@jassen.example:") && coat.text.contains("Goedendag"),
        "{}",
        coat.text
    );
    assert!(inbox.sent.lock().unwrap().is_empty(), "asking sends nothing");

    // The coat's money comes while the question stands: it goes, unsent.
    let today = chrono::Utc::now().date_naive().to_string();
    let paid = async |key: &str, amount: i64| {
        let row = json!([{ "key": key, "at": today, "title": key, "amount": amount, "counterparty": key }]);
        bank.call("table_put", json!({ "table": "transaction", "rows": row })).await;
    };
    paid("coat", 80).await;
    until("the coat's question to go", &|n| of(n, "Jassen").is_none_or(|n| n.choices.is_empty())).await;
    assert_ne!(
        phone.send("POST", &format!("/v1/runs/{}", coat.run), Some(json!({ "word": "yes" }))).await.0,
        200
    );

    // The lamp's goes out on their yes, as they saw it.
    let (status, said) = phone.send("POST", &format!("/v1/mind/{}", lamp.run), Some(json!({ "word": "yes" }))).await;
    assert_eq!(status, 200, "{said}");
    for _ in 0..100 {
        if !inbox.sent.lock().unwrap().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let sent = inbox.sent.lock().unwrap().clone();
    assert_eq!((sent.len(), sent[0].to.as_slice()), (1, ["help@lamps.example".to_string()].as_slice()));
    let data = &sent[0].data;
    assert!(
        data.contains("Re: Refund for your lamp") && data.contains("In-Reply-To: <refund-for-your-lamp@example.org>"),
        "{data}"
    );

    // Their answer comes from another address, to that very mail.
    let id = data.lines().find_map(|l| l.strip_prefix("Message-ID: ")).unwrap().trim().to_string();
    inbox.deliver(&mail("anna@lamps.example", "It is on its way", &format!("In-Reply-To: {id}\r\n"), "Tomorrow."));
    let all = until("word of the answer", &|n| of(n, "wrote back").is_some()).await;
    assert_eq!(of(&all, "wrote back").unwrap().text, "It is on its way");
    paid("lamp", 64).await;
    let kept = async || {
        let page: ViewPage = phone.get("/v1/views/day").await;
        page.page
    };
    for _ in 0..100 {
        if !kept().await.contains("\"who\":\"Lamp shop\"") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let page = kept().await;
    assert!(!page.contains("\"who\":\"Lamp shop\"") && !page.contains("\"who\":\"Jassenwinkel\""), "{page}");
    assert_eq!(inbox.sent.lock().unwrap().len(), 1, "one reminder, and no more");

    // One that cannot be sent is never called sent.
    inbox.deliver(&mail("me@vases.example", "Refund for the vase", "", "You will be refunded EUR 31."));
    let vase = of(&until("the vase", &|n| of(n, "Vase").is_some()).await, "Vase").unwrap();
    let _: SourceInfo = phone.post(&format!("/v1/sources/{}", source.id), json!({ "paused": true })).await;
    let (status, said) = phone.send("POST", &format!("/v1/mind/{}", vase.run), Some(json!({ "word": "yes" }))).await;
    assert_eq!(status, 200, "{said}");
    until("word that it did not go", &|n| of(n, "The reminder to Vase maker did not go out").is_some()).await;
    assert_eq!(inbox.sent.lock().unwrap().len(), 1);
}
