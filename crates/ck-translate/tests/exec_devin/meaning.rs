//! Fold Chat, Responses, Anthropic and Gemini output by meaning for fixture comparisons.

use serde_json::{Value, json};

/// The JSON values a client output carries: a whole body, or the `data:` payloads of SSE.
pub(super) fn values(raw: &str) -> Vec<Value> {
    if let Ok(v) = serde_json::from_str::<Value>(raw.trim()) {
        return vec![v];
    }
    raw.lines()
        .filter_map(|l| l.strip_prefix("data:"))
        .filter_map(|d| serde_json::from_str(d.trim()).ok())
        .collect()
}

/// Client output by meaning: text, reasoning, tool calls, finish, usage and model.
pub(super) fn meaning(values: &[Value]) -> Value {
    if let Some(response) = values.iter().rev().find_map(|value| {
        let response = value.get("response").unwrap_or(value);
        (response["object"] == "response" && matches!(response["status"].as_str(), Some("completed" | "incomplete")))
            .then_some(response)
    }) {
        return completed_response_meaning(response);
    }
    let mut meaning = ClientMeaning::default();
    for v in values {
        meaning.fold_chat(v);
        if v["type"] == "response.output_text.delta" {
            meaning.text.push_str(v["delta"].as_str().unwrap_or(""));
        }
        if v["type"] == "response.created" {
            meaning.model = v["response"]["model"].clone();
        }
        meaning.fold_anthropic(v);
        meaning.fold_gemini(v);
    }
    meaning.into_value()
}

fn completed_response_meaning(response: &Value) -> Value {
    let mut text = String::new();
    let mut reasoning = String::new();
    let mut tools = Vec::new();
    for item in response["output"].as_array().into_iter().flatten() {
        match item["type"].as_str() {
            Some("message") => {
                for part in item["content"].as_array().into_iter().flatten() {
                    text.push_str(part["text"].as_str().unwrap_or(""));
                }
            }
            Some("reasoning") => {
                for key in ["summary", "content"] {
                    for part in item[key].as_array().into_iter().flatten() {
                        reasoning.push_str(part["text"].as_str().unwrap_or(""));
                    }
                }
            }
            Some("function_call") => {
                let args = item["arguments"].as_str().unwrap_or("");
                tools.push(json!({"id": item["call_id"], "name": item["name"], "arguments": serde_json::from_str::<Value>(args).unwrap_or_else(|_| json!(args))}));
            }
            Some("custom_tool_call") => {
                tools.push(json!({"id": item["call_id"], "name": item["name"], "arguments": item["input"]}))
            }
            _ => {}
        }
    }
    json!({"text":text,"reasoning":reasoning,"tools":tools,"finish":response["status"],"usage":response["usage"],"model":response["model"]})
}

#[derive(Default)]
struct ClientMeaning {
    text: String,
    reasoning: String,
    tools: Vec<(String, String, String)>,
    finish: Value,
    usage: Value,
    model: Value,
}

impl ClientMeaning {
    fn tool(&mut self, id: Option<&str>, name: Option<&str>, args: &str, new: bool) {
        if new || self.tools.is_empty() {
            self.tools.push((
                id.unwrap_or_default().to_owned(),
                name.unwrap_or_default().to_owned(),
                String::new(),
            ));
        }
        let last = self.tools.last_mut().unwrap();
        if last.0.is_empty() {
            last.0 = id.unwrap_or_default().to_owned();
        }
        if last.1.is_empty() {
            last.1 = name.unwrap_or_default().to_owned();
        }
        last.2.push_str(args);
    }

    fn fold_chat(&mut self, v: &Value) {
        if let Some(choice) = v["choices"].get(0) {
            let part = if choice["message"].is_object() {
                &choice["message"]
            } else {
                &choice["delta"]
            };
            self.text.push_str(part["content"].as_str().unwrap_or(""));
            self.reasoning
                .push_str(part["reasoning_content"].as_str().unwrap_or(""));
            for call in part["tool_calls"].as_array().into_iter().flatten() {
                let f = &call["function"];
                let args = match &f["arguments"] {
                    Value::String(s) => s.clone(),
                    Value::Null => String::new(),
                    other => other.to_string(),
                };
                self.tool(call["id"].as_str(), f["name"].as_str(), &args, call["id"].is_string());
            }
            if !choice["finish_reason"].is_null() {
                self.finish = choice["finish_reason"].clone();
            }
        }
        if v["object"].as_str().is_some_and(|o| o.starts_with("chat.completion")) {
            self.model = v["model"].clone();
            if !v["usage"].is_null() {
                self.usage = v["usage"].clone();
            }
        }
    }

    fn fold_anthropic(&mut self, v: &Value) {
        match v["type"].as_str() {
            Some("message") => {
                self.model = v["model"].clone();
                self.finish = v["stop_reason"].clone();
                self.usage = v["usage"].clone();
                for block in v["content"].as_array().into_iter().flatten() {
                    match block["type"].as_str() {
                        Some("text") => self.text.push_str(block["text"].as_str().unwrap_or("")),
                        Some("thinking") => self.reasoning.push_str(block["thinking"].as_str().unwrap_or("")),
                        Some("tool_use") => self.tool(
                            block["id"].as_str(),
                            block["name"].as_str(),
                            &block["input"].to_string(),
                            true,
                        ),
                        _ => {}
                    }
                }
            }
            Some("message_start") => self.model = v["message"]["model"].clone(),
            Some("content_block_start") if v["content_block"]["type"] == "tool_use" => self.tool(
                v["content_block"]["id"].as_str(),
                v["content_block"]["name"].as_str(),
                "",
                true,
            ),
            Some("content_block_delta") => {
                let d = &v["delta"];
                self.text.push_str(d["text"].as_str().unwrap_or(""));
                self.reasoning.push_str(d["thinking"].as_str().unwrap_or(""));
                if let Some(args) = d["partial_json"].as_str() {
                    self.tool(None, None, args, false);
                }
            }
            Some("message_delta") => {
                self.finish = v["delta"]["stop_reason"].clone();
                self.usage = v["usage"].clone();
            }
            _ => {}
        }
    }

    fn fold_gemini(&mut self, v: &Value) {
        if let Some(candidate) = v["candidates"].get(0) {
            for part in candidate["content"]["parts"].as_array().into_iter().flatten() {
                let s = part["text"].as_str().unwrap_or("");
                if part["thought"] == true {
                    self.reasoning.push_str(s);
                } else {
                    self.text.push_str(s);
                }
                if let Some(call) = part["functionCall"].as_object() {
                    self.tool(
                        call.get("id").and_then(Value::as_str),
                        call.get("name").and_then(Value::as_str),
                        &call.get("args").map(Value::to_string).unwrap_or_default(),
                        true,
                    );
                }
            }
            if !candidate["finishReason"].is_null() {
                self.finish = candidate["finishReason"].clone();
            }
            if !v["modelVersion"].is_null() {
                self.model = v["modelVersion"].clone();
            }
            if !v["usageMetadata"].is_null() {
                self.usage = v["usageMetadata"].clone();
            }
        }
    }

    fn into_value(self) -> Value {
        let Self {
            text,
            reasoning,
            tools,
            finish,
            usage,
            model,
        } = self;
        // Arguments by JSON value where they parse (the pairs and the codec may space them apart).
        let tools: Vec<Value> = tools
            .into_iter()
            .map(|(id, name, args)| {
                let args = serde_json::from_str::<Value>(&args).unwrap_or(Value::String(args));
                json!({"id": id, "name": name, "arguments": args})
            })
            .collect();
        json!({"text": text, "reasoning": reasoning, "tools": tools, "finish": finish, "usage": usage, "model": model})
    }
}

/// The Go client output as JSON values: the buffered body, or the stream's frames.
pub(super) fn go_values(fx: &Value) -> Vec<Value> {
    let down = &fx["downstream"];
    if let Some(body) = down["body"].as_str().filter(|b| !b.is_empty()) {
        return values(body);
    }
    let chunks = if fx["request"]["source"] == "openai-response" {
        &down["frames"]
    } else {
        &down["chunks"]
    };
    chunks
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|c| values(c.as_str().unwrap()))
        .collect()
}
