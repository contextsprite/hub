//! The model a person's box may ask, with a key of their own. Without a
//! key the box runs everything a plain check can; with one, a workflow
//! can also read things out of what comes in, and decide what a plain
//! check cannot. Everything sent to the model is kept, word for word, in
//! the person's access log.

use std::time::Duration;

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

/// Model tokens this box has used in conversations with tools, ever.
pub fn used(store: &Store) -> u64 {
    store.meta(USED).ok().flatten().and_then(|n| n.parse().ok()).unwrap_or(0)
}
/// The most of one question that is sent, in characters.
pub const MOST: usize = 60_000;

/// Where the model is asked. Tests point it at a stand-in.
fn base() -> String {
    std::env::var("SPRITE_MODEL_URL").ok().filter(|u| !u.is_empty()).unwrap_or(API.into())
}

/// Where Mistral's models are asked. Tests point it at a stand-in.
fn mistral_base() -> String {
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

/// Whether this person's box has a key for the model it asks.
pub fn has(store: &Store) -> bool {
    key(store).is_some()
}

fn name(store: &Store) -> String {
    let kept = store.meta(NAME).ok().flatten().unwrap_or_default();
    if MODELS.contains(&kept.as_str()) { kept } else { MODELS[0].to_string() }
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
fn words(content: &Value) -> String {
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

#[cfg(test)]
mod tests {
    use super::*;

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
    /// the log of what is sent.
    pub async fn model_turn(&self, store: &Store, mut body: Value) -> std::result::Result<Value, String> {
        let key = key(store).ok_or("this box has no model key")?;
        let model = name(store);
        body["model"] = json!(model);
        let mut result = self.turn_once(&key, &model, &body).await;
        // A request the service will not take, with photos in it: the
        // model may be one that takes no pictures. Ask again without them.
        if let (Err((400 | 413 | 422, _)), Some(plain)) = (&result, without_photos(&body)) {
            result = self.turn_once(&key, &model, &plain).await;
        }
        let result = result.map_err(|(_, why)| why);
        let _ = store.set_meta(TROUBLE, result.as_ref().err().map_or("", String::as_str));
        if let Ok(answer) = &result {
            let took = answer["usage"]["input_tokens"].as_u64().unwrap_or(0) + answer["usage"]["output_tokens"].as_u64().unwrap_or(0);
            let _ = store.set_meta(USED, &(used(store) + took).to_string());
        }
        result
    }

    /// Send one request for a turn; an answer, or the service's status
    /// (0 when it could not be reached) and why not in words.
    async fn turn_once(&self, key: &str, model: &str, body: &Value) -> std::result::Result<Value, (u16, String)> {
        let ask = if mistral(model) {
            self.http
                .post(format!("{}/v1/chat/completions", mistral_base()))
                .bearer_auth(key)
                .json(&to_mistral(body))
        } else {
            self.http
                .post(format!("{}/v1/messages", base()))
                .header("x-api-key", key)
                .header("anthropic-version", VERSION)
                .json(body)
        };
        let answer = ask
            .timeout(Duration::from_secs(90))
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
        Ok(if mistral(model) { from_mistral(&body) } else { body })
    }

    /// The model this person's box asks, by its id.
    pub fn model_name(&self, store: &Store) -> String {
        name(store)
    }

    /// Ask the model one question and have its answer in the given shape.
    /// `by` says what asked, for the access log; what is sent is kept there.
    pub async fn model_ask(&self, store: &Store, by: &str, system: &str, prompt: &str, schema: &Value) -> std::result::Result<Value, String> {
        let key = key(store).ok_or("this box has no model key")?;
        let model = name(store);
        let prompt: String = prompt.chars().take(MOST).collect();
        if mistral(&model) {
            let body = json!({
                "model": model,
                "max_tokens": 16000,
                "messages": [{ "role": "system", "content": system }, { "role": "user", "content": prompt }],
                "response_format": { "type": "json_schema", "json_schema": { "name": "answer", "schema": schema, "strict": true } },
            });
            let result: std::result::Result<Value, String> = async {
                let answer = self
                    .http
                    .post(format!("{}/v1/chat/completions", mistral_base()))
                    .bearer_auth(&key)
                    .timeout(Duration::from_secs(150))
                    .json(&body)
                    .send()
                    .await
                    .map_err(|_| "could not reach the model's service".to_string())?;
                let status = answer.status().as_u16();
                let body: Value = answer
                    .json()
                    .await
                    .map_err(|_| "the model's service sent something that is not an answer".to_string())?;
                if status != 200 {
                    return Err(said(status, &body));
                }
                if body["choices"][0]["finish_reason"] == "length" {
                    return Err("the model's answer was cut short".into());
                }
                let text = words(&body["choices"][0]["message"]["content"]);
                if text.is_empty() {
                    return Err("the model gave no answer".into());
                }
                serde_json::from_str(&text).map_err(|_| "the model's answer was not in the shape asked for".to_string())
            }
            .await;
            let sent = format!("{system}\n\n{prompt}");
            let _ = store.log_access("model", &model, by, &prompt.chars().take(120).collect::<String>(), result.is_ok(), &sent);
            let _ = store.set_meta(TROUBLE, result.as_ref().err().map_or("", String::as_str));
            return result;
        }
        let mut body = json!({
            "model": model,
            "max_tokens": 16000,
            "system": system,
            "messages": [{ "role": "user", "content": prompt }],
            "output_config": { "effort": "low", "format": { "type": "json_schema", "schema": schema } },
        });
        // Should the model decline, its service may ask another in the same
        // call. The smallest model has no such fallback.
        let fallback = !model.contains("haiku");
        if fallback {
            body["fallbacks"] = json!("default");
        }
        let sent = format!("{system}\n\n{prompt}");
        let result: std::result::Result<Value, String> = async {
            let answer = self
                .http
                .post(format!("{}/v1/messages", base()))
                .header("x-api-key", &key)
                .header("anthropic-version", VERSION)
                .timeout(Duration::from_secs(150));
            let answer = if fallback {
                answer.header("anthropic-beta", "server-side-fallback-2026-07-01")
            } else {
                answer
            };
            let answer = answer.json(&body).send().await.map_err(|_| "could not reach the model's service".to_string())?;
            let status = answer.status().as_u16();
            let body: Value = answer
                .json()
                .await
                .map_err(|_| "the model's service sent something that is not an answer".to_string())?;
            if status != 200 {
                return Err(said(status, &body));
            }
            match body["stop_reason"].as_str() {
                Some("refusal") => return Err("the model declined to answer this".into()),
                Some("max_tokens") => return Err("the model's answer was cut short".into()),
                _ => {}
            }
            let text = body["content"]
                .as_array()
                .and_then(|blocks| blocks.iter().find(|b| b["type"] == "text"))
                .and_then(|b| b["text"].as_str())
                .ok_or("the model gave no answer")?;
            serde_json::from_str(text).map_err(|_| "the model's answer was not in the shape asked for".to_string())
        }
        .await;
        let _ = store.log_access("model", &model, by, &prompt.chars().take(120).collect::<String>(), result.is_ok(), &sent);
        let _ = store.set_meta(TROUBLE, result.as_ref().err().map_or("", String::as_str));
        result
    }
}
