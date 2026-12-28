//! Parcels, from a shop's mail to "delivered": the model reads the
//! tracking code out of the mail, the record starts the tracking, the
//! carrier is asked now and then, and the person is told when it will
//! come and when it has. The model, the mail server and DHL are stand-ins.
//!
//! Fetch the plugins first: scripts/fetch-plugins.sh

use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use axum::{Json, Router, http::StatusCode, routing::get, routing::post};
use serde_json::{Value, json};
use sprite_proto::*;
use sprite_testkit::*;
use sprite_wasm::standin::MailServer;

const SPRITED: &str = env!("CARGO_BIN_EXE_sprited");
const FROM_MAIL: &str = include_str!("../../../../workflows/parcels-from-mail.json");
const TRACKING: &str = include_str!("../../../../workflows/parcel-tracking.json");
const USER: &str = "noor@example.org";
const PASSWORD: &str = "app-password-for-tests";

fn connectors(dir: &std::path::Path, dhl: std::net::SocketAddr) -> String {
    let from = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/connectors");
    std::fs::create_dir_all(dir).unwrap();
    for id in ["mail", "browser", "parcel-postnl", "parcel-dhl-nl"] {
        std::fs::copy(from.join(format!("{id}.wasm")), dir.join(format!("{id}.wasm"))).expect("fetch the plugins first: scripts/fetch-plugins.sh");
        let mut manifest: Value = serde_json::from_str(&std::fs::read_to_string(from.join(format!("{id}.json"))).unwrap()).unwrap();
        if id == "parcel-dhl-nl" {
            manifest["hosts"] = json!([dhl.to_string()]);
            let settings = manifest["settings"].as_array_mut().unwrap();
            settings.push(json!({ "name": "track_url", "label": "DHL", "default": format!("http://{dhl}/track") }));
        }
        std::fs::write(dir.join(format!("{id}.json")), manifest.to_string()).unwrap();
    }
    dir.to_str().unwrap().to_string()
}

/// A model that reads the one mail there is, and DHL: on its way with a
/// delivery window at first, delivered from the third time it is asked.
async fn services(window: (String, String)) -> std::net::SocketAddr {
    let times = Arc::new(AtomicU32::new(0));
    let app = Router::new()
        .route("/v1/models/{id}", get(|| async { Json(json!({ "id": "a-model" })) }))
        .route(
            "/v1/messages",
            post(|| async {
                let answer = json!({ "fits": true, "shop": "The Bike Shop", "item": "a bell", "carrier": "DHL", "code": "JVGL0123456789", "expected": null, "delivered": "no", "status": "handed to the carrier" });
                Json(json!({ "stop_reason": "end_turn", "content": [{ "type": "text", "text": answer.to_string() }] }))
            }),
        )
        .route(
            "/track",
            get(move || {
                let (times, window) = (times.clone(), window.clone());
                async move {
                    let n = times.fetch_add(1, Ordering::SeqCst);
                    let mut events = vec![json!({ "category": "IN_DELIVERY", "localTimestamp": window.0, "status": "OUT_FOR_DELIVERY", "plannedDeliveryTimeframe": format!("{}/{}", window.0, window.1) })];
                    if n >= 2 {
                        events.push(json!({ "category": "DELIVERED", "localTimestamp": window.1, "status": "DELIVERED_AT_DOOR" }));
                    }
                    Ok::<_, StatusCode>(Json(json!([{ "barcode": "JVGL0123456789", "events": events }])))
                }
            }),
        );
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
async fn a_parcel_in_the_mail_is_followed_to_the_door() {
    let dir = tempfile::tempdir().unwrap();
    let day = chrono::Utc::now().date_naive() + chrono::Duration::days(1);
    let window = (format!("{day}T10:00:00+00:00"), format!("{day}T14:00:00+00:00"));
    let addr = services(window).await;
    let server = MailServer::start(USER, PASSWORD, &[]).await;
    let env = [
        ("SPRITE_CONNECTORS", connectors(&dir.path().join("connectors"), addr)),
        ("SPRITE_TEST_PLAIN_CONNECTIONS", "1".to_string()),
        ("SPRITE_TEST_FAST_POLLS", "1".to_string()),
        ("SPRITE_MODEL_URL", format!("http://{addr}")),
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
    let _: SourceInfo = phone.post("/v1/sources", json!({ "connector": "parcel-dhl-nl", "settings": {} })).await;
    assert_eq!(phone.send("PUT", "/v1/model", Some(json!({ "key": "a-key" }))).await.0, 200);

    let _: WorkflowInfo = phone.post("/v1/workflows", serde_json::from_str::<Value>(FROM_MAIL).unwrap()).await;
    // As shipped the carrier is asked every half hour; this box is set to not wait.
    let tracking: WorkflowInfo = phone.post("/v1/workflows", serde_json::from_str::<Value>(TRACKING).unwrap()).await;

    server.mailbox.deliver(&format!(
        "From: The Bike Shop <shop@example.org>\r\nTo: Noor <{USER}>\r\nSubject: Your order has shipped\r\nDate: {}\r\nMessage-ID: <shipped@example.org>\r\nMIME-Version: 1.0\r\nContent-Type: text/plain; charset=utf-8\r\n\r\nYour bell is on its way with DHL. Track and trace: JVGL0123456789\r\n",
        chrono::Utc::now().to_rfc2822()
    ));
    until(
        "the mail",
        async || phone.get::<SourceInfo>(&format!("/v1/sources/{}", post.id)).await,
        |s| s.items >= 1,
    )
    .await;

    // Told when it comes, then that it came.
    let notices = until("both notices", async || phone.get::<Vec<Notice>>("/v1/notices").await, |n| n.len() >= 2).await;
    let titles: Vec<&str> = notices.iter().map(|n| n.title.as_str()).collect();
    let coming = format!("The Bike Shop: a bell comes {}", day.format("%A %-d %B"));
    assert!(
        titles.contains(&coming.as_str()) && titles.contains(&"Delivered: The Bike Shop: a bell"),
        "{titles:?}"
    );
    let told = notices.iter().find(|n| n.title == coming).unwrap();
    assert_eq!(told.text, "Between 10:00 and 14:00, with DHL.");

    // The person is done with a notice: it leaves the list, the other stays.
    assert_eq!(phone.send("DELETE", &format!("/v1/notices/{}", told.seq), None).await.0, 200);
    let left: Vec<Notice> = phone.get("/v1/notices").await;
    assert!(left.iter().all(|n| n.seq != told.seq) && left.len() == notices.len() - 1, "{left:?}");

    // The carrier says so; whether it is really there is for the person to
    // say. This home has no doorbell to look at.
    let came = notices.iter().find(|n| n.title.starts_with("Delivered")).unwrap();
    assert!(came.text.ends_with("Do you have it?"), "{}", came.text);
    assert_eq!(came.choices, ["yes", "no"]);
    let _: WfRun = phone.post(&format!("/v1/runs/{}/reply", came.run), json!({ "word": "yes" })).await;

    // Nothing is on the way any more, and the run is over.
    let cards = until(
        "the card to empty",
        async || phone.get::<Vec<Card>>("/v1/cards").await,
        |c| c.iter().any(|c| c.headline == "0 on the way"),
    )
    .await;
    assert_eq!(cards[0].name, "Parcels");
    let tracking: WorkflowInfo = phone.get(&format!("/v1/workflows/{}", tracking.id)).await;
    assert_eq!(tracking.recent.len(), 1, "one parcel, one run, however often its record changed");
    assert_eq!(tracking.recent[0].outcome, "done");
}

/// A model for a shop that gives no tracking code: it names the parcel
/// its own way each time, and says which kept parcel a message is about
/// when it is shown one.
async fn shop_model() -> std::net::SocketAddr {
    let app = Router::new()
        .route("/v1/models/{id}", get(|| async { Json(json!({ "id": "a-model" })) }))
        .route(
            "/v1/messages",
            post(|Json(asked): Json<Value>| async move {
                let asked = asked.to_string();
                let answer = if asked.contains("Delivered: your order") {
                    // The parcel kept from the first mail is shown, by its key.
                    assert!(
                        asked.contains("Already kept, as `open` (1)") && asked.contains("The Mill Shop a coffee grinder"),
                        "{asked}"
                    );
                    json!({ "fits": true, "shop": "Mill Shop", "item": "Silent grinder for coffee", "carrier": "other", "code": null, "expected": null,
                        "delivered": "yes", "status": "Handed to a resident", "known": "The Mill Shop a coffee grinder" })
                } else {
                    assert!(asked.contains("Already kept, as `open` (0)"), "{asked}");
                    json!({ "fits": true, "shop": "The Mill Shop", "item": "a coffee grinder", "carrier": "other", "code": null, "expected": null,
                        "delivered": "no", "status": "Out for delivery", "known": "" })
                };
                Json(json!({ "stop_reason": "end_turn", "content": [{ "type": "text", "text": answer.to_string() }] }))
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    addr
}

#[tokio::test(flavor = "multi_thread")]
async fn a_late_delivered_mail_without_a_code_lands_on_the_parcel_it_is_about() {
    let dir = tempfile::tempdir().unwrap();
    let addr = shop_model().await;
    let server = MailServer::start(USER, PASSWORD, &[]).await;
    let env = [
        ("SPRITE_CONNECTORS", connectors(&dir.path().join("connectors"), addr)),
        ("SPRITE_TEST_PLAIN_CONNECTIONS", "1".to_string()),
        ("SPRITE_TEST_FAST_POLLS", "1".to_string()),
        ("SPRITE_MODEL_URL", format!("http://{addr}")),
    ];
    let sprite = BoxProc::start_with(SPRITED, &dir.path().join("data"), &env).await;
    let phone = Phone::claim(sprite.addr, &sprite.claim_link(), "Noor").await;
    assert_eq!(phone.send("PUT", "/v1/zone", Some(json!({ "utc_offset_min": 0 }))).await.0, 200);
    let _: SourceInfo = phone
        .post(
            "/v1/sources",
            json!({ "connector": "mail", "settings": { "user": USER, "password": PASSWORD, "imap_host": "127.0.0.1", "imap_port": server.imap_port.to_string(), "smtp_host": "127.0.0.1", "smtp_port": server.smtp_port.to_string(), "name": "Noor" } }),
        )
        .await;
    assert_eq!(phone.send("PUT", "/v1/model", Some(json!({ "key": "a-key" }))).await.0, 200);
    let from_mail: WorkflowInfo = phone.post("/v1/workflows", serde_json::from_str::<Value>(FROM_MAIL).unwrap()).await;
    let parcels = async || {
        phone
            .get::<Vec<RecordKind>>("/v1/records")
            .await
            .into_iter()
            .find(|k| k.kind == "parcel")
            .map_or(0, |k| k.count)
    };
    let runs = async |n: usize| {
        until(
            "the run to end",
            async || phone.get::<WorkflowInfo>(&format!("/v1/workflows/{}", from_mail.id)).await,
            |w| w.recent.len() >= n && w.recent.iter().all(|r| !r.outcome.is_empty()),
        )
        .await
    };

    server.mailbox.deliver(&format!(
        "From: The Mill Shop <shop@example.org>\r\nTo: Noor <{USER}>\r\nSubject: Out for delivery: your order\r\nDate: {}\r\nMessage-ID: <out@example.org>\r\nMIME-Version: 1.0\r\nContent-Type: text/plain; charset=utf-8\r\n\r\nYour coffee grinder is out for delivery today.\r\n",
        chrono::Utc::now().to_rfc2822()
    ));
    let first = runs(1).await;
    assert_eq!((first.recent[0].outcome.as_str(), parcels().await), ("done", 1), "{:?}", first.recent);

    // The mail that says it came is two hours old when the box sees it,
    // and words the parcel differently: it still lands on the one kept.
    server.mailbox.deliver(&format!(
        "From: The Mill Shop <shop@example.org>\r\nTo: Noor <{USER}>\r\nSubject: Delivered: your order\r\nDate: {}\r\nMessage-ID: <came@example.org>\r\nMIME-Version: 1.0\r\nContent-Type: text/plain; charset=utf-8\r\n\r\nYour parcel has been delivered. It was handed to a resident.\r\n",
        (chrono::Utc::now() - chrono::Duration::hours(2)).to_rfc2822()
    ));
    let both = runs(2).await;
    assert!(both.recent.iter().all(|r| r.outcome == "done"), "{:?}", both.recent);
    assert_eq!(parcels().await, 1, "the delivered mail made a second parcel");
    assert!(
        both.recent
            .iter()
            .any(|r| r.steps.iter().any(|s| s.text.contains("Added to the parcel record"))),
        "{:?}",
        both.recent
    );
}

/// A shop's mail is mostly a web page: the text of it says "follow your
/// parcel", and the address behind those words has to come along.
#[tokio::test(flavor = "multi_thread")]
async fn the_link_behind_the_words_of_a_mail_is_kept_on_the_parcel() {
    let link = "https://carrier.example/follow/77?a=1&b=2";
    let app = Router::new()
        .route("/v1/models/{id}", get(|| async { Json(json!({ "id": "a-model" })) }))
        .route(
            "/v1/messages",
            post(move |Json(body): Json<Value>| async move {
                // The model can only copy what it is shown.
                let shown = body["messages"][0]["content"]
                    .as_str()
                    .unwrap_or("")
                    .contains(&format!("Follow your parcel: {link}"));
                let answer = json!({ "fits": true, "shop": "The Lamp Shop", "item": "a lamp", "carrier": "other", "code": null, "expected": null,
                    "delivered": "no", "status": "on its way", "link": if shown { link } else { "" }, "known": "" });
                Json(json!({ "stop_reason": "end_turn", "content": [{ "type": "text", "text": answer.to_string() }] }))
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let dir = tempfile::tempdir().unwrap();
    let server = MailServer::start(USER, PASSWORD, &[]).await;
    let env = [
        ("SPRITE_CONNECTORS", connectors(&dir.path().join("connectors"), addr)),
        ("SPRITE_TEST_PLAIN_CONNECTIONS", "1".to_string()),
        ("SPRITE_MODEL_URL", format!("http://{addr}")),
    ];
    let sprite = BoxProc::start_with(SPRITED, &dir.path().join("data"), &env).await;
    let phone = Phone::claim(sprite.addr, &sprite.claim_link(), "Noor").await;
    let _: SourceInfo = phone
        .post(
            "/v1/sources",
            json!({ "connector": "mail", "settings": { "user": USER, "password": PASSWORD, "imap_host": "127.0.0.1", "imap_port": server.imap_port.to_string(), "smtp_host": "127.0.0.1", "smtp_port": server.smtp_port.to_string(), "name": "Noor" } }),
        )
        .await;
    assert_eq!(phone.send("PUT", "/v1/model", Some(json!({ "key": "a-key" }))).await.0, 200);
    let from_mail: WorkflowInfo = phone.post("/v1/workflows", serde_json::from_str::<Value>(FROM_MAIL).unwrap()).await;
    server.mailbox.deliver(&format!(
        "From: The Lamp Shop <shop@example.org>\r\nTo: Noor <{USER}>\r\nSubject: Your parcel is on its way\r\nDate: {}\r\nMessage-ID: <lamp@example.org>\r\nMIME-Version: 1.0\r\nContent-Type: text/html; charset=utf-8\r\n\r\n<p>Your lamp is on its way.</p><a href=\"{}\"><b>Follow</b> your parcel</a> <a href=\"https://shop.example/sale\">Sale</a>\r\n",
        chrono::Utc::now().to_rfc2822(),
        link.replace('&', "&amp;")
    ));
    let done = until(
        "the parcel",
        async || phone.get::<WorkflowInfo>(&format!("/v1/workflows/{}", from_mail.id)).await,
        |w| w.recent.first().is_some_and(|r| !r.outcome.is_empty()),
    )
    .await;
    assert_eq!(done.recent[0].vars["link"], link, "{:?}", done.recent[0]);
    // An app that can look out of sight has it asked about.
    let _: Option<BrowserDelivery> = phone.get("/v1/browser/next?wait=1&executor=in_app&behind=true").await;
    let mind: Mind = phone.get("/v1/mind").await;
    assert!(mind.things.iter().any(|t| t.think.contains("carrier.example")), "{:?}", mind.things);
}
