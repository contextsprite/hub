//! Talking with the box: what the person says is kept, the box's model
//! answers with every tool an assistant has, writing included, and the
//! answer is kept beside it with what now waits for the person's yes.
//! The conversation so far goes along with the next thing said. The
//! model is a stand-in.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::http::StatusCode;
use axum::{Json, Router, extract::State, routing::get, routing::post};
use serde_json::{Value, json};
use sprite_proto::*;
use sprite_testkit::*;

const SPRITED: &str = env!("CARGO_BIN_EXE_sprited");

type Asked = Arc<Mutex<Vec<Value>>>;

fn uses(name: &str, input: Value) -> Value {
    json!({ "stop_reason": "tool_use", "content": [{ "type": "tool_use", "id": "use_1", "name": name, "input": input }] })
}

fn says(text: &str) -> Value {
    json!({ "stop_reason": "end_turn", "content": [{ "type": "text", "text": text }] })
}

/// A model that keeps a reminder when asked to remind, writes a workflow
/// when asked for every morning, is down when asked to break, and
/// otherwise says how many things were said to it.
async fn model(asked: Asked) -> std::net::SocketAddr {
    let app = Router::new()
        .route("/v1/models/{id}", get(|| async { Json(json!({ "id": "a-model" })) }))
        // Mistral's side: one answer, after one use of a tool.
        .route(
            "/v1/chat/completions",
            post(|State(asked): State<Asked>, headers: axum::http::HeaderMap, Json(body): Json<Value>| async move {
                if !names_a_conversation(&body) {
                    asked.lock().unwrap().push(body.clone());
                }
                if headers.get("authorization").and_then(|v| v.to_str().ok()) != Some("Bearer m-key") {
                    return (StatusCode::UNAUTHORIZED, Json(json!({ "message": "Unauthorized" })));
                }
                let last = body["messages"].as_array().unwrap().last().cloned().unwrap();
                let message = if last["role"] == "tool" {
                    json!({ "role": "assistant", "content": "Bonjour.", "tool_calls": null })
                } else {
                    json!({ "role": "assistant", "content": "", "tool_calls": [{ "id": "D681PevKs", "type": "function", "function": { "name": "sources", "arguments": "{}" } }] })
                };
                let usage = json!({ "prompt_tokens": 7, "completion_tokens": 3, "total_tokens": 10 });
                (StatusCode::OK, Json(json!({ "choices": [{ "index": 0, "finish_reason": "stop", "message": message }], "usage": usage })))
            }),
        )
        .route(
            "/v1/messages",
            post(|State(asked): State<Asked>, Json(body): Json<Value>| async move {
                if !names_a_conversation(&body) {
                    asked.lock().unwrap().push(body.clone());
                }
                let messages = body["messages"].as_array().cloned().unwrap_or_default();
                let last = messages.last().cloned().unwrap_or_default();
                // What the person said last, also while tools go back and forth.
                let now = messages.iter().rev().find(|m| m["role"] == "user" && m["content"].is_string() && !m["content"].as_str().unwrap().starts_with('['));
                let now = now.and_then(|m| m["content"].as_str()).unwrap_or("").to_string();
                if now.ends_with("take your time") {
                    tokio::time::sleep(Duration::from_secs(60)).await;
                }
                if now.contains("long job") {
                    // It never stops using tools by itself; told it is out of steps, it says where it got to.
                    if body.to_string().contains("used all the steps") {
                        assert_eq!(body["tool_choice"]["type"], "none");
                        return (StatusCode::OK, Json(says("I got halfway. Ask me to go on.")));
                    }
                    return (StatusCode::OK, Json(uses("sources", json!({}))));
                }
                if now.contains("big table") {
                    // Its first try runs out of room; told so, it does it in parts.
                    if last["content"].as_str().is_some_and(|c| c.contains("was cut off")) {
                        return (StatusCode::OK, Json(says("Kept, in parts.")));
                    }
                    return (StatusCode::OK, Json(json!({ "stop_reason": "max_tokens", "content": [] })));
                }
                // A tool's answer came back: say what it led to.
                if let Some(back) = last["content"][0]["content"].as_str() {
                    let said = if back.starts_with("Named.") {
                        "I named it."
                    } else if back.contains("\"known\": true") && back.contains("Anna de Vries") {
                        "That is Anna, from your contacts."
                    } else if back.contains("\"known\": false") {
                        "Nobody you know."
                    } else if back.contains("under your answer") {
                        "Two are on the way."
                    } else if back.contains("a card needs") {
                        "That card did not work."
                    } else if back.contains("the person can open it") {
                        "Here is your day."
                    } else if back.contains("does not run") {
                        "That view did not work."
                    } else if back.contains("waiting for the person") {
                        "I wrote that up. It waits for your yes."
                    } else {
                        "Done, I will remind you."
                    };
                    return (StatusCode::OK, Json(says(said)));
                }
                let words = last["content"].as_str().unwrap_or("");
                if words.contains("break") {
                    return (StatusCode::SERVICE_UNAVAILABLE, Json(json!({ "error": { "message": "down" } })));
                }
                if words.contains("Remind me") {
                    return (StatusCode::OK, Json(uses("save", json!({ "type": "reminder", "title": "Call the dentist" }))));
                }
                if words.contains("at the station") {
                    return (
                        StatusCode::OK,
                        Json(uses("place_save", json!({ "name": "Station", "lat": 52.09, "lon": 5.11, "radius_m": 30 }))),
                    );
                }
                if words.contains("Who is") {
                    let who = if words.contains("stranger") {
                        json!({ "email": "stranger@example.com" })
                    } else {
                        json!({ "phone": "06 1234 5678" })
                    };
                    return (StatusCode::OK, Json(uses("who_is", who)));
                }
                if words.contains("my parcels") {
                    // What it showed before is recalled to it as the call that showed it.
                    if words.contains("again") {
                        let before = messages.iter().any(|m| {
                            let call = &m["content"][0];
                            call["name"] == "card_show" && call["input"]["title"] == "Parcels" && call["input"]["sections"][0]["rows"][0]["title"] == "A bell"
                        }) && !messages.iter().any(|m| m["content"].to_string().contains("You showed a card"));
                        return (StatusCode::OK, Json(says(if before { "As on the card above." } else { "I do not recall a card." })));
                    }
                    let card = if words.contains("empty") {
                        json!({ "title": "Parcels" })
                    } else {
                        json!({ "title": "Parcels", "headline": "2 on the way", "sections": [{ "title": "", "rows": [
                            { "lead": "Fri 11", "title": "A bell", "detail": "The Bike Shop", "figure": "DHL" },
                            { "title": "A coffee grinder" } ] }] })
                    };
                    return (StatusCode::OK, Json(uses("card_show", card)));
                }
                if words.contains("my day") {
                    let table = if words.contains("wrong") { "nothing_here" } else { "reminder" };
                    return (
                        StatusCode::OK,
                        Json(uses(
                            "view_save",
                            json!({ "title": "My day", "about": "What to remember", "queries": { "reminders": format!("SELECT title FROM {table}") },
                                    "html": "<h1>Today</h1><div id=\"list\"></div><script>list.textContent = sprite.data.reminders.length</script>" }),
                        )),
                    );
                }
                if words.contains("every morning") {
                    let workflow = json!({
                        "name": "Morning hello",
                        "start": { "every": { "freq": "daily", "at": "07:00" } },
                        "initial": "HELLO",
                        "states": { "HELLO": { "entry": [{ "tell": "Good morning" }], "final": true } },
                    });
                    return (StatusCode::OK, Json(uses("workflow_propose", json!({ "workflow": workflow }))));
                }
                (
                    StatusCode::OK,
                    Json(says(&format!(
                        "That makes {} from you.",
                        messages.iter().filter(|m| m["role"] == "user").count()
                    ))),
                )
            }),
        )
        .with_state(asked);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    addr
}

/// Say something and wait for the box's answer to it.
async fn say(phone: &Phone, text: &str) -> ChatMessage {
    let kept: Chat = phone.post("/v1/chat", json!({ "text": text })).await;
    assert_eq!((kept.messages[0].from.as_str(), kept.messages[0].text.as_str()), ("you", text));
    assert_eq!((kept.messages[1].from.as_str(), kept.messages[1].state.as_str()), ("sprite", "thinking"));
    for _ in 0..200 {
        let chat: Chat = phone.get("/v1/chat").await;
        let last = chat.messages.last().unwrap().clone();
        if last.from == "sprite" && last.state != "thinking" {
            return last;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("no answer to {text:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_person_talks_with_their_box() {
    let dir = tempfile::tempdir().unwrap();
    let asked: Asked = Default::default();
    let addr = model(asked.clone()).await;
    // Fetch the plugins first: scripts/fetch-plugins.sh
    let from = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/connectors");
    let plugins = dir.path().join("connectors");
    std::fs::create_dir_all(&plugins).unwrap();
    for file in ["location.wasm", "location.json"] {
        std::fs::copy(from.join(file), plugins.join(file)).expect("fetch the plugins first: scripts/fetch-plugins.sh");
    }
    let env = [
        ("SPRITE_MODEL_URL", format!("http://{addr}")),
        ("SPRITE_MISTRAL_URL", format!("http://{addr}")),
        ("SPRITE_CONNECTORS", plugins.to_str().unwrap().to_string()),
    ];
    let sprite = BoxProc::start_with(SPRITED, &dir.path().join("data"), &env).await;
    let phone = Phone::claim(sprite.addr, &sprite.claim_link(), "Noor").await;

    // No key: nothing is kept or asked, and the answer says what is missing.
    let empty: Chat = phone.get("/v1/chat").await;
    assert!(empty.messages.is_empty() && !empty.model);
    let (status, said) = phone.send("POST", "/v1/chat", Some(json!({ "text": "Hello" }))).await;
    assert_eq!(status, 400);
    assert!(said.to_string().contains("no model key"), "{said}");
    assert!(asked.lock().unwrap().is_empty());
    assert_eq!(phone.send("PUT", "/v1/model", Some(json!({ "key": "a-key" }))).await.0, 200);
    assert_eq!(phone.send("POST", "/v1/chat", Some(json!({ "text": "  " }))).await.0, 400);

    // The box does what was asked with a tool that writes, and says so.
    let seq = phone.get::<Changes>("/v1/changes?since=0").await.seq;
    let answer = say(&phone, "Remind me to call the dentist").await;
    assert_eq!((answer.text.as_str(), answer.state.as_str()), ("Done, I will remind you.", ""));
    assert_eq!(answer.steps, ["save"]);
    assert!(answer.waits.is_empty());
    let notes: NoteList = phone.get("/v1/notes").await;
    assert_eq!(
        notes.notes.iter().map(|n| (n.kind.as_str(), n.title.as_str())).collect::<Vec<_>>(),
        [("reminder", "Call the dentist")]
    );
    // The app hears of each message as a change.
    let changes: Changes = phone.get(&format!("/v1/changes?since={seq}")).await;
    assert!(changes.changes.iter().filter(|c| c.kind == "chat").count() >= 3, "{changes:?}");

    // It was offered every tool, the writing ones too.
    let bodies = asked.lock().unwrap().clone();
    assert!(bodies[0]["system"].to_string().contains("This is what you are like"));
    let names: Vec<&str> = bodies[0]["tools"].as_array().unwrap().iter().filter_map(|t| t["name"].as_str()).collect();
    for tool in ["schema", "search", "save", "update", "send_email", "workflow_propose"] {
        assert!(names.contains(&tool), "{tool} is missing from {names:?}");
    }

    // What was said before goes along with what is said next.
    let answer = say(&phone, "How many is that?").await;
    assert_eq!(answer.text, "That makes 2 from you.");
    let bodies = asked.lock().unwrap().clone();
    let sent = &bodies.last().unwrap()["messages"];
    assert_eq!(
        sent.as_array()
            .unwrap()
            .iter()
            .map(|m| (m["role"].as_str().unwrap(), m["content"].as_str().unwrap()))
            .collect::<Vec<_>>(),
        [
            ("user", "Remind me to call the dentist"),
            ("assistant", "Done, I will remind you."),
            ("user", "How many is that?"),
        ]
    );

    // A plain workflow it writes is on at once; the answer names it.
    let answer = say(&phone, "Say hello every morning").await;
    assert_eq!(answer.text, "Done, I will remind you.");
    let workflows: Vec<WorkflowInfo> = phone.get("/v1/workflows").await;
    assert_eq!((workflows.len(), workflows[0].waiting, workflows[0].enabled), (1, false, true));
    assert_eq!(
        answer.waits,
        [ChatWait {
            kind: "workflow".into(),
            id: workflows[0].id.clone()
        }]
    );

    // Asked to lay something out, the model writes a view: a page with
    // its questions, kept on the box and opened from under the answer.
    let answer = say(&phone, "Show me my day").await;
    assert_eq!(
        (answer.text.as_str(), answer.steps.clone()),
        ("Here is your day.", vec!["view_save".to_string()])
    );
    let views: Vec<ViewInfo> = phone.get("/v1/views").await;
    assert_eq!((views.len(), views[0].title.as_str(), views[0].by.as_str()), (1, "My day", "model"));
    assert_eq!(
        answer.waits,
        [ChatWait {
            kind: "view".into(),
            id: views[0].id.clone()
        }]
    );
    // Opened, it is a whole page that can fetch nothing, with the answers inside.
    let shown: ViewPage = phone.get(&format!("/v1/views/{}", views[0].id)).await;
    assert!(
        shown.page.contains("default-src 'none'") && shown.page.contains("<h1>Today</h1>"),
        "{}",
        shown.page
    );
    assert!(shown.page.contains(r#""reminders":[{"title":"Call the dentist"}]"#), "{}", shown.page);
    // A query that does not run is the model's to mend: nothing is kept.
    assert_eq!(say(&phone, "Show me my day, wrong").await.text, "That view did not work.");
    assert_eq!(phone.get::<Vec<ViewInfo>>("/v1/views").await.len(), 1);
    assert_eq!(phone.send("GET", "/v1/views/view_none", None).await.0, 404);
    assert_eq!(phone.send("DELETE", &format!("/v1/views/{}", views[0].id), None).await.0, 200);
    assert!(phone.get::<Vec<ViewInfo>>("/v1/views").await.is_empty());

    // ---- a handful of things is laid out as a card under the answer ----
    let answer = say(&phone, "Where are my parcels?").await;
    assert_eq!(
        (answer.text.as_str(), answer.steps.clone()),
        ("Two are on the way.", vec!["card_show".to_string()])
    );
    assert_eq!(answer.cards.len(), 1);
    let card = &answer.cards[0];
    assert_eq!(
        (card.title.as_str(), card.headline.as_str(), card.sections[0].rows.len()),
        ("Parcels", "2 on the way", 2)
    );
    assert_eq!(
        card.sections[0].rows[0],
        CardRow {
            lead: "Fri 11".into(),
            title: "A bell".into(),
            detail: "The Bike Shop".into(),
            figure: "DHL".into()
        }
    );
    // It is kept with the message, and the model recalls it later.
    let again: Chat = phone.get("/v1/chat?limit=1").await;
    assert_eq!(again.messages[0].cards, answer.cards);
    assert_eq!(say(&phone, "Where are my parcels again?").await.text, "As on the card above.");
    // A card with nothing on it is the model's to mend: none is shown.
    let none = say(&phone, "Where are my parcels, empty").await;
    assert_eq!((none.text.as_str(), none.cards.len()), ("That card did not work.", 0));

    // ---- an answer that runs out of steps or of room still ends in words ----
    let far = say(&phone, "Do the long job").await;
    assert_eq!(
        (far.text.as_str(), far.state.as_str(), far.steps.len()),
        ("I got halfway. Ask me to go on.", "", 200)
    );
    let parts = say(&phone, "Keep the big table").await;
    assert_eq!((parts.text.as_str(), parts.state.as_str()), ("Kept, in parts.", ""));

    // ---- the day page is the box's own: always there, not in the list, drawn from what it holds ----
    let day: ViewPage = phone.get("/v1/views/day").await;
    assert_eq!((day.info.id.as_str(), day.info.title.as_str(), day.info.by.as_str()), ("day", "Today", "box"));
    assert!(
        day.page.contains("default-src 'none'") && day.page.contains("window.sprite = {"),
        "{}",
        &day.page[..400]
    );
    // A box with no calendar, bills or mail still draws it: those are no rows.
    for part in ["\"events\":[]", "\"bills\":[]", "\"mail\":[]", "\"todo\":["] {
        assert!(day.page.contains(part), "{part} is not in the day page");
    }

    // A place named from chat is among the places the phone watches; the
    // tool is there only once the phone shares where it is.
    let tool = |asked: &Asked, name: &str| -> bool {
        let last = asked.lock().unwrap().last().cloned().unwrap();
        last["tools"].as_array().unwrap().iter().any(|t| t["name"] == name)
    };
    assert!(!tool(&asked, "place_save"));
    let source: SourceInfo = phone.post("/v1/sources", json!({ "connector": "location", "name": "", "settings": {} })).await;
    assert_eq!(say(&phone, "Tell me when I am at the station").await.text, "I named it.");
    assert!(tool(&asked, "place_save"));
    let places: Vec<FedItem> = phone.get(&format!("/v1/sources/{}/items?kind=place", source.id)).await;
    assert_eq!(
        (places.len(), places[0].title.as_str(), places[0].fields["radius_m"].as_f64()),
        (1, "Station", Some(100.0))
    );
    say(&phone, "Tell me when I am at the station").await;
    let places: Vec<FedItem> = phone.get(&format!("/v1/sources/{}/items?kind=place", source.id)).await;
    assert_eq!(places.len(), 1);

    // Contacts: the phone gives them, the model can ask about one person
    // and nothing more, and only once there are any.
    let offered = |asked: &Asked| -> bool {
        let last = asked.lock().unwrap().last().cloned().unwrap();
        last["tools"].as_array().unwrap().iter().any(|t| t["name"] == "who_is")
    };
    assert!(!offered(&asked));
    let book = json!([
        { "name": "Anna de Vries", "org": "", "emails": ["anna@example.com"], "phones": ["+31 6 1234 5678"] },
        { "name": "", "org": "", "emails": ["nobody@example.com"], "phones": [] },
    ]);
    let (status, kept) = phone.send("PUT", "/v1/contacts", Some(book)).await;
    assert_eq!((status, kept["count"].as_u64()), (200, Some(1)), "{kept}");
    assert_eq!(say(&phone, "Who is calling?").await.text, "That is Anna, from your contacts.");
    assert!(offered(&asked));
    assert_eq!(say(&phone, "Who is this stranger?").await.text, "Nobody you know.");
    // Contacts are no type to read: not in the schema, not in SQL.
    let schema = asked.lock().unwrap().iter().any(|b| b.to_string().contains("contact_ways"));
    assert!(!schema);
    assert_eq!(phone.send("PUT", "/v1/contacts", Some(json!([]))).await.1["count"], 0);

    // When the model cannot be asked, the answer says why, and that
    // exchange is left out of what the model hears next.
    let answer = say(&phone, "Now break").await;
    assert_eq!(answer.state, "failed");
    assert!(answer.text.contains("busy or down"), "{}", answer.text);

    // What went to the model is in the log, word for word.
    let log: Vec<AccessEntry> = phone.get("/v1/access_log").await;
    let tools: Vec<&str> = log.iter().map(|e| e.tool.as_str()).collect();
    assert!(tools.contains(&"chat") && tools.contains(&"chat:who_is"), "{tools:?}");

    // A thread of its own: what is said there stays there, it takes its
    // first words as its title, and the main conversation knows nothing of it.
    let thread: ChatThread = phone.post("/v1/threads", json!({})).await;
    assert_eq!((thread.by.as_str(), thread.title.as_str(), thread.unread), ("you", "", false));
    let kept: Chat = phone.post("/v1/chat", json!({ "text": "About  the garden", "thread": thread.id })).await;
    assert_eq!(kept.messages[0].thread, thread.id);
    let mut there = Chat::default();
    for _ in 0..200 {
        there = phone.get(&format!("/v1/chat?thread={}", thread.id)).await;
        if there.messages.last().is_some_and(|m| m.from == "sprite" && m.state.is_empty()) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(there.messages.len(), 2);
    assert_eq!(there.messages[1].text, "That makes 1 from you.");
    let threads: Vec<ChatThread> = phone.get("/v1/threads").await;
    assert_eq!(
        (threads.len(), threads[0].title.as_str(), threads[0].last.as_str(), threads[0].unread),
        (1, "About the garden", "That makes 1 from you.", false)
    );
    assert_eq!(
        phone.send("POST", "/v1/chat", Some(json!({ "text": "Hello", "thread": "thr_none" }))).await.0,
        400
    );
    assert_eq!(phone.send("DELETE", &format!("/v1/chat?thread={}", thread.id), None).await.0, 200);
    assert!(phone.get::<Vec<ChatThread>>("/v1/threads").await.is_empty());

    // How the box works by itself can be read and set, within reason;
    // a round asked for is kept, also when nothing had changed.
    let rounds: RoundsInfo = phone.get("/v1/rounds").await;
    assert!(rounds.rounds.on && rounds.model && rounds.today == 0);
    // Why no look is due now, in a word and a sentence, and when the next timed one is.
    assert!(["waiting", "resting", "hours"].contains(&rounds.reason.as_str()), "{rounds:?}");
    assert!(!rounds.reason_text.is_empty() && rounds.next_at > 0, "{rounds:?}");
    let mut quieter = rounds.rounds.clone();
    quieter.most_a_day = 2;
    let (status, set) = phone.send("PUT", "/v1/rounds", Some(serde_json::to_value(&quieter).unwrap())).await;
    assert_eq!((status, set["rounds"]["most_a_day"].as_u64()), (200, Some(2)));
    // Every 15 to 60 minutes; an app that knows only hours cannot set none.
    assert_eq!(
        (set["rounds"]["every_minutes"].as_u64(), set["tokens_limit"].as_u64()),
        (Some(20), Some(1_000_000))
    );
    for (minutes, hours) in [(5, 1), (0, 0)] {
        (quieter.every_minutes, quieter.every_hours) = (minutes, hours);
        assert_eq!(phone.send("PUT", "/v1/rounds", Some(serde_json::to_value(&quieter).unwrap())).await.0, 400);
    }
    // The first look is over a picture the model never saw; asked again
    // with nothing changed, it says so without asking the model.
    let made: Decision = phone.post("/v1/rounds/now", json!({})).await;
    assert_eq!((made.why.as_str(), made.found.as_str()), ("asked", "nothing new; saw: time"));
    let made: Decision = phone.post("/v1/rounds/now", json!({})).await;
    assert_eq!((made.why.as_str(), made.found.as_str(), made.tokens), ("asked", "Nothing new", 0));
    assert_eq!(phone.get::<Vec<Decision>>("/v1/decisions").await.len(), 2);

    // Older messages can be asked for, and the conversation forgotten.
    let before: Chat = phone.get("/v1/chat").await;
    assert_eq!(before.messages.len(), 30);
    let older: Chat = phone.get(&format!("/v1/chat?before={}&limit=2", before.messages[2].seq)).await;
    assert_eq!(older.messages, before.messages[..2]);
    assert_eq!(phone.send("DELETE", "/v1/chat", None).await.0, 200);
    assert!(phone.get::<Chat>("/v1/chat").await.messages.is_empty());

    // Another maker's model is chosen like any other; it needs that maker's
    // own key, and the conversation goes on in the same way, tools and all.
    let (status, info) = phone.send("PUT", "/v1/model", Some(json!({ "model": "mistral-5-flash" }))).await;
    assert_eq!(
        (status, info["set"].as_bool(), info["maker"].as_str()),
        (200, Some(false), Some("Mistral")),
        "{info}"
    );
    assert_eq!(
        info["makers"],
        json!([{ "name": "Anthropic", "first": "claude-opus-5-5", "set": true }, { "name": "Mistral", "first": "mistral-5-flash", "set": false }])
    );
    let (status, info) = phone.send("PUT", "/v1/model", Some(json!({ "key": "m-key" }))).await;
    assert_eq!((status, info["set"].as_bool()), (200, Some(true)), "{info}");
    let used: RoundsInfo = phone.get("/v1/rounds").await;
    assert_eq!(say(&phone, "Hello").await.text, "Bonjour.");
    let sent = asked.lock().unwrap().last().cloned().unwrap();
    assert_eq!(
        (sent["model"].as_str(), sent["messages"][0]["role"].as_str()),
        (Some("mistral-5-flash"), Some("system"))
    );
    let tool = sent["messages"].as_array().unwrap().last().cloned().unwrap();
    assert_eq!(
        (tool["role"].as_str(), tool["tool_call_id"].as_str(), tool["name"].as_str()),
        (Some("tool"), Some("D681PevKs"), Some("sources"))
    );
    assert!(sent["tools"].as_array().unwrap().iter().any(|t| t["function"]["name"] == "search"));
    let _ = used;
    // Removing the key removes this maker's; the other's is still there.
    assert_eq!(phone.send("DELETE", "/v1/model", None).await.0, 200);
    let (_, info) = phone.send("PUT", "/v1/model", Some(json!({ "model": "claude-sonnet-5-5" }))).await;
    assert_eq!((info["set"].as_bool(), info["maker"].as_str()), (Some(true), Some("Anthropic")), "{info}");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_answer_is_stopped_and_what_waited_is_answered() {
    let dir = tempfile::tempdir().unwrap();
    let asked: Asked = Default::default();
    let addr = model(asked.clone()).await;
    let env = [("SPRITE_MODEL_URL", format!("http://{addr}"))];
    let sprite = BoxProc::start_with(SPRITED, &dir.path().join("data"), &env).await;
    let phone = Phone::claim(sprite.addr, &sprite.claim_link(), "Noor").await;
    assert_eq!(phone.send("PUT", "/v1/model", Some(json!({ "key": "a-key" }))).await.0, 200);

    // Nothing is being answered: there is nothing to stop.
    let none: Value = phone.post("/v1/chat/stop", json!({})).await;
    assert_eq!(none["stopped"], false);

    // An answer that takes long, and something said meanwhile: it waits behind it.
    let first: Chat = phone.post("/v1/chat", json!({ "text": "take your time" })).await;
    assert_eq!(first.messages[1].state, "thinking");
    let second: Chat = phone.post("/v1/chat", json!({ "text": "And hello" })).await;
    assert_eq!(second.messages.len(), 1, "no second answer is begun beside the first");
    let chat: Chat = phone.get("/v1/chat").await;
    let states: Vec<(&str, &str)> = chat.messages.iter().map(|m| (m.from.as_str(), m.state.as_str())).collect();
    assert_eq!(states, [("you", ""), ("sprite", "thinking"), ("you", "")]);

    // Stopped: the first has no answer, and the one that waited gets its own at once.
    let stopped: Value = phone.post("/v1/chat/stop", json!({})).await;
    assert_eq!(stopped["stopped"], true);
    for _ in 0..200 {
        let chat: Chat = phone.get("/v1/chat").await;
        let last = chat.messages.last().unwrap();
        if chat.messages.len() == 4 && last.state.is_empty() {
            assert_eq!((chat.messages[1].state.as_str(), chat.messages[1].text.as_str()), ("stopped", ""));
            assert_eq!(last.from, "sprite");
            assert!(!last.text.is_empty());
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("what waited was not answered");
}
