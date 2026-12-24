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
    let first = written(dir.path(), &a.device_id);
    assert!(first > 0);
    tokio::time::sleep(Duration::from_millis(1100)).await;
    for _ in 0..5 {
        let _: Vec<DeviceInfo> = a.get("/v1/devices").await;
    }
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
    let addr = free_addr();
    let sprite = BoxProc::start_on(SPRITED, dir.path(), addr, &env).await;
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
    let _sprite = BoxProc::start_on(SPRITED, dir.path(), addr, &env).await;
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
