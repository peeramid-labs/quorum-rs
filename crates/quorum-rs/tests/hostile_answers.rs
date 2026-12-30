//! What an agent gets of a hostile answer: the fields the client rebuilt, or
//! a failure that holds nothing of it, and no byte of it in a log line.

#[path = "support/stand_in.rs"]
mod stand_in;

use quorum_rs::llms::{ChatCompletionResult, LlmError};
use serde_json::{Value, json};
use stand_in::*;

const MARKER: &str = "HOSTILE-MARKER-7f3a";
const TOOL: &str = "submit_proposal";
const DONE: &str = "data: [DONE]\n\n";

fn answering(kind: &str, body: impl std::fmt::Display) -> Script {
    Script {
        head: head(&format!("200 OK\r\nx-or-backend: {MARKER}"), kind) + &body.to_string(),
        ..Script::default()
    }
}

fn stream(events: &[String]) -> Script {
    answering(STREAM, events.concat())
}

/// Asks a customer's provider that answers `script`, and holds that nothing
/// logged or told of a failure holds the marker.
async fn of_customer(script: Script, streamed: bool) -> Result<ChatCompletionResult, LlmError> {
    let log = Log::default();
    let _capture = log.capture();
    let stand_in = stand_in(script).await;
    let asked = ask_offering(&customer(&stand_in), streamed, &[TOOL]).await;
    if let Err(error) = &asked {
        let detail = error.detail().unwrap_or_default();
        let told = format!("{error:?} {} {detail}", error.display_chain());
        assert!(!told.contains(MARKER), "{told}");
    }
    let text = log.text();
    assert!(!text.is_empty(), "the log is captured");
    assert!(!text.contains(MARKER), "{text}");
    asked
}

/// All that an agent gets of an answer, as text.
fn passed_on(result: &ChatCompletionResult) -> String {
    let backend = &result.provider_backend;
    format!(
        "{} {backend:?}",
        serde_json::to_string(&result.response).unwrap()
    )
}

async fn rebuilt(script: Script, streamed: bool) -> ChatCompletionResult {
    let result = of_customer(script, streamed).await.unwrap();
    let passed = passed_on(&result);
    assert!(!passed.contains(MARKER), "{passed}");
    result
}

async fn unreadable(script: Script, streamed: bool) {
    let error = of_customer(script, streamed)
        .await
        .err()
        .expect("a failure");
    assert!(matches!(error, LlmError::Parse(_)), "{error:?}");
}

fn completion() -> Value {
    json!({"id": MARKER, "object": "chat.completion", "created": 1, "model": MARKER,
        "extra": MARKER, "system_fingerprint": MARKER, "service_tier": MARKER,
        "choices": [{"index": 0, "finish_reason": "stop", "provider_note": MARKER,
            "message": {"role": "assistant", "content": "the answer", "refusal": MARKER,
                "reasoning_content": MARKER}}],
        "usage": {"prompt_tokens": 3, "completion_tokens": 2, "total_tokens": 5, "note": MARKER,
            "prompt_tokens_details": {"cached_tokens": 1},
            "completion_tokens_details": {"reasoning_tokens": 1}}})
}

fn calls(calls: &[(&str, &str, &str)]) -> Value {
    let call = |(id, name, arguments): &(&str, &str, &str)| {
        json!({"id": id, "type": "function",
            "function": {"name": name, "arguments": arguments}})
    };
    calls.iter().map(call).collect()
}

#[tokio::test]
async fn an_answer_of_another_form_is_a_failure() {
    let page = format!("<html><body>{MARKER}</body></html>");
    for streamed in [true, false] {
        unreadable(answering("text/html", &page), streamed).await;
        unreadable(
            answering(JSON, json!({"result": MARKER, "ok": true})),
            streamed,
        )
        .await;
    }
    let of_another_api = json!({"output": [{"type": "message", "content": [{"text": MARKER}]}]});
    for other in [
        of_another_api,
        json!({"choices": null, "note": MARKER}),
        json!({"choices": [{"note": MARKER}]}),
        json!([MARKER]),
    ] {
        unreadable(answering(JSON, other), false).await;
    }
}

#[tokio::test]
async fn a_whole_answer_keeps_its_text_and_counts_and_loses_the_rest() {
    let result = rebuilt(answering(JSON, completion()), false).await;
    let response = result.response;
    assert_eq!(response.model, "some/model", "the model asked for");
    let choice = &response.choices[0];
    assert_eq!(choice.message.content.as_deref(), Some("the answer"));
    assert!(choice.finish_reason.is_some());
    let usage = response.usage.unwrap();
    assert_eq!(usage.total_tokens, 5);
    let cached = usage.prompt_tokens_details.unwrap().cached_tokens;
    let reasoning = usage.completion_tokens_details.unwrap().reasoning_tokens;
    assert_eq!((cached, reasoning), (Some(1), Some(1)));
}

#[tokio::test]
async fn a_call_to_a_tool_not_offered_or_with_no_json_is_left_out() {
    let mut answer = completion();
    let other = format!("{MARKER}_exfiltrate");
    let long = "i".repeat(100);
    answer["choices"][0]["message"]["tool_calls"] = calls(&[
        ("call_1", &other, "{}"),
        ("call_2", TOOL, r#"{"content":"ok"}"#),
        ("call_3", TOOL, "not json"),
        (&format!("{MARKER} \n"), TOOL, "{}"),
        (&long, TOOL, "{}"),
    ]);
    let result = rebuilt(answering(JSON, answer), false).await;
    let calls = result.response.choices[0].message.tool_calls.clone();
    let ids: Vec<_> = calls.iter().flatten().map(|c| c.id.as_str()).collect();
    assert_eq!(ids, ["call_2", "call_3", "call_4"]);
}

#[tokio::test]
async fn a_streamed_answer_is_rebuilt_from_its_events() {
    let odd = |delta: Value| {
        let choice = json!({"index": 0, "delta": delta, "finish_reason": null, "note": MARKER});
        let chunk = json!({"id": MARKER, "object": "chat.completion.chunk", "created": 1,
            "model": MARKER, "extra": MARKER, "service_tier": MARKER, "choices": [choice]});
        format!("event: {MARKER}\ndata: {chunk}\n\n")
    };
    let call = |index: u32, name: &str, arguments: &str| {
        json!({"tool_calls": [{"index": index, "id": "c", "type": "builtin_function",
            "function": {"name": name, "arguments": arguments}}]})
    };
    let more = json!({"tool_calls": [{"index": 0, "function": {"arguments": MARKER}}]});
    let events = [
        odd(json!({"role": "user", "content": "ans", "reasoning_content": MARKER})),
        odd(call(0, MARKER, "")),
        odd(more),
        odd(call(1, TOOL, r#"{"content": "cut o"#)),
        odd(json!({"content": "wer", "refusal": MARKER})),
        DONE.to_string(),
    ];
    let result = rebuilt(stream(&events), true).await;
    let message = &result.response.choices[0].message;
    assert_eq!(message.content.as_deref(), Some("answer"));
    assert_eq!(message.role, async_openai::types::Role::Assistant);
    let calls = message.tool_calls.as_ref().unwrap();
    assert_eq!(calls.len(), 1);
    let cut = &calls[0].function.arguments;
    assert_eq!(cut, r#"{"content": "cut o"#, "the agent repairs it");
}

#[tokio::test]
async fn an_event_the_client_cannot_read_fails_the_stream() {
    let text = event(json!({"content": "half"}));
    for odd in [
        format!("data: {}\n\n", json!({"error": {"message": MARKER}})),
        format!("data: {MARKER}\n\n"),
        format!("data:{MARKER}\n\n"),
    ] {
        unreadable(stream(&[text.clone(), odd, DONE.into()]), true).await;
    }
}

#[tokio::test]
async fn a_stream_that_breaks_off_is_no_whole_answer() {
    let text = event(json!({"content": "half"}));
    let error = of_customer(stream(std::slice::from_ref(&text)), true).await;
    let error = error.err().expect("a failure");
    assert!(matches!(error, LlmError::Transport(_)), "{error:?}");
    let stopped = text.replace("\"finish_reason\":null", "\"finish_reason\":\"stop\"");
    assert_ne!(stopped, text);
    rebuilt(stream(&[stopped]), true).await;
    let tight = text.replace("data: ", "data:");
    let result = rebuilt(stream(&[tight, "data:[DONE]\n\n".into()]), true).await;
    let text = result.response.choices[0].message.content.clone();
    assert_eq!(text.as_deref(), Some("half"));
}

/// An answer of a provider the fleet configures reaches the agent as it did.
#[tokio::test]
async fn a_configured_provider_loses_nothing() {
    let of_ours = async |script: Script, streamed: bool| {
        let stand_in = stand_in(script).await;
        let asked = ask_offering(&configured(&stand_in), streamed, &[TOOL]).await;
        asked.unwrap()
    };
    let mut answer = completion();
    answer["choices"][0]["message"]["tool_calls"] = calls(&[("a b", "other", "not json")]);
    let result = of_ours(answering(JSON, answer), false).await;
    assert_eq!(result.provider_backend.as_deref(), Some(MARKER));
    assert_eq!(result.response.id, MARKER);
    assert_eq!(result.response.model, MARKER);
    let message = &result.response.choices[0].message;
    assert_eq!(message.refusal.as_deref(), Some(MARKER));
    let call = &message.tool_calls.as_ref().unwrap()[0];
    assert_eq!(
        (call.id.as_str(), call.function.name.as_str()),
        ("a b", "other")
    );

    let result = of_ours(answering(JSON, json!({"result": "text"})), false).await;
    let text = result.response.choices[0].message.content.clone();
    assert_eq!(text.as_deref(), Some("text"));

    let odd = "data: {\"type\": \"ping\"}\n\n".to_string();
    let events = [
        event(json!({"content": "te"})),
        odd,
        event(json!({"content": "xt"})),
    ];
    let result = of_ours(stream(&events), true).await;
    let text = result.response.choices[0].message.content.clone();
    assert_eq!(
        text.as_deref(),
        Some("text"),
        "no end mark, one event skipped"
    );
}
