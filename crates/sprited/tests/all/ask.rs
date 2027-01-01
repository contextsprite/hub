//! Asking the box a question: with a model key, the box's model looks
//! things up with reading tools and answers in a sentence; what it was
//! sent is in the access log. Without a key the box says what is
//! missing. The model is a stand-in.

use std::sync::{Arc, Mutex};

use axum::{Json, Router, extract::State, routing::get, routing::post};
use serde_json::{Value, json};
use sprite_proto::*;
use sprite_testkit::*;

const SPRITED: &str = env!("CARGO_BIN_EXE_sprited");

type Asked = Arc<Mutex<Vec<Value>>>;

/// A model that first asks for `schema`, then answers from what came back.
async fn model(asked: Asked) -> std::net::SocketAddr {
    let app = Router::new()
        .route("/v1/models/{id}", get(|| async { Json(json!({ "id": "a-model" })) }))
        .route(
            "/v1/messages",
            post(|State(asked): State<Asked>, Json(body): Json<Value>| async move {
                if !names_a_conversation(&body) {
                    asked.lock().unwrap().push(body.clone());
                }
                let turns = body["messages"].as_array().map_or(0, Vec::len);
                if turns == 1 {
                    return Json(json!({ "usage": { "input_tokens": 20, "output_tokens": 7, "cache_creation_input_tokens": 10, "cache_read_input_tokens": 100 }, "stop_reason": "tool_use", "content": [{ "type": "tool_use", "id": "use_1", "name": "schema", "input": {} }] }));
                }
                let back = body["messages"][2]["content"][0]["content"].as_str().unwrap_or("");
                let said = if body["system"].as_str().unwrap_or("").contains("filling in a form") {
                    "- IBAN, joint account | NL00BANK0123456789\nPolicy number, car | `P-4471`\nIBAN again | NL00BANK0123456789\nI found two."
                } else if back.contains("\"note\"") {
                    "You have no notes yet."
                } else {
                    "I could not look."
                };
                Json(json!({ "usage": { "input_tokens": 20, "output_tokens": 7, "cache_creation_input_tokens": 10, "cache_read_input_tokens": 100 }, "stop_reason": "end_turn", "content": [{ "type": "text", "text": said }] }))
            }),
        )
        .with_state(asked);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    addr
}

#[tokio::test(flavor = "multi_thread")]
async fn a_question_is_answered_from_what_the_box_holds() {
    let dir = tempfile::tempdir().unwrap();
    let asked: Asked = Default::default();
    let addr = model(asked.clone()).await;
    let env = [("SPRITE_MODEL_URL", format!("http://{addr}"))];
    let sprite = BoxProc::start_with(SPRITED, &dir.path().join("data"), &env).await;
    let phone = Phone::claim(sprite.addr, &sprite.claim_link(), "Noor").await;

    // No key: nothing is asked, and the answer says what is missing.
    let (status, said) = phone.send("POST", "/v1/ask", Some(json!({ "question": "How many notes do I have?" }))).await;
    assert_eq!(status, 400);
    assert!(said.to_string().contains("no model key"), "{said}");
    assert!(asked.lock().unwrap().is_empty());

    assert_eq!(phone.send("PUT", "/v1/model", Some(json!({ "key": "a-key" }))).await.0, 200);
    let answer: Answer = phone.post("/v1/ask", json!({ "question": "How many notes do I have?" })).await;
    assert_eq!(answer.answer, "You have no notes yet.");

    // The model was offered reading tools only, and got the tool's answer.
    let bodies = asked.lock().unwrap().clone();
    assert_eq!(bodies.len(), 2);
    let names: Vec<&str> = bodies[0]["tools"].as_array().unwrap().iter().filter_map(|t| t["name"].as_str()).collect();
    assert_eq!(names, ["schema", "search", "get", "sources"]);
    assert_eq!(bodies[1]["messages"][2]["content"][0]["tool_use_id"], "use_1");

    // The question and what the tool gave are in the log, word for word.
    let log: Vec<AccessEntry> = phone.get("/v1/access_log").await;
    let tools: Vec<&str> = log.iter().map(|e| e.tool.as_str()).collect();
    assert!(tools.contains(&"ask") && tools.contains(&"ask:schema"), "{tools:?}");
    let entry = log.iter().find(|e| e.tool == "ask").unwrap();
    let sent: AccessSent = phone.get(&format!("/v1/access_log/{}", entry.id)).await;
    assert!(sent.sent.ends_with("How many notes do I have?"), "{}", sent.sent);

    // How each request to the model went is kept, with its answer, and the day's use adds them up.
    let calls: Vec<ModelCall> = phone.get("/v1/model/calls?task=ask").await;
    assert_eq!(calls.len(), 2);
    let (last, first) = (&calls[0], &calls[1]);
    assert_eq!((first.stop.as_str(), first.tools.as_slice()), ("tool_use", &["schema".to_string()][..]));
    assert_eq!((last.stop.as_str(), last.ok, last.model.as_str()), ("end_turn", true, "claude-opus-5-5"));
    assert_eq!((last.tokens_in, last.tokens_out, last.cached), (130, 7, 100));
    assert!(!first.run.is_empty() && first.run == last.run && last.sent_chars > 0);
    let full: ModelCallFull = phone.get(&format!("/v1/model/calls/{}", last.id)).await;
    assert!(full.request.is_none());
    assert!(full.answer.contains("You have no notes yet."), "{}", full.answer);
    let used: Vec<ModelUse> = phone.get("/v1/model/use").await;
    assert_eq!(used.len(), 1);
    assert_eq!(
        (used[0].task.as_str(), used[0].calls, used[0].failed, used[0].tokens_in, used[0].tokens_out),
        ("ask", 2, 0, 260, 14)
    );
    assert!(phone.get::<Vec<ModelCall>>("/v1/model/calls?task=chat").await.is_empty());

    // The box says what machine it runs on.
    let machine: Machine = phone.get("/v1/machine").await;
    assert!(machine.cores >= 1 && machine.memory_mb > 0 && machine.disk_mb > 0, "{machine:?}");

    // Asked from a form elsewhere, it answers with values to type in.
    let fill: FillAnswer = phone
        .post(
            "/v1/fill",
            json!({ "said": [{ "mine": false, "text": "Hello" }, { "mine": true, "text": "my iban" }, { "mine": false, "text": "Which?" }, { "mine": true, "text": "the joint one" }] }),
        )
        .await;
    assert_eq!(fill.say, "I found two.");
    assert_eq!(
        fill.values.iter().map(|v| (v.label.as_str(), v.value.as_str())).collect::<Vec<_>>(),
        [("IBAN, joint account", "NL00BANK0123456789"), ("Policy number, car", "P-4471")]
    );
    let sent = asked.lock().unwrap().last().cloned().unwrap();
    assert_eq!(sent["messages"][0], json!({ "role": "user", "content": "my iban" }));
    assert_eq!(sent["messages"].as_array().unwrap().len(), 3);
    assert_eq!(
        phone
            .send("POST", "/v1/fill", Some(json!({ "said": [{ "mine": false, "text": "Hi" }] })))
            .await
            .0,
        400
    );

    // An empty question is refused.
    assert_eq!(phone.send("POST", "/v1/ask", Some(json!({ "question": " " }))).await.0, 400);
}

#[tokio::test(flavor = "multi_thread")]
async fn measured_chat() {
    let app=Router::new().route("/v1/models/{id}",get(||async{Json(json!({"id":"a-model"}))}))
 .route("/v1/messages",post(|Json(body):Json<Value>|async move{
 if body["messages"].as_array().unwrap().len()==1{
 Json(json!({"stop_reason":"tool_use","content":[{"type":"tool_use","id":"use_1","name":"query","input":{"sql":"SELECT 'apples' AS fruit UNION ALL SELECT 'oranges'"}}]}))
 }else{
 Json(json!({"stop_reason":"end_turn","content":[{"type":"text","text":"- apples\n- oranges"}]}))
 }
 }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let dir = tempfile::tempdir().unwrap();
    let env = [("SPRITE_MODEL_URL", format!("http://{addr}")), ("SPRITE_MEASURE_REQUESTS", "1".into())];
    let sprite = BoxProc::start_with(SPRITED, &dir.path().join("data"), &env).await;
    let phone = Phone::claim(sprite.addr, &sprite.claim_link(), "Test").await;
    assert_eq!(phone.send("PUT", "/v1/model", Some(json!({"key":"a-key"}))).await.0, 200);
    assert!(!phone.get::<bool>("/v1/model/recording").await);
    assert_eq!(phone.send("PUT", "/v1/model/recording", Some(json!(true))).await.0, 200);
    assert!(phone.get::<bool>("/v1/model/recording").await);
    let _: Chat = phone.post("/v1/chat", json!({"text":"List fruit for NL91ABNA0417164300"})).await;
    for _ in 0..100 {
        let report: Value = phone.get("/v1/model/measurements?days=7").await;
        if report[0]["answers"] == 1 {
            let g = &report[0];
            assert_eq!(g["task"], "chat");
            assert_eq!(g["lookups"], 1, "{g}");
            assert_eq!(g["rows"], 2);
            assert_eq!(g["requests"], 2);
            assert_eq!(g["with_hits"], 2);
            // History sends the same question once per turn.
            assert_eq!(g["hits"]["iban"]["checksum"], 2);
            let calls: Vec<ModelCall> = phone.get("/v1/model/calls?task=chat").await;
            let full: ModelCallFull = phone.get(&format!("/v1/model/calls/{}", calls[1].id)).await;
            let req = full.request.unwrap();
            assert_eq!(req["counts"]["iban"]["checksum"], 1);
            let hit = req["hits"].as_array().unwrap().iter().find(|h| h["kind"] == "iban").unwrap();
            assert_eq!(
                &req["text"].as_str().unwrap()[hit["start"].as_u64().unwrap() as usize..hit["end"].as_u64().unwrap() as usize],
                "NL91ABNA0417164300"
            );
            assert_eq!(phone.send("PUT", "/v1/model/recording", Some(json!(false))).await.0, 200);
            assert!(!phone.get::<bool>("/v1/model/recording").await);
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    panic!("no measured answer");
}
