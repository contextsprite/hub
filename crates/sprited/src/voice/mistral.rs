//! Mistral's side of a call: one connection that writes down what is
//! heard and says when the person starts and stops talking, and one that
//! speaks text as it is given. Neither is told anything of the
//! conversation but the sound and the words to say.

use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;
use futures_util::stream::{SplitSink, SplitStream};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

pub const LISTENS: &str = "voxtral-mini-transcribe-realtime-3";
pub const SPEAKS: &str = "voxtral-mini-tts-3-0";
/// How far behind the sound the words may come, in milliseconds: the
/// last words of a turn can arrive this long after the turn has ended.
pub const DELAY_MS: u64 = 240;

type Socket = tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;
pub type Out = SplitSink<Socket, Message>;
pub type In = SplitStream<Socket>;

/// What the listening side says.
#[derive(Debug, PartialEq, Eq)]
pub enum Heard {
    /// The person started talking.
    Start,
    /// More words of what they say; final, with their own spaces.
    Words(String),
    /// They stopped. The last words may still follow.
    End,
}

/// What the speaking side sends.
#[derive(Debug, PartialEq, Eq)]
pub enum Voiced {
    Sound(Vec<u8>),
    /// One phrase has been spoken in full.
    Done,
}

/// Where the voice services are: the address the models are asked at,
/// as a WebSocket address.
fn base() -> String {
    crate::model::mistral_base().replacen("http", "ws", 1)
}

async fn open(path: &str, model: &str, key: &str, session: Value) -> Result<(Out, In), String> {
    let unreachable = || "could not reach Mistral's voice service".to_string();
    let mut request = format!("{}{path}?model={model}", base()).into_client_request().map_err(|_| unreachable())?;
    request
        .headers_mut()
        .insert("authorization", format!("Bearer {key}").parse().map_err(|_| unreachable())?);
    let connected = tokio::time::timeout(Duration::from_secs(10), tokio_tungstenite::connect_async(request)).await;
    let mut socket = match connected {
        Ok(Ok((socket, _))) => socket,
        Ok(Err(tokio_tungstenite::tungstenite::Error::Http(answer))) if matches!(answer.status().as_u16(), 401 | 403) => {
            return Err("Mistral does not accept this key for voice".into());
        }
        Ok(Err(tokio_tungstenite::tungstenite::Error::Http(answer))) if answer.status().as_u16() == 429 => {
            return Err("Mistral says this key has been used too much for now, or has no credit".into());
        }
        _ => return Err(unreachable()),
    };
    let update = json!({ "type": "session.update", "session": session });
    socket.send(Message::text(update.to_string())).await.map_err(|_| unreachable())?;
    Ok(socket.split())
}

/// Start listening: English, and Mistral says where each turn starts and ends.
pub async fn listen(key: &str) -> Result<(Out, In), String> {
    let session = json!({
        "audio_format": { "encoding": "pcm_s16le", "sample_rate": sprite_proto::CALL_RATE_IN },
        "language": "en",
        "target_streaming_delay_ms": DELAY_MS,
        "turn_detection": {},
    });
    open("/v1/audio/transcriptions/realtime", LISTENS, key, session).await
}

/// Start a voice that speaks what it is given, as plain samples. It takes
/// no language: it speaks the language of the text.
pub async fn speaker(key: &str, voice: &str) -> Result<(Out, In), String> {
    let mut session = json!({ "streaming_mode": "responsive", "response_format": "pcm" });
    if !voice.is_empty() {
        session["voice"] = json!(voice);
    }
    open("/v1/audio/speech/realtime", SPEAKS, key, session).await
}

/// Hand on what the microphone heard.
pub async fn sound(out: &mut Out, pcm: &[u8]) -> Result<(), String> {
    let heard = json!({ "type": "input_audio.append", "audio": B64.encode(pcm) });
    out.send(Message::text(heard.to_string()))
        .await
        .map_err(|_| "Mistral's voice service hung up".to_string())
}

/// Say one phrase, whole.
pub async fn say(out: &mut Out, phrase: &str) -> Result<(), String> {
    let gone = |_| "Mistral's voice service hung up".to_string();
    out.send(Message::text(json!({ "type": "input_text.append", "text": phrase }).to_string()))
        .await
        .map_err(gone)?;
    out.send(Message::text(json!({ "type": "input_text.flush" }).to_string())).await.map_err(gone)
}

fn failed(event: &Value) -> String {
    match event["error"]["message"].as_str() {
        Some(why) if !why.is_empty() => format!("Mistral's voice service said: {why}"),
        _ => "Mistral's voice service failed".into(),
    }
}

/// What a message from the listening side means; none for what a call has no use for.
pub fn heard(message: &str) -> Option<Result<Heard, String>> {
    let event: Value = serde_json::from_str(message).ok()?;
    match event["type"].as_str()? {
        "turn.start" => Some(Ok(Heard::Start)),
        "turn.end" => Some(Ok(Heard::End)),
        "transcription.text.delta" => Some(Ok(Heard::Words(event["text"].as_str().unwrap_or("").to_string()))),
        "error" => Some(Err(failed(&event))),
        _ => None,
    }
}

/// Mistral's plain samples are 32-bit floats, little-endian, mono at
/// 24 kHz (found by trying, 2027-01-01). A call carries 16-bit ones.
fn sixteen(floats: &[u8]) -> Vec<u8> {
    floats
        .as_chunks::<4>()
        .0
        .iter()
        .flat_map(|sample| ((f32::from_le_bytes(*sample).clamp(-1.0, 1.0) * i16::MAX as f32).round() as i16).to_le_bytes())
        .collect()
}

/// What a message from the speaking side means.
pub fn voiced(message: &str) -> Option<Result<Voiced, String>> {
    let event: Value = serde_json::from_str(message).ok()?;
    match event["type"].as_str()? {
        "speech.audio.delta" => Some(Ok(Voiced::Sound(sixteen(
            &B64.decode(event["audio_data"].as_str().unwrap_or("")).unwrap_or_default(),
        )))),
        "speech.audio.done" => Some(Ok(Voiced::Done)),
        "error" => Some(Err(failed(&event))),
        _ => None,
    }
}
