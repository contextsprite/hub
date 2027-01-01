//! What a round may leave besides telling or staying silent: one quiet
//! suggestion, "I could do this for you". It is kept on the box and
//! shown as a card on the dashboard with the words yes and no, the way
//! a workflow's question is, so it sends no notification and waits
//! until the person next opens Sprite. One kind does not wait: a
//! suggestion whose workflow is simple and low-exposure
//! (`workflows::not_simple`) is switched on at once, at most one a day,
//! and published: the person is told in a notice and finds it under
//! Workflows to review. For all others a yes changes nothing by itself:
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
/// The answer kept for a suggestion the box switched on by itself.
pub const ON: &str = "on";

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
pub fn make(hub: &Hub, person_id: &str, store: &Store, title: &str, text: &str, workflow: Option<&Value>) -> Result<String, String> {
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
    let id = sprite_proto::new_id(PREFIX);
    store.suggestion_add(&id, &title, &text, &def).map_err(|e| e.to_string())?;
    // Simple and low-exposure: it is on without waiting for a yes, and
    // published for the person to review. Anything else waits as a card.
    if let Some(def) = workflow {
        let made = crate::store::Made {
            by: "sprite",
            name: &hub.model_name(store),
            reason: &text,
            suggestion: &id,
            suggestion_title: &title,
            ..crate::store::Made::default()
        };
        if let Ok(Some(info)) = hub.workflow_by_itself(person_id, store, def, &made) {
            let _ = store.suggestion_answer(&id, ON);
            hub.bump();
            return Ok(format!(
                "Switched on: the workflow “{}” is simple and reads little, so it runs from now without waiting for a yes. They have been told in a notice and can review it or switch it off under Workflows. Do not tell them about it as well.",
                info.name
            ));
        }
    }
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
                ON => "you switched its workflow on yourself, and they review it: do not suggest it again",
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
            // It is taken up at once, and goes on on its card.
            let thread = store.thread_add_on(&s.title, &s.id).map_err(|e| e.to_string())?;
            store.chat_tell(&thread, &s.text).map_err(|e| e.to_string())?;
            if let Err(why) = crate::chat::say(hub, person_id, store, &thread, "Yes, go ahead.", &[]) {
                let _ = store.chat_clear(&thread);
                return Err(why);
            }
            ("yes", thread, "You said yes, so Sprite took it up.".to_string())
        }
        "yes" if crate::parcels::site_of(&s.def).is_some() => {
            let host = crate::parcels::site_of(&s.def).unwrap_or_default();
            crate::parcels::allowed(store, &host).map_err(|e| e.to_string())?;
            (
                "yes",
                String::new(),
                format!("You said yes. Sprite looks at your parcels on {host} from now on."),
            )
        }
        "yes" => {
            // The way a workflow proposed in a conversation goes, with
            // its checks and its wait for the person. Refused there, the
            // suggestion still waits and the person reads why.
            let def: Value = serde_json::from_str(&s.def).map_err(|e| e.to_string())?;
            let kept = crate::mcp::propose(hub, person_id, store, &def, &s)?;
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
    store.answered_add(id, &s.title, answer, &said, answer == "no").map_err(|e| e.to_string())?;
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

#[cfg(test)]
mod tests {
    use serde_json::json;
    use sprite_proto::{ClaimRequest, DeviceKey, WorkflowInfo};

    use super::*;
    use crate::store::Made;
    use crate::workflows::not_simple;

    fn hub_and_person(dir: &std::path::Path) -> (Arc<Hub>, String, Arc<Store>) {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let hub = Hub::open(&crate::Config::new(dir, "127.0.0.1:0".parse().unwrap()), None).unwrap();
        let text = std::fs::read_to_string(dir.join("claim.txt")).unwrap();
        let claim = hub
            .claim(&ClaimRequest {
                code: text.lines().next().unwrap().into(),
                person_name: "Person".into(),
                device_name: "Phone".into(),
                device_key: DeviceKey::generate().public_b64(),
                person_key: String::new(),
            })
            .unwrap();
        let store = hub.store(&claim.person_id).unwrap();
        (hub, claim.person_id, store)
    }

    /// Every Monday morning: the chores still open, on one card.
    fn simple(name: &str) -> Value {
        json!({
            "name": name,
            "start": { "every": { "freq": "weekly", "weekday": "monday", "at": "08:30" } },
            "connections": { "open": { "items": "chore", "where": { "field": "status", "op": "ne", "value": "done" }, "limit": 10 } },
            "sections": { "open": { "title": "Still open", "from": "open", "row": "{title}" } },
            "initial": "SHOW",
            "states": { "SHOW": { "entry": [{ "read": ["open"] }, { "show": "Chores this week", "headline": "{open.count} open", "sections": ["open"], "until": "3d" }], "final": true } },
        })
    }

    fn read(def: &Value) -> sprite_flow::Workflow {
        serde_json::from_value(def.clone()).unwrap()
    }

    #[test]
    fn simple_and_low_exposure_is_one_strict_rule() {
        assert_eq!(not_simple(&read(&simple("Chores")), ""), Vec::<String>::new());
        // A notice instead of a card is as simple.
        let mut tells = simple("Chores");
        tells["states"]["SHOW"]["entry"][1] = json!({ "tell": "Chores this week", "text": "{open.count} open" });
        assert!(not_simple(&read(&tells), "").is_empty());

        let refused = |change: &dyn Fn(&mut Value), why: &str| {
            let mut def = simple("Chores");
            change(&mut def);
            let said = not_simple(&read(&def), "").join("; ");
            assert!(said.contains(why), "expected “{why}” in “{said}”");
        };
        // Replacing something is never simple.
        assert!(not_simple(&read(&simple("Chores")), "wf_other")[0].contains("takes the place"));
        // The model.
        refused(
            &|d| {
                d["states"]["SHOW"] =
                    json!({ "think": { "question": "Worth showing?", "send": [], "choices": { "yes": "END" }, "unclear": "END", "why": "judgement" } });
                d["states"]["END"] = json!({ "final": true });
            },
            "model",
        );
        // Any tool of a plugin, one that only reads included.
        refused(
            &|d| d["connections"]["weather"] = json!({ "tool": "weather.forecast", "args": { "place": "Springfield" } }),
            "weather.forecast",
        );
        refused(&|d| d["states"]["SHOW"]["entry"][0] = json!({ "call": "mail.send", "args": {} }), "mail.send");
        // Mail, notes, money and where the person has been are not on the list; nor is what a plugin brings.
        for kind in ["email", "note", "bill", "transaction", "balance", "location", "visit", "parcel", "reading"] {
            refused(&|d| d["connections"]["open"]["items"] = json!(kind), kind);
        }
        for kind in crate::workflows::LOW_EXPOSURE {
            let mut def = simple("Chores");
            def["connections"]["open"]["items"] = json!(kind);
            assert!(not_simple(&read(&def), "").is_empty(), "{kind}");
        }
        // Started by something coming in, such as the person arriving home.
        refused(
            &|d| {
                d["events"] = json!({ "HOME": { "item": "location", "where": { "field": "arrived", "value": "home" } } });
                d["start"] = json!({ "on": ["HOME"] });
            },
            "does not start by a daily",
        );
        refused(&|d| d["start"] = json!({ "now": true }), "does not start by a daily");
        // Bedtime and waking: the person does not live alone.
        refused(&|d| d["start"]["every"] = json!({ "freq": "daily", "at": "22:30" }), "bedtime");
        refused(&|d| d["start"]["every"] = json!({ "freq": "daily", "at": "06:15" }), "bedtime");
        // Waiting, asking, repeating.
        refused(
            &|d| {
                d["states"]["SHOW"] = json!({ "entry": [{ "tell": "Chores" }], "after": [{ "delay": "1h", "target": "END" }] });
                d["states"]["END"] = json!({ "final": true });
            },
            "does not run straight through",
        );
        refused(
            &|d| {
                d["states"]["SHOW"] = json!({ "ask": { "question": "Shall I?", "yes": "END", "no": "END", "no_answer": "END" } });
                d["states"]["END"] = json!({ "final": true });
            },
            "does not run straight through",
        );
        // More than showing.
        refused(&|d| d["states"]["SHOW"]["entry"][0] = json!({ "note": "Chores", "text": "x" }), "writes notes");
        refused(
            &|d| d["states"]["SHOW"]["entry"][0] = json!({ "record": "tally", "key": "k", "title": "t" }),
            "keeps records",
        );
        refused(&|d| d["states"]["SHOW"]["entry"][0] = json!({ "done": "{id}" }), "marks things done");
        refused(&|d| d["states"]["SHOW"]["entry"][1]["with_sources"] = json!(true), "bank");
        refused(&|d| d["states"]["SHOW"]["entry"][1]["urgent"] = json!(true), "urgent");
        refused(&|d| d["states"]["SHOW"]["entry"][1]["choices"] = json!(["done"]), "asks for an answer");
        // One card and one notice together are already too much: at most one or the other.
        refused(
            &|d| d["states"]["SHOW"]["entry"].as_array_mut().unwrap().push(json!({ "tell": "Chores" })),
            "more than one card or notice",
        );
        refused(
            &|d| {
                let entry = d["states"]["SHOW"]["entry"].as_array_mut().unwrap();
                entry.push(json!({ "tell": "One" }));
                entry.push(json!({ "tell": "Two" }));
            },
            "more than one card or notice",
        );
    }

    /// Every way a workflow comes to exist, and each is in the list the
    /// app asks for (`/v1/workflows` answers `Store::workflows` whole).
    #[test]
    fn no_workflow_is_hidden_and_each_says_who_made_it() {
        let dir = tempfile::tempdir().unwrap();
        let (hub, person, store) = hub_and_person(dir.path());
        let named = |all: &[WorkflowInfo], name: &str| all.iter().find(|w| w.name == name).cloned().unwrap_or_else(|| panic!("{name} is not listed"));

        // 1. The person, in the app.
        hub.workflow_add(&store, &simple("By the person")).unwrap();
        // 2. An assistant's proposal that needs no yes: on at once.
        hub.workflow_propose(&person, &store, &simple("By an assistant"), "Claude", "").unwrap();
        // 3. An assistant's proposal that waits: it would take the place of the person's own.
        let mine = store.workflows().unwrap().remove(0).id;
        hub.workflow_propose(&person, &store, &simple("By an assistant, waiting"), "Claude", &mine)
            .unwrap();
        // 4. A suggestion the person said yes to. Not simple (it starts at night), so it waited as a card.
        let mut late = simple("From a suggestion, after a yes");
        late["start"]["every"]["at"] = json!("22:00");
        let kept = make(
            &hub,
            &person,
            &store,
            "Chores at night",
            "I could list the open chores every Monday night.",
            Some(&late),
        )
        .unwrap();
        assert!(kept.starts_with("Kept."), "{kept}");
        assert_eq!(cards(&store).len(), 1);
        assert!(!store.workflows().unwrap().iter().any(|w| w.name == "From a suggestion, after a yes"));
        let waiting = store.suggestions(u64::MAX).unwrap().remove(0);
        answer(&hub, &person, &store, &waiting.id, "yes").unwrap();
        // 5. A suggestion simple enough to go on by itself.
        let kept = make(
            &hub,
            &person,
            &store,
            "Chores on Monday",
            "I could show the chores still open every Monday morning; three were left over last week.",
            Some(&simple("By Sprite itself")),
        )
        .unwrap();
        assert!(kept.starts_with("Switched on"), "{kept}");
        assert!(cards(&store).is_empty(), "nothing waits for a yes");
        // 6, 7. A plugin and the box as built write none today (see the
        // test below); were one to, this is the door, and it is listed.
        let plugin = Made {
            by: "plugin",
            name: "parcel-example",
            ..Made::default()
        };
        store.workflow_propose("wf_plugin", &simple("By a plugin").to_string(), &plugin, "").unwrap();
        let built = Made {
            by: "builtin",
            ..Made::default()
        };
        store.workflow_propose("wf_builtin", &simple("Built in").to_string(), &built, "").unwrap();
        // Nobody writes one without saying who.
        assert!(store.workflow_propose("wf_nobody", "{}", &Made::default(), "").is_err());

        let all = store.workflows().unwrap();
        assert_eq!(all.len(), 7, "{:?}", all.iter().map(|w| &w.name).collect::<Vec<_>>());
        let who = |name: &str| {
            let w = named(&all, name);
            assert!(w.created_at > 0);
            (w.made_by, w.maker, w.enabled, w.waiting, w.by_itself)
        };
        let is = |by: &str, maker: &str, on: bool, waiting: bool, by_itself: bool| (by.to_string(), maker.to_string(), on, waiting, by_itself);
        assert_eq!(who("By the person"), is("person", "you", true, false, false));
        assert_eq!(who("By an assistant"), is("assistant", "the assistant Claude", true, false, false));
        assert_eq!(who("By an assistant, waiting"), is("assistant", "the assistant Claude", false, true, false));
        assert_eq!(who("From a suggestion, after a yes"), is("sprite", "Sprite by itself", true, false, false));
        assert_eq!(who("By Sprite itself"), is("sprite", "Sprite by itself", true, false, true));
        assert_eq!(who("By a plugin"), is("plugin", "the plugin parcel-example", false, true, false));
        assert_eq!(who("Built in"), is("builtin", "built in", false, true, false));

        // Sprite's own carry the reason and the suggestion they came from, stored and in their lines.
        let own = named(&all, "By Sprite itself");
        assert_eq!(own.suggestion_title, "Chores on Monday");
        assert!(
            own.suggestion.starts_with("sug_") && own.reason.starts_with("I could show the chores still open"),
            "{own:?}"
        );
        let asked = named(&all, "From a suggestion, after a yes");
        assert_eq!(
            (asked.suggestion.as_str(), asked.suggestion_title.as_str()),
            (waiting.id.as_str(), "Chores at night")
        );
        let first = |id: &str| hub.workflow_info(&store, id).unwrap().unwrap().lines.remove(0);
        let line = first(&own.id);
        assert_eq!(line.kind, "made");
        assert!(
            line.text.starts_with("Made by Sprite by itself on ")
                && line.text.contains("switched on without asking you, because I could show the chores still open")
                && line.text.ends_with("from the suggestion “Chores on Monday”."),
            "{}",
            line.text
        );
        assert!(first(&named(&all, "By the person").id).text.starts_with("Made by you on "));
        assert!(first(&named(&all, "By an assistant").id).text.starts_with("Made by the assistant Claude on "));
        assert!(first("wf_plugin").text.starts_with("Made by the plugin parcel-example on "));
        assert!(first("wf_builtin").text.starts_with("Built in, here since "));

        // Published: a notice, the log of what the box did by itself, and the list to review.
        let notices = store.notices(20).unwrap();
        let told = notices.iter().find(|n| n.title == "Sprite switched on a workflow").expect("a notice");
        assert_eq!(
            told.text,
            "Sprite switched on “By Sprite itself”, because I could show the chores still open every Monday morning; three were left over last week; review it under Workflows."
        );
        let log = store.decisions(20).unwrap();
        let entry = log.iter().find(|d| d.why == "switched_on").expect("in the log");
        assert_eq!((entry.found.as_str(), entry.said.as_str()), ("Workflow: By Sprite itself", told.text.as_str()));
        // Neither it nor a review counts as a look the box made.
        assert_eq!(store.decisions_since(0), 0);
        // Later rounds are told it is on, so they do not suggest it again.
        assert!(
            remembered(&store, 10)
                .1
                .iter()
                .any(|l| l.starts_with("Chores on Monday: you switched its workflow on yourself"))
        );

        // To review: everything not made by the person, the person's own never.
        let names = |hub: &Hub| {
            let mut names = hub.workflows_to_review(&store).unwrap().into_iter().map(|w| w.name).collect::<Vec<_>>();
            names.sort();
            names
        };
        assert_eq!(
            names(&hub),
            [
                "Built in",
                "By Sprite itself",
                "By a plugin",
                "By an assistant",
                "By an assistant, waiting",
                "From a suggestion, after a yes"
            ]
        );
        assert!(hub.workflow_review(&store, &named(&all, "By the person").id, false).is_err());
        assert!(hub.workflow_review(&store, "wf_none", false).unwrap().is_none());
        // Marked reviewed: it stays on and leaves the list.
        let seen = hub.workflow_review(&store, &own.id, false).unwrap().unwrap();
        assert!(seen.enabled && seen.reviewed_at > 0);
        // Switched off from the list: off, and reviewed.
        let off = hub.workflow_review(&store, &named(&all, "By an assistant").id, true).unwrap().unwrap();
        assert!(!off.enabled && off.reviewed_at > 0);
        assert_eq!(
            names(&hub),
            ["Built in", "By a plugin", "By an assistant, waiting", "From a suggestion, after a yes"]
        );
        let log = store.decisions(2).unwrap();
        assert_eq!(
            (log[0].why.as_str(), log[0].found.as_str(), log[0].said.as_str()),
            ("review", "Workflow: By an assistant", "You looked at it and switched it off.")
        );
        assert_eq!(
            (log[1].why.as_str(), log[1].found.as_str(), log[1].said.as_str()),
            ("review", "Workflow: By Sprite itself", "You marked it reviewed.")
        );
        assert_eq!(store.decisions_since(0), 0);
        // Still listed among all workflows, reviewed or not.
        assert_eq!(store.workflows().unwrap().len(), 7);
    }

    #[test]
    fn at_most_one_a_day_and_not_with_suggestions_off() {
        let dir = tempfile::tempdir().unwrap();
        let (hub, person, store) = hub_and_person(dir.path());
        let on = |name: &str| store.workflows().unwrap().into_iter().find(|w| w.name == name);

        // With suggestions switched off nothing goes on by itself.
        store
            .set_meta(
                "rounds",
                r#"{"on":true,"every_hours":4,"most_a_day":8,"from_hour":7,"to_hour":22,"wake":[],"suggest":false}"#,
            )
            .unwrap();
        let made = Made {
            by: "sprite",
            name: "the model",
            reason: "it is Monday",
            suggestion: "sug_1",
            suggestion_title: "Chores",
            ..crate::store::Made::default()
        };
        assert!(hub.workflow_by_itself(&person, &store, &simple("While off"), &made).unwrap().is_none());
        assert!(on("While off").is_none() && store.notices(10).unwrap().is_empty());
        store
            .set_meta("rounds", r#"{"on":true,"every_hours":4,"most_a_day":8,"from_hour":7,"to_hour":22,"wake":[]}"#)
            .unwrap();

        // Only Sprite's own suggestions go this way.
        assert!(
            hub.workflow_by_itself(&person, &store, &simple("An assistant's"), &Made::assistant("Claude"))
                .unwrap()
                .is_none()
        );

        // The first of the day goes on; the second waits as a card with yes and no.
        assert!(
            make(
                &hub,
                &person,
                &store,
                "First",
                "I could show the open chores.",
                Some(&simple("First of the day"))
            )
            .unwrap()
            .starts_with("Switched on")
        );
        assert!(
            make(
                &hub,
                &person,
                &store,
                "Second",
                "I could show the open tasks.",
                Some(&simple("Second of the day"))
            )
            .unwrap()
            .starts_with("Kept.")
        );
        assert!(on("First of the day").is_some_and(|w| w.enabled && w.by_itself));
        assert!(on("Second of the day").is_none());
        assert_eq!(cards(&store).iter().map(|c| c.headline.as_str()).collect::<Vec<_>>(), ["Second"]);
        assert_eq!(store.notices(10).unwrap().len(), 1);
        // Its yes goes the way every yes goes, and it is Sprite's still, though not by itself.
        let id = store.suggestions(u64::MAX).unwrap().remove(0).id;
        answer(&hub, &person, &store, &id, "yes").unwrap();
        assert!(on("Second of the day").is_some_and(|w| w.made_by == "sprite" && !w.by_itself && w.suggestion == id));

        // A day later one more may; a workflow of a name already there never does.
        store.set_meta("wf_by_itself_at", &(crate::now() - 86_401).to_string()).unwrap();
        assert!(
            make(
                &hub,
                &person,
                &store,
                "Again",
                "I could show the open chores.",
                Some(&simple("First of the day"))
            )
            .unwrap()
            .starts_with("Kept.")
        );
        assert!(
            make(&hub, &person, &store, "Third", "I could show the goals.", Some(&simple("The next day")))
                .unwrap()
                .starts_with("Switched on")
        );
        assert_eq!(store.decisions(50).unwrap().iter().filter(|d| d.why == "switched_on").count(), 2);
    }

    /// A workflow kept by a box from before workflows said who made them.
    #[test]
    fn workflows_from_before_are_the_persons_or_an_assistants() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("p.db");
        let store = Store::open(&path, &[7; 32], true).unwrap();
        store.workflow_put("wf_mine", &simple("Mine").to_string()).unwrap();
        store
            .workflow_propose("wf_theirs", &simple("Theirs").to_string(), &Made::assistant("Claude"), "")
            .unwrap();
        store
            .db()
            .execute_batch(
                "ALTER TABLE workflows DROP COLUMN made_by; ALTER TABLE workflows DROP COLUMN reason;
                 ALTER TABLE workflows DROP COLUMN suggestion; ALTER TABLE workflows DROP COLUMN suggestion_title;
                 ALTER TABLE workflows DROP COLUMN by_itself; ALTER TABLE workflows DROP COLUMN reviewed_at;",
            )
            .unwrap();
        drop(store);
        let store = Store::open(&path, &[7; 32], false).unwrap();
        let all = store.workflows().unwrap();
        let who: Vec<(&str, &str, u64)> = all.iter().map(|w| (w.made_by.as_str(), w.maker.as_str(), w.reviewed_at)).collect();
        assert_eq!(who, [("person", "you", 0), ("assistant", "the assistant Claude", 0)]);
    }

    /// Nothing else writes a workflow: the table is added to in two
    /// places in the store, and both record who made it. A plugin or
    /// source being added, the box as built and an update's migration
    /// add none.
    #[test]
    fn a_workflow_is_written_in_two_places_only() {
        let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut found = Vec::new();
        for entry in std::fs::read_dir(&src).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().is_none_or(|e| e != "rs") {
                continue;
            }
            let text = std::fs::read_to_string(&path).unwrap();
            let needle = ["INSERT", "INTO workflows ("].join(" ");
            let name = path.file_name().unwrap().to_string_lossy().to_string();
            found.extend(text.lines().filter(|l| l.contains(&needle)).map(|l| (name.clone(), l.contains("made_by"))));
        }
        assert_eq!(found, [("store.rs".to_string(), true), ("store.rs".to_string(), true)]);
    }
}
