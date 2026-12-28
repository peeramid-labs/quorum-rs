//! Anthropic's Messages API, `POST /v1/messages`.
//!
//! A seat's request is held in the chat-completions shape; this strategy
//! sends it as a Messages request and reads the answer back into that shape.
//! The leading system messages become the top-level `system` blocks, every
//! other message becomes one Messages turn whose content is a list of blocks,
//! tool calls become `tool_use` blocks and tool results `tool_result` blocks.
//!
//! <https://platform.claude.com/docs/en/api/messages>

use super::{ChatStrategy, RequestOverrides};
use crate::agents::config::AgentConfig;
use crate::llms::{ProviderUsage, RequestConfig};
use crate::telemetry::LlmError;
use async_openai::types::CreateChatCompletionResponse;
use async_trait::async_trait;
use serde_json::{Value, json};

/// The API version every request names in its `anthropic-version` header.
///
/// <https://platform.claude.com/docs/en/api/versioning>
pub const DEFAULT_ANTHROPIC_VERSION: &str = "2026-10-21";

/// The output ceiling a request carries when the agent sets none. The
/// Messages API requires `max_tokens` and reads `0` as "write the prompt
/// cache and answer nothing".
pub const DEFAULT_MAX_OUTPUT_TOKENS: u32 = 16_384;

/// The headers of every Messages request beside authorisation.
const HEADERS: &[(&str, &str)] = &[("anthropic-version", DEFAULT_ANTHROPIC_VERSION)];

/// Sends a seat's request to Anthropic's Messages API. Selected by a
/// provider entry's `engine: anthropic`.
#[derive(Debug, Default)]
pub struct AnthropicMessagesStrategy;

#[async_trait]
impl ChatStrategy for AnthropicMessagesStrategy {
    async fn prepare_request(
        &self,
        agent: &AgentConfig,
        request: &RequestConfig,
        overrides: &RequestOverrides,
    ) -> Result<Value, LlmError> {
        let mut messages = request.messages.clone();
        llm_repair::pair_orphan_tool_calls(&mut messages);
        let wire = serde_json::to_value(&messages).map_err(|e| LlmError::Parse(e.into()))?;
        let (system, turns) = to_messages(wire.as_array().map(Vec::as_slice).unwrap_or_default());

        let max_tokens = overrides
            .max_tokens
            .filter(|n| *n > 0)
            .unwrap_or(DEFAULT_MAX_OUTPUT_TOKENS);
        let mut body = json!({
            "model": agent.model_name,
            "max_tokens": max_tokens,
            "messages": turns,
        });
        if !system.is_empty() {
            body["system"] = Value::Array(system);
        }
        if let Some(tools) = request.tools.as_ref().filter(|t| !t.is_empty()) {
            body["tools"] = tools.iter().map(to_tool).collect();
        }
        if let Some(choice) = &request.tool_choice {
            let choice = serde_json::to_value(choice).map_err(|e| LlmError::Parse(e.into()))?;
            body["tool_choice"] = to_tool_choice(&choice);
        }
        if let Some(effort) = &agent.reasoning_effort {
            body["output_config"] = json!({ "effort": effort });
        }
        if agent.json_mode {
            tracing::warn!(
                agent = %agent.name,
                "json_mode is not sent on the Messages API: it has no schema-free JSON mode"
            );
        }

        crate::dump_prompts::dump(
            &crate::dump_prompts::Meta {
                agent: &agent.name,
                round: None,
                phase: None,
            },
            "anthropic",
            "json",
            &serde_json::to_string_pretty(&body).unwrap_or_default(),
        );
        Ok(body)
    }

    async fn parse_response(
        &self,
        response_body: &str,
    ) -> Result<CreateChatCompletionResponse, LlmError> {
        let message: Value =
            serde_json::from_str(response_body).map_err(|e| LlmError::Parse(e.into()))?;
        serde_json::from_value(to_chat_completion(&message)).map_err(|e| LlmError::Parse(e.into()))
    }

    fn endpoint_suffix(&self) -> &str {
        "/messages"
    }

    fn supports_streaming(&self) -> bool {
        false
    }

    /// `cache_read_input_tokens` as cached reads and
    /// `cache_creation_input_tokens` as writes.
    fn provider_usage(&self, response: &Value) -> ProviderUsage {
        response
            .get("usage")
            .map(ProviderUsage::from_usage_value)
            .unwrap_or_default()
    }

    fn headers(&self) -> &[(&'static str, &'static str)] {
        HEADERS
    }

    /// Puts the top-level `cache_control` the route's rules added on the
    /// last block of the first user turn as well. The top-level marker
    /// caches through the request's last block, which the next request of a
    /// tool loop reads; the marker on the opening, the part every request
    /// of a seat repeats, is the entry the first request of a phase reads.
    /// Every request carries both on the same blocks, so no sent byte
    /// changes, and two breakpoints stay within the API's four.
    fn mark_cache_prefix(&self, body: &mut Value) {
        let Some(marker) = body.get("cache_control").cloned() else {
            return;
        };
        let opening = body["messages"]
            .as_array_mut()
            .and_then(|turns| turns.iter_mut().find(|t| t["role"] == "user"))
            .and_then(|turn| turn["content"].as_array_mut())
            .and_then(|blocks| blocks.last_mut());
        if let Some(block) = opening {
            block["cache_control"] = marker;
        }
    }
}

/// Splits chat-completions messages into the Messages API's `system` blocks
/// and its turns.
///
/// The system and developer messages ahead of the first other message are
/// the system blocks; one later in the conversation is sent as user text in
/// its place. Every message keeps its own turn, so a request that adds
/// messages adds turns and leaves the earlier ones byte for byte the same.
/// A message with no content is left out.
fn to_messages(messages: &[Value]) -> (Vec<Value>, Vec<Value>) {
    let opening = messages
        .iter()
        .take_while(|m| matches!(m["role"].as_str(), Some("system" | "developer")))
        .count();
    let system = messages[..opening]
        .iter()
        .flat_map(|m| text_blocks(&m["content"]))
        .collect();
    let turns = messages[opening..]
        .iter()
        .filter_map(|m| {
            let (role, content) = match m["role"].as_str()? {
                "assistant" => ("assistant", assistant_blocks(m)),
                "tool" => ("user", vec![tool_result(m)]),
                "user" => ("user", user_blocks(&m["content"])),
                "system" | "developer" => ("user", text_blocks(&m["content"])),
                _ => return None,
            };
            (!content.is_empty()).then(|| json!({ "role": role, "content": content }))
        })
        .collect();
    (system, turns)
}

fn text_blocks(content: &Value) -> Vec<Value> {
    match content {
        Value::String(text) => text_block(text).into_iter().collect(),
        Value::Array(parts) => parts
            .iter()
            .filter_map(|p| p["text"].as_str().or_else(|| p["refusal"].as_str()))
            .filter_map(text_block)
            .collect(),
        _ => Vec::new(),
    }
}

/// `None` for empty text, which the API refuses in a text block.
fn text_block(text: &str) -> Option<Value> {
    (!text.is_empty()).then(|| json!({ "type": "text", "text": text }))
}

/// A user message's content: its text, and its images by URL or as base64
/// data.
fn user_blocks(content: &Value) -> Vec<Value> {
    let Value::Array(parts) = content else {
        return text_blocks(content);
    };
    parts
        .iter()
        .filter_map(|part| match part["type"].as_str() {
            Some("image_url") => part["image_url"]["url"].as_str().map(image_block),
            _ => part["text"].as_str().and_then(text_block),
        })
        .collect()
}

fn image_block(url: &str) -> Value {
    let source = url
        .strip_prefix("data:")
        .and_then(|rest| rest.split_once(";base64,"))
        .map_or_else(
            || json!({ "type": "url", "url": url }),
            |(media_type, data)| json!({ "type": "base64", "media_type": media_type, "data": data }),
        );
    json!({ "type": "image", "source": source })
}

/// An assistant message's text, then one `tool_use` block per tool call.
/// Arguments that are not a JSON object are sent as an empty input, which
/// is the only input shape the API takes.
fn assistant_blocks(message: &Value) -> Vec<Value> {
    let mut blocks = text_blocks(&message["content"]);
    for call in message["tool_calls"].as_array().into_iter().flatten() {
        let parsed_arguments = call["function"]["arguments"]
            .as_str()
            .and_then(|arguments| serde_json::from_str::<Value>(arguments).ok())
            .filter(Value::is_object)
            .unwrap_or_else(|| json!({}));
        blocks.push(json!({
            "type": "tool_use",
            "id": call["id"],
            "name": call["function"]["name"],
            "input": parsed_arguments,
        }));
    }
    blocks
}

fn tool_result(message: &Value) -> Value {
    let content: String = match &message["content"] {
        Value::String(text) => text.clone(),
        Value::Array(parts) => parts.iter().filter_map(|p| p["text"].as_str()).collect(),
        _ => String::new(),
    };
    json!({
        "type": "tool_result",
        "tool_use_id": message["tool_call_id"],
        "content": content,
    })
}

fn to_tool(tool: &async_openai::types::ChatCompletionTool) -> Value {
    let function = &tool.function;
    let mut definition = json!({
        "name": function.name,
        "input_schema": function
            .parameters
            .clone()
            .unwrap_or_else(|| json!({ "type": "object", "properties": {} })),
    });
    if let Some(description) = &function.description {
        definition["description"] = json!(description);
    }
    if function.strict == Some(true) {
        definition["strict"] = json!(true);
    }
    definition
}

/// `none`, `auto`, `required` and a named function as the Messages API's
/// `none`, `auto`, `any` and `tool`.
fn to_tool_choice(choice: &Value) -> Value {
    match choice.as_str() {
        Some("required") => json!({ "type": "any" }),
        Some(kind) => json!({ "type": kind }),
        None => json!({ "type": "tool", "name": choice["function"]["name"] }),
    }
}

/// A Messages response in the chat-completions shape.
///
/// Text blocks join into the message content and `tool_use` blocks become
/// tool calls; thinking blocks are left out. `prompt_tokens` is every input
/// token of the request, the cached ones included: the API's `input_tokens`
/// counts only the tokens after the last cache breakpoint.
fn to_chat_completion(message: &Value) -> Value {
    let blocks = message["content"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    let text: String = blocks
        .iter()
        .filter(|b| b["type"] == "text")
        .filter_map(|b| b["text"].as_str())
        .collect();
    let tool_calls: Vec<Value> = blocks
        .iter()
        .filter(|b| b["type"] == "tool_use")
        .map(|b| {
            json!({
                "id": b["id"],
                "type": "function",
                "function": { "name": b["name"], "arguments": b["input"].to_string() },
            })
        })
        .collect();
    let finish_reason = match message["stop_reason"].as_str() {
        _ if !tool_calls.is_empty() => "tool_calls",
        Some("max_tokens" | "model_context_window_exceeded") => "length",
        Some("refusal" | "schema_enforcement_failed") => "content_filter",
        _ => "stop",
    };
    let mut reply = json!({ "role": "assistant", "content": (!text.is_empty()).then_some(text) });
    if !tool_calls.is_empty() {
        reply["tool_calls"] = Value::Array(tool_calls);
    }
    let usage = &message["usage"];
    let count = |field: &str| usage[field].as_u64().unwrap_or(0);
    let cached = count("cache_read_input_tokens");
    let prompt_tokens = count("input_tokens") + cached + count("cache_creation_input_tokens");
    let completion_tokens = count("output_tokens");
    json!({
        "id": message["id"].as_str().unwrap_or("message"),
        "object": "chat.completion",
        "created": 0,
        "model": message["model"].as_str().unwrap_or_default(),
        "choices": [{ "index": 0, "message": reply, "finish_reason": finish_reason }],
        "usage": {
            "prompt_tokens": prompt_tokens,
            "completion_tokens": completion_tokens,
            "total_tokens": prompt_tokens + completion_tokens,
            "prompt_tokens_details": { "cached_tokens": cached },
        },
    })
}

#[cfg(test)]
mod tests;
