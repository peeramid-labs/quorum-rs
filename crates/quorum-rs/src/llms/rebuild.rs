//! What reaches an agent of an answer from a provider with a record, whom a
//! customer may have named: the text, the calls to tools the request offered,
//! the finish reason and the token counts, each in a field made here. The
//! rest is left behind, and an answer of another form is a failure.

use std::collections::BTreeSet;

use async_openai::types::{
    ChatCompletionMessageToolCall, ChatCompletionResponseMessage, ChatCompletionToolType,
    CompletionTokensDetails, CompletionUsage, CreateChatCompletionResponse,
    CreateChatCompletionStreamResponse, PromptTokensDetails, Role,
};
use serde_json::Value;

use super::{LlmError, RequestConfig};
use crate::agents::AgentConfig;

/// Stands for the provider's id of an answer.
const ANSWER_ID: &str = "rebuilt";

const MAX_CALL_ID_CHARS: usize = 64;

/// An answer that is not in the form the client reads. It quotes nothing.
pub(super) fn unreadable() -> LlmError {
    LlmError::Parse("the answer has another form".into())
}

/// Fails when a whole answer has no `choices`. A dialect that makes an answer
/// of any JSON would pass it on as the model's text.
pub(super) fn check_form(body: &str) -> Result<(), LlmError> {
    let answer: Value = serde_json::from_str(body).map_err(|_| unreadable())?;
    let choices = answer.get("choices").is_some_and(Value::is_array);
    choices.then_some(()).ok_or_else(unreadable)
}

/// One event of a stream, or the failure of a stream that holds another.
///
/// Read as a whole answer is: a tool the provider marks as built in is a
/// function, and `error` is no finish reason of a part that has text.
pub(super) fn event(data: &str) -> Result<CreateChatCompletionStreamResponse, LlmError> {
    let mut event: Value = serde_json::from_str(data).map_err(|_| unreadable())?;
    super::drop_unknown_service_tier(&mut event);
    let choices = event.get_mut("choices").and_then(Value::as_array_mut);
    for choice in choices.into_iter().flatten() {
        let text = choice.pointer("/delta/content").and_then(Value::as_str);
        if choice["finish_reason"] == "error" && text.is_some_and(|text| !text.is_empty()) {
            choice["finish_reason"] = Value::Null;
        }
        let calls = choice.pointer_mut("/delta/tool_calls");
        for call in calls.and_then(Value::as_array_mut).into_iter().flatten() {
            if call["type"] == "builtin_function" {
                call["type"] = "function".into();
            }
        }
    }
    serde_json::from_value(event).map_err(|_| unreadable())
}

/// The tools an answer may call: the ones offered, and the ones its provider
/// was asked to run itself.
fn offered<'a>(agent: &'a AgentConfig, request: &'a RequestConfig) -> BTreeSet<&'a str> {
    let functions = request.tools.iter().flatten();
    let own = agent.provider_executed_tools.iter().map(String::as_str);
    functions
        .map(|t| t.function.name.as_str())
        .chain(own)
        .collect()
}

/// `answer` to `request`, made anew. Of a `whole` one, a call whose arguments
/// are no JSON is left out; a streamed one may be cut within them, which the
/// agent repairs.
pub(super) fn rebuild(
    answer: CreateChatCompletionResponse,
    agent: &AgentConfig,
    request: &RequestConfig,
    whole: bool,
) -> CreateChatCompletionResponse {
    let offered = offered(agent, request);
    let mut dropped = 0u64;
    let mut choices = answer.choices;
    for choice in &mut choices {
        let mut calls = Vec::new();
        let given = choice.message.tool_calls.take();
        for (at, call) in given.into_iter().flatten().enumerate() {
            let json = || serde_json::from_str::<Value>(&call.function.arguments).is_ok();
            if !offered.contains(call.function.name.as_str()) || (whole && !json()) {
                dropped += 1;
                continue;
            }
            calls.push(ChatCompletionMessageToolCall {
                id: call_id(call.id, at),
                r#type: ChatCompletionToolType::Function,
                function: call.function,
            });
        }
        #[allow(deprecated)]
        let message = ChatCompletionResponseMessage {
            content: choice.message.content.take(),
            tool_calls: (!calls.is_empty()).then_some(calls),
            role: Role::Assistant,
            refusal: None,
            function_call: None,
            audio: None,
        };
        choice.message = message;
        choice.logprobs = None;
    }
    if dropped > 0 {
        tracing::warn!(agent = %agent.name, dropped, "tool calls an answer may not hold were left out");
    }
    CreateChatCompletionResponse {
        id: ANSWER_ID.into(),
        object: "chat.completion".into(),
        created: answer.created,
        model: agent.model_name.clone(),
        choices,
        usage: answer.usage.map(counts),
        service_tier: None,
        system_fingerprint: None,
    }
}

/// The provider's id of a call when it is a plain word, else one from its
/// place: it pairs the call with its result and goes back to the provider.
fn call_id(id: String, at: usize) -> String {
    let plain = |c: char| c.is_ascii_alphanumeric() || matches!(c, '_' | '-');
    if (1..=MAX_CALL_ID_CHARS).contains(&id.len()) && id.chars().all(plain) {
        id
    } else {
        format!("call_{at}")
    }
}

/// The counts the client reads, and no other.
fn counts(usage: CompletionUsage) -> CompletionUsage {
    let cached = usage.prompt_tokens_details.and_then(|d| d.cached_tokens);
    let reasoning = usage
        .completion_tokens_details
        .and_then(|d| d.reasoning_tokens);
    CompletionUsage {
        prompt_tokens_details: cached.map(|cached| PromptTokensDetails {
            cached_tokens: Some(cached),
            audio_tokens: None,
        }),
        completion_tokens_details: reasoning.map(|reasoning| CompletionTokensDetails {
            reasoning_tokens: Some(reasoning),
            accepted_prediction_tokens: None,
            audio_tokens: None,
            rejected_prediction_tokens: None,
        }),
        ..usage
    }
}
