//! A call with the box: what the person says is written down by the
//! voice service, asked in their conversation as if typed, and the answer
//! is spoken phrase by phrase while it is written. Talking over the voice
//! cuts it off. The model and Mistral's voice services are stand-ins: the
//! "sound" a device sends is the text of what is said, and the sound that
//! comes back is the text that was spoken.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::ws::{Message as Ws, WebSocket, WebSocketUpgrade};
use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use axum::{Json, Router, extract::State, routing::get, routing::post};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use sprite_proto::*;
use sprite_testkit::*;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

const SPRITED: &str = env!("CARGO_BIN_EXE_sprited");

type Asked = Arc<Mutex<Vec<Value>>>;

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
            }
            "input_text.append" => text.push_str(event["text"].as_str().unwrap()),
            "input_text.flush" => {
                let mut sound = std::mem::take(&mut text).into_bytes();
                if String::from_utf8_lossy(&sound).contains("story") {
                    sound.resize(24_000 * 2 * 2, b' ');
                }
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

async fn services(asked: Asked) -> std::net::SocketAddr {
    let app = Router::new()
        .route("/v1/models/{id}", get(|| async { Json(json!({ "id": "a-model" })) }))
        .route(
            "/v1/chat/completions",
            post(|State(asked): State<Asked>, Json(body): Json<Value>| async move {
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

type Call = tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

/// Start a call from this phone: the request is signed like any other,
/// and only the box's own certificate is trusted.
async fn call(phone: &Phone, addr: std::net::SocketAddr, device: &str) -> Result<Call, u16> {
    let info: Info = phone.http.get(format!("{}/v1/info", phone.base)).send().await.unwrap().json().await.unwrap();
    let mut roots = rustls::RootCertStore::empty();
    roots.add(sprited::hub::pem_to_der(&info.cert_pem).unwrap().into()).unwrap();
    let tls = rustls::ClientConfig::builder().with_root_certificates(roots).with_no_client_auth();
    let path = "/v1/voice?thread=";
    let time = sprited::now();
    let mut request = format!("wss://{TLS_NAME}:{}{path}", addr.port()).into_client_request().unwrap();
    let headers = request.headers_mut();
    headers.insert(H_DEVICE, device.parse().unwrap());
    headers.insert(H_TIME, time.to_string().parse().unwrap());
    headers.insert(H_SIG, phone.key.sign("GET", path, time, b"").parse().unwrap());
    let stream = tokio::net::TcpStream::connect(addr).await.unwrap();
    let connector = tokio_tungstenite::Connector::Rustls(Arc::new(tls));
    match tokio_tungstenite::client_async_tls_with_config(request, stream, None, Some(connector)).await {
        Ok((call, _)) => Ok(call),
        Err(tokio_tungstenite::tungstenite::Error::Http(answer)) => Err(answer.status().as_u16()),
        Err(other) => panic!("no call: {other}"),
    }
}

/// What came from the box: something it told, or sound of a generation.
#[derive(Debug, PartialEq)]
enum Got {
    Told(CallHears),
    Sound(u32, String),
}

async fn next(call: &mut Call) -> Got {
    loop {
        let message = tokio::time::timeout(Duration::from_secs(10), call.next())
            .await
            .expect("the box says something");
        match message.expect("the call is on").unwrap() {
            Message::Text(text) => return Got::Told(serde_json::from_str(&text).unwrap()),
            Message::Binary(frame) => {
                let generation = u32::from_le_bytes(frame[..4].try_into().unwrap());
                return Got::Sound(generation, String::from_utf8_lossy(&frame[4..]).trim_end().to_string());
            }
            _ => {}
        }
    }
}

/// Everything up to and including the first thing `last` holds for.
async fn until(call: &mut Call, last: impl Fn(&Got) -> bool) -> Vec<Got> {
    let mut all = Vec::new();
    loop {
        all.push(next(call).await);
        if last(all.last().unwrap()) {
            return all;
        }
    }
}

/// Say something: the sound is its text, at an even number of bytes.
async fn speak(call: &mut Call, text: &str) {
    let mut sound = text.as_bytes().to_vec();
    if sound.len() % 2 == 1 {
        sound.push(b' ');
    }
    call.send(Message::binary(sound)).await.unwrap();
}

fn sprite_said(text: &str) -> Got {
    Got::Told(CallHears::Caption {
        who: "sprite".into(),
        text: text.into(),
        last: true,
    })
}

#[tokio::test(flavor = "multi_thread")]
async fn a_person_talks_with_their_box_out_loud() {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let dir = tempfile::tempdir().unwrap();
    let asked: Asked = Default::default();
    let addr = services(asked.clone()).await;
    let env = [("SPRITE_MODEL_URL", format!("http://{addr}")), ("SPRITE_MISTRAL_URL", format!("http://{addr}"))];
    let sprite = BoxProc::start_with(SPRITED, &dir.path().join("data"), &env).await;
    let phone = Phone::claim(sprite.addr, &sprite.claim_link(), "Noor").await;

    // No key, no call; and a request that is not signed gets nowhere.
    assert_eq!(call(&phone, sprite.addr, &phone.device_id).await.err(), Some(400));
    assert_eq!(phone.send("PUT", "/v1/model", Some(json!({ "model": "mistral-5-flash" }))).await.0, 200);
    assert_eq!(phone.send("PUT", "/v1/model", Some(json!({ "key": "m-key" }))).await.0, 200);
    assert_eq!(call(&phone, sprite.addr, "dev_nobody").await.err(), Some(401));

    let mut on = call(&phone, sprite.addr, &phone.device_id).await.unwrap();
    assert_eq!(
        next(&mut on).await,
        Got::Told(CallHears::Ready {
            provider: "Mistral".into(),
            model: "mistral-5-flash".into()
        })
    );
    assert_eq!(
        next(&mut on).await,
        Got::Told(CallHears::State {
            state: CallState::Listening,
            after_ms: None
        })
    );

    // What they say is shown while it is heard, and asked once it is whole:
    // with the words that came after the turn had ended.
    speak(&mut on, "Am I free on Saturday afternoon?").await;
    let got = until(&mut on, |g| matches!(g, Got::Sound(_, said) if said.contains("walk"))).await;
    let told = |says: CallHears| {
        got.iter()
            .position(|g| *g == Got::Told(says.clone()))
            .unwrap_or_else(|| panic!("never told {says:?} in {got:?}"))
    };
    let heard = told(CallHears::Caption {
        who: "you".into(),
        text: "Am I free on Saturday afternoon?".into(),
        last: true,
    });
    assert!(
        matches!(&got[0], Got::Told(CallHears::Caption { who, last: false, .. }) if who == "you"),
        "{got:?}"
    );
    let thinking = told(CallHears::State {
        state: CallState::Thinking,
        after_ms: None,
    });
    assert!(heard < thinking);
    // The answer is spoken a phrase at a time, the line before the tool first,
    // and what only a screen shows is left out of what is said.
    let sounds: Vec<&Got> = got.iter().filter(|g| matches!(g, Got::Sound(..))).collect();
    assert_eq!(
        sounds,
        [
            &Got::Sound(0, "Let me look at Saturday.".into()),
            &Got::Sound(0, "Your afternoon is clear.".into()),
            &Got::Sound(0, "How about a walk after lunch?".into()),
        ]
    );
    let first = got.iter().position(|g| matches!(g, Got::Sound(..))).unwrap();
    assert!(thinking < first);
    assert!(
        matches!(&got[first - 1], Got::Told(CallHears::State { state: CallState::Speaking, after_ms: Some(ms) }) if *ms < 5000),
        "{got:?}"
    );
    assert!(got.contains(&sprite_said("How about a walk after lunch?")));

    // It stands in their conversation as if typed, and the model was told it is a call.
    let mut chat: Chat = phone.get("/v1/chat").await;
    for _ in 0..100 {
        if chat.messages.last().is_some_and(|m| m.state != "thinking") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
        chat = phone.get("/v1/chat").await;
    }
    let texts: Vec<(&str, &str)> = chat.messages.iter().map(|m| (m.from.as_str(), m.text.as_str())).collect();
    assert_eq!(
        texts,
        [
            ("you", "Am I free on Saturday afternoon?"),
            ("sprite", "Your afternoon is clear. **How about** a walk after lunch?")
        ]
    );
    let sent = asked.lock().unwrap().last().cloned().unwrap();
    assert_eq!(sent["model"], "mistral-5-flash");
    assert!(sent["messages"][0]["content"].as_str().unwrap().contains("talking with you in a call"));

    // Talking over the voice cuts it off: what was still to play is dropped,
    // and what is spoken next belongs to a new generation.
    speak(&mut on, "Tell me a long story.").await;
    until(&mut on, |g| matches!(g, Got::Sound(0, said) if said.contains("story"))).await;
    speak(&mut on, "Stop.").await;
    let got = until(&mut on, |g| matches!(g, Got::Sound(1, _))).await;
    let cut = got
        .iter()
        .position(|g| *g == Got::Told(CallHears::Cut { generation: 1 }))
        .expect("the voice is cut off");
    assert!(got[cut..].iter().all(|g| !matches!(g, Got::Sound(0, _))), "{got:?}");
    assert_eq!(got.last(), Some(&Got::Sound(1, "Okay.".into())));

    // What went to the voice service to be spoken is in the access log.
    let log = phone.send("GET", "/v1/access_log", None).await.1.to_string();
    assert!(log.contains("voxtral-mini-tts-3-0") && log.contains("Your afternoon is clear."), "{log}");

    // With the microphone off nothing is heard. Hanging up ends it.
    on.send(Message::text(json!({ "type": "mute", "on": true }).to_string())).await.unwrap();
    speak(&mut on, "Can you hear this?").await;
    tokio::time::sleep(Duration::from_millis(600)).await;
    on.send(Message::text(json!({ "type": "end" }).to_string())).await.unwrap();
    let got = until(&mut on, |g| *g == Got::Told(CallHears::Ended)).await;
    assert!(!format!("{got:?}").contains("hear this"), "{got:?}");
    let chat: Chat = phone.get("/v1/chat").await;
    assert_eq!(chat.messages.iter().filter(|m| m.from == "you").count(), 3);
    sprite.stop();
}
