//! Presence: the box knows which of a person's devices is in use, and
//! announces a notice there only. With none in use it announces on all.
//! Waking devices to unlock a restarted box does not look at presence.

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::State;
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{Value, json};
use sprite_proto::*;
use sprite_testkit::*;

const SPRITED: &str = env!("CARGO_BIN_EXE_sprited");

type Pushes = Arc<Mutex<Vec<PushRequest>>>;

async fn push_relay() -> (String, Pushes) {
    let seen: Pushes = Arc::default();
    let app = Router::new()
        .route("/v1/net", get(|| async { Json(PushSent { net: "net-home".into() }) }))
        .route(
            "/v1/push",
            post(|State(seen): State<Pushes>, Json(req): Json<PushRequest>| async move {
                seen.lock().unwrap().push(req);
                Json(PushSent { net: "net-home".into() })
            }),
        )
        .with_state(seen.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (url, seen)
}

/// A second device of the same person. The box has no way to pair one yet,
/// so it is written into the box's database the way claiming writes the first.
fn second_device(data: &Path, first: &Phone) -> Phone {
    let key = DeviceKey::generate();
    let device_id = new_id("d");
    let db = rusqlite::Connection::open(data.join("box.db")).unwrap();
    db.busy_timeout(Duration::from_secs(5)).unwrap();
    db.execute(
        "INSERT INTO devices (id, person_id, public_key, created_at) VALUES (?1, ?2, ?3, ?4)",
        rusqlite::params![device_id, first.person_id, key.public_b64(), sprited::now() as i64 + 1],
    )
    .unwrap();
    Phone {
        http: first.http.clone(),
        base: first.base.clone(),
        key,
        device_id,
        person_id: first.person_id.clone(),
        data_key: first.data_key.clone(),
        household_key: first.household_key.clone(),
        lease_keys: Vec::new(),
    }
}

fn written(data: &Path, device_id: &str) -> i64 {
    let db = rusqlite::Connection::open(data.join("box.db")).unwrap();
    db.busy_timeout(Duration::from_secs(5)).unwrap();
    db.query_row("SELECT last_used FROM devices WHERE id = ?1", [device_id], |r| r.get(0)).unwrap()
}

/// The last use the box wrote down for a device, once it has written one:
/// no request waits for that.
async fn written_soon(data: &Path, device_id: &str) -> i64 {
    for _ in 0..50 {
        if written(data, device_id) > 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    written(data, device_id)
}

async fn give_token(phone: &Phone, token: &str) {
    let target = json!({ "platform": "apns", "token": token, "environment": "sandbox" });
    assert_eq!(phone.send("PUT", "/v1/push", Some(target)).await.0, 200);
}

/// A workflow that says one thing: at once, or at a set moment.
async fn tell(phone: &Phone, words: &str, start: Value) {
    let workflow = json!({
        "name": words,
        "start": start,
        "initial": "SAY",
        "states": { "SAY": { "entry": [{ "tell": words }], "final": true } },
    });
    let (status, said) = phone.send("POST", "/v1/workflows", Some(workflow)).await;
    assert_eq!(status, 200, "{said}");
}

/// The tokens the relay was asked to push `news` to since `from`, once
/// there are `want` of them and no more come.
async fn news(pushes: &Pushes, from: usize, want: usize) -> Vec<String> {
    let tokens = || -> Vec<String> {
        let all = pushes.lock().unwrap();
        all[from..].iter().filter(|p| p.kind == "news").map(|p| p.token.clone()).collect()
    };
    for _ in 0..150 {
        if tokens().len() >= want {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let mut got = tokens();
    got.sort();
    got
}

#[tokio::test(flavor = "multi_thread")]
async fn a_notice_goes_to_the_device_in_use_or_to_all() {
    let dir = tempfile::tempdir().unwrap();
    let (relay, pushes) = push_relay().await;
    // A device stays in use for two seconds here, not five minutes.
    let env = [("SPRITE_PUSH_URL", relay), ("SPRITE_TEST_IN_USE_SECS", "2".to_string())];
    let sprite = BoxProc::start_with(SPRITED, dir.path(), &env).await;
    let a = Phone::claim(sprite.addr, &sprite.claim_link(), "Noor").await;
    let b = second_device(dir.path(), &a);
    give_token(&a, "token-a").await;
    give_token(&b, "token-b").await;

    // ---- one in use: it gets the notice and the other does not ----
    tokio::time::sleep(Duration::from_secs(3)).await;
    tell(&a, "Only where you are", json!({ "now": true })).await;
    assert_eq!(news(&pushes, 0, 1).await, ["token-a"]);

    // ---- none in use: all get it ----
    let from = pushes.lock().unwrap().len();
    let later = (chrono::Utc::now() + chrono::Duration::seconds(5)).to_rfc3339();
    tell(&a, "Everywhere", json!({ "at": later })).await;
    assert_eq!(news(&pushes, from, 2).await, ["token-a", "token-b"]);

    // ---- a device that asks for the words of a notice is not thereby in use ----
    let from = pushes.lock().unwrap().len();
    let later = (chrono::Utc::now() + chrono::Duration::seconds(7)).to_rfc3339();
    tell(&a, "Everywhere again", json!({ "at": later })).await;
    let notices: Vec<Notice> = a.get("/v1/notices").await;
    let seq = notices.first().expect("a notice").seq;
    tokio::time::sleep(Duration::from_secs(3)).await;
    // Each woken device does that on its own; so it does to keep its lease.
    for phone in [&a, &b] {
        assert_eq!(phone.send("GET", &format!("/v1/notices/{seq}"), None).await.0, 200);
        assert_eq!(phone.send("GET", "/v1/lease", None).await.0, 200);
    }
    let listed: Vec<DeviceInfo> = serde_json::from_value(a.send("GET", "/v1/devices", None).await.1).unwrap();
    // Asking for that list is use of the first device, for two seconds.
    assert!(listed.iter().all(|d| d.in_use == d.this), "{listed:?}");
    assert_eq!(news(&pushes, from, 2).await, ["token-a", "token-b"]);

    // The relay still hears a token and a kind, and nothing about presence.
    let sent = serde_json::to_string(&*pushes.lock().unwrap()).unwrap();
    assert!(
        !sent.contains("last_used") && !sent.contains("in_use") && !sent.contains(&a.device_id),
        "{sent}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn of_two_devices_in_use_the_most_recent_gets_the_notice() {
    let dir = tempfile::tempdir().unwrap();
    let (relay, pushes) = push_relay().await;
    let sprite = BoxProc::start_with(SPRITED, dir.path(), &[("SPRITE_PUSH_URL", relay)]).await;
    let a = Phone::claim(sprite.addr, &sprite.claim_link(), "Noor").await;
    let b = second_device(dir.path(), &a);
    give_token(&a, "token-a").await;
    give_token(&b, "token-b").await;

    // Both made a request a moment ago; whoever made the last one gets it.
    tell(&b, "On the second", json!({ "now": true })).await;
    assert_eq!(news(&pushes, 0, 1).await, ["token-b"]);
    let from = pushes.lock().unwrap().len();
    tell(&a, "On the first", json!({ "now": true })).await;
    assert_eq!(news(&pushes, from, 1).await, ["token-a"]);

    // ---- the list of devices says when each was last used ----
    let before = sprited::now();
    let listed: Vec<DeviceInfo> = b.get("/v1/devices").await;
    assert_eq!(listed.len(), 2);
    assert_eq!(
        (listed[0].device_id.as_str(), listed[0].this, listed[0].name.as_str()),
        (b.device_id.as_str(), true, "")
    );
    assert_eq!(
        (listed[1].device_id.as_str(), listed[1].this, listed[1].name.as_str()),
        (a.device_id.as_str(), false, "Test phone")
    );
    assert!(
        listed.iter().all(|d| d.in_use && d.last_used + 60 > before && d.last_used <= sprited::now()),
        "{listed:?}"
    );
    assert!(listed[0].last_used >= listed[1].last_used);

    // ---- many requests, one write: the box writes a device's last use at most once a minute ----
    let first = written_soon(dir.path(), &a.device_id).await;
    assert!(first > 0);
    tokio::time::sleep(Duration::from_millis(1100)).await;
    for _ in 0..5 {
        let _: Vec<DeviceInfo> = a.get("/v1/devices").await;
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(written(dir.path(), &a.device_id), first);
    // What the list shows is still up to date.
    let listed: Vec<DeviceInfo> = a.get("/v1/devices").await;
    assert!(listed[0].this && listed[0].last_used > first as u64, "{listed:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_restart_wakes_every_leased_device_whichever_is_in_use() {
    let dir = tempfile::tempdir().unwrap();
    let (relay, pushes) = push_relay().await;
    let env = [("SPRITE_PUSH_URL", relay)];
    let socket = test_listener();
    let addr = socket.local_addr().unwrap();
    let sprite = BoxProc::start_on(SPRITED, dir.path(), &socket, None, &env).await;
    let mut a = Phone::claim(addr, &sprite.claim_link(), "Noor").await;
    let mut b = second_device(dir.path(), &a);
    give_token(&a, "token-a").await;
    give_token(&b, "token-b").await;
    assert_eq!(b.lease("/v1/lease").await.0, 200);
    assert_eq!(a.lease("/v1/lease").await.0, 200);

    // The first device is the one in use: a notice would go to it alone.
    tell(&a, "Where you are", json!({ "now": true })).await;
    assert_eq!(news(&pushes, 0, 1).await, ["token-a"]);

    // Unlocking does not depend on that: both are asked.
    sprite.stop();
    let from = pushes.lock().unwrap().len();
    let _sprite = BoxProc::start_on(SPRITED, dir.path(), &socket, None, &env).await;
    let woken = || -> Vec<String> {
        let all = pushes.lock().unwrap();
        let mut tokens: Vec<String> = all[from..].iter().filter(|p| p.kind == "restart").map(|p| p.token.clone()).collect();
        tokens.sort();
        tokens.dedup();
        tokens
    };
    for _ in 0..100 {
        if woken().len() == 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(woken(), ["token-a", "token-b"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn after_a_restart_the_box_goes_by_what_it_wrote_down() {
    let dir = tempfile::tempdir().unwrap();
    let (relay, pushes) = push_relay().await;
    let env = [("SPRITE_PUSH_URL", relay)];
    let socket = test_listener();
    let addr = socket.local_addr().unwrap();
    let sprite = BoxProc::start_on(SPRITED, dir.path(), &socket, None, &env).await;
    let mut a = Phone::claim(addr, &sprite.claim_link(), "Noor").await;
    let mut b = second_device(dir.path(), &a);
    give_token(&a, "token-a").await;
    give_token(&b, "token-b").await;
    assert_eq!(a.lease("/v1/lease").await.0, 200);
    assert_eq!(b.lease("/v1/lease").await.0, 200);

    // Used within the same minute, the first one last: the box wrote down
    // one time for each, and those do not say which was last.
    let later = (chrono::Utc::now() + chrono::Duration::seconds(8)).to_rfc3339();
    tell(&a, "After the restart", json!({ "at": later })).await;
    let wrote_a = written_soon(dir.path(), &a.device_id).await;
    let wrote_b = written_soon(dir.path(), &b.device_id).await;
    assert!(wrote_a > 0 && wrote_b > 0 && (wrote_a - wrote_b).abs() < 60);

    sprite.stop();
    let from = pushes.lock().unwrap().len();
    let _sprite = BoxProc::start_on(SPRITED, dir.path(), &socket, None, &env).await;
    // A woken device opens the box again. That is not a person using it.
    assert_eq!(b.lease("/v1/lease/answer").await.0, 200);

    // ---- two times too close to tell apart: the notice goes to all ----
    assert_eq!(news(&pushes, from, 2).await, ["token-a", "token-b"]);

    // ---- a restart does not make the box write a device's last use sooner ----
    for _ in 0..3 {
        let listed: Vec<DeviceInfo> = a.get("/v1/devices").await;
        assert!(listed[0].this && listed[0].in_use && listed[0].last_used >= wrote_a as u64, "{listed:?}");
    }
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(sprited::now() < wrote_a as u64 + 60, "this test took over a minute");
    assert_eq!(written(dir.path(), &a.device_id), wrote_a);

    // ---- a device seen since the restart is the one in use ----
    let from = pushes.lock().unwrap().len();
    tell(&a, "Where you are", json!({ "now": true })).await;
    assert_eq!(news(&pushes, from, 1).await, ["token-a"]);
}

type Held = tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

/// A desktop holds a connection to the box, to be told of notices on it.
async fn hold(desk: &Phone, addr: std::net::SocketAddr) -> Result<Held, u16> {
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    let info: Info = desk.http.get(format!("{}/v1/info", desk.base)).send().await.unwrap().json().await.unwrap();
    let mut roots = rustls::RootCertStore::empty();
    roots.add(sprited::hub::pem_to_der(&info.cert_pem).unwrap().into()).unwrap();
    let tls = rustls::ClientConfig::builder().with_root_certificates(roots).with_no_client_auth();
    let path = "/v1/held";
    let time = sprited::now();
    let mut request = format!("wss://{TLS_NAME}:{}{path}", addr.port()).into_client_request().unwrap();
    let headers = request.headers_mut();
    headers.insert(H_DEVICE, desk.device_id.parse().unwrap());
    headers.insert(H_TIME, time.to_string().parse().unwrap());
    headers.insert(H_SIG, desk.key.sign("GET", path, time, b"").parse().unwrap());
    let stream = tokio::net::TcpStream::connect(addr).await.unwrap();
    let connector = tokio_tungstenite::Connector::Rustls(Arc::new(tls));
    match tokio_tungstenite::client_async_tls_with_config(request, stream, None, Some(connector)).await {
        Ok((held, _)) => Ok(held),
        Err(tokio_tungstenite::tungstenite::Error::Http(answer)) => Err(answer.status().as_u16()),
        Err(other) => panic!("no connection: {other}"),
    }
}

/// The notices the box told of on a held connection within a few seconds, by their words.
async fn told(held: &mut Held, desk: &Phone) -> Vec<String> {
    use futures_util::StreamExt;
    use tokio_tungstenite::tungstenite::Message;
    let mut out = Vec::new();
    while let Ok(Some(Ok(message))) = tokio::time::timeout(Duration::from_secs(3), held.next()).await {
        if let Message::Text(text) = message {
            let news: HeldNews = serde_json::from_str(&text).unwrap();
            // Asking for its words is what a device does on its own.
            let notice: Notice = desk.get(&format!("/v1/notices/{}", news.notice)).await;
            out.push(notice.title);
        }
    }
    out
}

/// A request a device makes on its own, with nobody at it.
async fn on_its_own(desk: &Phone, path: &str) -> u16 {
    let time = sprited::now();
    let req = desk
        .http
        .get(format!("{}{path}", desk.base))
        .header(H_DEVICE, &desk.device_id)
        .header(H_TIME, time.to_string())
        .header(H_SIG, desk.key.sign("GET", path, time, b""))
        .header(H_OWN, "1");
    req.send().await.unwrap().status().as_u16()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_desktop_holding_a_connection_is_told_on_it() {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let dir = tempfile::tempdir().unwrap();
    let (relay, pushes) = push_relay().await;
    let env = [("SPRITE_PUSH_URL", relay), ("SPRITE_TEST_IN_USE_SECS", "2".to_string())];
    let sprite = BoxProc::start_with(SPRITED, dir.path(), &env).await;
    let phone = Phone::claim(sprite.addr, &sprite.claim_link(), "Noor").await;
    let desk = second_device(dir.path(), &phone);
    give_token(&phone, "token-a").await;
    // Only a paired device may hold one.
    let stranger = Phone {
        key: DeviceKey::generate(),
        ..second_device(dir.path(), &phone)
    };
    assert_eq!(hold(&stranger, sprite.addr).await.err(), Some(401));

    // ---- the desktop is in use but holds no connection: the phone is told, as before ----
    tokio::time::sleep(Duration::from_secs(3)).await;
    tell(&desk, "Nowhere else to say it", json!({ "now": true })).await;
    assert_eq!(news(&pushes, 0, 1).await, ["token-a"]);

    // ---- it holds one and is in use: it is told there, and the phone stays quiet ----
    let mut held = hold(&desk, sprite.addr).await.unwrap();
    tokio::time::sleep(Duration::from_secs(3)).await;
    let from = pushes.lock().unwrap().len();
    tell(&desk, "At the desk", json!({ "now": true })).await;
    assert_eq!(told(&mut held, &desk).await, ["At the desk"]);
    assert!(news(&pushes, from, 1).await.is_empty());

    // ---- what the app asks on its own is not the person using it: with none in use, all are told ----
    let later = (chrono::Utc::now() + chrono::Duration::seconds(6)).to_rfc3339();
    tell(&desk, "Everywhere", json!({ "at": later })).await;
    for _ in 0..5 {
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(on_its_own(&desk, "/v1/todo").await, 200);
    }
    assert_eq!(told(&mut held, &desk).await, ["Everywhere"]);
    assert_eq!(news(&pushes, from, 1).await, ["token-a"]);

    // ---- the connection is gone: the desktop is not told any more, in use or not ----
    drop(held);
    tokio::time::sleep(Duration::from_secs(3)).await;
    let from = pushes.lock().unwrap().len();
    tell(&desk, "The app was closed", json!({ "now": true })).await;
    assert_eq!(news(&pushes, from, 1).await, ["token-a"]);
    sprite.stop();
}
