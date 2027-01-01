//! What becomes of conversations: the model is given the whole of one,
//! a long one is kept short for it with notes of its older part, a
//! quiet one is archived and never thrown away, and what is asked and
//! answered on a card stays on that card. The model is a stand-in.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::http::StatusCode;
use axum::{Json, Router, extract::State, routing::get, routing::post};
use serde_json::{Value, json};
use sprite_testkit::*;

const SPRITED: &str = env!("CARGO_BIN_EXE_sprited");

#[derive(Default)]
struct Model {
    /// What it was asked to answer in a conversation.
    talks: Vec<Value>,
    /// What it was asked to make notes of.
    notes: Vec<Value>,
    /// What it was asked to name.
    names: Vec<Value>,
    /// It cannot make notes.
    no_notes: bool,
    /// It takes very long over them.
    slow_notes: bool,
}
type Shared = Arc<Mutex<Model>>;

async fn model(shared: Shared) -> std::net::SocketAddr {
    let app = Router::new()
        .route("/v1/models/{id}", get(|| async { Json(json!({ "id": "a-model" })) }))
        .route(
            "/v1/messages",
            post(|State(shared): State<Shared>, Json(body): Json<Value>| async move {
                let says = |text: &str| json!({ "stop_reason": "end_turn", "content": [{ "type": "text", "text": text }] });
                if checks_an_answer(&body) {
                    return (StatusCode::OK, Json(says(&json!({ "promise": "", "wrong": "" }).to_string())));
                }
                if body["output_config"]["format"].to_string().contains("\"title\"") {
                    let mut now = shared.lock().unwrap();
                    now.names.push(body.clone());
                    let name = if now.names.len() == 1 {
                        "\"Blue bicycle repair.\""
                    } else {
                        "Selling the blue bicycle"
                    };
                    return (StatusCode::OK, Json(says(&json!({ "title": name }).to_string())));
                }
                if body["output_config"]["format"].is_object() && shared.lock().unwrap().slow_notes {
                    tokio::time::sleep(Duration::from_secs(60)).await;
                }
                let mut now = shared.lock().unwrap();
                if body["output_config"]["format"].is_object() {
                    now.notes.push(body.clone());
                    if now.no_notes {
                        return (StatusCode::BAD_REQUEST, Json(json!({ "error": { "message": "no" } })));
                    }
                    let n = now.notes.len();
                    return (
                        StatusCode::OK,
                        Json(says(&json!({ "notes": format!("NOTES-{n}: the bicycle is blue") }).to_string())),
                    );
                }
                now.talks.push(body.clone());
                let last = body["messages"].as_array().unwrap().last().unwrap().clone();
                if last["content"].as_str().is_some_and(|w| w.ends_with("keep it in mind")) {
                    let matter = json!({ "line": "The boiler is noisy.", "note": "Since Monday.", "next": "Waiting for your answer",
                                         "weight": 4, "choices": ["Call someone", "Leave it"] });
                    let call = json!({ "type": "tool_use", "id": "use_1", "name": "mind_keep", "input": matter });
                    return (StatusCode::OK, Json(json!({ "stop_reason": "tool_use", "content": [call] })));
                }
                (StatusCode::OK, Json(says("Fine.")))
            }),
        )
        .with_state(shared);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    addr
}

/// A box with a model, and the person's phone.
async fn a_box(dir: &std::path::Path) -> (BoxProc, Phone, Shared) {
    let shared = Shared::default();
    let addr = model(shared.clone()).await;
    let env = [("SPRITE_MODEL_URL", format!("http://{addr}"))];
    let sprite = BoxProc::start_with(SPRITED, &dir.join("data"), &env).await;
    let phone = Phone::claim(sprite.addr, &sprite.claim_link(), "Noor").await;
    let (status, said) = phone.send("PUT", "/v1/model", Some(json!({ "key": "a-key" }))).await;
    assert_eq!(status, 200, "{said}");
    (sprite, phone, shared)
}

/// Say something in a thread and wait until it has been answered.
async fn say(phone: &Phone, thread: &str, text: &str) -> Value {
    let (status, said) = phone.send("POST", "/v1/chat", Some(json!({ "text": text, "thread": thread }))).await;
    assert_eq!(status, 200, "{said}");
    answered(phone, thread).await
}

async fn answered(phone: &Phone, thread: &str) -> Value {
    for _ in 0..400 {
        let chat: Value = phone.get(&format!("/v1/chat?thread={thread}&limit=1")).await;
        let last = chat["messages"][0].clone();
        if last["from"] == "sprite" && last["state"] != "thinking" {
            return last;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("no answer in {thread:?}");
}

async fn opened(phone: &Phone) -> String {
    phone.post::<Value>("/v1/threads", json!({})).await["id"].as_str().unwrap().to_string()
}

async fn listed(phone: &Phone) -> Vec<Value> {
    phone.get("/v1/threads?all=true").await
}

/// What the model was last given to answer: its rules, and the words of the conversation.
fn given(shared: &Shared) -> (String, String) {
    let body = shared.lock().unwrap().talks.last().unwrap().clone();
    (body["system"].to_string(), body["messages"].to_string())
}

fn long(what: &str) -> String {
    format!("{what} {}", "word ".repeat(1500))
}

#[tokio::test(flavor = "multi_thread")]
async fn the_model_is_given_the_whole_conversation() {
    let dir = tempfile::tempdir().unwrap();
    let (_sprite, phone, shared) = a_box(dir.path()).await;
    let thread = opened(&phone).await;
    say(&phone, &thread, "My bicycle is blue").await;
    for n in 0..30 {
        say(&phone, &thread, &format!("Thing {n}")).await;
    }
    // Sixty-two messages back, and still there; nothing needed notes.
    let (_, words) = given(&shared);
    assert!(words.contains("My bicycle is blue") && words.contains("Thing 29"), "{words}");
    assert!(shared.lock().unwrap().notes.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_long_conversation_is_kept_short_with_notes() {
    let dir = tempfile::tempdir().unwrap();
    let (_sprite, phone, shared) = a_box(dir.path()).await;
    let thread = opened(&phone).await;
    say(&phone, &thread, &long("My bicycle is blue")).await;
    for n in 0..19 {
        say(&phone, &thread, &long(&format!("Thing {n}."))).await;
    }
    // The notes are made after an answer, while nobody waits.
    for _ in 0..200 {
        if !shared.lock().unwrap().notes.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(shared.lock().unwrap().notes[0].to_string().contains("My bicycle is blue"));
    tokio::time::sleep(Duration::from_millis(500)).await;
    say(&phone, &thread, "What colour is my bicycle?").await;
    let (rules, words) = given(&shared);
    assert!(rules.contains("the bicycle is blue"), "{rules}");
    assert!(!words.contains("My bicycle is blue") && words.contains("Thing 18."));
    assert!(words.len() < 130_000, "{}", words.len());
    // The person still has every word of it.
    let chat: Value = phone.get(&format!("/v1/chat?thread={thread}&limit=200")).await;
    assert_eq!(chat["messages"].as_array().unwrap().len(), 42);
    assert!(chat["messages"][0]["text"].as_str().unwrap().starts_with("My bicycle is blue"));
}

#[tokio::test(flavor = "multi_thread")]
async fn without_notes_the_model_is_told_what_it_does_not_see() {
    let dir = tempfile::tempdir().unwrap();
    let (_sprite, phone, shared) = a_box(dir.path()).await;
    shared.lock().unwrap().no_notes = true;
    let thread = opened(&phone).await;
    say(&phone, &thread, &long("My bicycle is blue")).await;
    for n in 0..34 {
        let answer = say(&phone, &thread, &long(&format!("Thing {n}."))).await;
        assert_eq!(answer["state"], "", "{answer}");
    }
    let (rules, words) = given(&shared);
    assert!(words.contains("Thing 33.") && !words.contains("My bicycle is blue"));
    assert!(rules.contains("began earlier than what you are shown"), "{rules}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_conversation_is_archived_and_brought_back() {
    let dir = tempfile::tempdir().unwrap();
    let (_sprite, phone, _) = a_box(dir.path()).await;
    let thread = opened(&phone).await;
    say(&phone, &thread, "About the garden").await;
    let put = async |set: Value| phone.send("PUT", "/v1/threads", Some(set)).await;
    let (status, now) = put(json!({ "id": thread, "archived": true })).await;
    assert_eq!((status, &now["archived"]), (200, &json!(true)), "{now}");
    // Apps from before the archive do not see it; the others do.
    assert!(phone.get::<Vec<Value>>("/v1/threads").await.is_empty());
    assert_eq!(listed(&phone).await[0]["archived"], true);
    // It is found by what was said in it, in any case of letters.
    assert_eq!(phone.get::<Vec<Value>>("/v1/threads?all=true&q=GARDEN").await.len(), 1);
    assert!(phone.get::<Vec<Value>>("/v1/threads?all=true&q=100%25").await.is_empty());
    // Saying something in it brings it back.
    say(&phone, &thread, "The hedge too").await;
    assert_eq!(listed(&phone).await[0]["archived"], false);
    assert_eq!(put(json!({ "id": "thr_none", "archived": true })).await.0, 404);
}

#[tokio::test(flavor = "multi_thread")]
async fn no_conversation_is_thrown_away_to_make_room() {
    let dir = tempfile::tempdir().unwrap();
    let (_sprite, phone, _) = a_box(dir.path()).await;
    let first = opened(&phone).await;
    say(&phone, &first, "About the garden").await;
    for _ in 0..205 {
        opened(&phone).await;
    }
    let chat: Value = phone.get(&format!("/v1/chat?thread={first}")).await;
    assert_eq!(chat["messages"][0]["text"], "About the garden");
    // One in which nothing was ever said is no conversation.
    assert_eq!(listed(&phone).await.len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_first_conversation_is_one_among_the_others() {
    let dir = tempfile::tempdir().unwrap();
    let (_sprite, phone, _) = a_box(dir.path()).await;
    assert!(listed(&phone).await.is_empty());
    say(&phone, "", "Hello there").await;
    let all = listed(&phone).await;
    assert_eq!((all.len(), &all[0]["id"], &all[0]["title"]), (1, &json!(""), &json!("Earlier with Sprite")));
    // Apps from before have it apart already.
    assert!(phone.get::<Vec<Value>>("/v1/threads").await.is_empty());
    assert_eq!(phone.send("PUT", "/v1/threads", Some(json!({ "id": "", "archived": true }))).await.0, 200);
    assert_eq!(listed(&phone).await[0]["archived"], true);
    assert_eq!(phone.send("DELETE", "/v1/chat?thread=", None).await.0, 200);
    assert!(listed(&phone).await.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn what_is_answered_on_a_card_stays_on_the_card() {
    let dir = tempfile::tempdir().unwrap();
    let (_sprite, phone, shared) = a_box(dir.path()).await;
    say(&phone, "", "The boiler is noisy, keep it in mind").await;
    let mind: Value = phone.get("/v1/mind").await;
    let matter = mind["things"][0].clone();
    let path = format!("/v1/mind/{}", matter["id"].as_str().unwrap());
    let went: Value = phone.post(&path, json!({ "word": "Call someone" })).await;
    let thread = went["thread"].as_str().unwrap().to_string();
    answered(&phone, &thread).await;
    // The answer is with the card, and there is no new conversation.
    let mind: Value = phone.get("/v1/mind").await;
    let card = &mind["things"][0]["talk"];
    assert_eq!(
        (&card["thread"], &card["state"], &card["text"]),
        (&json!(thread), &json!("answered"), &json!("Fine.")),
        "{mind}"
    );
    let all = listed(&phone).await;
    assert_eq!(all.iter().find(|t| t["id"] == thread.as_str()).unwrap()["card"], matter["id"]);
    assert!(given(&shared).0.contains("on a card"));
    // Something else said on it goes on in the same place.
    let again: Value = phone.post(&path, json!({ "word": "Ask for the price first" })).await;
    assert_eq!(again["thread"], thread.as_str());
    answered(&phone, &thread).await;
    assert!(given(&shared).1.contains("Call someone"));
    // Both are in what was done today, as one, with what it came to.
    let done: Vec<Value> = phone.get("/v1/done").await;
    assert_eq!(
        (done.len(), &done[0]["line"], &done[0]["word"]),
        (1, &matter["line"], &json!("Ask for the price first"))
    );
    assert_eq!(done[0]["talk"]["text"], "Fine.");
    // Only the person makes a conversation of it.
    let (status, now) = phone.send("PUT", "/v1/threads", Some(json!({ "id": thread, "conversation": true }))).await;
    assert_eq!((status, &now["card"]), (200, &json!("")), "{now}");
    let mind: Value = phone.get("/v1/mind").await;
    assert_eq!(mind["things"][0]["talk"]["thread"], "");
}

#[tokio::test(flavor = "multi_thread")]
async fn what_was_put_away_can_be_taken_back() {
    let dir = tempfile::tempdir().unwrap();
    let (_sprite, phone, _) = a_box(dir.path()).await;
    say(&phone, "", "The boiler is noisy, keep it in mind").await;
    let before: Value = phone.get("/v1/mind").await;
    let id = before["things"][0]["id"].as_str().unwrap();
    assert_eq!(phone.send("DELETE", &format!("/v1/mind/{id}"), None).await.0, 200);
    let done: Vec<Value> = phone.get("/v1/done").await;
    assert_eq!((done.len(), &done[0]["undo"]), (1, &json!(true)));
    assert!(phone.post::<Vec<Value>>(&format!("/v1/done/{id}/undo"), json!({})).await.is_empty());
    let after: Value = phone.get("/v1/mind").await;
    assert_eq!(after["things"][0]["think"], before["things"][0]["think"]);
    assert_eq!(after["things"][0]["choices"], before["things"][0]["choices"]);
    // Once.
    assert_eq!(phone.send("POST", &format!("/v1/done/{id}/undo"), Some(json!({}))).await.0, 400);
}

#[tokio::test(flavor = "multi_thread")]
async fn reading_back_can_be_stopped() {
    let dir = tempfile::tempdir().unwrap();
    let (_sprite, phone, shared) = a_box(dir.path()).await;
    shared.lock().unwrap().no_notes = true;
    let thread = opened(&phone).await;
    for n in 0..34 {
        say(&phone, &thread, &long(&format!("Thing {n}."))).await;
    }
    shared.lock().unwrap().slow_notes = true;
    let (stop, to) = (format!("/v1/chat/stop?thread={thread}"), json!({ "text": "And now?", "thread": thread }));
    phone.post::<Value>("/v1/chat", to).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let chat: Value = phone.get(&format!("/v1/chat?thread={thread}&limit=1")).await;
    assert_eq!(chat["messages"][0]["doing"], "Reading back over our conversation", "{chat}");
    // Said meanwhile: it is answered once the first is stopped.
    phone.post::<Value>("/v1/chat", json!({ "text": "Never mind", "thread": thread })).await;
    shared.lock().unwrap().slow_notes = false;
    assert_eq!(phone.post::<Value>(&stop, json!({})).await["stopped"], true);
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert_eq!(answered(&phone, &thread).await["text"], "Fine.");
}

/// What is asked by a workflow is in what was done too, also when the
/// answer was the last thing the run waited for.
#[tokio::test(flavor = "multi_thread")]
async fn an_answer_that_ends_a_workflow_is_in_what_was_done() {
    let dir = tempfile::tempdir().unwrap();
    let (_sprite, phone, _) = a_box(dir.path()).await;
    let _: Value = phone
        .post(
            "/v1/workflows",
            json!({ "name": "Did it arrive?", "start": { "now": true }, "events": { "yes": { "reply": "yes" } }, "initial": "ASK", "states": {
                "ASK": { "entry": [{ "tell": "Did it arrive?", "text": "Tell me.", "choices": ["yes"] }], "on": [{ "event": "yes", "target": "END" }], "stale": { "after": "2d", "target": "END" } },
                "END": { "final": true } } }),
        )
        .await;
    let mut id = String::new();
    for _ in 0..100 {
        let mind: Value = phone.get("/v1/mind").await;
        let all = mind["things"].as_array().unwrap().iter().chain(mind["missing"].as_array().unwrap());
        if let Some(t) = all.into_iter().find(|t| t["line"] == "Did it arrive?") {
            id = t["id"].as_str().unwrap().into();
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    assert!(!id.is_empty(), "nothing was asked");
    let _: Value = phone.post(&format!("/v1/mind/{id}"), json!({ "word": "yes" })).await;
    let done: Vec<Value> = phone.get("/v1/done").await;
    assert_eq!(done.len(), 1, "{done:?}");
    assert_eq!(
        (&done[0]["line"], &done[0]["word"], &done[0]["undo"]),
        (&json!("Did it arrive?"), &json!("yes"), &json!(false))
    );
}

/// A conversation has a short name of its own once it was answered, not
/// the person's whole message, and is looked at once more when it went on.
#[tokio::test(flavor = "multi_thread")]
async fn a_conversation_gets_a_proper_name() {
    let dir = tempfile::tempdir().unwrap();
    let (_sprite, phone, shared) = a_box(dir.path()).await;
    let thread = opened(&phone).await;
    let named = async |name: &str| {
        for _ in 0..200 {
            if listed(&phone).await[0]["title"] == name {
                return;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        panic!("not {name:?}: {:?}", listed(&phone).await);
    };
    say(
        &phone,
        &thread,
        "Hello, so my bicycle, the blue one, needs a new chain, where could I have that done?",
    )
    .await;
    named("Blue bicycle repair").await;
    say(&phone, &thread, "Or I could sell it").await;
    say(&phone, &thread, "Yes, let us sell it").await;
    named("Selling the blue bicycle").await;
    assert!(shared.lock().unwrap().names[1].to_string().contains("let us sell it"));
    // Then it stays what it is called.
    say(&phone, &thread, "What is it worth?").await;
    say(&phone, &thread, "And with the pump?").await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(shared.lock().unwrap().names.len(), 2);
}
