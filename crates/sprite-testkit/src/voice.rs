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
            send.push(json!({ "type": "turn.start", "time_s": 0.1 }));
            // A sound that is no word, such as a cough, is written as dots: nothing is written down for it.
            if said.trim() == "..." {
                late = Some(String::new());
            } else {
                let (now, rest) = said.trim_end().split_at(said.trim_end().len() / 2);
                send.push(json!({ "type": "transcription.text.delta", "text": format!(" {now}") }));
                late = Some(rest.to_string());
            }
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

/// Sound for the GPT-Live stand-in: each letter as one sample, twice, so
/// that it is still readable once the box has brought it to 24 kHz.
pub fn live_sound(text: &str) -> Vec<u8> {
    text.bytes().flat_map(|c| [c, 0, c, 0]).collect()
}

/// OpenAI's GPT-Live, standing in: it reads the letters in the sound. A
/// sentence with "Hello" it answers by itself. Any other it hands to the
/// client, with half of its words coming after the handing over, and it
/// speaks the answer it is given. What it was sent is kept in `asked`.
async fn lives(mut socket: WebSocket, asked: Asked) {
    let say = |event: Value| Ws::text(event.to_string());
    let sound = |text: &str| {
        let mut bytes = text.as_bytes().to_vec();
        if bytes.len() % 2 == 1 {
            bytes.push(b' ');
        }
        B64.encode(bytes)
    };
    let (mut at, mut heard, mut started) = (0usize, String::new(), false);
    while let Some(Ok(Ws::Text(message))) = socket.recv().await {
        let event: Value = serde_json::from_str(&message).unwrap();
        match event["type"].as_str().unwrap() {
            "session.start" => {
                assert!(!started);
                started = true;
                assert_eq!(event["session"]["model"], "gpt-live-1.2");
                assert_eq!(event["session"]["audio"]["format"], json!({ "type": "audio/pcm", "rate": 24000 }));
                assert_eq!(event["session"]["delegation"]["type"], "client");
                asked.lock().unwrap().push(event.clone());
                let _ = socket.send(say(json!({ "type": "session.started", "session": { "id": "sess_1" } }))).await;
            }
            "session.input_audio.append" => {
                assert!(started, "sound before the session had started");
                let pcm = B64.decode(event["audio"].as_str().unwrap()).unwrap();
                for pair in pcm.as_chunks::<2>().0 {
                    let sample = i16::from_le_bytes(*pair);
                    if at % 3 == 0 && (1..256).contains(&sample) {
                        heard.push(sample as u8 as char);
                    }
                    at += 1;
                }
                if !heard.ends_with(['.', '?', '!']) {
                    continue;
                }
                let said = std::mem::take(&mut heard);
                if said.contains("Count") {
                    // It counts, and a word of theirs is written down while it does:
                    // they said no more than that.
                    let _ = socket.send(say(json!({ "type": "session.input_transcript.delta", "delta": said }))).await;
                    let _ = socket
                        .send(say(json!({ "type": "session.output_transcript.delta", "delta": "One, two, three." })))
                        .await;
                    let _ = socket
                        .send(say(json!({ "type": "session.output_audio.delta", "delta": sound("One, two, three.") })))
                        .await;
                    let _ = socket.send(say(json!({ "type": "session.input_transcript.delta", "delta": " Right" }))).await;
                    continue;
                }
                if said.contains("Hello") {
                    let _ = socket.send(say(json!({ "type": "session.input_transcript.delta", "delta": said }))).await;
                    let _ = socket
                        .send(say(json!({ "type": "session.output_transcript.delta", "delta": "Hello there." })))
                        .await;
                    // The voice starts softly, as a real one does, and a mark of what
                    // they said comes late, when it is already speaking.
                    let _ = socket
                        .send(say(json!({ "type": "session.output_audio.delta", "delta": B64.encode(live_sound("mm")) })))
                        .await;
                    let _ = socket
                        .send(say(json!({ "type": "session.output_audio.delta", "delta": sound("Hello there.") })))
                        .await;
                    let _ = socket.send(say(json!({ "type": "session.input_transcript.delta", "delta": "?" }))).await;
                    continue;
                }
                let (first, rest) = said.split_at(said.len() / 2);
                let _ = socket.send(say(json!({ "type": "session.input_transcript.delta", "delta": first }))).await;
                let handed =
                    json!({ "type": "session.delegation.created", "offset_ms": 1, "delegation": { "id": "item_1", "type": "delegation", "target": "client" } });
                let _ = socket.send(say(handed)).await;
                let _ = socket.send(say(json!({ "type": "session.input_transcript.delta", "delta": rest }))).await;
            }
            "session.commentary.append" => {
                asked.lock().unwrap().push(event.clone());
                let content = event["content"].as_str().unwrap();
                let _ = socket
                    .send(say(json!({ "type": "session.commentary.appended", "client_event_id": event["event_id"] })))
                    .await;
                let _ = socket.send(say(json!({ "type": "session.output_transcript.delta", "delta": content }))).await;
                let _ = socket.send(say(json!({ "type": "session.output_audio.delta", "delta": sound(content) }))).await;
            }
            "session.input_audio.mute" | "session.input_audio.unmute" => asked.lock().unwrap().push(event.clone()),
            "session.close" => {
                let _ = socket
                    .send(say(json!({ "type": "session.closed", "reason": "close_requested", "usage": { "seconds": 1 } })))
                    .await;
            }
            other => panic!("GPT-Live was sent {other}"),
        }
    }
}

/// The model and the voice services at one address; the key is `m-key`.
/// Asked about Saturday it looks something up first, asked for a story it
/// tells one whose first phrase takes two seconds to play, and to
/// anything else it says "Okay." Told to take its time it does, and has
/// a shape on its mind meanwhile.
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
                if body["response_format"]["json_schema"]["schema"]["properties"]["title"].is_object() {
                    let message = json!({ "role": "assistant", "content": json!({ "title": "Saturday" }).to_string() });
                    return Json(json!({ "choices": [{ "index": 0, "finish_reason": "stop", "message": message }], "usage": {} })).into_response();
                }
                if crate::draws_a_shape(&body) {
                    // Only what it is given time for has a shape: first a box, then a ball.
                    let about = body["messages"][1]["content"].as_str().unwrap_or("");
                    let steps = if !about.contains("Take your time") || about.contains("a ball") {
                        json!([])
                    } else if about.contains("a box") {
                        json!([{ "like": "a ball", "affinity": 1, "parts": [{ "path": [[0, 0]], "wide": 0.5, "sway": 0.5, "about": [0, 1] }] }])
                    } else {
                        json!([{ "like": "a box", "affinity": 0.5, "parts": [{ "path": [[-1, 0], [0, 0], [0, 1]], "wide": 0.25, "closed": true, "fill": true }] }])
                    };
                    return written(&json!({ "steps": steps }).to_string(), Value::Null).into_response();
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
                if said.contains("Take your time") {
                    tokio::time::sleep(std::time::Duration::from_secs(1)).await;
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
        .route(
            "/v1/models",
            get(|headers: HeaderMap| async move {
                if headers.get("authorization").and_then(|v| v.to_str().ok()) != Some("Bearer o-key") {
                    return StatusCode::UNAUTHORIZED.into_response();
                }
                axum::Json(serde_json::json!({ "data": [] })).into_response()
            }),
        )
        .route(
            "/v1/live/sessions",
            get(|State(asked): State<Asked>, headers: HeaderMap, upgrade: WebSocketUpgrade| async move {
                if headers.get("authorization").and_then(|v| v.to_str().ok()) != Some("Bearer o-key") {
                    return StatusCode::UNAUTHORIZED.into_response();
                }
                upgrade.on_upgrade(move |socket| lives(socket, asked))
            }),
        )
        .with_state(asked);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    addr
}
