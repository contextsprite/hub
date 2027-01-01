//! Stand-ins for a call: a model that answers in events, as Mistral's do
//! when asked to, and Mistral's two voice services. The "sound" a device
//! sends is the text of what is said, and the sound that comes back is
//! the text that was spoken. For the box's own tests and the apps'.

use std::sync::{Arc, Mutex};

use axum::extract::ws::{Message as Ws, WebSocket, WebSocketUpgrade};
use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use axum::{Json, Router, extract::State, routing::get, routing::post};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;
use serde_json::{Value, json};

/// Every request the model was sent.
pub type Asked = Arc<Mutex<Vec<Value>>>;

fn keyed(headers: &HeaderMap) -> bool {
    headers.get("authorization").and_then(|v| v.to_str().ok()) == Some("Bearer m-key")
}

/// An answer as Mistral sends it while writing: a few letters at a time.
fn written(text: &str, calls: Value) -> impl IntoResponse {
    let letters: Vec<char> = text.chars().collect();
    let mut events = String::new();
    for piece in letters.chunks(5) {
        let delta = json!({ "choices": [{ "index": 0, "delta": { "content": piece.iter().collect::<String>() }, "finish_reason": null }] });
        events.push_str(&format!("data: {delta}\n\n"));
    }
    let last = json!({ "choices": [{ "index": 0, "delta": { "content": "", "tool_calls": calls }, "finish_reason": "stop" }],
        "usage": { "prompt_tokens": 7, "completion_tokens": 3 } });
    events.push_str(&format!("data: {last}\n\ndata: [DONE]\n\n"));
    ([("content-type", "text/event-stream")], events)
}

/// Writes down "sound" that is text: a turn starts with the first sound
/// that is not silence and ends with the first silence after it. The last
/// words come after the turn has ended, as they may.
async fn listens(mut socket: WebSocket) {
    let first: Value = match socket.recv().await {
        Some(Ok(Ws::Text(text))) => serde_json::from_str(&text).unwrap(),
        _ => return,
    };
    assert_eq!(first["type"], "session.update");
    assert_eq!(first["session"]["audio_format"], json!({ "encoding": "pcm_s16le", "sample_rate": 16000 }));
    assert!(first["session"]["turn_detection"].is_object());
    let mut late = None;
    while let Some(Ok(Ws::Text(text))) = socket.recv().await {
        let event: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(event["type"], "input_audio.append");
        let sound = B64.decode(event["audio"].as_str().unwrap()).unwrap();
        let mut send = Vec::new();
        if sound.iter().all(|b| *b == 0) {
            if let Some(rest) = late.take() {
                send.push(json!({ "type": "turn.end", "time_s": 1.0, "end_reason": "threshold" }));
                send.push(json!({ "type": "transcription.text.delta", "text": rest }));
            }
        } else {
            let said = String::from_utf8(sound).unwrap();
            let (now, rest) = said.trim_end().split_at(said.trim_end().len() / 2);
            send.push(json!({ "type": "turn.start", "time_s": 0.1 }));
            send.push(json!({ "type": "transcription.text.delta", "text": format!(" {now}") }));
            late = Some(rest.to_string());
        }
        for event in send {
            if socket.send(Ws::text(event.to_string())).await.is_err() {
                return;
            }
        }
    }
}

/// Speaks by sending the text back as the sound. A phrase with "story"
/// in it takes two seconds to play.
async fn speaks(mut socket: WebSocket) {
    let mut text = String::new();
    let mut first = true;
    while let Some(Ok(Ws::Text(message))) = socket.recv().await {
        let event: Value = serde_json::from_str(&message).unwrap();
        match event["type"].as_str().unwrap() {
            "session.update" => {
                assert!(first);
                assert_eq!(event["session"]["response_format"], "pcm");
                // The real one refuses a language: "language is not supported for this model."
                assert!(event["session"].get("language").is_none());
            }
            "input_text.append" => text.push_str(event["text"].as_str().unwrap()),
            "input_text.flush" => {
                let mut sound = std::mem::take(&mut text).into_bytes();
                if String::from_utf8_lossy(&sound).contains("story") {
                    sound.resize(24_000 * 2 * 2, b' ');
                }
                if sound.len() % 2 == 1 {
                    sound.push(b' ');
                }
                // As Mistral sends it: each 16-bit sample as a 32-bit float.
                let sound: Vec<u8> = sound
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .flat_map(|pair| (i16::from_le_bytes(*pair) as f32 / i16::MAX as f32).to_le_bytes())
                    .collect();
                let _ = socket
                    .send(Ws::text(json!({ "type": "speech.audio.delta", "audio_data": B64.encode(&sound) }).to_string()))
                    .await;
                let _ = socket.send(Ws::text(json!({ "type": "speech.audio.done", "usage": {} }).to_string())).await;
            }
            other => panic!("the voice was sent {other}"),
        }
        first = false;
    }
}

/// The model and the voice services at one address; the key is `m-key`.
/// Asked about Saturday it looks something up first, asked for a story it
/// tells one whose first phrase takes two seconds to play, and to
/// anything else it says "Okay."
pub async fn voice_services(asked: Asked) -> std::net::SocketAddr {
    let app = Router::new()
        .route("/v1/models/{id}", get(|| async { Json(json!({ "id": "a-model" })) }))
        .route(
            "/v1/chat/completions",
            post(|State(asked): State<Asked>, Json(body): Json<Value>| async move {
                if crate::checks_an_answer(&body) {
                    let found = json!({ "promise": "", "wrong": "" }).to_string();
                    let message = json!({ "role": "assistant", "content": found });
                    return Json(json!({ "choices": [{ "index": 0, "finish_reason": "stop", "message": message }], "usage": {} })).into_response();
                }
                asked.lock().unwrap().push(body.clone());
                assert_eq!(body["stream"], true, "an answer in a call is asked for as it is written");
                let messages = body["messages"].as_array().unwrap();
                let last = messages.last().unwrap();
                let said = messages
                    .iter()
                    .rev()
                    .find(|m| m["role"] == "user")
                    .and_then(|m| m["content"].as_str())
                    .unwrap_or("");
                if last["role"] == "tool" {
                    return written("Your afternoon is clear. **How about** a walk after lunch?", Value::Null).into_response();
                }
                if said.contains("Saturday") {
                    let calls = json!([{ "index": 0, "id": "D681PevKs", "function": { "name": "sources", "arguments": "{}" } }]);
                    return written("Let me look at Saturday.", calls).into_response();
                }
                if said.contains("story") {
                    return written("Here is a story for you. Once there was a box. It lived on a shelf.", Value::Null).into_response();
                }
                written("Okay.", Value::Null).into_response()
            }),
        )
        .route(
            "/v1/audio/transcriptions/realtime",
            get(|headers: HeaderMap, uri: axum::http::Uri, upgrade: WebSocketUpgrade| async move {
                if !keyed(&headers) {
                    return StatusCode::UNAUTHORIZED.into_response();
                }
                assert_eq!(uri.query(), Some("model=voxtral-mini-transcribe-realtime-3"));
                upgrade.on_upgrade(listens)
            }),
        )
        .route(
            "/v1/audio/speech/realtime",
            get(|headers: HeaderMap, uri: axum::http::Uri, upgrade: WebSocketUpgrade| async move {
                if !keyed(&headers) {
                    return StatusCode::UNAUTHORIZED.into_response();
                }
                assert_eq!(uri.query(), Some("model=voxtral-mini-tts-3-0"));
                upgrade.on_upgrade(speaks)
            }),
        )
        .with_state(asked);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    addr
}
