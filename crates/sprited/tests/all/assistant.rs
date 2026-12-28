//! The box as an assistant over the mail: each mail in the inbox is
//! sorted, and what asks something of the person shows on their day; a
//! date in a mail waits for their phone to put it in the calendar; money
//! someone says is on its way is waited for until the bank shows it. The
//! model and the mail server are stand-ins.
//!
//! Fetch the plugins first: scripts/fetch-plugins.sh

use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::{Json, Router, extract::State, routing::get, routing::post};
use serde_json::{Value, json};
use sprite_proto::*;
use sprite_testkit::*;
use sprite_wasm::standin::MailServer;

const SPRITED: &str = env!("CARGO_BIN_EXE_sprited");
const TRIAGE: &str = include_str!("../../../../workflows/inbox-triage.json");
const DATES: &str = include_str!("../../../../workflows/dates-from-mail.json");
const MONEY: &str = include_str!("../../../../workflows/money-on-its-way.json");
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

type Asked = Arc<Mutex<Vec<String>>>;

/// A model that reads the four mails as a person would, for whichever
/// workflow asks: the question says what it wants read out.
async fn model(asked: Asked, day: String) -> std::net::SocketAddr {
    let app = Router::new()
        .route("/v1/models/{id}", get(|| async { Json(json!({ "id": "a-model" })) }))
        .route(
            "/v1/messages",
            post(move |State(asked): State<Asked>, Json(body): Json<Value>| {
                let day = day.clone();
                async move {
                    let prompt = body["messages"][0]["content"].as_str().unwrap_or("").to_string();
                    asked.lock().unwrap().push(prompt.clone());
                    let answer = if prompt.contains("- sort:") {
                        if prompt.contains("Half price") {
                            json!({ "sender": "The Shop", "sort": "noise", "what": "An offer", "urgent": "no", "by": null })
                        } else if prompt.contains("renewal") {
                            json!({ "sender": "Landlord", "sort": "needs_you", "what": "Sign the renewal of the lease", "urgent": "yes", "by": day })
                        } else if prompt.contains("afspraak") {
                            json!({ "sender": "Dentist", "sort": "good_to_know", "what": "Your appointment is confirmed", "urgent": "no", "by": null })
                        } else {
                            json!({ "sender": "Insurer", "sort": "good_to_know", "what": "Your claim will be paid", "urgent": "no", "by": null })
                        }
                    } else if prompt.contains("- start:") {
                        json!({ "fits": true, "what": "Dentist", "start": format!("{day}T14:30"), "end": null, "place": "Hoofdstraat 1", "known": "no" })
                    } else {
                        json!({ "fits": true, "who": "Insurer", "amount": 120.0, "currency": "EUR", "by": null, "about": "Claim 2231" })
                    };
                    Json(json!({ "stop_reason": "end_turn", "content": [{ "type": "text", "text": answer.to_string() }] }))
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
async fn mail_is_sorted_dates_wait_for_the_calendar_and_promised_money_is_waited_for() {
    let dir = tempfile::tempdir().unwrap();
    let asked: Asked = Default::default();
    let day = (chrono::Utc::now().date_naive() + chrono::Duration::days(3)).format("%Y-%m-%d").to_string();
    let model = model(asked.clone(), day.clone()).await;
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
            json!({ "connector": "mail", "settings": { "user": USER, "password": PASSWORD, "imap_host": "127.0.0.1", "imap_port": server.imap_port.to_string(), "smtp_host": "127.0.0.1", "smtp_port": server.smtp_port.to_string(), "name": "Noor", "list_days": "0" } }),
        )
        .await;
    assert_eq!(phone.send("PUT", "/v1/model", Some(json!({ "key": "a-key" }))).await.0, 200);
    // A table of transactions, as a bank would bring them.
    let box_info: Info = phone.http.get(format!("{}/v1/info", phone.base)).send().await.unwrap().json().await.unwrap();
    let grants = vec![Grant {
        kind: "transaction".into(),
        access: "write".into(),
    }];
    let created: AgentCreated = phone.post("/v1/agents", NewAgent { name: "bank".into(), grants }).await;
    let agent = Agent::connect(sprite.addr, &box_info.cert_pem, &created.token).await;
    let columns = json!([{ "name": "amount", "type": "number" }, { "name": "counterparty", "type": "text" }]);
    agent
        .call(
            "table_define",
            json!({ "name": "transaction", "about": "A payment in or out.", "columns": columns }),
        )
        .await;
    for workflow in [TRIAGE, DATES, MONEY] {
        let _: WorkflowInfo = phone.post("/v1/workflows", serde_json::from_str::<Value>(workflow).unwrap()).await;
    }

    let inbox = &server.mailbox;
    inbox.deliver(&mail(
        "The Shop",
        "Half price this week",
        &format!("Everything must go. {} THE-END", "More. ".repeat(400)),
    ));
    inbox.deliver(&mail("Landlord", "Your lease", "Please sign the renewal and send it back this week."));
    inbox.deliver(&mail(
        "Dentist",
        "Bevestiging van uw afspraak",
        "Uw afspraak staat gepland. Tandartspraktijk, Hoofdstraat 1.",
    ));
    inbox.deliver(&mail("Insurer", "Uw declaratie 2231", "De vergoeding van EUR 120,00 wordt uitbetaald."));
    until(
        "the mail",
        async || phone.get::<SourceInfo>(&format!("/v1/sources/{}", post.id)).await,
        |s| s.items >= 4,
    )
    .await;

    // Sorted: the offer is left, the rest is kept, and the urgent one is told.
    let kinds = until(
        "the records",
        async || phone.get::<Vec<RecordKind>>("/v1/records").await,
        |k| k.iter().map(|k| k.count).sum::<u64>() >= 5,
    )
    .await;
    let count = |kind: &str| kinds.iter().find(|k| k.kind == kind).map_or(0, |k| k.count);
    assert_eq!((count("triage"), count("calendar_add"), count("waiting")), (3, 1, 1), "{kinds:?}");
    let notices = until("the notice", async || phone.get::<Vec<Notice>>("/v1/notices").await, |n| !n.is_empty()).await;
    assert_eq!(
        (notices[0].title.as_str(), notices[0].text.as_str()),
        ("Landlord", "Sign the renewal of the lease")
    );
    assert_eq!(notices.len(), 1);
    // They can say how useful it was. Put off, it is away until tomorrow.
    assert!(notices[0].judged && notices[0].answer.is_empty());
    let judge = format!("/v1/notices/{}/answer", notices[0].seq);
    assert_eq!(phone.send("POST", &judge, Some(json!({ "answer": "maybe" }))).await.0, 400);
    assert_eq!(phone.send("POST", &judge, Some(json!({ "answer": "useful" }))).await.0, 200);
    assert_eq!(phone.get::<Vec<Notice>>("/v1/notices").await[0].answer, "useful");
    assert_eq!(phone.send("POST", &judge, Some(json!({ "answer": "later" }))).await.0, 200);
    assert!(phone.get::<Vec<Notice>>("/v1/notices").await.is_empty());

    // Every mail in the inbox was put to the model for sorting; only the
    // ones that looked like a date or like money for the other two.
    let prompts = asked.lock().unwrap().clone();
    assert_eq!(prompts.iter().filter(|p| p.contains("- sort:")).count(), 4);
    // For sorting it is shown the beginning of a long mail, not all of it.
    let long = prompts.iter().find(|p| p.contains("Half price")).unwrap();
    assert!(long.contains("Everything must go.") && !long.contains("THE-END"), "{long}");
    assert_eq!(prompts.iter().filter(|p| p.contains("- start:")).count(), 1, "{prompts:?}");
    assert_eq!(prompts.iter().filter(|p| p.contains("- who:")).count(), 1, "{prompts:?}");

    // The day shows what needs them and what they wait for.
    let page: ViewPage = phone.get("/v1/views/day").await;
    assert!(
        page.page.contains("Sign the renewal of the lease") && !page.page.contains("An offer"),
        "{}",
        page.page
    );
    assert!(
        page.page.contains("\"who\":\"Insurer\"") && page.page.contains("\"status\":\"open\""),
        "{}",
        page.page
    );
    assert!(!page.page.contains("Your appointment is confirmed"));

    // The phone is handed the appointment for the calendar, until it answers for it.
    let adds: Vec<CalendarAdd> = phone.get("/v1/calendar/adds").await;
    assert_eq!(adds.len(), 1);
    assert_eq!(
        (adds[0].title.as_str(), adds[0].start.as_str(), adds[0].end.as_str(), adds[0].place.as_str()),
        ("Dentist", format!("{day}T14:30").as_str(), "", "Hoofdstraat 1")
    );
    assert_eq!(adds[0].note, "Added by Sprite from the mail \"Bevestiging van uw afspraak\".");
    assert_eq!(
        phone
            .send("POST", "/v1/calendar/adds", Some(json!({ "key": "nothing", "event_id": "x" })))
            .await
            .0,
        404
    );
    let _: Value = phone.post("/v1/calendar/adds", json!({ "key": adds[0].key, "event_id": "event-1" })).await;
    assert!(phone.get::<Vec<CalendarAdd>>("/v1/calendar/adds").await.is_empty());

    // The money arrives at the bank: it is no longer waited for.
    let today = chrono::Utc::now().date_naive().to_string();
    let rows = json!([
        { "key": "t1", "at": today, "title": "Greengrocer", "amount": -12.5, "counterparty": "Greengrocer" },
        { "key": "t2", "at": today, "title": "Insurer", "amount": 120, "counterparty": "Insurer" },
    ]);
    agent.call("table_put", json!({ "table": "transaction", "rows": rows })).await;
    until(
        "the money to be seen",
        async || phone.get::<ViewPage>("/v1/views/day").await,
        |page| !page.page.contains("\"who\":\"Insurer\""),
    )
    .await;
}
