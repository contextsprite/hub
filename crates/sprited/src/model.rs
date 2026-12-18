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
pub const MODELS: [&str; 3] = ["claude-opus-5-5", "claude-sonnet-5-5", "claude-haiku-5-5"];
const KEY: &str = "model_key";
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

/// Whether this person's box has a model key.
pub fn has(store: &Store) -> bool {
    store.meta(KEY).ok().flatten().is_some_and(|k| !k.is_empty())
}

fn name(store: &Store) -> String {
    let kept = store.meta(NAME).ok().flatten().unwrap_or_default();
    if MODELS.contains(&kept.as_str()) { kept } else { MODELS[0].to_string() }
}

/// What the model's service said went wrong, in words for the person.
fn said(status: u16, body: &Value) -> String {
    let detail = body["error"]["message"].as_str().unwrap_or("");
    match status {
        401 | 403 => "the model's service does not accept this key".to_string(),
        429 => "the model's service says this key has been used too much for now, or has no credit".to_string(),
        529 | 500..=504 => "the model's service is busy or down for now".to_string(),
        _ if detail.is_empty() => format!("the model's service answered {status}"),
        _ => format!("the model's service answered {status}: {detail}"),
    }
}

impl Hub {
    pub fn model_info(&self, store: &Store) -> ModelInfo {
        ModelInfo {
            set: has(store),
            model: name(store),
            models: MODELS.iter().map(|m| m.to_string()).collect(),
            link: "https://console.anthropic.com/settings/keys".into(),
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
            let answer = self
                .http
                .get(format!("{}/v1/models/{}", base(), name(store)))
                .header("x-api-key", key)
                .header("anthropic-version", VERSION)
                .timeout(Duration::from_secs(20))
                .send()
                .await
                .map_err(|_| "could not reach the model's service to try the key; nothing was kept".to_string())?;
            let status = answer.status().as_u16();
            if status != 200 {
                let body: Value = answer.json().await.unwrap_or_default();
                return Err(format!("{}; nothing was kept", said(status, &body)));
            }
            store.set_meta(KEY, key).map_err(|e| e.to_string())?;
            let _ = store.set_meta(TROUBLE, "");
        }
        self.bump();
        Ok(())
    }

    /// Forget the key. Workflows that need a model are switched off, as
    /// they could no longer do what they say.
    pub fn model_clear(&self, store: &Store) -> Result<()> {
        store.set_meta(KEY, "")?;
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
        let key = store.meta(KEY).ok().flatten().filter(|k| !k.is_empty()).ok_or("this box has no model key")?;
        body["model"] = json!(name(store));
        let result: std::result::Result<Value, String> = async {
            let answer = self
                .http
                .post(format!("{}/v1/messages", base()))
                .header("x-api-key", &key)
                .header("anthropic-version", VERSION)
                .timeout(Duration::from_secs(90))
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
            Ok(body)
        }
        .await;
        let _ = store.set_meta(TROUBLE, result.as_ref().err().map_or("", String::as_str));
        if let Ok(answer) = &result {
            let took = answer["usage"]["input_tokens"].as_u64().unwrap_or(0) + answer["usage"]["output_tokens"].as_u64().unwrap_or(0);
            let _ = store.set_meta(USED, &(used(store) + took).to_string());
        }
        result
    }

    /// The model this person's box asks, by its id.
    pub fn model_name(&self, store: &Store) -> String {
        name(store)
    }

    /// Ask the model one question and have its answer in the given shape.
    /// `by` says what asked, for the access log; what is sent is kept there.
    pub async fn model_ask(&self, store: &Store, by: &str, system: &str, prompt: &str, schema: &Value) -> std::result::Result<Value, String> {
        let key = store.meta(KEY).ok().flatten().filter(|k| !k.is_empty()).ok_or("this box has no model key")?;
        let model = name(store);
        let prompt: String = prompt.chars().take(MOST).collect();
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
