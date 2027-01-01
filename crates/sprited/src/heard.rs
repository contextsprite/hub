//! A model's answer read while it is still being written. The service
//! sends it in small events; the words are handed on as they come, so a
//! voice can start speaking before the answer is complete, and at the end
//! the whole answer stands in the same shape as one that came at once.

use serde_json::{Value, json};

/// Told each run of words of the answer as it arrives. Between two
/// requests of one answer it is told a blank line.
pub type Heard<'a> = &'a (dyn Fn(&str) + Send + Sync);

/// The events of one answer, put together as they come.
pub struct Gather {
    mistral: bool,
    /// What came since the last whole line.
    rest: Vec<u8>,
    /// Anthropic: the message as it started, then its blocks and the
    /// arguments of each tool use, still as text.
    message: Value,
    blocks: Vec<Value>,
    inputs: Vec<String>,
    /// Mistral: the words so far and the tool calls, arguments as text.
    text: String,
    calls: Vec<Value>,
    finish: Value,
    usage: Value,
    stop: Value,
    /// Whether any words were handed on.
    pub spoke: bool,
    finished: bool,
}

impl Gather {
    pub fn new(mistral: bool) -> Self {
        Gather {
            mistral,
            rest: Vec::new(),
            message: json!({}),
            blocks: Vec::new(),
            inputs: Vec::new(),
            text: String::new(),
            calls: Vec::new(),
            finish: Value::Null,
            usage: json!({}),
            stop: Value::Null,
            spoke: false,
            finished: false,
        }
    }

    /// Take the next bytes from the service, however they were cut.
    pub fn feed(&mut self, bytes: &[u8], heard: Heard<'_>) -> Result<(), String> {
        self.rest.extend_from_slice(bytes);
        while let Some(end) = self.rest.iter().position(|b| *b == b'\n') {
            let line: Vec<u8> = self.rest.drain(..=end).collect();
            let line = String::from_utf8_lossy(&line);
            let Some(data) = line.trim_end().strip_prefix("data:") else {
                continue;
            };
            let data = data.trim_start();
            if data == "[DONE]" {
                self.finished = true;
                continue;
            }
            let Ok(event) = serde_json::from_str::<Value>(data) else {
                continue;
            };
            if self.mistral {
                self.mistral_event(&event, heard)
            } else {
                self.event(&event, heard)?
            }
        }
        Ok(())
    }

    fn say(&mut self, words: &str, heard: Heard<'_>) {
        if !words.is_empty() {
            self.spoke = true;
            heard(words);
        }
    }

    fn event(&mut self, event: &Value, heard: Heard<'_>) -> Result<(), String> {
        let at = event["index"].as_u64().unwrap_or(0) as usize;
        match event["type"].as_str().unwrap_or("") {
            "message_start" => {
                self.message = event["message"].clone();
                self.usage = self.message["usage"].clone();
            }
            "content_block_start" => {
                while self.blocks.len() <= at {
                    self.blocks.push(Value::Null);
                    self.inputs.push(String::new());
                }
                self.blocks[at] = event["content_block"].clone();
            }
            "content_block_delta" if at < self.blocks.len() => {
                let delta = &event["delta"];
                let add = |block: &mut Value, field: &str, more: &str| {
                    let so_far = block[field].as_str().unwrap_or("").to_string();
                    block[field] = json!(so_far + more);
                };
                match delta["type"].as_str().unwrap_or("") {
                    "text_delta" => {
                        let words = delta["text"].as_str().unwrap_or("");
                        add(&mut self.blocks[at], "text", words);
                        self.say(words, heard);
                    }
                    "input_json_delta" => self.inputs[at].push_str(delta["partial_json"].as_str().unwrap_or("")),
                    "thinking_delta" => add(&mut self.blocks[at], "thinking", delta["thinking"].as_str().unwrap_or("")),
                    "signature_delta" => self.blocks[at]["signature"] = delta["signature"].clone(),
                    _ => {}
                }
            }
            "content_block_stop" if at < self.blocks.len() && self.blocks[at]["type"] == "tool_use" => {
                let input = &self.inputs[at];
                self.blocks[at]["input"] = if input.trim().is_empty() {
                    json!({})
                } else {
                    serde_json::from_str(input).map_err(|_| "the model's service sent a tool call that could not be read".to_string())?
                };
            }
            "message_delta" => {
                self.stop = event["delta"]["stop_reason"].clone();
                if let (Some(usage), Some(more)) = (self.usage.as_object_mut(), event["usage"].as_object()) {
                    usage.extend(more.clone());
                }
            }
            "message_stop" => self.finished = true,
            "error" => {
                return Err(match event["error"]["type"].as_str() {
                    Some("overloaded_error" | "api_error") => "the model's service is busy or down for now".to_string(),
                    _ => format!("the model's service answered: {}", event["error"]["message"].as_str().unwrap_or("an error")),
                });
            }
            _ => {}
        }
        Ok(())
    }

    fn mistral_event(&mut self, event: &Value, heard: Heard<'_>) {
        if event["usage"].is_object() {
            self.usage = event["usage"].clone();
        }
        let choice = &event["choices"][0];
        if !choice["finish_reason"].is_null() {
            self.finish = choice["finish_reason"].clone();
        }
        let words = crate::model::words(&choice["delta"]["content"]);
        self.text.push_str(&words);
        self.say(&words, heard);
        for call in choice["delta"]["tool_calls"].as_array().into_iter().flatten() {
            // Which call this belongs to: the one it numbers, else the one
            // with its id, else a new one; more arguments alone go to the last.
            let id = call["id"].as_str().unwrap_or("");
            let at = match call["index"].as_u64() {
                Some(at) => at as usize,
                None if id.is_empty() => self.calls.len().saturating_sub(1),
                None => self.calls.iter().position(|c| c["id"] == id).unwrap_or(self.calls.len()),
            };
            while self.calls.len() <= at {
                self.calls
                    .push(json!({ "id": "", "type": "function", "function": { "name": "", "arguments": "" } }));
            }
            let kept = &mut self.calls[at];
            if let Some(id) = call["id"].as_str().filter(|id| !id.is_empty()) {
                kept["id"] = json!(id);
            }
            if let Some(name) = call["function"]["name"].as_str().filter(|n| !n.is_empty()) {
                kept["function"]["name"] = json!(name);
            }
            let more = match &call["function"]["arguments"] {
                Value::String(text) => text.clone(),
                Value::Object(_) => call["function"]["arguments"].to_string(),
                _ => String::new(),
            };
            let so_far = kept["function"]["arguments"].as_str().unwrap_or("").to_string();
            kept["function"]["arguments"] = json!(so_far + &more);
        }
    }

    /// The whole answer, as a Messages answer. An answer that stopped
    /// before its end is no answer: a tool call in it may be half there.
    pub fn done(mut self) -> Result<Value, String> {
        if !self.finished {
            return Err("the model's service stopped in the middle of its answer".into());
        }
        if self.mistral {
            let calls = if self.calls.is_empty() { Value::Null } else { json!(self.calls) };
            return Ok(crate::model::from_mistral(&json!({
                "choices": [{ "finish_reason": self.finish, "message": { "content": self.text, "tool_calls": calls } }],
                "usage": self.usage,
            })));
        }
        self.blocks.retain(|b| !b.is_null());
        self.message["content"] = json!(self.blocks);
        self.message["stop_reason"] = self.stop;
        self.message["usage"] = self.usage;
        Ok(self.message)
    }
}

/// Read an answer that comes in events to its end.
pub async fn gather(mut answer: reqwest::Response, mistral: bool, heard: Heard<'_>) -> Result<Value, (u16, String)> {
    let mut all = Gather::new(mistral);
    // Once words were spoken, asking again would say them twice: 0 is not tried again.
    let status = |all: &Gather| if all.spoke { 0 } else { 529 };
    loop {
        match answer.chunk().await {
            Ok(Some(bytes)) => {
                if let Err(why) = all.feed(&bytes, heard) {
                    return Err((status(&all), why));
                }
            }
            Ok(None) => break,
            Err(_) => return Err((status(&all), "the model's service stopped in the middle of its answer".into())),
        }
    }
    let code = status(&all);
    all.done().map_err(|why| (code, why))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    /// Feed a text in pieces of `size` bytes, which cuts lines and letters anywhere.
    fn fed(mistral: bool, events: &str, size: usize) -> (Result<Value, String>, String) {
        let said = Mutex::new(String::new());
        let heard = |words: &str| said.lock().unwrap().push_str(words);
        let mut all = Gather::new(mistral);
        for piece in events.as_bytes().chunks(size) {
            if let Err(why) = all.feed(piece, &heard) {
                return (Err(why), said.into_inner().unwrap());
            }
        }
        (all.done(), said.into_inner().unwrap())
    }

    const ANTHROPIC: &str = concat!(
        "event: message_start\n",
        "data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\",\"model\":\"claude-haiku-5-5\",\"role\":\"assistant\",\"content\":[],\"stop_reason\":null,\"usage\":{\"input_tokens\":12,\"cache_read_input_tokens\":5,\"output_tokens\":1}}}\n\n",
        "event: ping\ndata: {\"type\":\"ping\"}\n\n",
        "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"thinking\",\"thinking\":\"\",\"signature\":\"\"}}\n\n",
        "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"Hm.\"}}\n\n",
        "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"signature_delta\",\"signature\":\"sig\"}}\n\n",
        "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
        "data: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
        "data: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"text_delta\",\"text\":\"Let me look — \"}}\r\n\r\n",
        "data: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"text_delta\",\"text\":\"één moment.\"}}\n\n",
        "data: {\"type\":\"content_block_stop\",\"index\":1}\n\n",
        "data: {\"type\":\"content_block_start\",\"index\":2,\"content_block\":{\"type\":\"tool_use\",\"id\":\"use_1\",\"name\":\"search\",\"input\":{}}}\n\n",
        "data: {\"type\":\"content_block_delta\",\"index\":2,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"query\\\": \\\"An\"}}\n\n",
        "data: {\"type\":\"content_block_delta\",\"index\":2,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"na\\\"}\"}}\n\n",
        "data: {\"type\":\"content_block_stop\",\"index\":2}\n\n",
        "data: {\"type\":\"content_block_start\",\"index\":3,\"content_block\":{\"type\":\"tool_use\",\"id\":\"use_2\",\"name\":\"sources\",\"input\":{}}}\n\n",
        "data: {\"type\":\"content_block_stop\",\"index\":3}\n\n",
        "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\"},\"usage\":{\"output_tokens\":31}}\n\n",
        "data: {\"type\":\"message_stop\"}\n\n",
    );

    #[test]
    fn an_answer_in_events_reads_the_same_as_one_that_came_at_once() {
        for size in [1, 7, 4096] {
            let (answer, said) = fed(false, ANTHROPIC, size);
            let answer = answer.unwrap();
            assert_eq!(said, "Let me look — één moment.");
            assert_eq!(answer["model"], "claude-haiku-5-5");
            assert_eq!(answer["stop_reason"], "tool_use");
            assert_eq!(
                answer["content"],
                json!([
                    { "type": "thinking", "thinking": "Hm.", "signature": "sig" },
                    { "type": "text", "text": "Let me look — één moment." },
                    { "type": "tool_use", "id": "use_1", "name": "search", "input": { "query": "Anna" } },
                    { "type": "tool_use", "id": "use_2", "name": "sources", "input": {} },
                ])
            );
            assert_eq!(
                answer["usage"],
                json!({ "input_tokens": 12, "cache_read_input_tokens": 5, "output_tokens": 31 })
            );
        }
    }

    #[test]
    fn an_answer_that_stops_early_or_fails_is_no_answer() {
        let cut = ANTHROPIC.split("data: {\"type\":\"message_delta\"").next().unwrap();
        let (answer, said) = fed(false, cut, 50);
        assert!(answer.unwrap_err().contains("stopped in the middle"));
        assert_eq!(said, "Let me look — één moment.");

        let down = "data: {\"type\":\"error\",\"error\":{\"type\":\"overloaded_error\",\"message\":\"Overloaded\"}}\n\n";
        assert!(fed(false, down, 50).0.unwrap_err().contains("busy or down"));

        let broken = ANTHROPIC.replace("na\\\"}\"}}", "na\"}}");
        assert!(fed(false, &broken, 50).0.unwrap_err().contains("could not be read"));
    }

    #[test]
    fn mistral_answers_in_events_too() {
        let events = concat!(
            "data: {\"model\":\"mistral-5-flash\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"\"},\"finish_reason\":null}]}\n\n",
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"Yes, \"},\"finish_reason\":null}]}\n\n",
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":[{\"type\":\"text\",\"text\":\"one.\"}]},\"finish_reason\":null}]}\n\n",
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"\"},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":7,\"completion_tokens\":3}}\n\n",
            "data: [DONE]\n\n",
        );
        for size in [1, 4096] {
            let (answer, said) = fed(true, events, size);
            let answer = answer.unwrap();
            assert_eq!(said, "Yes, one.");
            assert_eq!(answer["content"], json!([{ "type": "text", "text": "Yes, one." }]));
            assert_eq!(answer["stop_reason"], "end_turn");
            assert_eq!(answer["usage"], json!({ "input_tokens": 7, "output_tokens": 3 }));
        }

        // A tool call, whole in one event or its arguments in parts.
        let calls = concat!(
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"\",\"tool_calls\":[{\"index\":0,\"id\":\"D681PevKs\",\"function\":{\"name\":\"get\",\"arguments\":\"{\\\"id\\\": \"}}]},\"finish_reason\":null}]}\n\n",
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"\\\"m1\\\"}\"}},{\"id\":\"second\",\"function\":{\"name\":\"sources\",\"arguments\":\"{}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\n",
            "data: [DONE]\n\n",
        );
        let (answer, said) = fed(true, calls, 13);
        let answer = answer.unwrap();
        assert_eq!(said, "");
        assert_eq!(answer["stop_reason"], "tool_use");
        assert_eq!(
            answer["content"],
            json!([
                { "type": "tool_use", "id": "D681PevKs", "name": "get", "input": { "id": "m1" } },
                { "type": "tool_use", "id": "second", "name": "sources", "input": {} },
            ])
        );
        assert!(fed(true, calls.trim_end().trim_end_matches("data: [DONE]"), 13).0.is_err());
    }

    #[tokio::test]
    async fn an_answer_is_heard_over_the_wire_while_it_comes() {
        use axum::{Router, routing::post};
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let app = Router::new().route("/v1/messages", post(|| async { ([("content-type", "text/event-stream")], ANTHROPIC) }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let at = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let answer = reqwest::Client::new().post(format!("http://{at}/v1/messages")).send().await.unwrap();
        let said = Mutex::new(String::new());
        let heard = |words: &str| said.lock().unwrap().push_str(words);
        let answer = gather(answer, false, &heard).await.unwrap();
        assert_eq!(answer["stop_reason"], "tool_use");
        assert_eq!(said.into_inner().unwrap(), "Let me look — één moment.");
    }
}
