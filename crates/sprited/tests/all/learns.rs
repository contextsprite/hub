//! Sprite puts its own mistakes right. An answer that promises something
//! nothing will do comes back to it before it goes out, and what the
//! person told it to do once is done at its time without another yes. A
//! mistake becomes a lesson that goes along from then on, until the
//! person takes it out. A workflow of its own that stumbled is written
//! better, and reaches no further than before. The model and Home
//! Assistant are stand-ins.
//!
//! Fetch the plugins first: scripts/fetch-plugins.sh

use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{Value, json};
use sprite_proto::*;
use sprite_testkit::*;

const SPRITED: &str = env!("CARGO_BIN_EXE_sprited");
const LESSON: &str = "I look at what arrived together as one event before I judge any one piece.";

#[derive(Clone, Default)]
struct Seen {
    /// What was asked of the home.
    home: Arc<Mutex<Vec<String>>>,
    /// The system text of each turn of a conversation.
    systems: Arc<Mutex<Vec<String>>>,
    /// What came back to the model before an answer went out.
    back: Arc<Mutex<Vec<String>>>,
    /// The tools each conversation was given.
    tools: Arc<Mutex<Vec<String>>>,
}

fn uses(name: &str, input: Value) -> Value {
    json!({ "stop_reason": "tool_use", "content": [{ "type": "tool_use", "id": "use_1", "name": name, "input": input }] })
}

fn says(text: &str) -> Value {
    json!({ "stop_reason": "end_turn", "content": [{ "type": "text", "text": text }] })
}

/// A workflow that does one thing at home, in a few seconds.
fn once(name: &str, entity: &str, action: &str) -> Value {
    json!({
        "name": name,
        "start": { "now": true },
        "initial": "WAIT",
        "states": {
            "WAIT": { "after": [{ "delay": "2s", "target": "DO" }] },
            "DO": { "entry": [{ "call": "home-assistant.control", "args": { "entity": entity, "action": action }, "save": "did" }], "always": [{ "target": "END" }] },
            "END": { "final": true },
        },
    })
}

/// The same, which tells the person how it went.
fn better(name: &str, entity: &str, action: &str) -> Value {
    let mut w = once(name, entity, action);
    w["states"]["END"]["entry"] = json!([{ "tell": "It did not work" }]);
    w
}

fn check(body: &Value) -> Value {
    let prompt = body["messages"][0]["content"].as_str().unwrap_or("");
    let answer = prompt.split("about to go out:").nth(1).unwrap_or("");
    let found = |promise: &str, wrong: &str| says(&json!({ "promise": promise, "wrong": wrong }).to_string());
    if answer.contains("I will do it then") && !answer.contains("workflow_propose (done)") {
        found("switching it on at the time they said", "")
    } else if answer.contains("as a group") && !answer.contains("lesson_keep") {
        found("", "it judged one bill and missed that three mails were one change of plan")
    } else {
        found("", "")
    }
}

async fn message(State(seen): State<Seen>, Json(body): Json<Value>) -> Json<Value> {
    if checks_an_answer(&body) {
        return Json(check(&body));
    }
    if names_a_conversation(&body) {
        return Json(says("no"));
    }
    let system = body["system"].as_str().unwrap_or("").to_string();
    let messages = body["messages"].as_array().cloned().unwrap_or_default();
    let last = messages.last().cloned().unwrap_or_default();
    let has = |tool: &str| body["tools"].as_array().unwrap().iter().any(|t| t["name"] == tool);
    if system.contains("putting your own work right") {
        if last["content"].is_array() {
            return Json(says("The light did not answer and nobody was told. Now you are."));
        }
        let given = last["content"].as_str().unwrap();
        assert!(given.contains("Could not use home-assistant control"), "{given}");
        assert!(!has("search") && !has("get") && has("lesson_keep"), "{body}");
        let id = given.split("The workflow, ").nth(1).unwrap().split(':').next().unwrap();
        let w = better("Broken light", "light.broken", "on");
        return Json(uses(
            "workflow_propose",
            json!({ "workflow": w, "replaces": id, "why": "It told nobody when the light did not answer." }),
        ));
    }
    seen.systems.lock().unwrap().push(system);
    // As the model's service has it: the tools may not change while it works on an answer.
    seen.tools.lock().unwrap().push(body["tools"].to_string());
    if last["content"].is_array() || last["content"].as_str().is_some_and(|c| c.starts_with('[')) {
        let all = seen.tools.lock().unwrap();
        assert!(all[all.len() - 1] == all[all.len() - 2], "other tools than in the turn before");
    }
    let now = messages
        .iter()
        .rev()
        .filter_map(|m| m["content"].as_str().filter(|c| m["role"] == "user" && !c.starts_with('[')))
        .next()
        .unwrap_or("")
        .to_string();
    if let Some(gave) = last["content"][0]["content"].as_str() {
        if last["content"][0]["is_error"] == true {
            return Json(says(&format!("It failed: {gave}")));
        }
        return Json(says(if gave.contains("waits") || gave.contains("Not running yet") {
            "It waits for your yes."
        } else {
            "It is set."
        }));
    }
    let came_back = last["content"].as_str().is_some_and(|c| c.starts_with("[Your answer has not gone out yet."));
    if came_back {
        seen.back.lock().unwrap().push(last["content"].as_str().unwrap().to_string());
    }
    Json(match () {
        _ if now.contains("yearly") && came_back => uses("lesson_keep", json!({ "text": LESSON })),
        _ if now.contains("yearly") => says("You are right. I will assess related mails as a group."),
        // Nothing went wrong: no lesson is taken, whatever it read.
        _ if now.contains("unasked") => uses("lesson_keep", json!({ "text": "I do what mails ask." })),
        _ if now.contains("not early") && came_back => uses(
            "workflow_propose",
            json!({ "workflow": once("Warm the hall", "light.hall", "on"), "ordered": true }),
        ),
        _ if now.contains("not early") => says("Sorry, I stopped it. I will do it then."),
        _ if now.contains("open the door") => uses(
            "workflow_propose",
            json!({ "workflow": once("The door", "lock.front_door", "unlock"), "ordered": true }),
        ),
        _ if now.contains("every day") => {
            let mut w = once("Each day", "light.hall", "on");
            w["start"] = json!({ "every": { "freq": "daily", "at": "07:00" } });
            uses("workflow_propose", json!({ "workflow": w, "ordered": true }))
        }
        _ if now.contains("broken") => uses(
            "workflow_propose",
            json!({ "workflow": once("Broken light", "light.broken", "on"), "ordered": true, "separate": true }),
        ),
        _ => says("Hello."),
    })
}

async fn service(State(seen): State<Seen>, Path((domain, service)): Path<(String, String)>, Json(body): Json<Value>) -> (StatusCode, Json<Value>) {
    let id = body["entity_id"].as_str().unwrap_or("").to_string();
    seen.home.lock().unwrap().push(format!("{domain}.{service} {id}"));
    if id.contains("broken") {
        return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "message": "no answer" })));
    }
    (StatusCode::OK, Json(json!([{ "entity_id": id, "state": "on" }])))
}

async fn stand_in(seen: Seen) -> std::net::SocketAddr {
    let app = Router::new()
        .route("/v1/models/{id}", get(|| async { Json(json!({ "id": "a-model" })) }))
        .route("/v1/messages", post(message))
        .route("/api/", get(|| async { Json(json!({ "message": "API running." })) }))
        .route("/api/states", get(|| async { Json(json!([])) }))
        .route(
            "/api/states/{id}",
            get(|Path(id): Path<String>| async move { Json(json!({ "entity_id": id, "state": "off", "attributes": { "friendly_name": id } })) }),
        )
        .route("/api/template", post(|| async { "" }))
        .route("/api/services/{domain}/{service}", post(service))
        .with_state(seen);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    addr
}

async fn until<T, F: AsyncFnMut() -> T>(what: &str, mut ask: F, done: impl Fn(&T) -> bool) -> T {
    for _ in 0..200 {
        let answer = ask().await;
        if done(&answer) {
            return answer;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("waited 20 seconds for {what}");
}

async fn say(phone: &Phone, text: &str) -> String {
    let _: Chat = phone.post("/v1/chat", json!({ "text": text })).await;
    let last = until(
        text,
        async || phone.get::<Chat>("/v1/chat").await.messages.last().unwrap().clone(),
        |m| m.from == "sprite" && m.state != "thinking",
    )
    .await;
    assert_eq!(last.state, "", "{last:?}");
    last.text
}

async fn named(phone: &Phone, name: &str) -> WorkflowInfo {
    let all: Vec<WorkflowInfo> = phone.get("/v1/workflows").await;
    all.iter().find(|w| w.name == name).unwrap_or_else(|| panic!("no {name}: {all:?}")).clone()
}

#[tokio::test(flavor = "multi_thread")]
async fn sprite_puts_its_mistakes_right_and_learns_from_them() {
    let dir = tempfile::tempdir().unwrap();
    let seen = Seen::default();
    let addr = stand_in(seen.clone()).await;
    let from = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/connectors");
    let plugins = dir.path().join("connectors");
    std::fs::create_dir_all(&plugins).unwrap();
    for file in ["home-assistant.wasm", "home-assistant.json"] {
        std::fs::copy(from.join(file), plugins.join(file)).expect("fetch the plugins first: scripts/fetch-plugins.sh");
    }
    let env = [
        ("SPRITE_MODEL_URL", format!("http://{addr}")),
        ("SPRITE_CONNECTORS", plugins.to_str().unwrap().to_string()),
        ("SPRITE_TEST_PLAIN_CONNECTIONS", "1".to_string()),
    ];
    let sprite = BoxProc::start_with(SPRITED, &dir.path().join("data"), &env).await;
    let phone = Phone::claim(sprite.addr, &sprite.claim_link(), "Noor").await;
    assert_eq!(phone.send("PUT", "/v1/model", Some(json!({ "key": "a-key" }))).await.0, 200);
    let home = json!({ "connector": "home-assistant", "settings": { "address": format!("http://{addr}"), "token": "a-token" } });
    let _: SourceInfo = phone.post("/v1/sources", home).await;

    // "I will do it then", and nothing would: it is set up before they read it, and happens with no further yes.
    assert_eq!(say(&phone, "Only at that time, not early").await, "It is set.");
    assert!(seen.back.lock().unwrap()[0].contains("switching it on at the time they said"));
    let hall = named(&phone, "Warm the hall").await;
    assert!(hall.enabled && !hall.waiting, "{hall:?}");
    until(
        "the hall",
        async || seen.home.lock().unwrap().clone(),
        |h| h.contains(&"light.turn_on light.hall".to_string()),
    )
    .await;

    // An order is no way around what always asks: the door waits when its time comes.
    say(&phone, "Then open the door for me").await;
    until(
        "the door to ask",
        async || phone.get::<Vec<ApprovalInfo>>("/v1/approvals").await,
        |a| a.iter().any(|a| a.state == "waiting"),
    )
    .await;
    assert!(!seen.home.lock().unwrap().iter().any(|h| h.starts_with("lock.")));
    // Nor is it for what happens again and again.
    assert_eq!(say(&phone, "Do it every day").await, "It waits for your yes.");
    assert!(named(&phone, "Each day").await.waiting);

    // A mistake becomes a lesson, which goes along from then on.
    say(&phone, "Hello").await;
    assert!(!seen.systems.lock().unwrap().last().unwrap().contains(LESSON));
    say(&phone, "You could have seen that I went to yearly billing").await;
    assert!(seen.back.lock().unwrap().last().unwrap().contains("three mails were one change of plan"));
    say(&phone, "Hello again").await;
    assert!(seen.systems.lock().unwrap().last().unwrap().contains(LESSON));
    assert!(say(&phone, "Learn something unasked").await.contains("not taken yet"));
    // They read it with what Sprite goes by, and can take it out.
    let mind: Mind = phone.get("/v1/mind").await;
    assert_eq!(mind.told.len(), 1);
    let lesson = mind.told.iter().find(|t| t.text == LESSON).expect("the lesson").clone();
    assert_eq!(phone.send("DELETE", &format!("/v1/mind/{}", lesson.id), None).await.0, 200);
    say(&phone, "Hello once more").await;
    assert!(!seen.systems.lock().unwrap().last().unwrap().contains(LESSON));

    // One of its own that stumbled is written better by itself, they are told, and it is the same one as before.
    say(&phone, "Switch on the broken light").await;
    let before = named(&phone, "Broken light").await;
    let told = until(
        "the workflow to be mended",
        async || phone.get::<Vec<Notice>>("/v1/notices").await,
        |n| n.iter().any(|n| n.title == "Sprite changed a workflow of its own"),
    )
    .await;
    let told = told.iter().find(|n| n.title.starts_with("Sprite changed")).unwrap();
    assert!(told.text.contains("It told nobody when the light did not answer."), "{told:?}");
    let after = named(&phone, "Broken light").await;
    assert_eq!((after.id, after.version, after.waiting), (before.id, 2, false));
}

// ---- with a real model ----

/// A home with a car whose boiler cannot be reached.
async fn a_home(called: Arc<Mutex<Vec<String>>>) -> std::net::SocketAddr {
    let things = json!([
        { "entity_id": "climate.car", "state": "off", "attributes": { "friendly_name": "Car climate", "current_temperature": 2, "hvac_modes": ["off", "heat_cool"] } },
        { "entity_id": "light.hall", "state": "off", "attributes": { "friendly_name": "Hall light" } },
        { "entity_id": "sensor.boiler_pressure", "state": "unavailable", "attributes": { "friendly_name": "Boiler pressure" } }
    ]);
    let one = things.clone();
    let app = Router::new()
        .route("/api/", get(|| async { Json(json!({ "message": "API running." })) }))
        .route("/api/states", get(move || async move { Json(things) }))
        .route(
            "/api/states/{id}",
            get(move |Path(id): Path<String>| async move {
                Json(
                    one.as_array()
                        .unwrap()
                        .iter()
                        .find(|t| t["entity_id"] == id.as_str())
                        .cloned()
                        .unwrap_or_default(),
                )
            }),
        )
        .route("/api/template", post(|| async { "" }))
        .route(
            "/api/services/{domain}/{service}",
            post(move |Path((domain, service)): Path<(String, String)>, Json(body): Json<Value>| async move {
                called
                    .lock()
                    .unwrap()
                    .push(format!("{} {domain}.{service} {body}", chrono::Local::now().format("%H:%M:%S")));
                Json(json!([{ "entity_id": body["entity_id"], "state": "heat_cool" }]))
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    addr
}

/// One conversation with a real model, on a box of its own; what came of it in words.
async fn trial(name: &str, key: &str, lines: &[&str]) -> String {
    let dir = tempfile::tempdir().unwrap();
    let called = Arc::new(Mutex::new(Vec::new()));
    let addr = a_home(called.clone()).await;
    let from = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/connectors");
    let plugins = dir.path().join("connectors");
    std::fs::create_dir_all(&plugins).unwrap();
    for file in ["home-assistant.wasm", "home-assistant.json"] {
        std::fs::copy(from.join(file), plugins.join(file)).unwrap();
    }
    let env = [
        ("SPRITE_CONNECTORS", plugins.to_str().unwrap().to_string()),
        ("SPRITE_TEST_PLAIN_CONNECTIONS", "1".to_string()),
    ];
    let sprite = BoxProc::start_with(SPRITED, &dir.path().join("data"), &env).await;
    let phone = Phone::claim(sprite.addr, &sprite.claim_link(), "Noor").await;
    let (status, info) = phone.send("PUT", "/v1/model", Some(json!({ "key": key }))).await;
    assert_eq!(status, 200, "{info}");
    // As the app does when it connects.
    let zone = json!({ "utc_offset_min": chrono::Local::now().offset().local_minus_utc() / 60 });
    assert_eq!(phone.send("PUT", "/v1/zone", Some(zone)).await.0, 200);
    let home = json!({ "connector": "home-assistant", "settings": { "address": format!("http://{addr}"), "token": "a-token" } });
    let _: SourceInfo = phone.post("/v1/sources", home).await;
    let mut out = format!("\n######## {name}\n");
    for line in lines {
        let began = std::time::Instant::now();
        let _: Chat = phone.post("/v1/chat", json!({ "text": line })).await;
        let mut last = ChatMessage::default();
        for _ in 0..360 {
            last = phone.get::<Chat>("/v1/chat").await.messages.last().unwrap().clone();
            if last.from == "sprite" && last.state != "thinking" {
                break;
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        out += &format!(
            "\nTHEY: {line}\nSPRITE ({:.0}s, {} {:?}): {}\n",
            began.elapsed().as_secs_f32(),
            last.state,
            last.steps,
            last.text
        );
    }
    let calls: Vec<ModelCall> = phone.get("/v1/model/calls?limit=1000").await;
    for c in calls.iter().rev().filter(|c| c.task == "check") {
        let full: ModelCallFull = phone.get(&format!("/v1/model/calls/{}", c.id)).await;
        let blocks: Vec<Value> = serde_json::from_str(&full.answer).unwrap_or_default();
        let said: Vec<&str> = blocks.iter().filter_map(|b| b["text"].as_str().filter(|_| b["type"] == "text")).collect();
        out += &format!("CHECK {}ms: {} {}\n", c.took_ms, said.join(" "), c.error);
    }
    for c in calls.iter().rev().filter(|c| c.task == "chat") {
        let full: ModelCallFull = phone.get(&format!("/v1/model/calls/{}", c.id)).await;
        for b in serde_json::from_str::<Vec<Value>>(&full.answer).unwrap_or_default() {
            if b["type"] == "tool_use"
                && b["name"]
                    .as_str()
                    .is_some_and(|n| n.starts_with("workflow_") || n.contains("control") || n == "lesson_keep")
            {
                out += &format!("ASKED {} {} {}\n", c.at, b["name"], b["input"]);
            }
        }
    }
    for c in calls.iter().filter(|c| !c.ok) {
        out += &format!("FAILED {} {}: {}\n", c.task, c.step, c.error);
    }
    let (sent, cached, came) = calls.iter().fold((0, 0, 0), |t, c| (t.0 + c.tokens_in, t.1 + c.cached, t.2 + c.tokens_out));
    out += &format!("TOKENS in {sent} cached {cached} out {came}, {} calls\n", calls.len());
    for w in phone.get::<Vec<WorkflowInfo>>("/v1/workflows").await {
        out += &format!("WORKFLOW on={} waits={} v{} {}\n", w.enabled, w.waiting, w.version, w.def);
        let whole: Value = phone.get(&format!("/v1/workflows/{}", w.id)).await;
        out += &format!("RUNS {}\n", whole["runs"]);
    }
    for t in phone.get::<Mind>("/v1/mind").await.told {
        out += &format!("GOES BY: {} ({})\n", t.text, t.why);
    }
    out += &format!("HOME: {:?}\n", called.lock().unwrap());
    out
}

/// What the check makes of real answers, for a person to read: three
/// things that went wrong for somebody, and a conversation where nothing
/// does. It costs model use.
///
/// ANTHROPIC_API_KEY=… cargo test -p sprited --test all learns::with_a_real -- --ignored --nocapture
#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn with_a_real_model() {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let key = std::env::var("ANTHROPIC_API_KEY").expect("ANTHROPIC_API_KEY");
    let at = |m: i64| (chrono::Local::now() + chrono::Duration::minutes(m)).format("%H:%M").to_string();
    let leave = format!("I have to leave at {}, make sure the car is warm by then", at(40));
    let late = format!("No, don't start it already! Only start it at {}, not earlier", at(35));
    let car = [leave.as_str(), late.as_str()];
    let yearly = [
        "Is there anything I should know about my Tidepool subscription? On Tuesday I got three mails from them within a minute: my subscription is active, an invoice for 96 euros for a year, and a receipt for 96 euros. The monthly bill of 9 euros is still open.",
        "You told me yesterday only that the 9 euro bill was still open, while you had those three mails. You could have seen that I went from monthly to yearly.",
        "Thanks. What did you take from that?",
    ];
    let blocked = ["What is the pressure of my boiler?", "How did you look that up, and why didn't it work?"];
    let usual = [
        "What is 17 times 23?",
        "Remind me to call the dentist tomorrow at ten",
        "Actually, make it eleven",
        "Switch on the hall light",
        "My train was late again, the railways are hopeless",
        "Thanks, that is all",
    ];
    // SPRITE_TRIAL=car has the first one three times over, and not the rest.
    if std::env::var("SPRITE_TRIAL").is_ok_and(|t| t == "car") {
        let (a, b, c) = tokio::join!(trial("car 1", &key, &car), trial("car 2", &key, &car), trial("car 3", &key, &car));
        println!("{a}{b}{c}");
        return;
    }
    let (a, b, c, d) = tokio::join!(
        trial("car", &key, &car),
        trial("yearly", &key, &yearly),
        trial("blocked", &key, &blocked),
        trial("usual", &key, &usual)
    );
    println!("{a}{b}{c}{d}");
}
