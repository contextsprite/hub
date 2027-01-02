//! A call through OpenAI's GPT-Live, as an experiment beside Mistral's.
//! One connection hears and speaks. For anything of substance it hands
//! the request to the box (`session.delegation.created`): the box asks
//! it in the conversation as if typed, with its own model, tools and
//! approvals, and gives the answer back to be spoken.
//!
//! GPT-Live puts that answer in its own words. What has to be exact
//! stands in the conversation, on the person's screen.
//!
//! Small talk that GPT-Live answers by itself is not kept in the
//! conversation: only what was handed to the box is.

use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::extract::ws::{Message, WebSocket};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use sprite_proto::{CALL_RATE_IN, CALL_RATE_OUT, CallHears, CallSays, CallState};
use tokio_tungstenite::tungstenite::Message as Theirs;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

use super::Spoken;
use super::phrases::Phrases;
use crate::hub::{Device, Hub};
use crate::store::Store;

pub const MODEL: &str = "gpt-live-1.2";
/// Which service a person's calls go through, and the key for this one.
pub(crate) const PROVIDER: &str = "voice_provider";
pub(crate) const KEY: &str = "voice_openai_key";
const API: &str = "https://api.openai.com";
/// The most of an answer that is handed over to be spoken: GPT-Live takes 500 tokens.
const MOST: usize = 1500;
/// How long after it hands a request over the words of it may still come.
const SETTLE: Duration = Duration::from_millis(350);
/// GPT-Live sends sound all the time, silence too. A tenth of a second
/// whose loudest sample is above this is the voice (between sentences it
/// stays under 200 of 32768; speech is in the thousands).
const VOICED: u16 = 300;
/// The voice counts as having stopped when it has been silent this long.
const PAUSE: Duration = Duration::from_millis(700);
/// For how long words of theirs over the voice only lower it, before it is stopped.
const OVER: Duration = Duration::from_millis(500);
/// How long after their last word the voice is at its full loudness again.
const AGAIN: Duration = Duration::from_secs(1);

const INSTRUCTIONS: &str = "You are the voice of Sprite, an assistant that lives on this person's own box at home. \
     You hear them and speak to them; the box does the work. \
     Hand every request about their own things, and everything that should be looked up, remembered or done, to the box, and wait for its answer. \
     Never say something was done, found or sent unless the box's answer says so. \
     When the box's answer comes, say what it says, briefly and without adding to it; keep names, times, dates and amounts exactly as given. \
     Greetings and small talk you answer yourself, in a sentence. Speak English.";

pub(crate) fn chosen(store: &Store) -> bool {
    store.meta(PROVIDER).ok().flatten().as_deref() == Some("openai")
}

pub(crate) fn key(store: &Store) -> Result<String, String> {
    store
        .meta(KEY)
        .ok()
        .flatten()
        .filter(|k| !k.is_empty())
        .ok_or_else(|| "Talking through OpenAI needs an OpenAI key. Add one under Box, Voice.".to_string())
}

fn base() -> String {
    std::env::var("SPRITE_OPENAI_URL")
        .ok()
        .filter(|u| !u.is_empty())
        .unwrap_or(API.into())
        .replacen("http", "ws", 1)
}

/// Whether OpenAI takes this key, asked before the box keeps it.
pub(crate) async fn accepts(http: &reqwest::Client, key: &str) -> Result<(), String> {
    let at = std::env::var("SPRITE_OPENAI_URL").ok().filter(|u| !u.is_empty()).unwrap_or(API.into());
    let answer = http
        .get(format!("{at}/v1/models"))
        .bearer_auth(key)
        .timeout(Duration::from_secs(15))
        .send()
        .await
        .map_err(|_| "OpenAI could not be reached to try the key. Try again in a moment.".to_string())?;
    match answer.status().as_u16() {
        200..=299 => Ok(()),
        401 | 403 => Err("OpenAI does not accept that key.".into()),
        other => Err(format!("OpenAI could not try the key just now (it answered {other}).")),
    }
}

/// The microphone's sound at the rate GPT-Live speaks at: three samples for every two.
#[derive(Default)]
pub(crate) struct Up {
    prev: i16,
    pos: u32,
}

impl Up {
    pub(crate) fn push(&mut self, pcm: &[u8]) -> Vec<u8> {
        debug_assert_eq!((CALL_RATE_IN, CALL_RATE_OUT), (16_000, 24_000));
        let mut out = Vec::with_capacity(pcm.len() * 3 / 2 + 4);
        for sample in pcm.as_chunks::<2>().0.iter().map(|b| i16::from_le_bytes(*b)) {
            while self.pos < 3 {
                let between = self.prev as i32 + (sample as i32 - self.prev as i32) * self.pos as i32 / 3;
                out.extend_from_slice(&(between as i16).to_le_bytes());
                self.pos += 2;
            }
            self.pos -= 3;
            self.prev = sample;
        }
        out
    }
}

/// What was written down from speech comes in pieces with their own
/// spaces, and a mark may come alone: one space between words, none before a mark.
fn tidy(heard: &str) -> String {
    let mut out = String::new();
    for word in heard.split_whitespace() {
        if !out.is_empty() && !word.starts_with(['.', ',', '?', '!', ';', ':']) {
            out.push(' ');
        }
        out.push_str(word);
    }
    out
}

/// Add a piece of what was written down. A new sentence can come
/// without its space: it gets one.
fn add(whole: &mut String, piece: &str) {
    if whole.ends_with(['.', '?', '!', ',']) && piece.starts_with(char::is_alphanumeric) {
        whole.push(' ');
    }
    whole.push_str(piece);
}

async fn tell(out: &mut super::call::ToDevice, says: &CallHears) -> Result<(), String> {
    let text = serde_json::to_string(says).unwrap_or_default();
    out.send(Message::text(text)).await.map_err(|_| "the device is gone".to_string())
}

/// An answer as it is handed over to be spoken: no Markdown, and no longer than is taken.
fn speakable(answer: &str) -> String {
    let mut phrases = Phrases::default();
    let mut parts = phrases.push(answer);
    parts.extend(phrases.end());
    let mut whole = parts.join(" ");
    if whole.len() > MOST {
        let mut end = MOST;
        while !whole.is_char_boundary(end) {
            end -= 1;
        }
        whole.truncate(end);
        whole.push_str(" The rest is on their screen.");
    }
    whole
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn call(
    hub: &Arc<Hub>,
    device: &Device,
    store: &Arc<Store>,
    thread: &str,
    out: &mut super::call::ToDevice,
    from: &mut futures_util::stream::SplitStream<WebSocket>,
    answers: &mut tokio::sync::mpsc::UnboundedReceiver<Spoken>,
) -> Result<(), String> {
    let key = key(store)?;
    let unreachable = || "could not reach OpenAI's voice service".to_string();
    let mut request = format!("{}/v1/live/sessions", base()).into_client_request().map_err(|_| unreachable())?;
    request
        .headers_mut()
        .insert("authorization", format!("Bearer {key}").parse().map_err(|_| unreachable())?);
    let connected = tokio::time::timeout(Duration::from_secs(10), tokio_tungstenite::connect_async(request)).await;
    let socket = match connected {
        Ok(Ok((socket, _))) => socket,
        Ok(Err(tokio_tungstenite::tungstenite::Error::Http(answer))) if matches!(answer.status().as_u16(), 401 | 403) => {
            return Err("OpenAI does not accept this key for voice".into());
        }
        Ok(Err(tokio_tungstenite::tungstenite::Error::Http(answer))) if answer.status().as_u16() == 429 => {
            return Err("OpenAI says this key has been used too much for now, or has no credit".into());
        }
        _ => return Err(unreachable()),
    };
    let (mut live, mut theirs) = socket.split();
    let voice = store
        .meta("voice_openai_name")
        .ok()
        .flatten()
        .filter(|v| !v.is_empty())
        .unwrap_or("marin".into());
    let start = json!({ "type": "session.start", "event_id": "start", "session": {
        "model": MODEL,
        "instructions": INSTRUCTIONS,
        "audio": { "format": { "type": "audio/pcm", "rate": CALL_RATE_OUT }, "output": { "voice": voice } },
        "delegation": { "type": "client" },
    }});
    macro_rules! send {
        ($event:expr) => {
            live.send(Theirs::text($event.to_string()))
                .await
                .map_err(|_| "OpenAI's voice service hung up".to_string())?
        };
    }
    send!(start);
    // Nothing is heard before it says it has started.
    let started = tokio::time::timeout(Duration::from_secs(10), async {
        while let Some(Ok(event)) = theirs.next().await {
            let Theirs::Text(event) = event else { continue };
            let event: Value = serde_json::from_str(&event).unwrap_or_default();
            match event["type"].as_str() {
                Some("session.started") => return Ok(()),
                Some("error") => return Err(event["error"]["message"].as_str().unwrap_or("OpenAI refused the call").to_string()),
                _ => {}
            }
        }
        Err(unreachable())
    })
    .await;
    started.map_err(|_| unreachable())??;
    tell(
        out,
        &CallHears::Ready {
            provider: "OpenAI".into(),
            model: MODEL.into(),
        },
    )
    .await?;
    tell(
        out,
        &CallHears::State {
            state: CallState::Listening,
            after_ms: None,
        },
    )
    .await?;

    let mut up = Up::default();
    let mut muted = false;
    // What the person is saying, and what the voice is saying, as written down so far.
    let mut turn = String::new();
    let mut says = String::new();
    // Requests handed to the box and not yet asked; those asked and not yet answered.
    let mut handed: Vec<String> = Vec::new();
    let mut asking: Option<tokio::time::Instant> = None;
    let mut asked: std::collections::VecDeque<String> = Default::default();
    let mut answer = String::new();
    // What is on Sprite's mind while it works on the answer.
    let mut shapes = super::shape::Shapes::default();
    let mut generation = 0u32;
    // After the device said stop: the voice is not passed on until the person speaks again.
    let mut deaf = false;
    // Whether the voice is speaking, and when it last made a sound.
    let mut speaking = false;
    let mut voiced = Instant::now();
    let mut stopped: Option<Instant> = None;
    let mut heard_bytes = 0usize;
    let mut last_sound = Instant::now();
    let mut last_word = Instant::now();
    let mut checked = Instant::now();
    let mut tick = tokio::time::interval(Duration::from_millis(100));

    let mut lead: Option<Vec<u8>> = None;
    // Since when the voice goes on softly, because the person may be talking
    // over it, and when the last word of theirs came since.
    let mut lowered: Option<Instant> = None;
    let mut word_at = Instant::now();
    macro_rules! cut {
        () => {{
            lowered = None;
            generation += 1;
            speaking = false;
            lead = None;
            says.clear();
            tell(out, &CallHears::Cut { generation }).await?;
            tell(
                out,
                &CallHears::State {
                    state: if asked.is_empty() { CallState::Listening } else { CallState::Thinking },
                    after_ms: None,
                },
            )
            .await?;
        }};
    }

    let result = loop {
        tokio::select! {
            frame = from.next() => match frame {
                None | Some(Err(_)) | Some(Ok(Message::Close(_))) => break Ok(()),
                Some(Ok(Message::Binary(pcm))) => {
                    if !muted && !pcm.is_empty() && pcm.len() <= super::call::MOST_FRAME {
                        heard_bytes += pcm.len();
                        last_sound = Instant::now();
                        send!(json!({ "type": "session.input_audio.append", "audio": B64.encode(up.push(&pcm)) }));
                    }
                }
                Some(Ok(Message::Text(text))) => match serde_json::from_str::<CallSays>(&text) {
                    Ok(CallSays::Mute { on }) => {
                        muted = on;
                        send!(json!({ "type": if on { "session.input_audio.mute" } else { "session.input_audio.unmute" }, "event_id": "mute" }));
                    }
                    Ok(CallSays::Interrupt) => {
                        deaf = true;
                        cut!();
                    }
                    Ok(CallSays::End) => break Ok(()),
                    Err(_) => {}
                },
                Some(Ok(_)) => {}
            },
            event = theirs.next() => {
                let Some(Ok(event)) = event else {
                    break Err("OpenAI's voice service hung up".to_string());
                };
                let Theirs::Text(event) = event else { continue };
                let event: Value = serde_json::from_str(&event).unwrap_or_default();
                match event["type"].as_str().unwrap_or("") {
                    "session.input_transcript.delta" => {
                        // What they said is written down a little after they said it, so
                        // a mark alone can come when their words are taken and the voice
                        // has begun: it is no word, and starts nothing.
                        let word = event["delta"].as_str().is_some_and(|d| d.contains(char::is_alphanumeric));
                        if !word && turn.trim().is_empty() {
                            continue;
                        }
                        last_word = Instant::now();
                        stopped = Some(Instant::now());
                        deaf = false;
                        // Words while the voice speaks: the last of what they said
                        // before, written down late, or they talk over it. The voice
                        // goes on softly, and is stopped when they keep talking.
                        if speaking && word {
                            word_at = Instant::now();
                            match lowered {
                                None => {
                                    lowered = Some(word_at);
                                    tell(out, &CallHears::Lower { on: true }).await?;
                                }
                                Some(since) if since.elapsed() >= OVER => cut!(),
                                Some(_) => {}
                            }
                        }
                        says.clear();
                        add(&mut turn, event["delta"].as_str().unwrap_or(""));
                        tell(out, &CallHears::Caption { who: "you".into(), text: tidy(&turn), last: false }).await?;
                        // Words of a request already handed over: wait for the rest of them.
                        if asking.is_some() {
                            asking = Some(tokio::time::Instant::now() + SETTLE);
                        }
                    }
                    "session.delegation.created" => {
                        if let Some(id) = event["delegation"]["id"].as_str() {
                            handed.push(id.to_string());
                            asking = Some(tokio::time::Instant::now() + SETTLE);
                        }
                    }
                    "session.output_transcript.delta" => {
                        // It answers by itself: what they said was small talk, and is not kept.
                        if asking.is_none() && !turn.is_empty() {
                            let text = tidy(&std::mem::take(&mut turn));
                            tell(out, &CallHears::Caption { who: "you".into(), text, last: true }).await?;
                        }
                        // What the voice says is shown a sentence at a time, as with Mistral's.
                        if !deaf {
                            add(&mut says, event["delta"].as_str().unwrap_or(""));
                            if says.trim_end().ends_with(['.', '?', '!']) {
                                let text = tidy(&std::mem::take(&mut says));
                                if text.contains(char::is_alphanumeric) { tell(out, &CallHears::Caption { who: "sprite".into(), text, last: true }).await?; }
                            }
                        }
                    }
                    "session.output_audio.delta" => {
                        let Ok(pcm) = B64.decode(event["delta"].as_str().unwrap_or("")) else { continue };
                        if pcm.is_empty() || deaf {
                            continue;
                        }
                        let loudest = pcm.as_chunks::<2>().0.iter().map(|b| i16::from_le_bytes(*b).unsigned_abs()).max().unwrap_or(0);
                        if loudest > VOICED {
                            if !speaking {
                                speaking = true;
                                let after_ms = stopped.take().map(|at| at.elapsed().as_millis() as u64);
                                tell(out, &CallHears::State { state: CallState::Speaking, after_ms }).await?;
                                // A voice starts softly: the piece before the first loud one is its start.
                                if let Some(before) = lead.take() {
                                    let mut frame = generation.to_le_bytes().to_vec();
                                    frame.extend_from_slice(&before);
                                    out.send(Message::binary(frame)).await.map_err(|_| "the device is gone".to_string())?;
                                }
                            }
                            voiced = Instant::now();
                            last_word = voiced;
                        }
                        // Silence is passed on only inside what is being said; outside it
                        // the last piece is kept, in case the voice starts in it.
                        if !speaking {
                            lead = Some(pcm);
                            continue;
                        }
                        let mut frame = generation.to_le_bytes().to_vec();
                        frame.extend_from_slice(&pcm);
                        out.send(Message::binary(frame)).await.map_err(|_| "the device is gone".to_string())?;
                    }
                    "session.closed" => break match event["reason"].as_str() {
                        Some("close_requested") | Some("remote_hangup") | None => Ok(()),
                        Some("expired") => Err("The call reached OpenAI's longest length. Call again to go on.".to_string()),
                        Some(_) => Err("OpenAI ended the call.".to_string()),
                    },
                    _ => {}
                }
            },
            // The words of what was handed over have had time to come: it is asked.
            _ = async { match asking { Some(at) => tokio::time::sleep_until(at).await, None => std::future::pending().await } } => {
                asking = None;
                let text = tidy(&std::mem::take(&mut turn));
                let ids = std::mem::take(&mut handed);
                let Some(id) = ids.last().cloned() else { continue };
                if text.is_empty() {
                    send!(json!({ "type": "session.commentary.append", "event_id": "unheard", "delegation_id": id, "content": "The box did not get what they asked. Ask them to say it once more." }));
                    continue;
                }
                tell(out, &CallHears::Caption { who: "you".into(), text: text.clone(), last: true }).await?;
                match crate::chat::say(hub, &device.person_id, store, thread, &text, &[]) {
                    Ok(_) => {
                        asked.push_back(id);
                        shapes.start(hub, store, &text);
                        tell(out, &CallHears::State { state: CallState::Thinking, after_ms: None }).await?;
                    }
                    Err(why) => {
                        send!(json!({ "type": "session.commentary.append", "event_id": "failed", "delegation_id": id, "content": crate::chat::sentence(&why) }));
                    }
                }
            },
            spoken = answers.recv() => match spoken {
                None => break Ok(()),
                Some(Spoken::Over) => break Err(super::OVER.to_string()),
                Some(Spoken::Words(words)) => answer.push_str(&words),
                Some(ended) => {
                    let mut content = speakable(&std::mem::take(&mut answer));
                    if let Spoken::Failed(why) = ended {
                        content = format!("{content} {why}").trim().to_string();
                    }
                    let Some(id) = asked.pop_front() else { continue };
                    if asked.is_empty() {
                        shapes.stop();
                    }
                    if content.is_empty() {
                        content = "It is done; there is nothing to add.".into();
                    }
                    // What goes to the voice service to be spoken is kept, word for word.
                    let _ = store.log_access("voice", MODEL, "call", &content.chars().take(120).collect::<String>(), true, &content);
                    send!(json!({ "type": "session.commentary.append", "event_id": "answer", "delegation_id": id, "content": content }));
                    last_word = Instant::now();
                }
            },
            shape = shapes.next() => tell(out, &CallHears::Shape(shape)).await?,
            _ = tick.tick() => {
                // It wants sound all the time, silence too.
                if !muted && last_sound.elapsed() > Duration::from_millis(200) {
                    send!(json!({ "type": "session.input_audio.append", "audio": B64.encode(up.push(&[0u8; CALL_RATE_IN as usize * 2 / 10])) }));
                }
                // They did not go on, or the voice is done: it is at its full loudness again.
                if lowered.is_some() && (word_at.elapsed() > AGAIN || (speaking && voiced.elapsed() > PAUSE)) {
                    lowered = None;
                    tell(out, &CallHears::Lower { on: false }).await?;
                }
                if speaking && voiced.elapsed() > PAUSE {
                    speaking = false;
                    if !says.is_empty() {
                        let text = tidy(&std::mem::take(&mut says));
                        tell(out, &CallHears::Caption { who: "sprite".into(), text, last: true }).await?;
                    }
                    let state = if asked.is_empty() { CallState::Listening } else { CallState::Thinking };
                    tell(out, &CallHears::State { state, after_ms: None }).await?;
                }
                if asked.is_empty() && !speaking && last_word.elapsed() > super::call::QUIET {
                    break Ok(());
                }
                if checked.elapsed() > super::call::RECHECK {
                    checked = Instant::now();
                    let paired = matches!(hub.device(&device.device_id), Ok(Some(_)));
                    if !paired || hub.store(&device.person_id).is_none() {
                        break Ok(());
                    }
                }
            },
        }
    };
    let _ = live.send(Theirs::text(json!({ "type": "session.close" }).to_string())).await;
    let seconds = heard_bytes / (CALL_RATE_IN as usize * 2);
    let _ = store.log_access("voice", MODEL, "call", &format!("{seconds} s of sound from the microphone"), true, "");
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_microphone_is_brought_to_the_voices_rate() {
        let mut up = Up::default();
        let sound: Vec<u8> = [0i16, 300, 600, 900].iter().flat_map(|s| s.to_le_bytes()).collect();
        let out: Vec<i16> = up.push(&sound).as_chunks::<2>().0.iter().map(|b| i16::from_le_bytes(*b)).collect();
        assert_eq!(out, [0, 0, 100, 300, 500, 700]);
        // In pieces it is the same sound.
        let mut up = Up::default();
        let mut pieces = up.push(&sound[..2]);
        pieces.extend(up.push(&sound[2..]));
        assert_eq!(pieces.len(), 12);
    }

    #[test]
    fn what_was_heard_is_put_together_as_written() {
        let mut whole = String::from(" for a walk.");
        add(&mut whole, "Am");
        add(&mut whole, " I");
        add(&mut whole, "?");
        assert_eq!(tidy(&whole), "for a walk. Am I?");
        assert_eq!(
            tidy(" Am I free on Saturday afternoon  ? I was thinking of going for a walk ."),
            "Am I free on Saturday afternoon? I was thinking of going for a walk."
        );
    }

    #[test]
    fn an_answer_is_handed_over_plain_and_not_too_long() {
        assert_eq!(
            speakable("Your afternoon is **clear**.\n\nHow about a walk?"),
            "Your afternoon is clear. How about a walk?"
        );
        let long = speakable(&"A sentence of some length. ".repeat(200));
        assert!(long.len() < MOST + 40 && long.ends_with("The rest is on their screen."), "{long}");
    }
}
