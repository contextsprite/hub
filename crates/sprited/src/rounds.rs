//! The box working by itself. From time to time, and soon after
//! something of a waking kind arrives, the model is shown what sources
//! brought in since it last looked. It may read closer; it changes
//! nothing; it tells the person only what is worth interrupting them
//! for, in a thread they can answer in. Every round is kept for them to
//! look back on, and rounds are counted so they cannot run off: so many
//! a day, only while the person is awake, never two at once, and none at
//! all when nothing came in.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use sprite_proto::{Decision, Rounds, RoundsInfo};

use crate::hub::Hub;
use crate::store::Store;

const SETTINGS: &str = "rounds";
const LOOKED: &str = "rounds_seq";
const LAST: &str = "rounds_last_at";
/// After a round, news waits this long before it starts another.
const REST_SECS: u64 = 600;
/// Titles shown to the model of each kind that came in.
const TITLES: usize = 15;
/// Kinds that arrive all day and say nothing by arriving.
const QUIET: [&str; 3] = ["location", "place", "balance"];

static RUNNING: Mutex<Vec<String>> = Mutex::new(Vec::new());

pub fn settings(store: &Store) -> Rounds {
    store
        .meta(SETTINGS)
        .ok()
        .flatten()
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_default()
}

pub fn set(store: &Store, rounds: &Rounds) -> Result<Rounds, String> {
    let mut kept = rounds.clone();
    if !(1..=24).contains(&kept.every_hours) || !(1..=48).contains(&kept.most_a_day) || kept.from_hour > 23 || kept.to_hour > 24 {
        return Err("those are not hours and counts a day has".into());
    }
    kept.wake.retain(|k| crate::store::column_name(k));
    kept.wake.truncate(20);
    store
        .set_meta(SETTINGS, &serde_json::to_string(&kept).map_err(|e| e.to_string())?)
        .map_err(|e| e.to_string())?;
    Ok(kept)
}

fn number(store: &Store, key: &str) -> Option<u64> {
    store.meta(key).ok().flatten().and_then(|n| n.parse().ok())
}

pub fn info(store: &Store) -> RoundsInfo {
    RoundsInfo {
        rounds: settings(store),
        today: store.decisions_since(crate::now().saturating_sub(86_400)),
        last_at: number(store, LAST).unwrap_or(0),
        model: crate::model::has(store),
    }
}

/// Whether the person's own hour is one the box may work in.
fn awake(rounds: &Rounds, hour: u32) -> bool {
    if rounds.from_hour <= rounds.to_hour {
        (rounds.from_hour..rounds.to_hour).contains(&hour)
    } else {
        hour >= rounds.from_hour || hour < rounds.to_hour
    }
}

/// Whether a round is due now, and what for: the time, or news.
fn due(store: &Store) -> Option<&'static str> {
    let rounds = settings(store);
    if !rounds.on || !crate::model::has(store) || crate::privacy::restricted(store) {
        return None;
    }
    // The first look: from here on, not everything the box ever took in.
    let Some(looked) = number(store, LOOKED) else {
        let _ = store.set_meta(LOOKED, &store.last_seq().unwrap_or(0).to_string());
        let _ = store.set_meta(LAST, &crate::now().to_string());
        return None;
    };
    let now = crate::now();
    let offset = store.meta("utc_offset_min").ok().flatten().and_then(|m| m.parse::<i64>().ok()).unwrap_or(0);
    let hour = ((now as i64 + offset * 60).rem_euclid(86_400) / 3600) as u32;
    if !awake(&rounds, hour) || store.decisions_since(now.saturating_sub(86_400)) >= rounds.most_a_day as u64 {
        return None;
    }
    let since = now.saturating_sub(number(store, LAST).unwrap_or(0));
    if since >= rounds.every_hours as u64 * 3600 {
        return Some("time");
    }
    if since >= REST_SECS {
        let (news, _) = store.news_since(looked, 0).ok()?;
        if news.iter().any(|(kind, ..)| rounds.wake.contains(kind)) {
            return Some("news");
        }
    }
    None
}

/// Make one round. `None`: nothing had come in, so the model was not
/// asked and nothing is kept (unless the person asked for the round).
pub async fn run(hub: Arc<Hub>, person_id: String, store: Arc<Store>, why: &str) -> Result<Option<Decision>, String> {
    {
        let mut running = RUNNING.lock().unwrap();
        if running.contains(&person_id) {
            return Err("a round is already being made".into());
        }
        running.push(person_id.clone());
    }
    let done = made(hub, &person_id, store, why).await;
    RUNNING.lock().unwrap().retain(|p| *p != person_id);
    done
}

async fn made(hub: Arc<Hub>, person_id: &str, store: Arc<Store>, why: &str) -> Result<Option<Decision>, String> {
    if crate::privacy::restricted(&store) {
        return Err("Rounds paused for source privacy".into());
    }
    let looked = number(&store, LOOKED).unwrap_or(0);
    let (news, upto) = store.news_since(looked, TITLES).map_err(|e| e.to_string())?;
    let news: Vec<_> = news.into_iter().filter(|(kind, ..)| !QUIET.contains(&kind.as_str())).collect();
    // Looked at from here on whatever comes of it: a round that fails is
    // not made again and again over the same things.
    let _ = store.set_meta(LOOKED, &upto.to_string());
    let _ = store.set_meta(LAST, &crate::now().to_string());
    let keep = |found: &str, said: &str, steps: &[String], thread: &str, state: &str, tokens: u64| {
        let id = store.decision_add(why, found, said, steps, thread, state, tokens).map_err(|e| e.to_string())?;
        hub.bump();
        Ok(store.decisions(20).unwrap_or_default().into_iter().find(|d| d.id == id))
    };
    if news.is_empty() {
        return if why == "asked" {
            keep(
                "Nothing new",
                "Nothing had come in since I last looked, so I did not look further.",
                &[],
                "",
                "",
                0,
            )
        } else {
            Ok(None)
        };
    }
    let found = news.iter().map(|(kind, n, _)| format!("{n} {kind}")).collect::<Vec<_>>().join(", ");
    let mut shown = String::from("This came in since you last looked.\n");
    for (kind, n, titles) in &news {
        shown.push_str(&format!("\n{kind}: {n} new"));
        if *n as usize > titles.len() {
            shown.push_str(&format!(" (the latest {})", titles.len()));
        }
        shown.push('\n');
        for title in titles {
            shown.push_str(&format!("- {}\n", title.chars().take(160).collect::<String>()));
        }
    }
    // New transactions are first put to the fixed money rules; what they
    // find is shown beside the titles.
    if news.iter().any(|(kind, ..)| kind == "transaction") {
        let ids = store.news_ids("transaction", looked, upto).unwrap_or_default();
        let offset = store.meta("utc_offset_min").ok().flatten().and_then(|m| m.parse::<i64>().ok()).unwrap_or(0);
        let today = chrono::DateTime::from_timestamp(crate::now() as i64 + offset * 60, 0)
            .map(|t| t.date_naive())
            .unwrap_or_default();
        let warnings = crate::money::check(&store, &ids, today);
        if !warnings.is_empty() {
            shown.push_str("\nFixed rules over the bank transactions found this in the new ones (each is worth a look, not each worth telling):\n");
            for warning in &warnings {
                shown.push_str(&format!("- {warning}\n"));
            }
        }
    }
    let before = store.model_call_latest();
    let told: Mutex<String> = Mutex::new(String::new());
    let tell = {
        let (hub, store, told) = (hub.clone(), store.clone(), &told);
        let person_id = person_id.to_string();
        move |title: &str, text: &str| -> Result<String, String> {
            let mut thread = told.lock().unwrap();
            if !thread.is_empty() {
                return Err("you already told them something in this round; one message is enough".into());
            }
            let title = if title.is_empty() { "Sprite noticed something" } else { title };
            let id = store.thread_add(title, "sprite").map_err(|e| e.to_string())?;
            store.chat_tell(&id, text).map_err(|e| e.to_string())?;
            hub.tell(&person_id, &store, title, &text.chars().take(300).collect::<String>(), &format!("chat:{id}"))
                .map_err(|e| e.to_string())?;
            *thread = id;
            Ok("They have been told.".into())
        }
    };
    let answer = crate::mcp::round(hub.clone(), person_id, store.clone(), &shown, tell).await;
    // Only this round's own requests: a conversation going on at the
    // same time is not counted with it.
    let tokens = store.model_tokens_after("round", before);
    let thread = told.lock().unwrap().clone();
    match answer {
        Ok((said, steps)) => keep(&found, &said, &crate::chat::names(&steps), &thread, "", tokens),
        Err(why_not) => keep(&found, &why_not, &[], &thread, "failed", tokens),
    }
}

/// Look every little while whether anyone's round is due.
pub fn spawn(hub: Arc<Hub>) {
    let tick = std::env::var("SPRITE_ROUNDS_TICK").ok().and_then(|s| s.parse().ok()).unwrap_or(30);
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_secs(tick)).await;
            for (person_id, store) in hub.open_people() {
                if let Err(e) = crate::graph::grow(&store, 2000) {
                    eprintln!("sprited: the graph could not take in what is new ({e})");
                }
                if crate::goals::due(&store) {
                    let offset = store.meta("utc_offset_min").ok().flatten().and_then(|m| m.parse::<i32>().ok()).unwrap_or(0);
                    let zone = chrono::FixedOffset::east_opt(offset * 60).unwrap_or_else(|| chrono::FixedOffset::east_opt(0).unwrap());
                    match crate::goals::count(&hub, &person_id, &store, chrono::Utc::now().with_timezone(&zone)) {
                        Ok(0) => {}
                        Ok(_) => hub.bump(),
                        Err(e) => eprintln!("sprited: the goals could not be counted ({e})"),
                    }
                }
                if let Some(why) = due(&store)
                    && let Err(e) = run(hub.clone(), person_id, store, why).await
                {
                    eprintln!("sprited: a round could not be made ({e})");
                }
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn awake_hours_wrap_midnight() {
        let day = Rounds::default();
        assert!(awake(&day, 7) && awake(&day, 21) && !awake(&day, 22) && !awake(&day, 3));
        let night = Rounds {
            from_hour: 20,
            to_hour: 2,
            ..Rounds::default()
        };
        assert!(awake(&night, 23) && awake(&night, 1) && !awake(&night, 2) && !awake(&night, 12));
    }

    use axum::{Json, Router, extract::State, routing::post};
    use serde_json::{Value, json};
    use sprite_proto::{ClaimRequest, DeviceKey};

    type Asked = Arc<Mutex<Vec<Value>>>;

    /// A model that tells the person when it is shown an overdue invoice,
    /// and otherwise only says what it looked at.
    async fn model(asked: Asked) -> std::net::SocketAddr {
        let app = Router::new()
            .route(
                "/v1/messages",
                post(|State(asked): State<Asked>, Json(body): Json<Value>| async move {
                    asked.lock().unwrap().push(body.clone());
                    let last = body["messages"].as_array().and_then(|m| m.last().cloned()).unwrap_or_default();
                    let usage = json!({ "input_tokens": 100, "output_tokens": 20 });
                    if last["content"][0]["type"] == "tool_result" {
                        return Json(json!({ "stop_reason": "end_turn", "usage": usage,
                            "content": [{ "type": "text", "text": "Two mails came in; the invoice is overdue, so I told them." }] }));
                    }
                    let shown = last["content"].as_str().unwrap_or("");
                    if shown.contains("Invoice overdue") && body["tools"].as_array().is_some_and(|t| t.iter().any(|t| t["name"] == "tell")) {
                        return Json(
                            json!({ "stop_reason": "tool_use", "usage": usage, "content": [{ "type": "tool_use", "id": "u1", "name": "tell",
                            "input": { "title": "An invoice is overdue", "text": "The plumber's invoice was due last week." } }] }),
                        );
                    }
                    Json(json!({ "stop_reason": "end_turn", "usage": usage, "content": [{ "type": "text", "text": "Pay it from the joint account." }] }))
                }),
            )
            .with_state(asked);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        addr
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_box_looks_by_itself_tells_what_matters_and_keeps_count() {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let asked: Asked = Default::default();
        let addr = model(asked.clone()).await;
        // Only this test in the crate's own tests asks a model.
        unsafe { std::env::set_var("SPRITE_MODEL_URL", format!("http://{addr}")) };
        let dir = tempfile::tempdir().unwrap();
        let hub = Hub::open(&crate::Config::new(dir.path(), "127.0.0.1:0".parse().unwrap()), None).unwrap();
        let text = std::fs::read_to_string(dir.path().join("claim.txt")).unwrap();
        let claim = hub
            .claim(&ClaimRequest {
                code: text.lines().next().unwrap().into(),
                person_name: "Person".into(),
                device_name: "Phone".into(),
                device_key: DeviceKey::generate().public_b64(),
                person_key: String::new(),
            })
            .unwrap();
        let (person, store) = (claim.person_id.clone(), hub.store(&claim.person_id).unwrap());

        // No model key, no rounds; with one, the first look only marks the place.
        assert_eq!(due(&store), None);
        assert!(number(&store, LOOKED).is_none());
        store.set_meta("model_key", "a-key").unwrap();
        set(
            &store,
            &Rounds {
                from_hour: 0,
                to_hour: 24,
                most_a_day: 3,
                ..Rounds::default()
            },
        )
        .unwrap();
        assert_eq!(due(&store), None);
        assert!(number(&store, LOOKED).is_some());

        // Mail arrives: not at once after a round, but soon; other kinds wait for the hour.
        store.item_put("src_mail", "", "email", "1", 1, "Invoice overdue", "Pay now", "{}").unwrap();
        store.item_put("src_mail", "", "email", "2", 2, "Your receipt", "Thanks", "{}").unwrap();
        store.item_put("src_gps", "", "location", "3", 3, "Home", "", "{}").unwrap();
        assert_eq!(due(&store), None);
        store.set_meta(LAST, &(crate::now() - REST_SECS - 1).to_string()).unwrap();
        assert_eq!(due(&store), Some("news"));
        set(
            &store,
            &Rounds {
                from_hour: 0,
                to_hour: 24,
                most_a_day: 3,
                wake: vec![],
                ..Rounds::default()
            },
        )
        .unwrap();
        assert_eq!(due(&store), None);
        store.set_meta(LAST, "1").unwrap();
        assert_eq!(due(&store), Some("time"));

        // The round: the model sees the titles, tells once, and the round is kept.
        let made = run(hub.clone(), person.clone(), store.clone(), "time").await.unwrap().unwrap();
        assert_eq!(
            (made.found.as_str(), made.state.as_str(), made.steps.clone()),
            ("2 email", "", vec!["tell".to_string()])
        );
        assert!(made.said.contains("so I told them") && made.tokens == 240, "{made:?}");
        let first = asked.lock().unwrap()[0].clone();
        let shown = first["messages"][0]["content"].as_str().unwrap();
        assert!(
            shown.contains("email: 2 new") && shown.contains("- Invoice overdue") && !shown.contains("location"),
            "{shown}"
        );
        let tools: Vec<&str> = first["tools"].as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap()).collect();
        assert!(
            tools.contains(&"tell") && tools.contains(&"search") && !tools.contains(&"save") && !tools.contains(&"send_email"),
            "{tools:?}"
        );

        // What it told is a thread the person has not read, and a notice for their phone.
        let threads = store.threads().unwrap();
        assert_eq!(threads.len(), 1);
        assert_eq!(
            (threads[0].id.as_str(), threads[0].title.as_str(), threads[0].by.as_str(), threads[0].unread),
            (made.thread.as_str(), "An invoice is overdue", "sprite", true)
        );
        assert_eq!(store.chat(&made.thread, 0, 10).unwrap()[0].text, "The plumber's invoice was due last week.");
        assert!(store.chat("", 0, 10).unwrap().is_empty());
        let notices = store.notices(10).unwrap();
        assert_eq!(
            (notices[0].title.as_str(), notices[0].by.clone()),
            ("An invoice is overdue", format!("chat:{}", made.thread))
        );

        // Nothing new: the model is not asked, unless the person asks for a round.
        let calls = asked.lock().unwrap().len();
        store.set_meta(LAST, "1").unwrap();
        assert_eq!(due(&store), Some("time"));
        assert!(run(hub.clone(), person.clone(), store.clone(), "time").await.unwrap().is_none());
        assert_eq!(
            run(hub.clone(), person.clone(), store.clone(), "asked").await.unwrap().unwrap().found,
            "Nothing new"
        );
        assert_eq!(asked.lock().unwrap().len(), calls);

        // So many a day and no more.
        store.item_put("src_mail", "", "email", "4", 4, "Hello", "", "{}").unwrap();
        run(hub.clone(), person.clone(), store.clone(), "time").await.unwrap().unwrap();
        store.set_meta(LAST, "1").unwrap();
        assert_eq!(store.decisions(10).unwrap().len(), 3);
        assert_eq!(due(&store), None);
        assert_eq!(info(&store).today, 3);

        // The person answers in the thread: the model has what it told them before it.
        crate::chat::say(&hub, &person, &store, &made.thread, "How should I pay it?", &[]).unwrap();
        for _ in 0..200 {
            if store
                .chat(&made.thread, 0, 10)
                .unwrap()
                .last()
                .is_some_and(|m| m.from == "sprite" && m.state.is_empty() && m.seq > 2)
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        let said = store.chat(&made.thread, 0, 10).unwrap();
        assert_eq!(said.last().unwrap().text, "Pay it from the joint account.", "{said:?}");
        let last = asked.lock().unwrap().last().cloned().unwrap();
        assert!(last["system"].as_str().unwrap().contains("The plumber's invoice was due last week."));
        assert_eq!(last["messages"].as_array().unwrap().len(), 1);
        assert!(crate::chat::say(&hub, &person, &store, "thr_gone", "Hello", &[]).is_err());

        // New transactions go through the money rules first: what they find
        // is shown to the model, and the subscriptions are kept as a table.
        let pay = |id: &str, day: &str, amount: f64, who: &str| {
            let fields = json!({ "day": day, "amount": amount, "currency": "EUR", "counterparty": who }).to_string();
            store.item_put("src_bank", "", "transaction", id, 1, who, "", &fields).unwrap();
        };
        for (id, day) in [("t1", "2026-08-03"), ("t2", "2026-09-03"), ("t3", "2026-10-03")] {
            pay(id, day, -12.99, "Streaming BV");
        }
        store.set_meta(LOOKED, &store.last_seq().unwrap().to_string()).unwrap();
        set(
            &store,
            &Rounds {
                from_hour: 0,
                to_hour: 24,
                most_a_day: 9,
                ..Rounds::default()
            },
        )
        .unwrap();
        pay("t4", "2026-11-03", -15.99, "Streaming BV");
        run(hub.clone(), person.clone(), store.clone(), "time").await.unwrap().unwrap();
        let shown = asked.lock().unwrap().last().cloned().unwrap()["messages"][0]["content"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(shown.contains("- Streaming BV charged €15.99 on 2026-11-03, usually €12.99."), "{shown}");
        let subs = store.items_of("subscription", 10).unwrap();
        assert_eq!(subs.len(), 1, "{subs:?}");
        assert!(subs[0].1.contains("monthly"), "{subs:?}");
        // The day page saved before the box had its own goes, once.
        store.view_put("old-day", "Daily report", "", "{}", "<p></p>", "chat").unwrap();
        crate::day::drop_saved(&store);
        assert!(store.view("old-day").unwrap().is_none());
        store.view_put("old-day", "Day overview", "", "{}", "<p></p>", "chat").unwrap();
        assert!(store.view("old-day").unwrap().is_some());
        store.view_remove("old-day").unwrap();
        // A page for them is among the views, made once: deleted, it stays gone.
        let page = crate::views::page(&hub, &person, &store, crate::money::PAGE).unwrap().unwrap();
        assert_eq!((page.info.title.as_str(), page.info.by.as_str()), ("Subscriptions", "box"));
        assert!(page.page.contains("\"per_month\":") && page.page.contains("Streaming BV"), "{}", page.page);
        store.view_remove(crate::money::PAGE).unwrap();
        // The same warning is not given twice.
        assert!(crate::money::check(&store, &["t4".to_string()], chrono::NaiveDate::from_ymd_opt(2026, 11, 4).unwrap()).is_empty());
        assert!(store.view(crate::money::PAGE).unwrap().is_none());

        // Read, it is no longer unread; forgotten, the thread is gone.
        store.thread_seen(&made.thread).unwrap();
        assert!(!store.threads().unwrap()[0].unread);
        store.chat_clear(&made.thread).unwrap();
        assert!(store.threads().unwrap().is_empty());
    }
}
