//! One call, from the moment a device connects until it hangs up. The
//! box sits between the device and the voice service: it hands the sound
//! on, puts what the person said into the conversation as if they had
//! typed it, and speaks the answer phrase by phrase while it is written.
//!
//! Cutting the voice off stops the sound at once. It does not stop the
//! work: what was being done is finished and stands in the conversation.

use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::extract::ws::{Message, WebSocket};
use futures_util::stream::SplitSink;
use futures_util::{SinkExt, StreamExt};
use sprite_proto::{CALL_RATE_IN, CALL_RATE_OUT, CallHears, CallSays, CallState};
use tokio_tungstenite::tungstenite::Message as Theirs;

use super::phrases::Phrases;
use super::shape::Shapes;
use super::{Spoken, mistral};
use crate::hub::{Device, Hub};
use crate::store::Store;

/// The most of one frame of sound from a device: two seconds.
pub(crate) const MOST_FRAME: usize = CALL_RATE_IN as usize * 2 * 2;
/// A call in which nothing is said for this long is ended.
pub(crate) const QUIET: Duration = Duration::from_secs(300);
/// For how long the voice stays soft when a sound of theirs neither became words nor ended.
const LOWERED: Duration = Duration::from_secs(3);
/// How long after the voice has played out it counts as done.
const DONE: Duration = Duration::from_millis(300);
/// How often the box looks whether the device may still call.
pub(crate) const RECHECK: Duration = Duration::from_secs(5);

pub(crate) type ToDevice = SplitSink<WebSocket, Message>;

/// Why a call cannot start now, if it cannot.
pub fn ready(store: &Store) -> Result<(), String> {
    if !crate::model::has(store) {
        return Err("this box has no model key yet. Add one under Box, Model.".into());
    }
    if super::openai::chosen(store) {
        return super::openai::key(store).map(|_| ());
    }
    key(store).map(|_| ())
}

fn key(store: &Store) -> Result<String, String> {
    crate::model::key_for(store, "mistral-5-flash").ok_or_else(|| "Talking out loud uses Mistral's voice. Add a Mistral key under Box, Model.".to_string())
}

async fn tell(out: &mut ToDevice, says: &CallHears) -> Result<(), String> {
    let text = serde_json::to_string(says).unwrap_or_default();
    out.send(Message::text(text)).await.map_err(|_| "the device is gone".to_string())
}

/// The speaking side: opened when there is first something to say, and
/// dropped to cut it off.
struct Voice {
    key: String,
    name: String,
    out: Option<mistral::Out>,
    /// Phrases handed over and not yet spoken in full.
    saying: usize,
}

impl Voice {
    /// Have the voice ready. Gives the side to listen on when it had to be opened.
    async fn open(&mut self) -> Result<Option<mistral::In>, String> {
        if self.out.is_some() {
            return Ok(None);
        }
        let (out, from) = mistral::speaker(&self.key, &self.name).await?;
        self.out = Some(out);
        Ok(Some(from))
    }

    /// Say a phrase. Gives the side to listen on when it had to be opened.
    async fn say(&mut self, phrase: &str) -> Result<Option<mistral::In>, String> {
        let opened = self.open().await?;
        mistral::say(self.out.as_mut().expect("just opened"), phrase).await?;
        self.saying += 1;
        Ok(opened)
    }
}

/// Run a call to its end, and say why when it ended badly.
pub async fn run(hub: Arc<Hub>, device: Device, store: Arc<Store>, thread: String, socket: WebSocket) {
    let (mut out, mut from) = socket.split();
    let (ear, mut answers) = tokio::sync::mpsc::unbounded_channel();
    hub.ear_set(&device.person_id, &thread, ear.clone());
    let ended = call(&hub, &device, &store, &thread, &mut out, &mut from, &mut answers).await;
    hub.ear_clear(&device.person_id, &ear);
    if let Err(why) = ended {
        let _ = tell(&mut out, &CallHears::Failed { why }).await;
    }
    let _ = tell(&mut out, &CallHears::Ended).await;
    let _ = out.send(Message::Close(None)).await;
}

#[allow(clippy::too_many_arguments)]
async fn call(
    hub: &Arc<Hub>,
    device: &Device,
    store: &Arc<Store>,
    thread: &str,
    out: &mut ToDevice,
    from: &mut futures_util::stream::SplitStream<WebSocket>,
    answers: &mut tokio::sync::mpsc::UnboundedReceiver<Spoken>,
) -> Result<(), String> {
    if super::openai::chosen(store) {
        return super::openai::call(hub, device, store, thread, out, from, answers).await;
    }
    let key = key(store)?;
    let (mut hears, mut heard) = mistral::listen(&key).await?;
    let mut voice = Voice {
        key,
        name: store.meta("voice_name").ok().flatten().unwrap_or_default(),
        out: None,
        saying: 0,
    };
    let mut spoken: Option<mistral::In> = None;
    tell(
        out,
        &CallHears::Ready {
            provider: "Mistral".into(),
            model: super::model(store),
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

    let mut muted = false;
    // What the person is saying now, and when it counts as said.
    let mut turn = String::new();
    let mut closing: Option<tokio::time::Instant> = None;
    let mut stopped: Option<Instant> = None;
    // Answers asked for and not yet complete; whether the one being
    // written was cut off and is no longer spoken.
    let mut waiting = 0usize;
    let mut skipping = false;
    let mut phrases = Phrases::default();
    let mut said = Vec::<String>::new();
    let mut generation = 0u32;
    // Until when the device is still playing what it was sent.
    let mut playing = Instant::now();
    // Whether the device was last told that the voice speaks.
    let mut speaking = false;
    // What is on Sprite's mind while it works on the answer.
    let mut shapes = Shapes::default();
    let mut heard_bytes = 0usize;
    let mut last_sound = Instant::now();
    let mut last_word = Instant::now();
    let mut checked = Instant::now();
    let mut tick = tokio::time::interval(Duration::from_millis(100));
    // Since when the voice goes on softly, because the person may be starting to talk.
    let mut lowered: Option<Instant> = None;

    // Stop the voice: the device drops what it has, the rest of the answer is not spoken.
    macro_rules! cut {
        () => {{
            lowered = None;
            generation += 1;
            voice.out = None;
            voice.saying = 0;
            spoken = None;
            phrases = Phrases::default();
            skipping = waiting > 0;
            playing = Instant::now();
            speaking = false;
            tell(out, &CallHears::Cut { generation }).await?;
            tell(
                out,
                &CallHears::State {
                    state: CallState::Listening,
                    after_ms: None,
                },
            )
            .await?;
        }};
    }
    macro_rules! speak {
        ($phrase:expr) => {{
            let phrase: String = $phrase;
            if let Some(opened) = voice.say(&phrase).await? {
                spoken = Some(opened);
            }
            last_word = Instant::now();
            tell(
                out,
                &CallHears::Caption {
                    who: "sprite".into(),
                    text: phrase.clone(),
                    last: true,
                },
            )
            .await?;
            said.push(phrase);
        }};
    }

    let result = loop {
        tokio::select! {
            frame = from.next() => match frame {
                None | Some(Err(_)) | Some(Ok(Message::Close(_))) => break Ok(()),
                Some(Ok(Message::Binary(pcm))) => {
                    if !muted && !pcm.is_empty() && pcm.len() <= MOST_FRAME {
                        heard_bytes += pcm.len();
                        last_sound = Instant::now();
                        mistral::sound(&mut hears, &pcm).await?;
                    }
                }
                Some(Ok(Message::Text(text))) => match serde_json::from_str::<CallSays>(&text) {
                    Ok(CallSays::Mute { on }) => muted = on,
                    Ok(CallSays::Interrupt) => cut!(),
                    Ok(CallSays::End) => break Ok(()),
                    Err(_) => {}
                },
                Some(Ok(_)) => {}
            },
            event = heard.next() => {
                let Some(Ok(event)) = event else {
                    break Err("Mistral's voice service hung up".to_string());
                };
                let Theirs::Text(event) = event else { continue };
                match mistral::heard(&event) {
                    Some(Err(why)) => break Err(why),
                    Some(Ok(mistral::Heard::Start)) => {
                        last_word = Instant::now();
                        // They go on, or talk over the voice. A sound alone may be
                        // a cough or the voice itself: the voice goes on, softly,
                        // until there are words.
                        closing = None;
                        if lowered.is_none() && (voice.saying > 0 || Instant::now() < playing) {
                            lowered = Some(Instant::now());
                            tell(out, &CallHears::Lower { on: true }).await?;
                        }
                    }
                    Some(Ok(mistral::Heard::Words(words))) => {
                        // Words over the voice: they have taken over.
                        if words.contains(char::is_alphanumeric) && (voice.saying > 0 || Instant::now() < playing) {
                            cut!();
                        }
                        last_word = Instant::now();
                        turn.push_str(&words);
                        tell(out, &CallHears::Caption { who: "you".into(), text: turn.trim().to_string(), last: false }).await?;
                    }
                    Some(Ok(mistral::Heard::End)) => {
                        stopped = Some(Instant::now());
                        // The last words may still be on their way. When what came
                        // ends like a sentence, they are all there: it is not waited for.
                        let whole = turn.trim_end().ends_with(['.', '?', '!']);
                        closing = Some(tokio::time::Instant::now() + Duration::from_millis(if whole { 0 } else { mistral::DELAY_MS + 80 }));
                    }
                    None => {}
                }
            },
            // The turn is over and its last words have had time to come: it is said.
            _ = async { match closing { Some(at) => tokio::time::sleep_until(at).await, None => std::future::pending().await } } => {
                closing = None;
                let text = std::mem::take(&mut turn).trim().to_string();
                if text.is_empty() {
                    // It was no word: the voice is at its full loudness again.
                    if lowered.take().is_some() {
                        tell(out, &CallHears::Lower { on: false }).await?;
                    }
                    continue;
                }
                tell(out, &CallHears::Caption { who: "you".into(), text: text.clone(), last: true }).await?;
                match crate::chat::say(hub, &device.person_id, store, thread, &text, &[]) {
                    Ok(_) => {
                        waiting += 1;
                        speaking = false;
                        shapes.start(hub, store, &text);
                        tell(out, &CallHears::State { state: CallState::Thinking, after_ms: None }).await?;
                        // The voice is opened while the model thinks, not when it has something to say.
                        if let Some(opened) = voice.open().await? {
                            spoken = Some(opened);
                        }
                    }
                    Err(why) => speak!(crate::chat::sentence(&why)),
                }
            },
            answer = answers.recv() => match answer {
                None => break Ok(()),
                Some(Spoken::Over) => break Err(super::OVER.to_string()),
                Some(Spoken::Words(words)) => {
                    if !skipping {
                        for phrase in phrases.push(&words) {
                            speak!(phrase);
                        }
                    }
                }
                Some(ended) => {
                    if !skipping {
                        if let Some(phrase) = phrases.end() {
                            speak!(phrase);
                        }
                        if let Spoken::Failed(why) = ended {
                            speak!(why);
                        }
                    }
                    phrases = Phrases::default();
                    skipping = false;
                    waiting = waiting.saturating_sub(1);
                    if waiting == 0 {
                        shapes.stop();
                    }
                    // What went to the voice service to be spoken is kept, word for word.
                    if !said.is_empty() {
                        let all = std::mem::take(&mut said).join(" ");
                        let _ = store.log_access("voice", mistral::SPEAKS, "call", &all.chars().take(120).collect::<String>(), true, &all);
                    }
                }
            },
            shape = shapes.next() => tell(out, &CallHears::Shape(shape)).await?,
            sound = async { match spoken.as_mut() { Some(from) => from.next().await, None => std::future::pending().await } } => {
                let Some(Ok(event)) = sound else {
                    // The voice broke off: the next phrase opens a new one.
                    voice.out = None;
                    voice.saying = 0;
                    spoken = None;
                    continue;
                };
                let Theirs::Text(event) = event else { continue };
                match mistral::voiced(&event) {
                    Some(Err(why)) => break Err(why),
                    Some(Ok(mistral::Voiced::Done)) => voice.saying = voice.saying.saturating_sub(1),
                    Some(Ok(mistral::Voiced::Sound(pcm))) => {
                        if pcm.is_empty() {
                            continue;
                        }
                        let now = Instant::now();
                        if !speaking {
                            speaking = true;
                            let after_ms = stopped.take().map(|at| at.elapsed().as_millis() as u64);
                            tell(out, &CallHears::State { state: CallState::Speaking, after_ms }).await?;
                        }
                        playing = playing.max(now) + Duration::from_micros(pcm.len() as u64 * 1_000_000 / (CALL_RATE_OUT as u64 * 2));
                        last_word = playing;
                        let mut frame = generation.to_le_bytes().to_vec();
                        frame.extend_from_slice(&pcm);
                        out.send(Message::binary(frame)).await.map_err(|_| "the device is gone".to_string())?;
                    }
                    None => {}
                }
            },
            _ = tick.tick() => {
                // With the microphone off or the device quiet, the listening side
                // hears silence: that is how it knows a turn has ended.
                if last_sound.elapsed() > Duration::from_millis(200) {
                    mistral::sound(&mut hears, &[0u8; CALL_RATE_IN as usize * 2 / 10]).await?;
                }
                // The voice has said what there was so far: the box listens again, or is
                // still at work, as after the line before it looks something up.
                if speaking && voice.saying == 0 && playing.elapsed() > DONE {
                    speaking = false;
                    let state = if waiting > 0 { CallState::Thinking } else { CallState::Listening };
                    tell(out, &CallHears::State { state, after_ms: None }).await?;
                }
                // No word came of it, and no end either.
                if lowered.is_some_and(|since| since.elapsed() > LOWERED) {
                    lowered = None;
                    tell(out, &CallHears::Lower { on: false }).await?;
                }
                if waiting == 0 && last_word.elapsed() > QUIET && Instant::now() > playing {
                    break Ok(());
                }
                if checked.elapsed() > RECHECK {
                    checked = Instant::now();
                    let paired = matches!(hub.device(&device.device_id), Ok(Some(_)));
                    if !paired || hub.store(&device.person_id).is_none() {
                        break Ok(());
                    }
                }
            },
        }
    };
    let seconds = heard_bytes / (CALL_RATE_IN as usize * 2);
    let _ = store.log_access(
        "voice",
        mistral::LISTENS,
        "call",
        &format!("{seconds} s of sound from the microphone"),
        true,
        "",
    );
    result
}
