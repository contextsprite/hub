//! What a round may leave besides telling or staying silent: one quiet
//! suggestion, "I could do this for you". It is kept on the box and
//! shown as a card on the dashboard with the words yes and no, the way
//! a workflow's question is, so it sends no notification and waits
//! until the person next opens Sprite. A yes changes nothing by itself:
//! with a workflow attached it proposes that workflow the way a
//! conversation would, and the workflow waits for the person where it
//! calls for their yes; without one it opens a conversation that starts
//! from the suggestion's words. A no puts it away. Later rounds are
//! shown the titles and the answers, and nothing else.

use std::sync::{Arc, Mutex};

use serde_json::Value;
use sprite_proto::{Card, WfRun};

use crate::hub::Hub;
use crate::store::{Store, Suggestion};

/// So many may wait for an answer; a further one is refused.
pub const WAITING: usize = 3;
/// Answers stay before the model this long.
const REMEMBERED_SECS: u64 = 14 * 86_400;
/// What the card is called above its headline.
const NAME: &str = "Sprite could do this for you";
const PREFIX: &str = "sug";

/// One answer at a time: a yes pressed twice proposes once.
static ANSWERING: Mutex<()> = Mutex::new(());

/// Whether a run's id is a suggestion's.
pub fn is(run: &str) -> bool {
    run.starts_with("sug_")
}

/// Words the model wrote, held to one line of so many letters.
fn line(words: &str, most: usize) -> String {
    let flat = words.split_whitespace().collect::<Vec<_>>().join(" ");
    flat.chars().take(most).collect()
}

/// Keep a suggestion a round made. Refused, with a reason the model
/// sees, when three wait already or its workflow would not do.
pub fn make(hub: &Hub, store: &Store, title: &str, text: &str, workflow: Option<&Value>) -> Result<String, String> {
    let (title, text) = (line(title, 80), line(text, 400));
    if title.is_empty() || text.is_empty() {
        return Err("give a `title` and say in `text` what you could do and why now".into());
    }
    let waiting = store.suggestions(u64::MAX).map_err(|e| e.to_string())?;
    if waiting.len() >= WAITING {
        return Err(format!(
            "nothing was kept: {WAITING} suggestions still wait for the person's answer, and that is the most. Suggest nothing more until they have answered."
        ));
    }
    if waiting.iter().any(|s| s.title.eq_ignore_ascii_case(&title)) {
        return Err("nothing was kept: this suggestion already waits for the person's answer".into());
    }
    let def = match workflow {
        Some(def) => {
            hub.workflow_read(store, def)
                .map_err(|e| format!("nothing was kept, the workflow would not do: {e}. Suggest it without a workflow, or put the workflow right."))?;
            def.to_string()
        }
        None => String::new(),
    };
    store
        .suggestion_add(&sprite_proto::new_id(PREFIX), &title, &text, &def)
        .map_err(|e| e.to_string())?;
    hub.bump();
    Ok("Kept. They see it when they next open Sprite and answer yes or no; nothing happens before that. Do not tell them about it as well.".into())
}

/// The suggestions that wait, as cards for the dashboard: the title as
/// the main line, the words under it, and yes and no to answer with.
pub fn cards(store: &Store) -> Vec<Card> {
    store
        .suggestions(u64::MAX)
        .unwrap_or_default()
        .into_iter()
        .map(|s| Card {
            workflow_id: format!("suggestion:{}", s.id),
            name: NAME.into(),
            headline: s.title,
            text: s.text,
            at: s.at,
            run: s.id,
            choices: vec!["yes".into(), "no".into()],
            ..Card::default()
        })
        .collect()
}

/// What a round is shown of earlier suggestions: a heading, and the
/// titles of those that wait and of those answered in the last 14 days,
/// each with the answer. Those that wait come first, then the newest;
/// at most `most`. No lines when there are none.
pub fn remembered(store: &Store, most: usize) -> (String, Vec<String>) {
    let mut all = store.suggestions(crate::now().saturating_sub(REMEMBERED_SECS)).unwrap_or_default();
    all.sort_by_key(|s| (!s.answer.is_empty(), std::cmp::Reverse(s.at)));
    let lines = all
        .iter()
        .take(most)
        .map(|s| {
            let answer = match s.answer.as_str() {
                "yes" => "they said yes",
                "no" => "they said no: do not suggest it again",
                _ => "not answered yet: do not suggest it again",
            };
            format!("{}: {answer}", s.title)
        })
        .collect();
    ("What you suggested to them before, and what they answered (titles only)".into(), lines)
}

/// The person's yes or no to a suggestion. What comes back is shaped as
/// an ended run, which is what the apps expect of an answer.
pub fn answer(hub: &Arc<Hub>, person_id: &str, store: &Arc<Store>, id: &str, word: &str) -> Result<WfRun, String> {
    let _one = ANSWERING.lock().unwrap_or_else(|e| e.into_inner());
    let Some(s) = store.suggestions(u64::MAX).map_err(|e| e.to_string())?.into_iter().find(|s| s.id == id) else {
        return Err("this suggestion has been answered already".into());
    };
    let (answer, thread, said) = match word.trim().to_lowercase().as_str() {
        "no" => ("no", String::new(), "You said no, so it was put away.".to_string()),
        "yes" if s.def.is_empty() => {
            // Together, in a conversation that starts from its words.
            let thread = store.thread_add(&s.title, "sprite").map_err(|e| e.to_string())?;
            let words = format!(
                "{}\n\nYou said yes to this. Tell me how you want it done, or just say go, and we do it here together.",
                s.text
            );
            store.chat_tell(&thread, &words).map_err(|e| e.to_string())?;
            (
                "yes",
                thread,
                "You said yes. A conversation was opened for it, starting from the suggestion.".to_string(),
            )
        }
        "yes" => {
            // The way a workflow proposed in a conversation goes, with
            // its checks and its wait for the person. Refused there, the
            // suggestion still waits and the person reads why.
            let def: Value = serde_json::from_str(&s.def).map_err(|e| e.to_string())?;
            let kept = crate::mcp::propose(hub, person_id, store, &def)?;
            let name = kept["name"].as_str().unwrap_or(&s.title).to_string();
            let said = if kept["state"] == "on" {
                format!(
                    "You said yes. The workflow “{name}” was written; nothing in it called for your approval, so it is on. Switch it off under Workflows if you do not want it."
                )
            } else {
                format!(
                    "You said yes. The workflow “{name}” was written and waits for you to read it and switch it on, under Workflows. Nothing runs until then."
                )
            };
            ("yes", String::new(), said)
        }
        _ => return Err("answer with yes or no".into()),
    };
    if !store.suggestion_answer(id, answer).map_err(|e| e.to_string())? {
        return Err("this suggestion has been answered already".into());
    }
    // Each answer is in the log of what the box did by itself.
    let _ = store.decision_add("answer", &format!("Suggestion: {}", s.title), &said, &[], &thread, "", 0);
    hub.bump();
    Ok(ended(&s))
}

fn ended(s: &Suggestion) -> WfRun {
    WfRun {
        id: s.id.clone(),
        workflow_id: format!("suggestion:{}", s.id),
        started_by: s.title.clone(),
        started_at: s.at,
        ended_at: crate::now(),
        outcome: "done".into(),
        ..WfRun::default()
    }
}
