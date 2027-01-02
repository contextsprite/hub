//! A call with the box: what the person says is written down by the
//! voice service, asked in their conversation as if typed, and the answer
//! is spoken phrase by phrase while it is written. Talking over the voice
//! cuts it off. The model and Mistral's voice services are the stand-ins
//! of `sprite_testkit::voice`: the "sound" a device sends is the text of
//! what is said, and the sound that comes back is the text that was spoken.

use std::sync::Arc;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde_json::json;
use sprite_proto::*;
use sprite_testkit::voice::{Asked, voice_services};
use sprite_testkit::*;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

const SPRITED: &str = env!("CARGO_BIN_EXE_sprited");

type Call = tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

/// Start a call from this phone: the request is signed like any other,
/// and only the box's own certificate is trusted.
async fn call(phone: &Phone, addr: std::net::SocketAddr, device: &str) -> Result<Call, u16> {
    call_in(phone, addr, device, "").await
}

async fn call_in(phone: &Phone, addr: std::net::SocketAddr, device: &str, thread: &str) -> Result<Call, u16> {
    let info: Info = phone.http.get(format!("{}/v1/info", phone.base)).send().await.unwrap().json().await.unwrap();
    let mut roots = rustls::RootCertStore::empty();
    roots.add(sprited::hub::pem_to_der(&info.cert_pem).unwrap().into()).unwrap();
    let tls = rustls::ClientConfig::builder().with_root_certificates(roots).with_no_client_auth();
    let path = &format!("/v1/voice?thread={thread}");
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

fn is_state(got: &Got, is: CallState) -> bool {
    matches!(got, Got::Told(CallHears::State { state, .. }) if *state == is)
}

/// Asked something that takes a while, what is on Sprite's mind comes
/// before the answer, as shapes, after the box said it is thinking.
fn shapes_came_first(got: &[Got]) {
    let likes: Vec<(usize, &CallShape)> = got
        .iter()
        .enumerate()
        .filter_map(|(i, g)| match g {
            Got::Told(CallHears::Shape(shape)) => Some((i, shape)),
            _ => None,
        })
        .collect();
    assert_eq!(likes.iter().map(|(_, s)| s.like.as_str()).collect::<Vec<_>>(), ["a box", "a ball"], "{got:?}");
    assert!(got.iter().position(|g| is_state(g, CallState::Thinking)).unwrap() < likes[0].0, "{got:?}");
    assert!(likes[0].1.parts[0].fill && likes[0].1.affinity == 0.5, "{got:?}");
    assert_eq!(likes[1].1.parts[0].about, Some([0.0, 1.0]));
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
    let addr = voice_services(asked.clone()).await;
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

    // When the voice has played out, the box says it listens again.
    until(&mut on, |g| is_state(g, CallState::Listening)).await;
    speak(&mut on, "Take your time, is the shop open?").await;
    let got = until(&mut on, |g| matches!(g, Got::Sound(..))).await;
    shapes_came_first(&got);
    // What was sent to have them drawn is in the access log.
    let log = phone.send("GET", "/v1/access_log", None).await.1.to_string();
    assert!(log.contains("\"shape\""), "{log}");
    until(&mut on, |g| is_state(g, CallState::Listening)).await;

    // Talking over the voice cuts it off: what was still to play is dropped,
    // and what is spoken next belongs to a new generation.
    speak(&mut on, "Tell me a long story.").await;
    until(&mut on, |g| matches!(g, Got::Sound(0, said) if said.contains("story"))).await;
    // A sound of theirs that is no word only makes the voice softer for a moment:
    // nothing of it is dropped.
    speak(&mut on, "...").await;
    let got = until(&mut on, |g| *g == Got::Told(CallHears::Lower { on: false })).await;
    assert!(got.contains(&Got::Told(CallHears::Lower { on: true })), "{got:?}");
    assert!(!got.iter().any(|g| matches!(g, Got::Told(CallHears::Cut { .. }))), "{got:?}");
    // Words do stop it: softer first, at the sound of them.
    speak(&mut on, "Stop.").await;
    let got = until(&mut on, |g| matches!(g, Got::Sound(1, _))).await;
    let cut = got
        .iter()
        .position(|g| *g == Got::Told(CallHears::Cut { generation: 1 }))
        .expect("the voice is cut off");
    assert!(got[..cut].contains(&Got::Told(CallHears::Lower { on: true })), "{got:?}");
    assert!(got[cut..].iter().all(|g| !matches!(g, Got::Sound(0, _))), "{got:?}");
    assert_eq!(got.last(), Some(&Got::Sound(1, "Okay.".into())));

    // What went to the voice service to be spoken is in the access log.
    let log = phone.send("GET", "/v1/access_log", None).await.1.to_string();
    assert!(log.contains("voxtral-mini-tts-3-0") && log.contains("Your afternoon is clear."), "{log}");

    // One call at a time: starting another, in any conversation, ends this one.
    let (status, made) = phone.send("POST", "/v1/threads", Some(json!({}))).await;
    assert_eq!(status, 200, "{made}");
    let other = made["id"].as_str().expect("the new conversation's id").to_string();
    let second = call_in(&phone, sprite.addr, &phone.device_id, &other).await.unwrap();
    let got = until(&mut on, |g| *g == Got::Told(CallHears::Ended)).await;
    assert!(
        got.contains(&Got::Told(CallHears::Failed {
            why: "You started another call, so this one ended.".into()
        })),
        "{got:?}"
    );
    let mut on = second;
    until(&mut on, |g| {
        matches!(
            g,
            Got::Told(CallHears::State {
                state: CallState::Listening,
                ..
            })
        )
    })
    .await;
    speak(&mut on, "Am I free on Saturday afternoon?").await;
    until(&mut on, |g| matches!(g, Got::Sound(_, said) if said.contains("walk"))).await;

    // With the microphone off nothing is heard. Hanging up ends it.
    on.send(Message::text(json!({ "type": "mute", "on": true }).to_string())).await.unwrap();
    speak(&mut on, "Can you hear this?").await;
    tokio::time::sleep(Duration::from_millis(600)).await;
    on.send(Message::text(json!({ "type": "end" }).to_string())).await.unwrap();
    let got = until(&mut on, |g| *g == Got::Told(CallHears::Ended)).await;
    assert!(!format!("{got:?}").contains("hear this"), "{got:?}");
    let chat: Chat = phone.get("/v1/chat").await;
    assert_eq!(chat.messages.iter().filter(|m| m.from == "you").count(), 4);
    sprite.stop();
}

/// A whole call against Mistral itself, for trying by hand: it costs a
/// little and needs a key. `SPRITE_TEST_SPEECH` is a file of what the
/// person says (16-bit mono at 16 kHz); what the voice answers is written
/// to `SPRITE_TEST_OUT` (16-bit mono at 24 kHz).
///
/// MISTRAL_API_KEY=… SPRITE_TEST_SPEECH=said16.pcm SPRITE_TEST_OUT=answer.pcm \
///   cargo test -p sprited --test all voice::a_real_call -- --ignored --nocapture
#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn a_real_call_with_mistral() {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let key = std::env::var("MISTRAL_API_KEY").expect("MISTRAL_API_KEY");
    let speech = std::fs::read(std::env::var("SPRITE_TEST_SPEECH").expect("SPRITE_TEST_SPEECH")).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let sprite = BoxProc::start(SPRITED, &dir.path().join("data")).await;
    let phone = Phone::claim(sprite.addr, &sprite.claim_link(), "Noor").await;
    assert_eq!(phone.send("PUT", "/v1/model", Some(json!({ "model": "mistral-5-flash" }))).await.0, 200);
    let (status, info) = phone.send("PUT", "/v1/model", Some(json!({ "key": key }))).await;
    assert_eq!(status, 200, "{info}");
    // With OPENAI_API_KEY as well, the call goes through GPT-Live.
    if let Ok(key) = std::env::var("OPENAI_API_KEY") {
        let (status, now) = phone.send("PUT", "/v1/voice", Some(json!({ "provider": "openai", "openai_key": key }))).await;
        assert_eq!(status, 200, "{now}");
    }

    let began = std::time::Instant::now();
    let mut on = call(&phone, sprite.addr, &phone.device_id).await.unwrap();
    println!("{:>6} ms  the call is on", began.elapsed().as_millis());
    // Said at the pace of speech, 20 ms at a time; then the device is quiet.
    for frame in speech.chunks(640) {
        on.send(Message::binary(frame.to_vec())).await.unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let stopped = std::time::Instant::now();
    println!("the person stopped talking; times below count from here");
    let mut sound = Vec::new();
    let mut first = None;
    loop {
        // The answer is over when nothing has come for a while after the voice began.
        let wait = if first.is_some() { 6 } else { 60 };
        let Ok(Some(Ok(message))) = tokio::time::timeout(Duration::from_secs(wait), on.next()).await else {
            break;
        };
        let at = stopped.elapsed().as_millis();
        match message {
            Message::Text(text) => println!("{at:>6} ms  {text}"),
            Message::Binary(frame) => {
                if first.is_none() {
                    first = Some(at);
                    println!("{at:>6} ms  the first sound, {} bytes", frame.len() - 4);
                }
                sound.extend_from_slice(&frame[4..]);
            }
            _ => {}
        }
    }
    println!("the voice: {:.1} s of sound, first after {:?} ms", sound.len() as f32 / 48_000.0, first);
    if let Ok(out) = std::env::var("SPRITE_TEST_OUT") {
        std::fs::write(out, &sound).unwrap();
    }
    let chat: Chat = phone.get("/v1/chat").await;
    for message in &chat.messages {
        println!("{}: {}", message.from, message.text);
    }
    assert!(first.is_some(), "the voice answered");
    sprite.stop();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_call_can_go_through_gpt_live() {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let dir = tempfile::tempdir().unwrap();
    let asked: Asked = Default::default();
    let addr = voice_services(asked.clone()).await;
    let at = format!("http://{addr}");
    let env = [("SPRITE_MODEL_URL", at.clone()), ("SPRITE_MISTRAL_URL", at.clone()), ("SPRITE_OPENAI_URL", at)];
    let sprite = BoxProc::start_with(SPRITED, &dir.path().join("data"), &env).await;
    let phone = Phone::claim(sprite.addr, &sprite.claim_link(), "Noor").await;
    assert_eq!(phone.send("PUT", "/v1/model", Some(json!({ "model": "mistral-5-flash" }))).await.0, 200);
    assert_eq!(phone.send("PUT", "/v1/model", Some(json!({ "key": "m-key" }))).await.0, 200);

    // Mistral's voice until OpenAI's is chosen, and that needs its key.
    let (_, now) = phone.send("GET", "/v1/voice/info", None).await;
    assert_eq!(now, json!({ "provider": "mistral", "openai": false }));
    assert_eq!(phone.send("PUT", "/v1/voice", Some(json!({ "provider": "openai" }))).await.0, 400);
    assert_eq!(phone.send("PUT", "/v1/voice", Some(json!({ "provider": "whisper" }))).await.0, 400);
    // A key OpenAI does not take is not kept.
    let (status, why) = phone
        .send("PUT", "/v1/voice", Some(json!({ "provider": "openai", "openai_key": "wrong" })))
        .await;
    assert_eq!(status, 400, "{why}");
    assert!(why.to_string().contains("does not accept"), "{why}");
    let (_, now) = phone.send("GET", "/v1/voice/info", None).await;
    assert_eq!(now["openai"], false, "{now}");
    let (status, now) = phone
        .send("PUT", "/v1/voice", Some(json!({ "provider": "openai", "openai_key": "o-key" })))
        .await;
    assert_eq!((status, now), (200, json!({ "provider": "openai", "openai": true })));

    let mut on = call(&phone, sprite.addr, &phone.device_id).await.unwrap();
    assert_eq!(
        next(&mut on).await,
        Got::Told(CallHears::Ready {
            provider: "OpenAI".into(),
            model: "gpt-live-1.2".into()
        })
    );

    // Small talk it answers by itself, and none of it is kept.
    on.send(Message::binary(sprite_testkit::voice::live_sound("Hello."))).await.unwrap();
    let got = until(&mut on, |g| matches!(g, Got::Sound(_, said) if said.contains("Hello"))).await;
    assert_eq!(got.last(), Some(&Got::Sound(0, "Hello there.".into())));
    // The quiet start of the voice is not lost: it comes just before.
    let quiet = String::from_utf8(sprite_testkit::voice::live_sound("mm")).unwrap();
    assert_eq!(got.iter().rev().nth(1), Some(&Got::Sound(0, quiet)), "{got:?}");
    let chat: Chat = phone.get("/v1/chat").await;
    assert!(chat.messages.is_empty(), "{:?}", chat.messages);
    assert!(got.contains(&sprite_said("Hello there.")), "{got:?}");
    // It sends sound all the time; the box says when the voice has stopped.
    // A mark that came late, with no word in it, is not them talking over the voice.
    let got = until(&mut on, |g| {
        matches!(
            g,
            Got::Told(CallHears::State {
                state: CallState::Listening,
                ..
            })
        )
    })
    .await;
    assert!(!got.iter().any(|g| matches!(g, Got::Told(CallHears::Cut { .. }))), "{got:?}");

    // A request is handed to the box, whole, though half its words came
    // after the handing over; it is asked in the conversation as if typed,
    // and the answer is given back to be spoken.
    on.send(Message::binary(sprite_testkit::voice::live_sound("Am I free on Saturday afternoon?")))
        .await
        .unwrap();
    let got = until(&mut on, |g| matches!(g, Got::Sound(_, said) if said.contains("walk"))).await;
    let answer = "Let me look at Saturday. Your afternoon is clear. How about a walk after lunch?";
    assert_eq!(got.last(), Some(&Got::Sound(0, answer.into())));
    let place = |says: CallHears| {
        got.iter()
            .position(|g| *g == Got::Told(says.clone()))
            .unwrap_or_else(|| panic!("never told {says:?} in {got:?}"))
    };
    let heard = place(CallHears::Caption {
        who: "you".into(),
        text: "Am I free on Saturday afternoon?".into(),
        last: true,
    });
    let thinking = place(CallHears::State {
        state: CallState::Thinking,
        after_ms: None,
    });
    assert!(heard < thinking);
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
    let sent: Vec<serde_json::Value> = asked
        .lock()
        .unwrap()
        .iter()
        .filter(|e| e["type"] == "session.commentary.append")
        .cloned()
        .collect();
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert_eq!((sent[0]["delegation_id"].as_str(), sent[0]["content"].as_str()), (Some("item_1"), Some(answer)));
    // What went to OpenAI to be spoken is in the access log.
    let log = phone.send("GET", "/v1/access_log", None).await.1.to_string();
    assert!(log.contains("gpt-live-1.2") && log.contains("Your afternoon is clear."), "{log}");

    until(&mut on, |g| is_state(g, CallState::Listening)).await;
    on.send(Message::binary(sprite_testkit::voice::live_sound("Take your time, is the shop open?")))
        .await
        .unwrap();
    let got = until(&mut on, |g| matches!(g, Got::Sound(..))).await;
    shapes_came_first(&got);
    until(&mut on, |g| is_state(g, CallState::Listening)).await;

    // A word of theirs while the voice speaks makes it softer, not silent: when
    // they say no more, it is at its full loudness again and nothing was dropped.
    on.send(Message::binary(sprite_testkit::voice::live_sound("Count to three."))).await.unwrap();
    let got = until(&mut on, |g| *g == Got::Told(CallHears::Lower { on: false })).await;
    assert!(got.contains(&Got::Sound(0, "One, two, three.".into())), "{got:?}");
    assert!(got.contains(&Got::Told(CallHears::Lower { on: true })), "{got:?}");
    assert!(!got.iter().any(|g| matches!(g, Got::Told(CallHears::Cut { .. }))), "{got:?}");

    // The microphone is switched off at OpenAI too. Hanging up ends it.
    on.send(Message::text(json!({ "type": "mute", "on": true }).to_string())).await.unwrap();
    on.send(Message::text(json!({ "type": "end" }).to_string())).await.unwrap();
    until(&mut on, |g| *g == Got::Told(CallHears::Ended)).await;
    assert!(asked.lock().unwrap().iter().any(|e| e["type"] == "session.input_audio.mute"));
}
