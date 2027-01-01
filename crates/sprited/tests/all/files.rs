//! Handing the box a file in a conversation: it is read on the box, the
//! model is told what the box made of it and reads its text only on
//! asking, and the lines of a statement become transactions, each once.
//! The model is a stand-in.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::{Json, Router, extract::State, routing::get, routing::post};
use base64::Engine;
use serde_json::{Value, json};
use sprite_proto::*;
use sprite_testkit::*;

const SPRITED: &str = env!("CARGO_BIN_EXE_sprited");

type Asked = Arc<Mutex<Vec<Value>>>;

fn uses(name: &str, input: Value) -> Value {
    json!({ "stop_reason": "tool_use", "content": [{ "type": "tool_use", "id": "use_1", "name": name, "input": input }] })
}

fn says(text: &str) -> Value {
    json!({ "stop_reason": "end_turn", "content": [{ "type": "text", "text": text }] })
}

/// The id of the file named in what the model was told.
fn file_id(words: &str) -> String {
    let at = words.rfind("id `file_").expect("a file's id") + 4;
    words[at..].chars().take_while(|c| *c != '`').collect()
}

/// A model that keeps a statement when asked to keep, reads a file when
/// asked what it says, and repeats what a tool gave it.
async fn model(asked: Asked) -> std::net::SocketAddr {
    let app = Router::new()
        .route("/v1/models/{id}", get(|| async { Json(json!({ "id": "a-model" })) }))
        .route(
            "/v1/messages",
            post(|State(asked): State<Asked>, Json(body): Json<Value>| async move {
                if !names_a_conversation(&body) {
                    asked.lock().unwrap().push(body.clone());
                }
                let last = body["messages"].as_array().unwrap().last().cloned().unwrap();
                if let Some(back) = last["content"][0]["content"].as_str() {
                    return Json(says(back));
                }
                let words = last["content"].as_str().unwrap_or("");
                // The file may have come with something said earlier.
                let all = body["messages"].to_string();
                Json(if words.contains("Keep") {
                    uses("statement_keep", json!({ "file": file_id(&all), "account": "Card" }))
                } else if words.contains("What does it say") {
                    uses("file_read", json!({ "file": file_id(&all) }))
                } else if words.contains("Sum") {
                    uses(
                        "query",
                        json!({ "sql": "SELECT count(*) AS n, sum(amount) AS total, min(account) AS account FROM \"transaction\"" }),
                    )
                } else {
                    says("Fine.")
                })
            }),
        )
        .with_state(asked);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    addr
}

/// A one-page PDF with these lines of text on it.
fn pdf(lines: &[&str]) -> Vec<u8> {
    let mut text = String::from("BT /F1 11 Tf\n");
    for (n, line) in lines.iter().enumerate() {
        text.push_str(&format!("1 0 0 1 50 {} Tm ({line}) Tj\n", 780 - 16 * n));
    }
    text.push_str("ET");
    let objects = [
        "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_string(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 595 842] /Contents 4 0 R /Resources << /Font << /F1 5 0 R >> >> >>".to_string(),
        format!("<< /Length {} >>\nstream\n{text}\nendstream", text.len()),
        "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica /Encoding /WinAnsiEncoding >>".to_string(),
    ];
    let mut out = b"%PDF-1.4\n".to_vec();
    let mut at = Vec::new();
    for (n, object) in objects.iter().enumerate() {
        at.push(out.len());
        out.extend(format!("{} 0 obj\n{object}\nendobj\n", n + 1).bytes());
    }
    let xref = out.len();
    out.extend(format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1).bytes());
    for place in at {
        out.extend(format!("{place:010} 00000 n \n").bytes());
    }
    out.extend(format!("trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n", objects.len() + 1).bytes());
    out
}

async fn hand(phone: &Phone, name: &str, body: &[u8]) -> ChatFile {
    phone
        .post(
            "/v1/files",
            json!({ "name": name, "data": base64::engine::general_purpose::STANDARD.encode(body) }),
        )
        .await
}

/// Say something with files and wait for the box's answer to it.
async fn say(phone: &Phone, text: &str, files: &[&ChatFile]) -> ChatMessage {
    let ids: Vec<&str> = files.iter().map(|f| f.id.as_str()).collect();
    let kept: Chat = phone.post("/v1/chat", json!({ "text": text, "files": ids })).await;
    assert_eq!(
        kept.messages[0].files.iter().map(|f| f.name.as_str()).collect::<Vec<_>>(),
        files.iter().map(|f| f.name.as_str()).collect::<Vec<_>>()
    );
    for _ in 0..200 {
        let chat: Chat = phone.get("/v1/chat").await;
        let last = chat.messages.last().unwrap().clone();
        if last.from == "sprite" && last.state != "thinking" {
            return last;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("no answer to {text:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_statement_handed_over_becomes_transactions() {
    let dir = tempfile::tempdir().unwrap();
    let asked: Asked = Default::default();
    let addr = model(asked.clone()).await;
    let env = [("SPRITE_MODEL_URL", format!("http://{addr}"))];
    let sprite = BoxProc::start_with(SPRITED, &dir.path().join("data"), &env).await;
    let phone = Phone::claim(sprite.addr, &sprite.claim_link(), "Noor").await;
    assert_eq!(phone.send("PUT", "/v1/model", Some(json!({ "key": "a-key" }))).await.0, 200);

    // A statement as a PDF: the box reads it and says what it is.
    let statement = pdf(&[
        "Card statement October 2026",
        "12-10-2026 Example Hosting Betaling 1.631,00",
        "14-10-2026 Refund Shop Ontvangst 20,00",
        "16-10-2026 Corner Cafe Betaling 4,50",
        "16-10-2026 Corner Cafe Betaling 4,50",
        "20-10-2026 Incasso ING creditcard Ontvangst 900,00",
    ]);
    let file = hand(&phone, "/somewhere/october.pdf", &statement).await;
    assert_eq!(
        (file.name.as_str(), file.kind.as_str(), file.size),
        ("october.pdf", "PDF", statement.len() as u64)
    );
    assert!(
        file.about.contains("A PDF of 1 page.")
            && file
                .about
                .contains("5 lines with a date and an amount, 2026-10-12 to 2026-10-20, 1640.00 out and 20.00 in"),
        "{}",
        file.about
    );

    // Said with nothing but the file, the model hears of it and not of what is in it.
    let answer = say(&phone, "", &[&file]).await;
    assert_eq!(answer.text, "Fine.");
    let sent = asked.lock().unwrap().last().unwrap()["messages"].to_string();
    assert!(
        sent.contains("october.pdf") && sent.contains(&file.id) && sent.contains("reads as a statement"),
        "{sent}"
    );
    assert!(!sent.contains("Example Hosting"), "{sent}");
    let names: Vec<String> = asked.lock().unwrap()[0]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|t| t["name"].as_str().map(str::to_string))
        .collect();
    assert!(
        names.contains(&"file_read".to_string()) && names.contains(&"statement_keep".to_string()),
        "{names:?}"
    );

    // Kept: every line once, the one that pays off the bill left out, the same payment twice on a day kept twice.
    let answer = say(&phone, "Keep it, it is my card", &[]).await;
    assert_eq!(answer.steps, ["statement_keep"]);
    let gave: Value = serde_json::from_str(&answer.text).unwrap();
    assert_eq!(
        (
            gave["kept"].as_u64(),
            gave["already_there"].as_u64(),
            gave["left_out_as_paying_off_the_bill"].as_u64()
        ),
        (Some(4), Some(0), Some(1)),
        "{gave}"
    );
    let answer = say(&phone, "Sum them", &[]).await;
    let found = answer.text.replace([' ', '\n'], "");
    assert!(found.contains("[4,-1620.0,\"Card\"]"), "{}", answer.text);

    // Asked again, nothing is kept twice.
    let answer = say(&phone, "Keep it once more", &[]).await;
    let gave: Value = serde_json::from_str(&answer.text).unwrap();
    assert_eq!((gave["kept"].as_u64(), gave["already_there"].as_u64()), (Some(0), Some(4)), "{gave}");

    // A letter is text to read on asking; it is no statement.
    let letter = hand(&phone, "letter.txt", "Dear Noor,\nthe meter is read on 3 November.\n".as_bytes()).await;
    assert_eq!((letter.kind.as_str(), letter.about.as_str()), ("text", "2 lines of text."));
    let answer = say(&phone, "What does it say?", &[&letter]).await;
    assert_eq!(
        (answer.steps.as_slice(), answer.text.trim()),
        (["file_read".to_string()].as_slice(), "Dear Noor,\nthe meter is read on 3 November.")
    );
    let answer = say(&phone, "Keep it anyway", &[&letter]).await;
    assert!(answer.text.contains("finds no lines with a date and an amount"), "{}", answer.text);

    // What the box cannot read is kept and said so; a file that never arrived cannot be said with.
    let picture = hand(&phone, "photo.heic", &[0, 159, 146, 150]).await;
    assert!(picture.about.contains("cannot read"), "{}", picture.about);
    let (status, why) = phone.send("POST", "/v1/chat", Some(json!({ "text": "Look", "files": ["file_nowhere"] }))).await;
    assert_eq!(status, 400, "{why}");
    assert_eq!(phone.send("POST", "/v1/files", Some(json!({ "name": "empty.txt", "data": "" }))).await.0, 400);

    // The conversation keeps the files with the messages they came with.
    let chat: Chat = phone.get("/v1/chat").await;
    assert_eq!(chat.messages[0].files, vec![file]);
}
