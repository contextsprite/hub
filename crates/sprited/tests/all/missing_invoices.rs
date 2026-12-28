//! An invoice that did not come: paid to a company whose invoices reach
//! the mail as a rule, with none for this payment. Companies that never
//! sent one are not asked about.

use std::time::Duration;

use serde_json::{Value, json};
use sprite_proto::*;
use sprite_testkit::*;

use sprite_wasm::standin::MailServer;

const SPRITED: &str = env!("CARGO_BIN_EXE_sprited");
const MISSING: &str = include_str!("../../../../workflows/missing-invoices.json");

/// A folder of plugins with the mail plugin in it.
fn with_mail(dir: &std::path::Path) -> String {
    let from = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/connectors");
    let plugins = dir.join("connectors");
    std::fs::create_dir_all(&plugins).unwrap();
    for file in ["mail.wasm", "mail.json"] {
        std::fs::copy(from.join(file), plugins.join(file)).expect("fetch the plugins first: scripts/fetch-plugins.sh");
    }
    plugins.to_str().unwrap().to_string()
}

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
    let env = [("SPRITE_CONNECTORS", with_mail(dir.path()))];
    let sprite = BoxProc::start_with(SPRITED, &dir.path().join("data"), &env).await;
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

/// Where the company's address is known, Sprite writes to them itself: the
/// mail is shown first, goes out on a yes, and the invoice ends it.
#[tokio::test(flavor = "multi_thread")]
async fn the_company_is_asked_for_its_invoice_on_a_yes() {
    let (user, password) = ("noor@example.org", "app-password-for-tests");
    let dir = tempfile::tempdir().unwrap();
    let server = MailServer::start(user, password, &[]).await;
    let env = [("SPRITE_CONNECTORS", with_mail(dir.path())), ("SPRITE_TEST_PLAIN_CONNECTIONS", "1".to_string())];
    let sprite = BoxProc::start_with(SPRITED, &dir.path().join("data"), &env).await;
    let phone = Phone::claim(sprite.addr, &sprite.claim_link(), "Noor").await;
    assert_eq!(phone.send("PUT", "/v1/zone", Some(json!({ "utc_offset_min": 0 }))).await.0, 200);
    let _: SourceInfo = phone
        .post(
            "/v1/sources",
            json!({ "connector": "mail", "settings": { "user": user, "password": password, "imap_host": "127.0.0.1", "imap_port": server.imap_port.to_string(), "smtp_host": "127.0.0.1", "smtp_port": server.smtp_port.to_string(), "name": "Noor", "list_days": "0" } }),
        )
        .await;
    let bill = |payee: &str, address: &str, language: &str| json!({ "payee": payee, "amount": "20", "address": address, "language": language });
    let hosting = bill("Example Hosting", "billing@example.org", "en");
    let garage = bill("Garage Noord", "garage@example.org", "nl");
    let power = bill("Voltage", "no-reply@example.org", "en");
    let before = [
        ("bill", "host 1", -70, hosting.clone()),
        ("bill", "host 2", -40, hosting.clone()),
        ("bill", "garage 1", -70, garage.clone()),
        ("bill", "garage 2", -40, garage.clone()),
        ("bill", "power 1", -70, power.clone()),
        ("bill", "power 2", -40, power),
        ("transaction", "older", -60, json!({ "counterparty": "Somebody", "amount": -1.0 })),
    ];
    let _: WorkflowInfo = phone.post("/v1/workflows", keep("Before", &before)).await;
    let mut missing: Value = serde_json::from_str(MISSING).unwrap();
    missing["states"]["WAIT"]["after"][0]["delay"] = json!("2s");
    let missing: WorkflowInfo = phone.post("/v1/workflows", missing).await;
    let paid = |to: &str, amount: f64| json!({ "counterparty": to, "amount": amount, "currency": "EUR" });
    let now = [
        ("transaction", "a", -1, paid("Example Hosting GmbH", -23.5)),
        ("transaction", "b", -1, paid("Garage Noord", -80.0)),
        ("transaction", "c", -1, paid("Voltage B.V.", -31.0)),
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
        let info: WorkflowInfo = phone.get(&format!("/v1/workflows/{}", missing.id)).await;
        panic!("waited for {what}: {info:?}");
    };
    let asked = until("the questions", &|_, n| n.len() == 3).await;
    let of = |word: &str| asked.iter().find(|n| n.title.contains(word)).unwrap().clone();
    // Nobody reads a no-reply address: that one is for the person.
    assert_eq!(of("Voltage").choices, ["skip"]);
    let (host, garage) = (of("Hosting"), of("Garage"));
    assert_eq!(host.title, "No invoice yet: Example Hosting GmbH, 23.5 EUR. Ask them for it?");
    assert_eq!(host.choices, ["yes", "no"]);
    let day = (chrono::Utc::now() - chrono::Duration::days(1)).format("%Y-%m-%d").to_string();
    assert!(
        host.text.contains("To billing@example.org:") && host.text.contains(&format!("On {day} I paid you 23.5 EUR")),
        "{}",
        host.text
    );
    assert!(
        garage.text.contains("To garage@example.org:") && garage.text.contains("Goedendag"),
        "{}",
        garage.text
    );
    let sent = &server.mailbox.sent;
    assert!(sent.lock().unwrap().is_empty(), "asking sends nothing");

    let answer = async |run: &str, word: &str| phone.send("POST", &format!("/v1/mind/{run}"), Some(json!({ "word": word }))).await;
    assert_eq!(answer(&garage.run, "no").await.0, 200);
    assert_eq!(answer(&host.run, "yes").await.0, 200);
    for _ in 0..100 {
        if !sent.lock().unwrap().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    {
        let sent = sent.lock().unwrap();
        assert_eq!((sent.len(), sent[0].to.as_slice()), (1, ["billing@example.org".to_string()].as_slice()));
        assert!(sent[0].data.contains(&format!("Invoice for my payment of {day}")), "{}", sent[0].data);
    }
    let _: WorkflowInfo = phone.post("/v1/workflows", keep("Late", &[("bill", "host 3", 7, hosting)])).await;
    until("the asked one and the declined one to end", &|w, _| {
        w.recent.iter().filter(|r| r.outcome == "done").count() == 2
    })
    .await;
    assert_eq!(sent.lock().unwrap().len(), 1, "one mail, and no more");
}
