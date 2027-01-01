//! Photos and voice notes in a conversation: the model is shown the
//! latest few photos beside what was said, a voice note reaches it as
//! the words the phone heard, and what the model says it is doing shows
//! while it works. A model that takes no pictures still answers the
//! words. The model is a stand-in.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::http::StatusCode;
use axum::{Json, Router, extract::State, routing::get, routing::post};
use serde_json::{Value, json};
use sprite_proto::*;
use sprite_testkit::*;

const SPRITED: &str = env!("CARGO_BIN_EXE_sprited");

type Asked = Arc<Mutex<Vec<Value>>>;

fn says(text: &str) -> Value {
    json!({ "stop_reason": "end_turn", "content": [{ "type": "text", "text": text }] })
}

/// The words of a message the model was sent, whether plain or in parts.
fn words(message: &Value) -> String {
    match &message["content"] {
        Value::String(text) => text.clone(),
        Value::Array(blocks) => blocks.iter().filter_map(|b| b["text"].as_str()).collect::<Vec<_>>().join("\n"),
        _ => String::new(),
    }
}

/// The photos among everything the model was sent in one request.
fn photos(body: &Value) -> Vec<Value> {
    body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|m| m["content"].as_array())
        .flatten()
        .filter(|b| b["type"] == "image")
        .cloned()
        .collect()
}

/// A model that says how many photos it was shown; asked what is
/// connected it says so and looks, slowly; asked to be a model without
/// eyes it refuses any request with a photo in it.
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
                if last["content"][0]["type"] == "tool_result" {
                    // Long enough for the phone to see what it said it was doing.
                    tokio::time::sleep(Duration::from_millis(600)).await;
                    return (StatusCode::OK, Json(says("Two sources.")));
                }
                let said = words(&last);
                let shown = photos(&body).len();
                if said.contains("no eyes") && shown > 0 {
                    return (StatusCode::BAD_REQUEST, Json(json!({ "error": { "message": "this model takes no images" } })));
                }
                if said.contains("connected") {
                    return (
                        StatusCode::OK,
                        Json(json!({ "stop_reason": "tool_use", "content": [
                            { "type": "text", "text": "**Looking at what is connected.**\nThen I will say." },
                            { "type": "tool_use", "id": "use_1", "name": "sources", "input": {} },
                        ] })),
                    );
                }
                (StatusCode::OK, Json(says(&format!("{shown} shown."))))
            }),
        )
        .with_state(asked);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    addr
}

/// A file that begins as a PNG does, and differs by its number.
fn png(n: u8) -> Vec<u8> {
    let mut out = b"\x89PNG\r\n\x1a\n".to_vec();
    out.extend([n; 40]);
    out
}

async fn hand(phone: &Phone, name: &str, body: &[u8], heard: &str) -> ChatFile {
    phone.post("/v1/files", json!({ "name": name, "data": b64(body), "heard": heard })).await
}

/// Say something with files and wait for the box's answer to it.
async fn say(phone: &Phone, text: &str, files: &[&ChatFile]) -> ChatMessage {
    let ids: Vec<&str> = files.iter().map(|f| f.id.as_str()).collect();
    let _: Chat = phone.post("/v1/chat", json!({ "text": text, "files": ids })).await;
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
async fn photos_are_shown_and_a_voice_note_is_heard() {
    let dir = tempfile::tempdir().unwrap();
    let asked: Asked = Default::default();
    let addr = model(asked.clone()).await;
    let env = [("SPRITE_MODEL_URL", format!("http://{addr}"))];
    let sprite = BoxProc::start_with(SPRITED, &dir.path().join("data"), &env).await;
    let phone = Phone::claim(sprite.addr, &sprite.claim_link(), "Noor").await;
    assert_eq!(phone.send("PUT", "/v1/model", Some(json!({ "key": "a-key" }))).await.0, 200);

    // A photo is known by its bytes, whatever it is called, and comes back as it went.
    let receipt = hand(&phone, "IMG_0042", &png(1), "").await;
    assert_eq!(
        (receipt.kind.as_str(), receipt.about.as_str(), receipt.heard.as_str()),
        ("photo", "A photo.", "")
    );
    let back: FileDown = phone.get(&format!("/v1/files/{}", receipt.id)).await;
    assert_eq!(
        (back.name.as_str(), back.kind.as_str(), unb64(&back.data).unwrap()),
        ("IMG_0042", "photo", png(1))
    );
    assert_eq!(phone.send("GET", "/v1/files/file_nowhere", None).await.0, 404);

    // Said with a photo, the model is shown it, before the words.
    let answer = say(&phone, "What did I pay?", &[&receipt]).await;
    assert_eq!(answer.text, "1 shown.");
    let sent = asked.lock().unwrap().last().unwrap().clone();
    let content = sent["messages"][0]["content"].as_array().unwrap().clone();
    assert_eq!(
        (
            content[0]["type"].as_str(),
            content[0]["source"]["media_type"].as_str(),
            content[0]["source"]["data"].as_str()
        ),
        (Some("image"), Some("image/png"), Some(b64(&png(1)).as_str()))
    );
    let said = content[1]["text"].as_str().unwrap();
    assert!(said.starts_with("What did I pay?") && said.contains("You are shown it here."), "{said}");

    // Several at once; of all the photos of a conversation only the latest four are shown.
    let more: Vec<ChatFile> = hand_each(&phone, &[2, 3, 4, 5]).await;
    let answer = say(&phone, "And these?", &more.iter().collect::<Vec<_>>()).await;
    assert_eq!(answer.text, "4 shown.");
    let sent = asked.lock().unwrap().last().unwrap().clone();
    assert_eq!(
        sent["messages"][0]["content"].as_str().map(|w| w.contains("not shown to you again")),
        Some(true),
        "{sent}"
    );
    assert_eq!(photos(&sent).len(), 4);

    // A voice note: the recording is kept, and the model gets what the phone heard as their words.
    let note = hand(&phone, "note.m4a", &[0, 0, 0, 24, 102, 116, 121, 112], "Remind me to call Sam on Thursday").await;
    assert_eq!((note.kind.as_str(), note.heard.as_str()), ("voice note", "Remind me to call Sam on Thursday"));
    say(&phone, "", &[&note]).await;
    let sent = asked.lock().unwrap().last().unwrap().clone();
    let last = words(sent["messages"].as_array().unwrap().last().unwrap());
    assert!(
        last.contains("in a voice note") && last.ends_with("Remind me to call Sam on Thursday"),
        "{last}"
    );
    let chat: Chat = phone.get("/v1/chat").await;
    let kept = chat.messages.iter().rev().find(|m| m.from == "you").unwrap();
    assert_eq!(kept.files[0].heard, "Remind me to call Sam on Thursday");
    // One the phone made nothing of is said to be so.
    let mumble = hand(&phone, "mumble.m4a", &[1, 2, 3], "  ").await;
    assert!(mumble.about.contains("no words"), "{}", mumble.about);

    // A model that takes no pictures is asked again without them, and told why.
    let answer = say(&phone, "You have no eyes", &[&receipt]).await;
    assert_eq!(answer.text, "0 shown.");
    let sent = asked.lock().unwrap().last().unwrap().clone();
    assert!(sent["messages"].to_string().contains("could not be shown it"), "{sent}");
}

/// Hand over a photo for each number, one after the other.
async fn hand_each(phone: &Phone, numbers: &[u8]) -> Vec<ChatFile> {
    let mut out = Vec::new();
    for n in numbers {
        out.push(hand(phone, &format!("photo{n}.png"), &png(*n), "").await);
    }
    out
}

#[tokio::test(flavor = "multi_thread")]
async fn what_the_model_says_it_is_doing_shows_while_it_works() {
    let dir = tempfile::tempdir().unwrap();
    let asked: Asked = Default::default();
    let addr = model(asked.clone()).await;
    let env = [("SPRITE_MODEL_URL", format!("http://{addr}"))];
    let sprite = BoxProc::start_with(SPRITED, &dir.path().join("data"), &env).await;
    let phone = Phone::claim(sprite.addr, &sprite.claim_link(), "Noor").await;
    assert_eq!(phone.send("PUT", "/v1/model", Some(json!({ "key": "a-key" }))).await.0, 200);

    let _: Chat = phone.post("/v1/chat", json!({ "text": "What is connected?" })).await;
    let mut doing = String::new();
    let answer = loop {
        let chat: Chat = phone.get("/v1/chat").await;
        let last = chat.messages.last().unwrap().clone();
        if last.state == "thinking" && !last.doing.is_empty() {
            doing = last.doing.clone();
        }
        if last.from == "sprite" && last.state != "thinking" {
            break last;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    // Its first line, without the marks and the full stop; gone once it has answered.
    assert_eq!(doing, "Looking at what is connected");
    assert_eq!(
        (answer.text.as_str(), answer.doing.as_str(), answer.steps.as_slice()),
        ("Two sources.", "", ["sources".to_string()].as_slice())
    );
    // The system text tells it to say so.
    let system = asked.lock().unwrap()[0]["system"].as_str().unwrap().to_string();
    assert!(system.contains("first write one short line saying what you are doing"), "{system}");
}
