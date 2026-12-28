//! The conversation between a person and their box. What they say is
//! kept; the box's model answers with the tools an assistant has, and
//! the answer is kept beside it. The conversation lives in the person's
//! store, encrypted with everything else, and nowhere but there.

use std::sync::Arc;

use serde_json::Value;
use sprite_proto::{ChatMessage, ChatWait};

use crate::hub::Hub;
use crate::mcp::{Said, Step};
use crate::store::Store;

/// The most of one message, in characters, and how much of the
/// conversation the model is given to answer the next.
const MOST: usize = 8000;
const RECALLED: usize = 40;

/// The person says something. It is kept at once and comes back with
/// the place where the answer will go, unless an answer is already
/// being worked on: then this is answered after it.
pub fn say(hub: &Arc<Hub>, person_id: &str, store: &Arc<Store>, thread: &str, text: &str, files: &[String]) -> Result<Vec<ChatMessage>, String> {
    if !store.thread_exists(thread) {
        return Err("that conversation is gone".into());
    }
    let text = text.trim();
    if text.is_empty() && files.is_empty() {
        return Err("say something".into());
    }
    if files.len() > crate::files::MOST_FILES {
        return Err(format!("at most {} files with one message", crate::files::MOST_FILES));
    }
    let mut handed = Vec::new();
    for id in files {
        match store.file(id).map_err(|e| e.to_string())? {
            Some(file) => handed.push(file),
            None => return Err("that file did not arrive; attach it again".into()),
        }
    }
    if text.chars().count() > MOST {
        return Err("that is too long for one message".into());
    }
    if !crate::model::has(store) {
        return Err("this box has no model key yet. Add one under Box, Model.".into());
    }
    let mut out = vec![store.chat_say(thread, text, &handed).map_err(|e| e.to_string())?];
    if !thread.is_empty() {
        // A thread is named for what opened it: the words, a voice note's words, or a file's name.
        let first = handed.first().map(|f| if f.heard.is_empty() { f.name.as_str() } else { f.heard.as_str() });
        let _ = store.thread_title(thread, if text.is_empty() { first.unwrap_or("") } else { text });
    }
    if let Some(place) = store.chat_begin(thread).map_err(|e| e.to_string())? {
        out.push(place.clone());
        tokio::spawn(answer(hub.clone(), person_id.to_string(), store.clone(), place));
    }
    hub.bump();
    Ok(out)
}

/// Work on answers until the person has said nothing that waits for one.
async fn answer(hub: Arc<Hub>, person_id: String, store: Arc<Store>, mut place: ChatMessage) {
    loop {
        let began = crate::now();
        let recalled: Vec<ChatMessage> = store
            .chat(&place.thread, place.seq, RECALLED)
            .unwrap_or_default()
            .into_iter()
            .filter(|m| m.state.is_empty())
            .collect();
        // The model is shown the latest few photos; the ones before are only named.
        let shown: std::collections::HashSet<String> = recalled
            .iter()
            .rev()
            .flat_map(|m| m.files.iter().rev())
            .filter(|f| f.kind == crate::files::PHOTO && f.size <= crate::files::MOST_SHOWN)
            .take(crate::files::SHOWN)
            .map(|f| f.id.clone())
            .collect();
        let said: Vec<Said> = recalled
            .iter()
            .map(|m| {
                // A file is named to the model with what the box made of it; its text is read on asking.
                let told = if m.from == "you" {
                    crate::files::told(&m.files, &shown)
                } else {
                    fetched_words(&m.files)
                };
                // One it once wrote out in words is recalled as the card it stood for.
                let (text, mut cards) = if m.from == "you" {
                    (m.text.clone(), Vec::new())
                } else {
                    written_out(&m.text)
                };
                if !m.cards.is_empty() {
                    cards.clone_from(&m.cards);
                }
                let words = [text.as_str(), told.as_str()]
                    .into_iter()
                    .filter(|w| !w.is_empty())
                    .collect::<Vec<_>>()
                    .join("\n\n");
                let photos = m
                    .files
                    .iter()
                    .filter(|f| shown.contains(&f.id))
                    .filter_map(|f| crate::files::shown(&store, &f.id))
                    .collect();
                Said {
                    person: m.from == "you",
                    words,
                    photos,
                    cards,
                }
            })
            .collect();
        let seen = {
            let (hub, store, seq) = (hub.clone(), store.clone(), place.seq);
            move |steps: &[Step], doing: &str| {
                let _ = store.chat_steps(seq, &names(steps), doing);
                hub.bump();
            }
        };
        // The person may stop it: the work is dropped where it is, and
        // what they said meanwhile is answered next.
        let stopped = {
            let (store, seq) = (store.clone(), place.seq);
            async move {
                while store.chat_thinking(seq) {
                    tokio::time::sleep(std::time::Duration::from_millis(250)).await;
                }
            }
        };
        let answered = tokio::select! {
            answered = crate::mcp::chat(hub.clone(), &person_id, store.clone(), &said, seen) => Some(answered),
            _ = stopped => None,
        };
        let kept = match answered {
            None => Ok(()),
            Some(Ok((text, steps))) => {
                // Words that stand for a card are shown as the card.
                let (text, written) = written_out(&text);
                let mut laid_out = cards(&steps);
                if laid_out.is_empty() {
                    laid_out = written;
                }
                // An answer that took a while: they may have put the phone away.
                if crate::now() >= began + SLOW_SECS {
                    announce(&hub, &person_id, &store, &place.thread, "Sprite answered", &text);
                }
                store.chat_answer(
                    place.seq,
                    &text,
                    "",
                    &crate::store::ChatExtras {
                        steps: &names(&steps),
                        waits: &waits(&steps),
                        cards: &laid_out,
                        files: &fetched(&store, &steps),
                    },
                )
            }
            Some(Err(why)) => store.chat_answer(place.seq, &sentence(&why), "failed", &crate::store::ChatExtras::default()),
        };
        if let Err(e) = kept {
            eprintln!("sprited: an answer could not be kept ({e})");
        }
        hub.bump();
        match store.chat_begin(&place.thread) {
            Ok(Some(next)) => place = next,
            _ => return,
        }
    }
}

/// An answer that took this long is announced on the person's phones.
const SLOW_SECS: u64 = 20;

/// Announce something said in a conversation on the person's phones. The
/// notice it rides on is done with from the start: the words live in the
/// conversation, not on the dashboard.
pub fn announce(hub: &Hub, person_id: &str, store: &Store, thread: &str, title: &str, text: &str) {
    let short: String = text.chars().take(300).collect();
    if let Ok(seq) = store.notice_add(title, &short, &format!("chat:{thread}")) {
        let _ = store.notice_done(seq);
        hub.news.lock().unwrap().push((person_id.to_string(), seq));
        hub.bump();
    }
}

pub(crate) fn names(steps: &[Step]) -> Vec<String> {
    steps.iter().map(|s| s.tool.clone()).collect()
}

/// What now waits for the person's yes because of the tools an answer used.
fn waits(steps: &[Step]) -> Vec<ChatWait> {
    let mut out: Vec<ChatWait> = Vec::new();
    for step in steps.iter().filter(|s| s.ok) {
        let Ok(gave) = serde_json::from_str::<Value>(&step.gave) else {
            continue;
        };
        let wait = if step.tool == "workflow_propose" {
            gave["id"].as_str().map(|id| ("workflow", id))
        } else if step.tool == "view_save" {
            gave["id"].as_str().map(|id| ("view", id))
        } else if gave["state"] == "waiting" {
            gave["request_id"].as_str().map(|id| ("approval", id))
        } else {
            None
        };
        if let Some((kind, id)) = wait
            && !out.iter().any(|w| w.id == id)
        {
            out.push(ChatWait {
                kind: kind.into(),
                id: id.into(),
            });
        }
    }
    out
}

/// The most cards under one answer, the most parts of a card, and the
/// most lines of a part.
pub const MOST_CARDS: usize = 3;
pub const MOST_PARTS: usize = 4;
pub const MOST_LINES: usize = 12;

/// A card the model asks to show, checked: it needs a title and
/// something on it, and stays small enough to read in a conversation.
pub fn card(args: &serde_json::Map<String, Value>) -> Result<Value, String> {
    let mut card: sprite_proto::ChatCard = serde_json::from_value(Value::Object(args.clone())).map_err(|e| format!("that is not a card: {e}"))?;
    card.title = card.title.trim().to_string();
    if card.title.is_empty() {
        return Err("a card needs a title".into());
    }
    card.sections.retain(|s| !s.rows.is_empty() || !s.empty.is_empty());
    if card.headline.trim().is_empty() && card.text.trim().is_empty() && card.sections.is_empty() {
        return Err("a card needs a headline, a text or a section with rows".into());
    }
    if card.sections.len() > MOST_PARTS || card.sections.iter().any(|s| s.rows.len() > MOST_LINES) {
        return Err(format!(
            "a card holds at most {MOST_PARTS} sections of {MOST_LINES} rows: show the most important, or make a view for all of it"
        ));
    }
    if card.sections.iter().flat_map(|s| &s.rows).any(|r| r.title.trim().is_empty()) {
        return Err("every row needs a title".into());
    }
    Ok(serde_json::json!({ "shown": "under your answer", "card": card }))
}

/// The cards an answer's tools laid out, in order.
fn cards(steps: &[Step]) -> Vec<sprite_proto::ChatCard> {
    steps
        .iter()
        .filter(|s| s.ok && s.tool == "card_show")
        .filter_map(|s| serde_json::from_str::<Value>(&s.gave).ok())
        .filter_map(|gave| serde_json::from_value(gave["card"].clone()).ok())
        .take(MOST_CARDS)
        .collect()
}

/// The files the browser brought back while an answer was worked on.
fn fetched(store: &Store, steps: &[Step]) -> Vec<sprite_proto::ChatFile> {
    steps
        .iter()
        .filter(|s| s.ok && s.tool == "browse")
        .filter_map(|s| serde_json::from_str::<Value>(&s.gave).ok())
        .flat_map(|gave| gave["files"].as_array().cloned().unwrap_or_default())
        .filter_map(|f| store.file(f["file"].as_str()?).ok().flatten())
        .take(MOST_FETCHED)
        .collect()
}
const MOST_FETCHED: usize = 40;

/// The files under an answer of its own, for the model to recall them.
fn fetched_words(files: &[sprite_proto::ChatFile]) -> String {
    files
        .iter()
        .map(|f| {
            format!(
                "[You fetched a file with the browser, kept on the box: `{}` ({}, {} kB), id `{}`. {}]",
                f.name,
                f.kind,
                f.size.div_ceil(1024),
                f.id,
                f.about
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// What a card in plain lines begins with.
const CARD_IN_WORDS: &str = "[You showed a card, \"";

/// Cards that the model wrote out in the words the log has for them,
/// instead of showing them: the text without those, and the cards.
fn written_out(text: &str) -> (String, Vec<sprite_proto::ChatCard>) {
    let (mut said, mut cards, mut rest) = (String::new(), Vec::new(), text);
    while let Some(at) = rest.find(CARD_IN_WORDS) {
        let after = &rest[at + CARD_IN_WORDS.len()..];
        let Some((title, body)) = after.split_once("\":").filter(|(title, _)| !title.contains('\n')) else {
            break;
        };
        // It ends with the first line that closes it, or with the text.
        let end = body
            .match_indices(']')
            .map(|(i, _)| i)
            .find(|i| matches!(body[i + 1..].chars().next(), None | Some('\n')));
        let (inside, next) = end.map_or((body, ""), |i| (&body[..i], &body[i + 1..]));
        said.push_str(&rest[..at]);
        match card_from_words(title, inside) {
            Some(card) if cards.len() < MOST_CARDS => cards.push(card),
            // Not one that can be drawn: its words are still the answer.
            _ => said.push_str(&format!("{title}\n{}", inside.trim())),
        }
        rest = next;
    }
    if cards.is_empty() {
        return (text.to_string(), cards);
    }
    said.push_str(rest);
    (said.trim().to_string(), cards)
}

/// The card that [`card_words`] would have written these lines for.
fn card_from_words(title: &str, lines: &str) -> Option<sprite_proto::ChatCard> {
    let (mut headline, mut text, mut sections) = (String::new(), Vec::new(), Vec::<Value>::new());
    for line in lines.lines().map(str::trim).filter(|l| !l.is_empty()) {
        if let Some(row) = ["- ", "\u{2022} ", "* "].iter().find_map(|mark| line.strip_prefix(mark)) {
            if sections.is_empty() {
                sections.push(serde_json::json!({ "title": "", "rows": [] }));
            }
            sections.last_mut()?["rows"].as_array_mut()?.push(serde_json::json!({ "title": row }));
        } else if let Some(name) = line.strip_suffix(':') {
            sections.push(serde_json::json!({ "title": name, "rows": [] }));
        } else if headline.is_empty() {
            headline = line.to_string();
        } else {
            text.push(line);
        }
    }
    let whole = serde_json::json!({ "title": title, "headline": headline, "text": text.join("\n"), "sections": sections });
    let checked = card(whole.as_object()?).ok()?;
    serde_json::from_value(checked["card"].clone()).ok()
}

/// A card in plain lines, for the log of what the model was given.
pub(crate) fn card_words(card: &sprite_proto::ChatCard) -> String {
    let mut out = vec![format!("{CARD_IN_WORDS}{}\":", card.title)];
    out.extend([&card.headline, &card.text].into_iter().filter(|t| !t.is_empty()).cloned());
    for section in &card.sections {
        if !section.title.is_empty() {
            out.push(format!("{}:", section.title));
        }
        for row in &section.rows {
            let parts: Vec<&str> = [&row.lead, &row.title, &row.detail, &row.figure]
                .into_iter()
                .map(String::as_str)
                .filter(|p| !p.is_empty())
                .collect();
            out.push(format!("- {}", parts.join(", ")));
        }
    }
    format!("{}]", out.join("\n"))
}

/// A reason, as a sentence of its own.
fn sentence(why: &str) -> String {
    let mut chars = why.chars();
    let first = chars.next().map(|c| c.to_uppercase().collect::<String>()).unwrap_or_default();
    let rest = chars.as_str();
    format!("{first}{rest}{}", if rest.ends_with(['.', '?', '!']) { "" } else { "." })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_card_written_out_in_words_is_the_card() {
        let said = "I couldn't load it.\n\n[You showed a card, \"Package tracking\":\nTracking not retrieved\nCode: 21_1\nStatus:\n- Ask me to retry.\n- The page [was] empty.]";
        let (text, cards) = written_out(said);
        assert_eq!((text.as_str(), cards.len()), ("I couldn't load it.", 1));
        let card = &cards[0];
        assert_eq!(
            (card.title.as_str(), card.headline.as_str(), card.text.as_str()),
            ("Package tracking", "Tracking not retrieved", "Code: 21_1")
        );
        assert_eq!((card.sections[0].title.as_str(), card.sections[0].rows.len()), ("Status", 2));
        assert_eq!(card.sections[0].rows[1].title, "The page [was] empty.");
        // What the log writes for a card reads back as one.
        let (text, again) = written_out(&format!("{}\n\nAnything else?", card_words(card)));
        assert_eq!((text.as_str(), again.as_slice()), ("Anything else?", cards.as_slice()));
        for plain in ["Nothing here", "[You showed a card, \"", "A [note] of \"mine\":"] {
            assert_eq!(written_out(plain), (plain.to_string(), vec![]));
        }
    }
}
