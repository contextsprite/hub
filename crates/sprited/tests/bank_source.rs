//! Bank accounts through Enable Banking: the plugin signs each request
//! with the application's key inside its sandbox, brings in booked
//! transactions and balances, keeps to the few reads a day banks allow,
//! and rows moved from another program become its own rows instead of
//! being there twice. Enable Banking is a stand-in that checks the
//! signature.
//!
//! Fetch the plugins first: scripts/fetch-plugins.sh

use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::{
    Json, Router,
    extract::{Path, RawQuery, Request, State},
    http::StatusCode,
    middleware::{self, Next},
    response::Response,
    routing::get,
};
use base64::Engine;
use rsa::pkcs1v15::{Signature, VerifyingKey};
use rsa::pkcs8::{EncodePrivateKey, LineEnding};
use rsa::sha2::Sha256;
use rsa::signature::Verifier;
use rsa::{RsaPrivateKey, RsaPublicKey};
use serde_json::{Value, json};
use sprite_proto::*;
use sprite_testkit::*;

const SPRITED: &str = env!("CARGO_BIN_EXE_sprited");
const ID: &str = "bank-enablebanking";

fn connectors(dir: &std::path::Path) -> String {
    let from = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/connectors");
    std::fs::create_dir_all(dir).unwrap();
    std::fs::copy(from.join(format!("{ID}.wasm")), dir.join(format!("{ID}.wasm"))).expect("fetch the plugins first: scripts/fetch-plugins.sh");
    let mut manifest: Value = serde_json::from_str(&std::fs::read_to_string(from.join(format!("{ID}.json"))).unwrap()).unwrap();
    manifest["hosts"] = json!(["{host}"]);
    let settings = manifest["settings"].as_array_mut().unwrap();
    for name in ["host", "base_url", "look_ms", "rounds", "daily_hour"] {
        settings.push(json!({ "name": name, "label": name, "default": "" }));
    }
    std::fs::write(dir.join(format!("{ID}.json")), manifest.to_string()).unwrap();
    dir.to_str().unwrap().to_string()
}

#[derive(Clone)]
struct Bank {
    key: RsaPublicKey,
    asked: Arc<Mutex<Vec<String>>>,
}

/// Only a token that names the application and is signed with its key gets in.
async fn signed(State(bank): State<Bank>, request: Request, next: Next) -> Result<Response, StatusCode> {
    let token = request
        .headers()
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .ok_or(StatusCode::UNAUTHORIZED)?;
    let parts: Vec<&str> = token.split('.').collect();
    let decode = |part: &str| {
        base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(part)
            .map_err(|_| StatusCode::UNAUTHORIZED)
    };
    if parts.len() != 3 {
        return Err(StatusCode::UNAUTHORIZED);
    }
    let head: Value = serde_json::from_slice(&decode(parts[0])?).map_err(|_| StatusCode::UNAUTHORIZED)?;
    let signature = Signature::try_from(decode(parts[2])?.as_slice()).map_err(|_| StatusCode::UNAUTHORIZED)?;
    let good = VerifyingKey::<Sha256>::new(bank.key.clone())
        .verify(format!("{}.{}", parts[0], parts[1]).as_bytes(), &signature)
        .is_ok();
    if head["kid"] != "an-app-id" || !good {
        return Err(StatusCode::UNAUTHORIZED);
    }
    Ok(next.run(request).await)
}

async fn service(bank: Bank) -> std::net::SocketAddr {
    let app = Router::new()
        .route("/application", get(|| async { Json(json!({ "name": "An application" })) }))
        .route(
            "/accounts/{uid}/transactions",
            get(|State(bank): State<Bank>, Path(uid): Path<String>, RawQuery(q): RawQuery| async move {
                let q = q.unwrap_or_default();
                bank.asked.lock().unwrap().push(format!("transactions {uid} {q}"));
                // Two pages: the second is asked for with the key the first gave.
                if !q.contains("continuation_key") {
                    return Json(json!({ "continuation_key": "more & more", "transactions": [
                        { "entry_reference": "ref-1", "booking_date": "2026-11-03", "status": "BOOK", "credit_debit_indicator": "DBIT",
                          "transaction_amount": { "amount": "12.50", "currency": "EUR" }, "creditor": { "name": "Greengrocer" },
                          "remittance_information": ["Card payment"] },
                        { "entry_reference": "ref-held", "booking_date": "2026-11-04", "status": "PDNG", "credit_debit_indicator": "DBIT",
                          "transaction_amount": { "amount": "40.00", "currency": "EUR" }, "creditor": { "name": "Hotel" } },
                    ] }));
                }
                assert!(q.contains("continuation_key=more%20%26%20more"), "{q}");
                Json(json!({ "transactions": [
                    { "entry_reference": "ref-2", "booking_date": "2026-11-05", "status": "BOOK", "credit_debit_indicator": "CRDT",
                      "transaction_amount": { "amount": "2000.00", "currency": "EUR" }, "debtor": { "name": "Work" } },
                ] }))
            }),
        )
        .route(
            "/accounts/{uid}/balances",
            get(|State(bank): State<Bank>, Path(uid): Path<String>| async move {
                bank.asked.lock().unwrap().push(format!("balances {uid}"));
                Json(json!({ "balances": [{ "balance_type": "ITAV", "balance_amount": { "amount": "75.25", "currency": "EUR" } }] }))
            }),
        )
        .layer(middleware::from_fn_with_state(bank.clone(), signed))
        .with_state(bank);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    addr
}

async fn until<T, F: AsyncFnMut() -> T>(what: &str, mut ask: F, done: impl Fn(&T) -> bool) -> T {
    for _ in 0..300 {
        let answer = ask().await;
        if done(&answer) {
            return answer;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("timed out waiting for {what}");
}

#[tokio::test(flavor = "multi_thread")]
async fn transactions_and_balances_come_in_signed_for() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    let key = RsaPrivateKey::new(&mut rand::thread_rng(), 2048).unwrap();
    let other = RsaPrivateKey::new(&mut rand::thread_rng(), 2048).unwrap();
    let pem = |k: &RsaPrivateKey| k.to_pkcs8_pem(LineEnding::LF).unwrap().to_string();
    let asked = Arc::new(Mutex::new(Vec::new()));
    let addr = service(Bank {
        key: key.to_public_key(),
        asked: asked.clone(),
    })
    .await;
    let env = [
        ("SPRITE_CONNECTORS", connectors(&dir.path().join("connectors"))),
        ("SPRITE_TEST_PLAIN_CONNECTIONS", "1".to_string()),
    ];
    let sprite = BoxProc::start_with(SPRITED, &data, &env).await;
    let phone = Phone::claim(sprite.addr, &sprite.claim_link(), "Noor").await;
    let info: Info = phone.http.get(format!("{}/v1/info", phone.base)).send().await.unwrap().json().await.unwrap();
    let grants = vec![Grant {
        kind: format!("plugin:{ID}"),
        access: "read".into(),
    }];
    let created: AgentCreated = phone.post("/v1/agents", NewAgent { name: "claude".into(), grants }).await;
    let agent = Agent::connect(sprite.addr, &info.cert_pem, &created.token).await;

    let sessions = json!([{ "bank": "A Bank", "session_id": "s1", "valid_until": "2030-01-01T00:00:00+00:00",
        "accounts": [{ "uid": "acc-1", "name": "Current", "iban": "NL00BANK0000000001" }] }]);
    let with = |pem: String| {
        json!({ "connector": ID, "name": "", "settings": {
            "app_id": "an-app-id", "private_key": pem, "sessions": sessions.to_string(),
            "host": addr.to_string(), "base_url": format!("http://{addr}"), "look_ms": "200", "daily_hour": "0",
        } })
    };

    // A key that is not the application's is told at once, and nothing is kept.
    let (status, said) = phone.send("POST", "/v1/sources", Some(with(pem(&other)))).await;
    assert_eq!(status, 400);
    assert!(said["error"].as_str().unwrap().contains("did not accept the application id and key"), "{said}");
    let (status, said) = phone.send("POST", "/v1/sources", Some(with("not a key".into()))).await;
    assert_eq!(status, 400);
    assert!(said["error"].as_str().unwrap().contains("PEM"), "{said}");
    assert!(phone.get::<Vec<SourceInfo>>("/v1/sources").await.is_empty());

    // With the right key the day's read happens by itself: booked
    // transactions from every page, and not among them the one the bank only holds.
    let _: SourceInfo = phone.post("/v1/sources", with(pem(&key))).await;
    let count = "SELECT count(*) FROM \"transaction\"";
    until(
        "the transactions",
        async || agent.call("query", json!({ "sql": count })).await["rows"][0][0].clone(),
        |n| *n == json!(2),
    )
    .await;
    let sql = "SELECT id IS NOT NULL, title, day, amount, counterparty, bank, account FROM \"transaction\" ORDER BY day";
    let rows = agent.call("query", json!({ "sql": sql })).await["rows"].clone();
    assert_eq!(
        rows,
        json!([
            [1, "Greengrocer: -12.50 EUR", "2026-11-03", -12.5, "Greengrocer", "A Bank", "Current"],
            [1, "Work: 2000.00 EUR", "2026-11-05", 2000.0, "Work", "A Bank", "Current"],
        ])
    );
    // What the bank only holds is not a transaction yet: it is kept apart, as what is reserved now.
    let held = agent
        .call("query", json!({ "sql": "SELECT title, day, amount FROM reserved_transaction" }))
        .await["rows"]
        .clone();
    assert_eq!(held, json!([["Hotel: -40.00 EUR", "2026-11-04", -40.0]]));
    until(
        "the balance",
        async || agent.call("query", json!({ "sql": "SELECT count(*) FROM balance" })).await["rows"][0][0].clone(),
        |n| *n == json!(1),
    )
    .await;
    let balances = agent.call("query", json!({ "sql": "SELECT title, amount, access_until FROM balance" })).await["rows"].clone();
    assert_eq!(balances, json!([["A Bank Current: 75.25 EUR", 75.25, "2030-01-01"]]));

    // It asked once, from ninety days back, and does not ask again the same day.
    tokio::time::sleep(Duration::from_millis(700)).await;
    let first = asked.lock().unwrap().clone();
    assert_eq!(first.len(), 3, "{first:?}");
    assert!(first[0].starts_with("transactions acc-1 date_from=20"), "{first:?}");
    assert_eq!(first[2], "balances acc-1");

    // Asked to look now, it does, until the day's reads are used up.
    let status = agent.call(&format!("{ID}_status"), json!({})).await;
    assert_eq!(status["reads_left_today"], json!({ "transactions": 3, "balances": 3 }));
    assert_eq!(status["banks"], json!([{ "bank": "A Bank", "accounts": 1, "lasts_until": "2030-01-01" }]));
    for _ in 0..3 {
        let did = agent.call(&format!("{ID}_refresh"), json!({})).await;
        assert_eq!((did["transactions"].as_u64(), did["balances"].as_u64()), (Some(2), Some(1)), "{did}");
    }
    let said = agent.refused(&format!("{ID}_refresh"), json!({})).await;
    assert!(said.contains("as often as they allow today"), "{said}");
    // After the first read it asks from a few days before yesterday, not ninety.
    let later = asked.lock().unwrap().clone();
    assert_ne!(later[3], first[0], "{later:?}");

    // Rows moved from another program, some of them the same payments,
    // become this source's own rows: nothing is there twice.
    std::fs::create_dir_all(data.join("import")).unwrap();
    let plain = json!({ "table": "transaction", "columns": [{ "name": "amount", "type": "number" }, { "name": "day", "type": "date" }],
        "rows": [{ "key": "acc-1:old-1", "at": "2025-03-01", "title": "Baker: -3.10 EUR", "day": "2025-03-01", "amount": -3.1 }] });
    let moved = json!({ "table": "transaction", "source": ID, "columns": [{ "name": "amount", "type": "number" }, { "name": "day", "type": "date" }],
        "rows": [
            { "key": "acc-1:old-1", "at": "2025-03-01", "title": "Baker: -3.10 EUR", "day": "2025-03-01", "amount": -3.1 },
            { "key": "acc-1:ref-1", "at": "2026-11-03", "title": "Greengrocer: -12.50 EUR", "day": "2026-11-03", "amount": -12.5 },
        ] });
    for (name, body) in [("a.json", plain), ("b.json", moved)] {
        let file = data.join("import").join(name);
        std::fs::write(&file, body.to_string()).unwrap();
        until("the file to be taken", async || file.exists(), |there| !there).await;
    }
    let rows = agent.call("query", json!({ "sql": "SELECT title FROM \"transaction\" ORDER BY day" })).await["rows"].clone();
    assert_eq!(rows, json!([["Baker: -3.10 EUR"], ["Greengrocer: -12.50 EUR"], ["Work: 2000.00 EUR"]]));
}
