use super::*;
use crate::llms::{AiModel, OpenAICompatibleModel};
use async_openai::types::{
    ChatCompletionMessageToolCall, ChatCompletionNamedToolChoice,
    ChatCompletionRequestAssistantMessage, ChatCompletionRequestMessage,
    ChatCompletionRequestSystemMessage, ChatCompletionRequestToolMessage,
    ChatCompletionRequestUserMessage, ChatCompletionTool, ChatCompletionToolChoiceOption,
    ChatCompletionToolType, FinishReason, FunctionCall, FunctionName, FunctionObject,
};

fn agent() -> AgentConfig {
    AgentConfig {
        name: "Seat".to_string(),
        model_name: "claude-model".to_string(),
        temperature: 0.7,
        use_streaming: false,
        ..Default::default()
    }
}

fn system(text: &str) -> ChatCompletionRequestMessage {
    ChatCompletionRequestSystemMessage {
        content: text.to_string().into(),
        ..Default::default()
    }
    .into()
}

fn user(text: &str) -> ChatCompletionRequestMessage {
    ChatCompletionRequestUserMessage {
        content: text.to_string().into(),
        ..Default::default()
    }
    .into()
}

fn called(id: &str, name: &str, arguments: &str) -> ChatCompletionRequestMessage {
    ChatCompletionRequestAssistantMessage {
        tool_calls: Some(vec![ChatCompletionMessageToolCall {
            id: id.to_string(),
            r#type: ChatCompletionToolType::Function,
            function: FunctionCall {
                name: name.to_string(),
                arguments: arguments.to_string(),
            },
        }]),
        ..Default::default()
    }
    .into()
}

fn answered(id: &str, text: &str) -> ChatCompletionRequestMessage {
    ChatCompletionRequestToolMessage {
        content: text.to_string().into(),
        tool_call_id: id.to_string(),
    }
    .into()
}

fn tool(name: &str) -> ChatCompletionTool {
    ChatCompletionTool {
        r#type: ChatCompletionToolType::Function,
        function: FunctionObject {
            name: name.to_string(),
            description: Some(format!("{name} does one thing.")),
            parameters: Some(json!({"type": "object", "properties": {"x": {"type": "string"}}})),
            strict: None,
        },
    }
}

fn request(messages: Vec<ChatCompletionRequestMessage>) -> RequestConfig {
    RequestConfig {
        messages,
        tools: Some(vec![tool("submit_proposal"), tool("read_file")]),
        tool_choice: None,
        presence_penalty: Some(1.5),
        service_tier: Some("flex".to_string()),
    }
}

/// A tool loop's messages: the opening, the phase, one call and its result.
fn tool_loop() -> Vec<ChatCompletionRequestMessage> {
    vec![
        system("You are a seat."),
        user("<task>Sort a list.</task>"),
        user("Round 1. Propose."),
        called("toolu_1", "read_file", r#"{"x":"src/lib.rs"}"#),
        answered("toolu_1", "fn main() {}"),
    ]
}

async fn prepare(request: &RequestConfig, max_tokens: Option<u32>) -> Value {
    AnthropicMessagesStrategy
        .prepare_request(&agent(), request, &RequestOverrides { max_tokens })
        .await
        .expect("the request maps")
}

#[tokio::test]
async fn a_tool_loop_maps_to_system_blocks_and_one_turn_per_message() {
    let body = prepare(&request(tool_loop()), Some(512)).await;
    assert_eq!(
        body["system"],
        json!([{"type": "text", "text": "You are a seat."}])
    );
    assert_eq!(
        body["messages"],
        json!([
            {"role": "user", "content": [{"type": "text", "text": "<task>Sort a list.</task>"}]},
            {"role": "user", "content": [{"type": "text", "text": "Round 1. Propose."}]},
            {"role": "assistant", "content": [{"type": "tool_use", "id": "toolu_1",
                "name": "read_file", "input": {"x": "src/lib.rs"}}]},
            {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "toolu_1",
                "content": "fn main() {}"}]},
        ])
    );
    assert_eq!(body["model"], "claude-model");
    assert_eq!(body["max_tokens"], 512);
}

#[tokio::test]
async fn tools_map_to_input_schemas_and_strict_stays() {
    let mut req = request(vec![user("hi")]);
    let mut strict = tool("submit_proposal");
    strict.function.strict = Some(true);
    strict.function.parameters = None;
    req.tools = Some(vec![strict, tool("read_file")]);
    let body = prepare(&req, None).await;
    assert_eq!(
        body["tools"],
        json!([
            {"name": "submit_proposal", "description": "submit_proposal does one thing.",
             "input_schema": {"type": "object", "properties": {}}, "strict": true},
            {"name": "read_file", "description": "read_file does one thing.",
             "input_schema": {"type": "object", "properties": {"x": {"type": "string"}}}},
        ])
    );
}

#[tokio::test]
async fn each_tool_choice_maps_to_its_messages_kind() {
    let named = ChatCompletionToolChoiceOption::Named(ChatCompletionNamedToolChoice {
        r#type: ChatCompletionToolType::Function,
        function: FunctionName {
            name: "submit_proposal".to_string(),
        },
    });
    for (choice, expected) in [
        (named, json!({"type": "tool", "name": "submit_proposal"})),
        (
            ChatCompletionToolChoiceOption::Required,
            json!({"type": "any"}),
        ),
        (
            ChatCompletionToolChoiceOption::Auto,
            json!({"type": "auto"}),
        ),
        (
            ChatCompletionToolChoiceOption::None,
            json!({"type": "none"}),
        ),
    ] {
        let mut req = request(vec![user("hi")]);
        req.tool_choice = Some(choice);
        assert_eq!(prepare(&req, None).await["tool_choice"], expected);
    }
    assert!(
        prepare(&request(vec![user("hi")]), None)
            .await
            .get("tool_choice")
            .is_none()
    );
}

#[tokio::test]
async fn an_unset_ceiling_sends_the_default_and_never_zero() {
    for unset in [None, Some(0)] {
        let body = prepare(&request(vec![user("hi")]), unset).await;
        assert_eq!(body["max_tokens"], DEFAULT_MAX_OUTPUT_TOKENS, "{unset:?}");
    }
}

#[tokio::test]
async fn the_reasoning_effort_rides_in_output_config() {
    let mut seat = agent();
    seat.reasoning_effort = Some("high".to_string());
    let body = AnthropicMessagesStrategy
        .prepare_request(
            &seat,
            &request(vec![user("hi")]),
            &RequestOverrides::default(),
        )
        .await
        .expect("maps");
    assert_eq!(body["output_config"], json!({"effort": "high"}));
    assert!(body.get("thinking").is_none(), "the model's own default");
    assert!(
        prepare(&request(vec![user("hi")]), None)
            .await
            .get("output_config")
            .is_none()
    );
}

/// The API version this strategy names removes `temperature`; chat
/// completions' `presence_penalty` and service tiers have no Messages field.
#[tokio::test]
async fn sampling_params_and_chat_only_fields_are_not_sent() {
    let body = prepare(&request(vec![user("hi")]), None).await;
    for field in [
        "temperature",
        "presence_penalty",
        "service_tier",
        "stream",
        "response_format",
    ] {
        assert!(body.get(field).is_none(), "{field} in {body}");
    }
}

#[tokio::test]
async fn an_empty_system_placeholder_and_empty_turns_are_left_out() {
    let body = prepare(&request(vec![system(""), user("hi"), user("")]), None).await;
    assert!(body.get("system").is_none(), "{body}");
    assert_eq!(body["messages"].as_array().map(Vec::len), Some(1));
}

#[tokio::test]
async fn a_system_message_after_the_conversation_starts_is_user_text() {
    let body = prepare(
        &request(vec![system("s"), user("hi"), system("late")]),
        None,
    )
    .await;
    assert_eq!(body["system"], json!([{"type": "text", "text": "s"}]));
    assert_eq!(
        body["messages"][1],
        json!({"role": "user", "content": [{"type": "text", "text": "late"}]})
    );
}

#[tokio::test]
async fn arguments_that_are_not_an_object_become_an_empty_input() {
    let body = prepare(
        &request(vec![
            user("hi"),
            called("toolu_1", "read_file", "not json"),
            answered("toolu_1", "r"),
        ]),
        None,
    )
    .await;
    assert_eq!(body["messages"][1]["content"][0]["input"], json!({}));
}

#[tokio::test]
async fn a_call_with_no_result_gets_one_so_the_api_accepts_the_turn() {
    let body = prepare(
        &request(vec![user("hi"), called("toolu_1", "read_file", "{}")]),
        None,
    )
    .await;
    let last = &body["messages"][2]["content"][0];
    assert_eq!(last["type"], "tool_result");
    assert_eq!(last["tool_use_id"], "toolu_1");
}

#[test]
fn images_go_by_url_or_as_base64_data() {
    let content = json!([
        {"type": "text", "text": "Look."},
        {"type": "image_url", "image_url": {"url": "https://example.com/a.png"}},
        {"type": "image_url", "image_url": {"url": "data:image/png;base64,AAAA"}},
    ]);
    assert_eq!(
        user_blocks(&content),
        vec![
            json!({"type": "text", "text": "Look."}),
            json!({"type": "image", "source": {"type": "url", "url": "https://example.com/a.png"}}),
            json!({"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "AAAA"}}),
        ]
    );
}

/// The next request of a loop is the previous one plus the new turns, and
/// the turns already sent are the same bytes.
#[tokio::test]
async fn a_longer_conversation_keeps_every_earlier_turn_byte_for_byte() {
    let earlier = prepare(&request(tool_loop()), None).await;
    let mut more = tool_loop();
    more.push(called("toolu_2", "submit_proposal", r#"{"x":"y"}"#));
    more.push(answered("toolu_2", "accepted"));
    let later = prepare(&request(more), None).await;
    let (before, after) = (
        earlier["messages"].as_array().expect("turns"),
        later["messages"].as_array().expect("turns"),
    );
    assert_eq!(after.len(), before.len() + 2);
    assert_eq!(
        serde_json::to_string(&after[..before.len()]).ok(),
        serde_json::to_string(before).ok()
    );
    assert_eq!(earlier["system"], later["system"]);
    assert_eq!(earlier["tools"], later["tools"]);
}

#[tokio::test]
async fn the_top_level_marker_also_marks_the_end_of_the_opening() {
    let marker = json!({"type": "ephemeral", "ttl": "1h"});
    let mut body = prepare(&request(tool_loop()), None).await;
    body["cache_control"] = marker.clone();
    AnthropicMessagesStrategy.mark_cache_prefix(&mut body);
    assert_eq!(body["messages"][0]["content"][0]["cache_control"], marker);
    assert_eq!(body.to_string().matches("\"cache_control\"").count(), 2);
}

#[tokio::test]
async fn a_body_without_a_top_level_marker_is_left_as_prepared() {
    let prepared = prepare(&request(tool_loop()), None).await;
    let mut body = prepared.clone();
    AnthropicMessagesStrategy.mark_cache_prefix(&mut body);
    assert_eq!(body, prepared);
}

const TOOL_ANSWER: &str = r#"{
    "id": "msg_1", "type": "message", "role": "assistant", "model": "claude-model",
    "content": [
        {"type": "thinking", "thinking": "", "signature": "sig"},
        {"type": "text", "text": "Reading it."},
        {"type": "tool_use", "id": "toolu_9", "name": "read_file", "input": {"x": "a"}}
    ],
    "stop_reason": "tool_use",
    "usage": {"input_tokens": 50, "output_tokens": 20,
              "cache_read_input_tokens": 1800, "cache_creation_input_tokens": 248}
}"#;

#[tokio::test]
async fn an_answer_maps_back_to_text_and_tool_calls() {
    let response = AnthropicMessagesStrategy
        .parse_response(TOOL_ANSWER)
        .await
        .expect("parses");
    let choice = &response.choices[0];
    assert_eq!(choice.message.content.as_deref(), Some("Reading it."));
    let calls = choice.message.tool_calls.as_ref().expect("a call");
    assert_eq!(calls[0].id, "toolu_9");
    assert_eq!(calls[0].function.name, "read_file");
    assert_eq!(
        serde_json::from_str::<Value>(&calls[0].function.arguments).ok(),
        Some(json!({"x": "a"}))
    );
    assert_eq!(choice.finish_reason, Some(FinishReason::ToolCalls));
    assert_eq!(response.id, "msg_1");
}

#[tokio::test]
async fn prompt_tokens_count_every_input_token_and_the_cached_ones_are_reads() {
    let message: Value = serde_json::from_str(TOOL_ANSWER).expect("json");
    let response = AnthropicMessagesStrategy
        .parse_response(TOOL_ANSWER)
        .await
        .expect("parses");
    let usage = response.usage.expect("usage");
    let reported = &message["usage"];
    let field = |name: &str| reported[name].as_u64().expect("a count") as u32;
    assert_eq!(
        usage.prompt_tokens,
        field("input_tokens")
            + field("cache_read_input_tokens")
            + field("cache_creation_input_tokens")
    );
    assert_eq!(usage.completion_tokens, field("output_tokens"));
    assert_eq!(
        usage.prompt_tokens_details.and_then(|d| d.cached_tokens),
        Some(field("cache_read_input_tokens"))
    );

    let provider = AnthropicMessagesStrategy.provider_usage(&message);
    assert_eq!(
        provider.cached_tokens,
        Some(field("cache_read_input_tokens"))
    );
    assert_eq!(
        provider.cache_write_tokens,
        Some(field("cache_creation_input_tokens"))
    );
}

#[tokio::test]
async fn each_stop_reason_maps_to_a_finish_reason() {
    for (stop, finish) in [
        ("end_turn", FinishReason::Stop),
        ("stop_sequence", FinishReason::Stop),
        ("pause_turn", FinishReason::Stop),
        ("max_tokens", FinishReason::Length),
        ("model_context_window_exceeded", FinishReason::Length),
        ("refusal", FinishReason::ContentFilter),
    ] {
        let body = json!({"id": "m", "model": "x", "stop_reason": stop,
                          "content": [{"type": "text", "text": "t"}], "usage": {}});
        let response = AnthropicMessagesStrategy
            .parse_response(&body.to_string())
            .await
            .expect("parses");
        assert_eq!(response.choices[0].finish_reason, Some(finish), "{stop}");
        assert!(response.choices[0].message.tool_calls.is_none());
    }
}

#[tokio::test]
async fn an_answer_with_only_thinking_has_no_content() {
    let body = json!({"id": "m", "model": "x", "stop_reason": "end_turn",
                      "content": [{"type": "thinking", "thinking": "", "signature": "s"}],
                      "usage": {"input_tokens": 1, "output_tokens": 1}});
    let response = AnthropicMessagesStrategy
        .parse_response(&body.to_string())
        .await
        .expect("parses");
    assert_eq!(response.choices[0].message.content, None);
}

#[tokio::test]
async fn a_body_that_is_not_json_is_a_parse_error() {
    let err = AnthropicMessagesStrategy
        .parse_response("<html>")
        .await
        .expect_err("not json");
    assert!(matches!(err, LlmError::Parse(_)), "{err:?}");
}

mod wire {
    use super::*;
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn model(server: &MockServer) -> OpenAICompatibleModel {
        OpenAICompatibleModel::new(
            format!("{}/v1", server.uri()),
            "sk-test".to_string(),
            Some("anthropic".to_string()),
        )
    }

    fn hello() -> RequestConfig {
        RequestConfig {
            messages: vec![user("Hello")],
            tools: None,
            tool_choice: None,
            presence_penalty: None,
            service_tier: None,
        }
    }

    #[tokio::test]
    async fn a_request_goes_to_messages_with_the_version_and_the_key() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/messages"))
            .and(header("anthropic-version", DEFAULT_ANTHROPIC_VERSION))
            .and(header("authorization", "Bearer sk-test"))
            .respond_with(ResponseTemplate::new(200).set_body_string(TOOL_ANSWER))
            .expect(1)
            .mount(&server)
            .await;
        let result = model(&server)
            .chat_completion(&agent(), hello())
            .await
            .expect("answered");
        assert_eq!(
            result.response.choices[0].message.content.as_deref(),
            Some("Reading it.")
        );
        assert_eq!(result.provider_usage.cache_write_tokens, Some(248));
    }

    /// "A direct HTTP request sends the key in the `Authorization` header
    /// after `Bearer`. It can send it in the legacy `x-api-key` header
    /// instead. Send only one."
    /// (<https://platform.claude.com/docs/en/manage-claude/api-keys>)
    #[tokio::test]
    async fn a_request_sends_the_key_once_as_a_bearer_token_with_a_json_body() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_string(TOOL_ANSWER))
            .mount(&server)
            .await;
        model(&server)
            .chat_completion(&agent(), hello())
            .await
            .expect("answered");
        let received = server.received_requests().await.expect("recorded");
        let headers = &received[0].headers;
        let header_value = |name: &str| headers.get(name).and_then(|v| v.to_str().ok());
        assert_eq!(header_value("authorization"), Some("Bearer sk-test"));
        assert_eq!(header_value("x-api-key"), None);
        assert_eq!(
            header_value("anthropic-version"),
            Some(DEFAULT_ANTHROPIC_VERSION)
        );
        assert_eq!(header_value("content-type"), Some("application/json"));
    }

    async fn failing(status: u16, body: &str) -> LlmError {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(status).set_body_string(body))
            .mount(&server)
            .await;
        model(&server)
            .chat_completion(&agent(), hello())
            .await
            .err()
            .expect("an error")
    }

    #[tokio::test]
    async fn an_invalid_request_is_a_bad_request_carrying_the_reason() {
        let body = r#"{"type":"error","error":{"type":"invalid_request_error","message":"messages: at least one message is required"}}"#;
        let err = failing(400, body).await;
        assert!(
            matches!(&err, LlmError::BadRequest { status: 400, .. }),
            "{err:?}"
        );
        assert_eq!(err.detail(), Some(body));
    }

    #[tokio::test]
    async fn an_authentication_error_keeps_its_status() {
        let err = failing(
            401,
            r#"{"type":"error","error":{"type":"authentication_error","message":"invalid x-api-key"}}"#,
        )
        .await;
        assert!(matches!(&err, LlmError::Api { status: 401, .. }), "{err:?}");
    }

    /// `529 overloaded_error` is retried like any server error.
    #[tokio::test]
    async fn an_overloaded_answer_is_retried() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(529).set_body_string(
                r#"{"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}"#,
            ))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_string(TOOL_ANSWER))
            .mount(&server)
            .await;
        let result = model(&server)
            .chat_completion(&agent(), hello())
            .await
            .expect("the retry is answered");
        assert_eq!(result.response.id, "msg_1");
    }
}
