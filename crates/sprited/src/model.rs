//! The model a person's box may ask, with a key of their own. Without a
//! key the box runs everything a plain check can; with one, a workflow
//! can also read things out of what comes in, and decide what a plain
//! check cannot. Everything sent to the model is kept, word for word, in
//! the person's access log.

use std::time::{Duration, Instant};

use anyhow::Result;
use serde_json::{Value, json};
use sprite_proto::{ModelInfo, ModelSet};

use crate::hub::Hub;
use crate::store::Store;

const API: &str = "https://api.anthropic.com";
const VERSION: &str = "2026-10-21";
/// The models a person can choose from; the first is the usual one.
pub const MODELS: [&str; 7] = [
    "claude-opus-5-5",
    "claude-sonnet-5-5",
    "claude-haiku-5-5",
    "mistral-5-flash",
    "mistral-5-nano",
    "mistral-large-latest",
    "mistral-small-latest",
];
const MISTRAL: &str = "https://api.mistral.ai";
const KEY: &str = "model_key";
const KEY_MISTRAL: &str = "model_key_mistral";
const NAME: &str = "model_name";
const TROUBLE: &str = "model_trouble";
const USED: &str = "model_tokens";

/// What a request to the model is for. It is kept with how the request
/// went, so it can be seen which kinds of work need which model.
#[derive(Debug, Clone, Copy, Default)]
pub struct Asked<'a> {
    /// `chat`, `ask`, `fill`, `round`, `browse`, `shape` or `workflow:<id>`.
    pub task: &'a str,
    /// For a workflow, which kind of question: `start`, `judge` or `think`.
    pub step: &'a str,
    /// The same for all requests of one answer, one browser task or one run.
    pub run: &'a str,
}

/// A name for the requests that belong together, made new each time.
pub fn run_name() -> String {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    format!("{:x}-{:x}", crate::now(), NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed))
}

/// Keep how one request went. `answer` is what the service gave, in the
/// shape of a Messages answer; `unusable` says why an answer that came
/// could still not be used.
#[allow(clippy::too_many_arguments)]
fn record(
    store: &Store,
    asked: &Asked<'_>,
    model: &str,
    began: Instant,
    sent: usize,
    request: Value,
    again: bool,
    answer: &std::result::Result<Value, String>,
    unusable: Option<&str>,
) {
    let none = Value::Null;
    let body = answer.as_ref().unwrap_or(&none);
    let count = |name: &str| body["usage"][name].as_u64().unwrap_or(0);
    let cached = count("cache_read_input_tokens");
    let answered = body["model"].as_str().unwrap_or(model);
    let call = sprite_proto::ModelCall {
        id: 0,
        at: crate::now(),
        task: asked.task.to_string(),
        step: asked.step.to_string(),
        run: asked.run.to_string(),
        model: answered.to_string(),
        maker: if mistral(answered) { "Mistral" } else { "Anthropic" }.to_string(),
        tokens_in: count("input_tokens") + count("cache_creation_input_tokens") + cached,
        tokens_out: count("output_tokens"),
        cached,
        took_ms: began.elapsed().as_millis() as u64,
        stop: body["stop_reason"].as_str().unwrap_or("").to_string(),
        ok: answer.is_ok() && unusable.is_none(),
        error: unusable.or(answer.as_ref().err().map(String::as_str)).unwrap_or("").to_string(),
        tools: body["content"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|b| b["type"] == "tool_use")
            .filter_map(|b| b["name"].as_str().map(str::to_string))
            .collect(),
        again,
        sent_chars: sent as u64,
    };
    let said = if body["content"].is_null() {
        String::new()
    } else {
        body["content"].to_string()
    };
    let capture = crate::measurement::enabled(store).then(|| crate::measurement::Capture::new(request));
    let _ = store.model_call_add(&call, &said, capture);
}

/// Model tokens this box has used in conversations with tools, ever.
pub fn used(store: &Store) -> u64 {
    store.meta(USED).ok().flatten().and_then(|n| n.parse().ok()).unwrap_or(0)
}
/// How long to wait before a request is made again when the service was busy.
#[cfg(not(any(test, feature = "test-hooks")))]
const BUSY_WAITS: [Duration; 3] = [Duration::from_secs(2), Duration::from_secs(8), Duration::from_secs(20)];
#[cfg(any(test, feature = "test-hooks"))]
const BUSY_WAITS: [Duration; 0] = [];
/// The most of one question that is sent, in characters.
pub const MOST: usize = 60_000;

/// Where the model is asked. Tests point it at a stand-in.
fn base() -> String {
    std::env::var("SPRITE_MODEL_URL").ok().filter(|u| !u.is_empty()).unwrap_or(API.into())
}

/// Where Mistral's models are asked. Tests point it at a stand-in.
pub(crate) fn mistral_base() -> String {
    std::env::var("SPRITE_MISTRAL_URL").ok().filter(|u| !u.is_empty()).unwrap_or(MISTRAL.into())
}

/// Whether a model is one of Mistral's; the others are Anthropic's.
fn mistral(model: &str) -> bool {
    model.starts_with("mistral")
}

/// Where the key for a model's maker is kept.
fn key_of(model: &str) -> &'static str {
    if mistral(model) { KEY_MISTRAL } else { KEY }
}

/// The key for the model this box asks, if it has one.
fn key(store: &Store) -> Option<String> {
    store.meta(key_of(&name(store))).ok().flatten().filter(|k| !k.is_empty())
}

/// The key for one model's maker, if the box has it.
pub(crate) fn key_for(store: &Store, model: &str) -> Option<String> {
    store.meta(key_of(model)).ok().flatten().filter(|k| !k.is_empty())
}

/// Whether this is a model the box can ask now.
pub(crate) fn usable(store: &Store, model: &str) -> bool {
    MODELS.contains(&model) && key_for(store, model).is_some()
}

/// Whether this person's box has a key for the model it asks.
pub fn has(store: &Store) -> bool {
    key(store).is_some()
}

pub(crate) fn name(store: &Store) -> String {
    let kept = store.meta(NAME).ok().flatten().unwrap_or_default();
    if MODELS.contains(&kept.as_str()) { kept } else { MODELS[0].to_string() }
}

/// Whether asking the same again would end the same way.
pub fn settled(why: &str) -> bool {
    [
        "declined to answer",
        "cut short",
        "not in the shape",
        "no model key",
        "gave no answer",
        "could not be read",
    ]
    .iter()
    .any(|w| why.contains(w))
}

/// What the model's service said went wrong, in words for the person.
fn said(status: u16, body: &Value) -> String {
    let detail = body["error"]["message"]
        .as_str()
        .or(body["message"].as_str())
        .or(body["detail"].as_str())
        .unwrap_or("");
    match status {
        401 | 403 => "the model's service does not accept this key".to_string(),
        429 => "the model's service says this key has been used too much for now, or has no credit".to_string(),
        529 | 500..=504 => "the model's service is busy or down for now".to_string(),
        _ if detail.is_empty() => format!("the model's service answered {status}"),
        _ => format!("the model's service answered {status}: {detail}"),
    }
}

/// The text of a Mistral message's content: a string, or chunks of text.
pub(crate) fn words(content: &Value) -> String {
    match content {
        Value::String(text) => text.clone(),
        Value::Array(chunks) => chunks.iter().filter_map(|c| c["text"].as_str()).collect::<Vec<_>>().join(""),
        _ => String::new(),
    }
}

/// A Messages request, as the box writes them, as a request to Mistral's
/// chat completions: the system text first, tool uses as tool calls, and
/// each tool's answer as a message of its own.
pub fn to_mistral(body: &Value) -> Value {
    let mut messages = Vec::new();
    if let Some(system) = body["system"].as_str().filter(|s| !s.is_empty()) {
        messages.push(json!({ "role": "system", "content": system }));
    }
    // A tool's answer names the tool: the call it answers says which.
    let mut names: std::collections::HashMap<String, String> = Default::default();
    for message in body["messages"].as_array().into_iter().flatten() {
        let role = message["role"].as_str().unwrap_or("user");
        let Some(blocks) = message["content"].as_array() else {
            messages.push(json!({ "role": role, "content": message["content"].as_str().unwrap_or("") }));
            continue;
        };
        let text: Vec<&str> = blocks.iter().filter(|b| b["type"] == "text").filter_map(|b| b["text"].as_str()).collect();
        if role == "assistant" {
            let calls: Vec<Value> = blocks
                .iter()
                .filter(|b| b["type"] == "tool_use")
                .map(|b| {
                    let (id, name) = (b["id"].as_str().unwrap_or(""), b["name"].as_str().unwrap_or(""));
                    names.insert(id.to_string(), name.to_string());
                    json!({ "id": id, "type": "function", "function": { "name": name, "arguments": b["input"].to_string() } })
                })
                .collect();
            let mut said = json!({ "role": "assistant", "content": text.join("\n\n") });
            if !calls.is_empty() {
                said["tool_calls"] = json!(calls);
            }
            messages.push(said);
            continue;
        }
        for block in blocks.iter().filter(|b| b["type"] == "tool_result") {
            let id = block["tool_use_id"].as_str().unwrap_or("");
            let content = match &block["content"] {
                Value::String(text) => text.clone(),
                other => words(other),
            };
            messages.push(json!({ "role": "tool", "tool_call_id": id, "name": names.get(id).cloned().unwrap_or_default(), "content": content }));
        }
        // A photo goes along as a picture given in the message itself.
        let photos: Vec<Value> = blocks
            .iter()
            .filter(|b| b["type"] == "image")
            .map(|b| {
                let (media, data) = (b["source"]["media_type"].as_str().unwrap_or(""), b["source"]["data"].as_str().unwrap_or(""));
                json!({ "type": "image_url", "image_url": format!("data:{media};base64,{data}") })
            })
            .collect();
        if !photos.is_empty() {
            let mut content = vec![json!({ "type": "text", "text": text.join("\n\n") })];
            content.extend(photos);
            messages.push(json!({ "role": "user", "content": content }));
        } else if !text.is_empty() {
            messages.push(json!({ "role": "user", "content": text.join("\n\n") }));
        }
    }
    let tools: Vec<Value> = body["tools"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|t| json!({ "type": "function", "function": { "name": t["name"], "description": t["description"], "parameters": t["input_schema"] } }))
        .collect();
    let mut out = json!({ "model": body["model"], "max_tokens": body["max_tokens"], "messages": messages });
    // How long it thinks first, where that is asked for.
    if let Some(effort) = body["reasoning_effort"].as_str() {
        out["reasoning_effort"] = json!(effort);
    }
    if !tools.is_empty() {
        out["tools"] = json!(tools);
        // "Use no tools now" is said the same way to both makers.
        out["tool_choice"] = json!(match body["tool_choice"]["type"].as_str() {
            Some("none") => "none",
            Some("any") => "any",
            _ => "auto",
        });
    }
    out
}

/// The same request with its photos taken out, each leaving a line
/// that says so; none when it holds no photo. For a model that turns out
/// not to take pictures: it still answers the words.
pub fn without_photos(body: &Value) -> Option<Value> {
    let mut out = body.clone();
    let mut found = false;
    for message in out["messages"].as_array_mut().into_iter().flatten() {
        let Some(blocks) = message["content"].as_array_mut() else {
            continue;
        };
        let before = blocks.len();
        blocks.retain(|b| b["type"] != "image");
        if blocks.len() < before {
            found = true;
            blocks.push(json!({ "type": "text", "text": "[A photo came with this. The model in use could not be shown it: tell them so, and that another model, under Box, Model, can look at photos.]" }));
        }
    }
    found.then_some(out)
}

/// Mistral's answer in the shape of a Messages answer, which is what the
/// rest of the box reads.
pub fn from_mistral(answer: &Value) -> Value {
    let choice = &answer["choices"][0];
    let mut blocks = Vec::new();
    let text = words(&choice["message"]["content"]);
    if !text.trim().is_empty() {
        blocks.push(json!({ "type": "text", "text": text }));
    }
    let calls = choice["message"]["tool_calls"].as_array().cloned().unwrap_or_default();
    for call in &calls {
        let input = match &call["function"]["arguments"] {
            Value::String(text) => serde_json::from_str(text).unwrap_or_else(|_| json!({})),
            Value::Object(_) => call["function"]["arguments"].clone(),
            _ => json!({}),
        };
        blocks.push(json!({ "type": "tool_use", "id": call["id"], "name": call["function"]["name"], "input": input }));
    }
    let stop = if !calls.is_empty() {
        "tool_use"
    } else if choice["finish_reason"] == "length" {
        "max_tokens"
    } else {
        "end_turn"
    };
    json!({
        "content": blocks,
        "stop_reason": stop,
        "usage": { "input_tokens": answer["usage"]["prompt_tokens"], "output_tokens": answer["usage"]["completion_tokens"] },
    })
}

impl Hub {
    pub fn model_info(&self, store: &Store) -> ModelInfo {
        ModelInfo {
            set: has(store),
            model: name(store),
            models: MODELS.iter().map(|m| m.to_string()).collect(),
            link: if mistral(&name(store)) {
                "https://console.mistral.ai"
            } else {
                "https://console.anthropic.com/settings/keys"
            }
            .into(),
            maker: if mistral(&name(store)) { "Mistral" } else { "Anthropic" }.into(),
            makers: [("Anthropic", MODELS[0]), ("Mistral", "mistral-5-flash")]
                .iter()
                .map(|(maker, first)| sprite_proto::ModelMaker {
                    name: maker.to_string(),
                    first: first.to_string(),
                    set: store.meta(key_of(first)).ok().flatten().is_some_and(|k| !k.is_empty()),
                })
                .collect(),
            trouble: store.meta(TROUBLE).ok().flatten().unwrap_or_default(),
        }
    }

    /// Keep a key after trying it, or choose the model.
    pub async fn model_set(&self, store: &Store, set: &ModelSet) -> std::result::Result<(), String> {
        if let Some(model) = &set.model {
            if !MODELS.contains(&model.as_str()) {
                return Err(format!("choose one of {}", MODELS.join(", ")));
            }
            store.set_meta(NAME, model).map_err(|e| e.to_string())?;
        }
        if let Some(key) = &set.key {
            let key = key.trim();
            if key.is_empty() || key.len() > 400 || key.chars().any(char::is_whitespace) {
                return Err("paste the key as it was given, in one piece".into());
            }
            // Asking for the model's own description costs nothing and
            // shows whether the key is good.
            let model = name(store);
            let ask = if mistral(&model) {
                self.http.get(format!("{}/v1/models/{model}", mistral_base())).bearer_auth(key)
            } else {
                self.http
                    .get(format!("{}/v1/models/{model}", base()))
                    .header("x-api-key", key)
                    .header("anthropic-version", VERSION)
            };
            let answer = ask
                .timeout(Duration::from_secs(20))
                .send()
                .await
                .map_err(|_| "could not reach the model's service to try the key; nothing was kept".to_string())?;
            let status = answer.status().as_u16();
            if status != 200 {
                let body: Value = answer.json().await.unwrap_or_default();
                return Err(format!("{}; nothing was kept", said(status, &body)));
            }
            store.set_meta(key_of(&model), key).map_err(|e| e.to_string())?;
            let _ = store.set_meta(TROUBLE, "");
        }
        self.bump();
        Ok(())
    }

    /// Forget the key. Workflows that need a model are switched off, as
    /// they could no longer do what they say.
    pub fn model_clear(&self, store: &Store) -> Result<()> {
        store.set_meta(key_of(&name(store)), "")?;
        store.set_meta(TROUBLE, "")?;
        for info in store.workflows()?.into_iter().filter(|w| w.enabled) {
            let needs = serde_json::from_value::<sprite_flow::Workflow>(info.def.clone()).is_ok_and(|w| !w.needs_model().is_empty());
            if needs {
                self.workflow_change(
                    store,
                    &info.id,
                    &sprite_proto::WorkflowChange {
                        enabled: Some(false),
                        ..Default::default()
                    },
                )?;
            }
        }
        self.bump();
        Ok(())
    }

    /// One turn with the model, for a conversation that uses tools: the
    /// body is a Messages request without its model. Whoever calls keeps
    /// the log of what is sent; how the request went is kept here.
    pub async fn model_turn(&self, store: &Store, asked: &Asked<'_>, body: Value) -> std::result::Result<Value, String> {
        self.model_turn_heard(store, asked, body, None, None).await
    }

    /// The same turn, with its words handed to `heard` while the answer
    /// is still being written. What comes back is the whole answer.
    /// `with` names another model than the usual one, when the box can ask it.
    pub async fn model_turn_heard(
        &self,
        store: &Store,
        asked: &Asked<'_>,
        mut body: Value,
        heard: Option<crate::heard::Heard<'_>>,
        with: Option<&str>,
    ) -> std::result::Result<Value, String> {
        let model = with.filter(|m| usable(store, m)).map_or_else(|| name(store), str::to_string);
        let key = key_for(store, &model).ok_or("this box has no model key")?;
        body["model"] = json!(model);
        let began = Instant::now();
        let size = body.to_string().len();
        let mut result = self.turn_once(&key, &model, &body, heard).await;
        // A service that is busy for a moment does not end a long task.
        for wait in BUSY_WAITS {
            if !matches!(result, Err((429 | 500..=599, _))) {
                break;
            }
            tokio::time::sleep(wait).await;
            result = self.turn_once(&key, &model, &body, heard).await;
        }
        // A request the service will not take, with photos in it: the
        // model may be one that takes no pictures. Ask again without them.
        let mut again = false;
        if let (Err((400 | 413 | 422, _)), Some(plain)) = (&result, without_photos(&body)) {
            again = true;
            body = plain;
            result = self.turn_once(&key, &model, &body, heard).await;
        }
        let result = result.map_err(|(_, why)| why);
        record(
            store,
            asked,
            &model,
            began,
            size,
            if mistral(&model) { to_mistral(&body) } else { body },
            again,
            &result,
            None,
        );
        // A shape for the cloud is not worth telling the person about when it
        // fails, nor does one that came say that the answers do.
        if asked.task != "shape" {
            let _ = store.set_meta(TROUBLE, result.as_ref().err().map_or("", String::as_str));
        }
        if let Ok(answer) = &result {
            let took = answer["usage"]["input_tokens"].as_u64().unwrap_or(0) + answer["usage"]["output_tokens"].as_u64().unwrap_or(0);
            let _ = store.set_meta(USED, &(used(store) + took).to_string());
        }
        result
    }

    /// Send one request for a turn; an answer, or the service's status
    /// (0 when it could not be reached) and why not in words.
    async fn turn_once(&self, key: &str, model: &str, body: &Value, heard: Option<crate::heard::Heard<'_>>) -> std::result::Result<Value, (u16, String)> {
        let mut body = body.clone();
        if !mistral(model) {
            // Each step sends the whole task again; what was sent before is
            // read from the service's cache, at a fraction of the price.
            body["cache_control"] = json!({ "type": "ephemeral" });
        }
        let body = &body;
        let ask = if mistral(model) {
            let mut sent = to_mistral(body);
            if heard.is_some() {
                sent["stream"] = json!(true);
            }
            self.http.post(format!("{}/v1/chat/completions", mistral_base())).bearer_auth(key).json(&sent)
        } else {
            let mut sent = body.clone();
            if heard.is_some() {
                sent["stream"] = json!(true);
            }
            self.http
                .post(format!("{}/v1/messages", base()))
                .header("x-api-key", key)
                .header("anthropic-version", VERSION)
                .json(&sent)
        };
        let answer = ask
            .timeout(Duration::from_secs(300))
            .send()
            .await
            .map_err(|_| (0, "could not reach the model's service".to_string()))?;
        let status = answer.status().as_u16();
        if let (200, Some(heard)) = (status, heard) {
            return crate::heard::gather(answer, mistral(model), heard).await;
        }
        let body: Value = answer
            .json()
            .await
            .map_err(|_| (status, "the model's service sent something that is not an answer".to_string()))?;
        if status != 200 {
            return Err((status, said(status, &body)));
        }
        Ok(if mistral(model) { from_mistral(&body) } else { body })
    }

    /// The model this person's box asks, by its id.
    pub fn model_name(&self, store: &Store) -> String {
        name(store)
    }

    /// Ask the model one question and have its answer in the given shape.
    /// `asked` says what asks, for the access log, where what is sent is
    /// kept; how the request went is kept too.
    pub async fn model_ask(&self, store: &Store, asked: &Asked<'_>, system: &str, prompt: &str, schema: &Value) -> std::result::Result<Value, String> {
        let key = key(store).ok_or("this box has no model key")?;
        let model = name(store);
        let prompt: String = prompt.chars().take(MOST).collect();
        let sent = format!("{system}\n\n{prompt}");
        let mut request = Value::Null;
        let began = Instant::now();
        // The service's answer as a Messages answer, whoever made the model.
        let mut waits = BUSY_WAITS.iter();
        let answer: std::result::Result<Value, String> = loop {
            let got: std::result::Result<Value, (u16, String)> = async {
                let ask = if mistral(&model) {
                    request = json!({
                        "model": model,
                        "max_tokens": 16000,
                        "messages": [{ "role": "system", "content": system }, { "role": "user", "content": prompt }],
                        "response_format": { "type": "json_schema", "json_schema": { "name": "answer", "schema": schema, "strict": true } },
                    });
                    self.http
                        .post(format!("{}/v1/chat/completions", mistral_base()))
                        .bearer_auth(&key)
                        .json(&request)
                } else {
                    request = json!({
                        "model": model,
                        "max_tokens": 16000,
                        "system": system,
                        "messages": [{ "role": "user", "content": prompt }],
                        "output_config": { "effort": "low", "format": { "type": "json_schema", "schema": schema } },
                    });
                    let ask = self
                        .http
                        .post(format!("{}/v1/messages", base()))
                        .header("x-api-key", &key)
                        .header("anthropic-version", VERSION);
                    // Should the model decline, its service may ask another in the
                    // same call. The smallest model has no such fallback.
                    if model.contains("haiku") {
                        ask.json(&request)
                    } else {
                        request["fallbacks"] = json!("default");
                        ask.header("anthropic-beta", "server-side-fallback-2026-07-01").json(&request)
                    }
                };
                let answer = ask
                    .timeout(Duration::from_secs(150))
                    .send()
                    .await
                    .map_err(|_| (0, "could not reach the model's service".to_string()))?;
                let status = answer.status().as_u16();
                let body: Value = answer
                    .json()
                    .await
                    .map_err(|_| (status, "the model's service sent something that is not an answer".to_string()))?;
                if status != 200 {
                    return Err((status, said(status, &body)));
                }
                Ok(if mistral(&model) { from_mistral(&body) } else { body })
            }
            .await;
            match got {
                // A service that is busy for a moment is asked again.
                Err((429 | 500..=599, why)) => match waits.next() {
                    Some(wait) => tokio::time::sleep(*wait).await,
                    None => break Err(why),
                },
                other => break other.map_err(|(_, why)| why),
            }
        };
        let result = answer.clone().and_then(|body| {
            match body["stop_reason"].as_str() {
                Some("refusal") => return Err("the model declined to answer this".to_string()),
                Some("max_tokens") => return Err("the model's answer was cut short".into()),
                _ => {}
            }
            let text = body["content"]
                .as_array()
                .and_then(|blocks| blocks.iter().find(|b| b["type"] == "text"))
                .and_then(|b| b["text"].as_str())
                .ok_or("the model gave no answer")?;
            serde_json::from_str(text).map_err(|_| "the model's answer was not in the shape asked for".to_string())
        });
        record(
            store,
            asked,
            &model,
            began,
            sent.len(),
            request,
            false,
            &answer,
            result.as_ref().err().map(String::as_str),
        );
        let _ = store.log_access(
            "model",
            &model,
            asked.task,
            &prompt.chars().take(120).collect::<String>(),
            result.is_ok(),
            &sent,
        );
        let _ = store.set_meta(TROUBLE, result.as_ref().err().map_or("", String::as_str));
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recording_requires_each_person_to_opt_in() {
        // Set the box switch in a child so other tests keep their own environment.
        if std::env::var("SPRITE_MEASURE_REQUESTS").as_deref() != Ok("1") {
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .env("SPRITE_MEASURE_REQUESTS", "1")
                .arg("recording_requires_each_person_to_opt_in")
                .status()
                .unwrap();
            assert!(status.success());
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let first = Store::open(&dir.path().join("first.db"), &[1; 32], true).unwrap();
        let second = Store::open(&dir.path().join("second.db"), &[2; 32], true).unwrap();
        first.set_meta(crate::measurement::SETTING, "true").unwrap();
        let asked = Asked {
            task: "chat",
            step: "",
            run: "test",
        };
        for (store, opted_in) in [(&first, true), (&second, false)] {
            let request = json!({"messages":[{"role":"user","content":"test@example.org"}]});
            record(
                store,
                &asked,
                "test",
                Instant::now(),
                request.to_string().len(),
                request,
                false,
                &Ok(json!({})),
                None,
            );
            let call = store.model_call(store.model_call_latest()).unwrap().unwrap();
            assert_eq!(call.request.is_some(), opted_in);
        }
    }

    #[test]
    fn a_conversation_with_tools_goes_to_mistral_and_back() {
        let body = json!({
            "model": "mistral-large-latest", "max_tokens": 4000, "system": "You are the box.", "output_config": { "effort": "low" },
            "tools": [{ "name": "search", "description": "Search.", "input_schema": { "type": "object", "properties": { "query": { "type": "string" } } } }],
            "messages": [
                { "role": "user", "content": "Any mail from Anna?" },
                { "role": "assistant", "content": [{ "type": "text", "text": "Looking." }, { "type": "tool_use", "id": "abc123XYZ", "name": "search", "input": { "query": "Anna" } }] },
                { "role": "user", "content": [{ "type": "tool_result", "tool_use_id": "abc123XYZ", "content": "One: Lunch?" }] },
            ],
        });
        let sent = to_mistral(&body);
        assert_eq!(sent.get("output_config"), None);
        assert_eq!(sent["tools"][0]["function"]["parameters"]["properties"]["query"]["type"], "string");
        let roles: Vec<&str> = sent["messages"].as_array().unwrap().iter().map(|m| m["role"].as_str().unwrap()).collect();
        assert_eq!(roles, ["system", "user", "assistant", "tool"]);
        assert_eq!(sent["messages"][2]["tool_calls"][0]["function"]["arguments"], "{\"query\":\"Anna\"}");
        assert_eq!(
            sent["messages"][3],
            json!({ "role": "tool", "tool_call_id": "abc123XYZ", "name": "search", "content": "One: Lunch?" })
        );

        let back = from_mistral(&json!({
            "choices": [{ "finish_reason": "tool_calls", "message": { "role": "assistant", "content": "",
                "tool_calls": [{ "id": "D681PevKs", "type": "function", "function": { "name": "get", "arguments": "{\"id\": \"m1\"}" } }] } }],
            "usage": { "prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15 },
        }));
        assert_eq!(back["stop_reason"], "tool_use");
        assert_eq!(
            back["content"],
            json!([{ "type": "tool_use", "id": "D681PevKs", "name": "get", "input": { "id": "m1" } }])
        );
        assert_eq!(
            (back["usage"]["input_tokens"].as_u64(), back["usage"]["output_tokens"].as_u64()),
            (Some(10), Some(5))
        );
        // A photo goes to Mistral as a picture in the message; taken out, a line says so.
        let shown = json!({ "model": "mistral-small-latest", "max_tokens": 100, "messages": [{ "role": "user", "content": [
            { "type": "image", "source": { "type": "base64", "media_type": "image/jpeg", "data": "AAAA" } },
            { "type": "text", "text": "What is this?" },
        ] }] });
        assert_eq!(
            to_mistral(&shown)["messages"][0]["content"],
            json!([{ "type": "text", "text": "What is this?" }, { "type": "image_url", "image_url": "data:image/jpeg;base64,AAAA" }])
        );
        let plain = without_photos(&shown).unwrap();
        assert_eq!(plain["messages"][0]["content"].as_array().unwrap().len(), 2);
        assert!(!plain.to_string().contains("AAAA") && plain.to_string().contains("could not be shown it"));
        assert_eq!(without_photos(&body), None);

        let said = from_mistral(
            &json!({ "choices": [{ "finish_reason": "stop", "message": { "content": [{ "type": "text", "text": "Yes, one." }], "tool_calls": null } }] }),
        );
        assert_eq!(
            (said["stop_reason"].as_str(), said["content"][0]["text"].as_str()),
            (Some("end_turn"), Some("Yes, one."))
        );
    }
}
