//! Claude through Anthropic's Messages API.
//!
//! ZeptoClaw 0.7's `ClaudeProvider` can't be used with current models: it
//! has no way to set `thinking`, and it fails to parse a response that
//! contains a `thinking` block (or any block type it doesn't know). Claude
//! Haiku 5.5 thinks by default, so a long enough task breaks it.
//!
//! This provider turns thinking off where the model allows it (Haiku 5.x),
//! which also keeps each step quick, and skips block types it doesn't use.

use async_trait::async_trait;
use serde_json::{json, Value};
use zeptoclaw::providers::{
    parse_provider_error, ChatOptions, LLMProvider, LLMResponse, LLMToolCall, ToolDefinition, Usage,
};
use zeptoclaw::session::{ContentPart, ImageSource, Message, Role};
use zeptoclaw::{Result as ZeptoResult, ZeptoError};

const API_VERSION: &str = "2023-06-01";
pub const DEFAULT_BASE_URL: &str = "https://api.anthropic.com";

pub struct AnthropicProvider {
    client: reqwest::Client,
    base_url: String,
    api_key: String,
}

impl AnthropicProvider {
    /// `base_url` without the `/v1/messages` path. `client` carries any
    /// extra default headers the host needs.
    pub fn new(api_key: &str, base_url: &str, client: reqwest::Client) -> Self {
        Self {
            client,
            base_url: base_url.trim_end_matches('/').to_string(),
            api_key: api_key.to_string(),
        }
    }
}

/// The `thinking` setting that turns thinking off for `model`, if the model
/// accepts one. Haiku 5.x accepts `disabled` at its default effort. Other
/// current models either reject `disabled` or think only when asked.
fn thinking_off(model: &str) -> Option<Value> {
    model
        .starts_with("claude-haiku-5")
        .then(|| json!({ "type": "disabled" }))
}

/// Build the request body.
pub fn request_body(
    model: &str,
    messages: Vec<Message>,
    tools: Vec<ToolDefinition>,
    options: &ChatOptions,
) -> Value {
    let (system, messages) = convert_messages(messages);
    let mut body = json!({
        "model": model,
        "max_tokens": options.max_tokens.unwrap_or(4096),
        "messages": messages,
    });
    if let Some(system) = system {
        body["system"] = json!(system);
    }
    if !tools.is_empty() {
        body["tools"] = tools
            .into_iter()
            .map(|t| {
                json!({
                    "name": t.name,
                    "description": t.description,
                    "input_schema": t.parameters,
                })
            })
            .collect();
    }
    if let Some(thinking) = thinking_off(model) {
        body["thinking"] = thinking;
    }
    if let Some(stop) = &options.stop {
        body["stop_sequences"] = json!(stop);
    }
    body
}

/// Messages API format: the system prompt goes in its own field, and
/// consecutive tool results are sent together in one user message.
fn convert_messages(messages: Vec<Message>) -> (Option<String>, Vec<Value>) {
    let mut system = None;
    let mut out: Vec<Value> = Vec::new();
    let mut results: Vec<Value> = Vec::new();

    fn flush(out: &mut Vec<Value>, results: &mut Vec<Value>) {
        if !results.is_empty() {
            out.push(json!({ "role": "user", "content": std::mem::take(results) }));
        }
    }

    for msg in messages {
        match msg.role {
            Role::System => system = Some(msg.content),
            Role::User => {
                flush(&mut out, &mut results);
                let content = if msg.has_images() {
                    let blocks: Vec<Value> = msg
                        .content_parts
                        .iter()
                        .filter_map(|p| match p {
                            ContentPart::Text { text } => {
                                Some(json!({ "type": "text", "text": text }))
                            }
                            ContentPart::Image {
                                source: ImageSource::Base64 { data },
                                media_type,
                            } => Some(json!({
                                "type": "image",
                                "source": { "type": "base64", "media_type": media_type, "data": data },
                            })),
                            ContentPart::Image { .. } => None,
                        })
                        .collect();
                    json!(blocks)
                } else {
                    json!(msg.content)
                };
                out.push(json!({ "role": "user", "content": content }));
            }
            Role::Assistant => {
                flush(&mut out, &mut results);
                let mut blocks = Vec::new();
                if !msg.content.is_empty() {
                    blocks.push(json!({ "type": "text", "text": msg.content }));
                }
                for tc in msg.tool_calls.unwrap_or_default() {
                    let input: Value = serde_json::from_str(&tc.arguments).unwrap_or(json!({}));
                    blocks.push(json!({
                        "type": "tool_use", "id": tc.id, "name": tc.name, "input": input,
                    }));
                }
                if !blocks.is_empty() {
                    out.push(json!({ "role": "assistant", "content": blocks }));
                }
            }
            Role::Tool => {
                if let Some(id) = msg.tool_call_id {
                    results.push(json!({
                        "type": "tool_result", "tool_use_id": id, "content": msg.content,
                    }));
                }
            }
        }
    }
    flush(&mut out, &mut results);
    (system, out)
}

/// Read a Messages API response. Keeps text and tool calls; skips every
/// other block type (thinking, server tools, anything newer).
pub fn parse_response(body: &Value) -> LLMResponse {
    let mut content = String::new();
    let mut tool_calls = Vec::new();
    for block in body["content"].as_array().into_iter().flatten() {
        match block["type"].as_str() {
            Some("text") => {
                if !content.is_empty() {
                    content.push('\n');
                }
                content.push_str(block["text"].as_str().unwrap_or_default());
            }
            Some("tool_use") => {
                let args = serde_json::to_string(&block["input"]).unwrap_or_else(|_| "{}".into());
                tool_calls.push(LLMToolCall::new(
                    block["id"].as_str().unwrap_or_default(),
                    block["name"].as_str().unwrap_or_default(),
                    &args,
                ));
            }
            _ => {}
        }
    }
    if body["stop_reason"] == "refusal" {
        tool_calls.clear();
        if content.is_empty() {
            content = "I can't help with that request.".into();
        }
    }
    let tokens = |k: &str| body["usage"][k].as_u64().unwrap_or(0) as u32;
    LLMResponse {
        content,
        tool_calls,
        usage: Some(Usage::new(tokens("input_tokens"), tokens("output_tokens"))),
    }
}

#[async_trait]
impl LLMProvider for AnthropicProvider {
    async fn chat(
        &self,
        messages: Vec<Message>,
        tools: Vec<ToolDefinition>,
        model: Option<&str>,
        options: ChatOptions,
    ) -> ZeptoResult<LLMResponse> {
        let model = model.unwrap_or(self.default_model());
        let body = request_body(model, messages, tools, &options);
        let response = self
            .client
            .post(format!("{}/v1/messages", self.base_url))
            .header("x-api-key", &self.api_key)
            .header("anthropic-version", API_VERSION)
            .json(&body)
            .send()
            .await
            .map_err(|e| ZeptoError::Provider(format!("Claude request failed: {e}")))?;
        let status = response.status();
        let text = response
            .text()
            .await
            .map_err(|e| ZeptoError::Provider(format!("Claude response read failed: {e}")))?;
        if !status.is_success() {
            let detail = serde_json::from_str::<Value>(&text)
                .ok()
                .and_then(|v| {
                    Some(format!(
                        "{} - {}",
                        v["error"]["type"].as_str()?,
                        v["error"]["message"].as_str()?
                    ))
                })
                .unwrap_or(text);
            return Err(ZeptoError::from(parse_provider_error(
                status.as_u16(),
                &format!("Claude API error: {detail}"),
            )));
        }
        let body: Value = serde_json::from_str(&text)
            .map_err(|e| ZeptoError::Provider(format!("Claude response was not JSON: {e}")))?;
        Ok(parse_response(&body))
    }

    fn default_model(&self) -> &str {
        super::agent::DEFAULT_CLAUDE_MODEL
    }

    fn name(&self) -> &str {
        "anthropic"
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use zeptoclaw::session::ToolCall;

    #[test]
    fn haiku_5_gets_thinking_off_and_others_do_not() {
        let opts = ChatOptions::new();
        let body = request_body("claude-haiku-5-5", vec![Message::user("hi")], vec![], &opts);
        assert_eq!(body["thinking"]["type"], "disabled");
        assert!(body.get("temperature").is_none());
        let body = request_body("claude-opus-5-5", vec![Message::user("hi")], vec![], &opts);
        assert!(body.get("thinking").is_none());
    }

    #[test]
    fn tool_results_in_a_row_go_in_one_user_message() {
        let mut assistant = Message::assistant("");
        assistant.tool_calls = Some(vec![
            ToolCall::new("a", "one", "{}"),
            ToolCall::new("b", "two", r#"{"x":1}"#),
        ]);
        let msgs = vec![
            Message::system("sys"),
            Message::user("go"),
            assistant,
            Message::tool_result("a", "ok1"),
            Message::tool_result("b", "ok2"),
        ];
        let body = request_body("claude-haiku-5-5", msgs, vec![], &ChatOptions::new());
        assert_eq!(body["system"], "sys");
        let m = body["messages"].as_array().unwrap();
        assert_eq!(m.len(), 3);
        assert_eq!(m[1]["content"].as_array().unwrap().len(), 2);
        assert_eq!(m[1]["content"][1]["input"]["x"], 1);
        assert_eq!(m[2]["role"], "user");
        assert_eq!(m[2]["content"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn unknown_blocks_are_skipped() {
        let body = json!({
            "content": [
                { "type": "thinking", "thinking": "", "signature": "x" },
                { "type": "text", "text": "Opening Safari." },
                { "type": "tool_use", "id": "t1", "name": "open_app", "input": { "name": "Safari" } },
                { "type": "something_new" }
            ],
            "stop_reason": "tool_use",
            "usage": { "input_tokens": 10, "output_tokens": 5 }
        });
        let r = parse_response(&body);
        assert_eq!(r.content, "Opening Safari.");
        assert_eq!(r.tool_calls.len(), 1);
        assert_eq!(r.tool_calls[0].name, "open_app");
        assert_eq!(r.usage.unwrap().prompt_tokens, 10);
    }

    #[test]
    fn a_refusal_runs_no_tools() {
        let body = json!({
            "content": [{ "type": "tool_use", "id": "t1", "name": "x", "input": {} }],
            "stop_reason": "refusal",
            "usage": { "input_tokens": 1, "output_tokens": 1 }
        });
        let r = parse_response(&body);
        assert!(r.tool_calls.is_empty());
        assert_eq!(r.content, "I can't help with that request.");
    }
}
