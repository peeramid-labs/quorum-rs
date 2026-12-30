//! How much of an answer the model client takes, and what it sends, against
//! a stand-in provider on the loopback.

#[path = "support/stand_in.rs"]
mod stand_in;

use std::time::Duration;

use quorum_rs::llms::LlmError;
use quorum_rs::llms::answer::{AnswerLimit, AnswerLimits};
use quorum_rs::telemetry::LlmErrorClass;
use serde_json::json;
use stand_in::*;

const LIMITS: [AnswerLimits; 2] = [AnswerLimits::CONFIGURED, AnswerLimits::GUARDED];

/// Asks `script` under [`SMALL`] and expects it to end on `limit`, in time.
async fn ends_on(limit: AnswerLimit, streamed: bool, script: Script) {
    let stand_in = stand_in(script).await;
    let model = configured(&stand_in).with_answer_limits(SMALL);
    let bound = SMALL.whole + Duration::from_secs(1);
    let asked = tokio::time::timeout(bound, ask(&model, streamed)).await;
    let error = asked.expect("an end in time").err().expect("a failure");
    assert!(
        matches!(error, LlmError::AnswerLimit(met) if met == limit),
        "{limit:?} streamed={streamed}: {error:?}"
    );
    let asked = stand_in.requests.lock().unwrap().len();
    assert_eq!(asked, 1, "asked once, with no retry");
}

#[tokio::test]
async fn a_provider_without_a_record_is_sent_what_it_was_always_sent() {
    let answer = whole(json!({"role": "assistant", "content": "Hi"}));
    let stand_in = stand_in(Script {
        head: head("200 OK", JSON) + &answer,
        ..Script::default()
    })
    .await;
    ask(&configured(&stand_in), false).await.unwrap();
    let sent = stand_in.requests.lock().unwrap()[0].clone();
    let recorded = include_str!("fixtures/model_client_request.txt")
        .trim_end()
        .replace('\n', "\r\n")
        .replace("{port}", &stand_in.port.to_string())
        .replace("{key}", KEY);
    assert_eq!(sent, recorded);
}

#[tokio::test]
async fn an_answer_without_end_is_cut_at_its_bytes() {
    let events = event(json!({"reasoning": "x".repeat(4000)}));
    ends_on(AnswerLimit::Bytes, true, endless(STREAM, events)).await;
    let text = event(json!({"content": "x".repeat(4000)}));
    ends_on(AnswerLimit::Bytes, true, endless(STREAM, text)).await;
    ends_on(AnswerLimit::Bytes, false, endless(JSON, " ".repeat(4000))).await;
}

#[tokio::test]
async fn calls_without_arguments_count_as_kept() {
    let calls: Vec<_> = (0..600).map(|index| json!({"index": index})).collect();
    let script = Script {
        head: head("200 OK", STREAM) + &event(json!({"tool_calls": calls})),
        ..Script::default()
    };
    ends_on(AnswerLimit::Bytes, true, script).await;
}

#[tokio::test]
async fn a_line_without_end_and_one_huge_event_are_cut_at_the_line() {
    ends_on(AnswerLimit::Line, true, endless(STREAM, "x".repeat(4000))).await;
    let huge = Script {
        head: head("200 OK", STREAM) + &event(json!({"content": "x".repeat(40 << 10)})),
        ..Script::default()
    };
    ends_on(AnswerLimit::Line, true, huge).await;
}

#[tokio::test]
async fn the_arguments_of_one_call_are_bounded() {
    let grows = event(json!({"tool_calls": call(&"x".repeat(1000))}));
    ends_on(AnswerLimit::Arguments, true, endless(STREAM, grows)).await;
    let big = "x".repeat(9 << 10);
    let message = json!({"role": "assistant", "content": null, "tool_calls": call(&big)});
    let once = Script {
        head: head("200 OK", JSON) + &whole(message),
        ..Script::default()
    };
    ends_on(AnswerLimit::Arguments, false, once).await;
}

#[tokio::test]
async fn an_answer_that_trickles_stalls_or_never_begins_is_cut_in_time() {
    let slow = |first: &str, part: &str, millis| Script {
        head: head("200 OK", STREAM) + first,
        part: part.into(),
        pause: Duration::from_millis(millis),
    };
    for streamed in [true, false] {
        ends_on(AnswerLimit::Silence, streamed, slow("x", "x", 1000)).await;
        ends_on(AnswerLimit::Whole, streamed, slow("x", "x", 100)).await;
    }
    ends_on(AnswerLimit::FirstByte, true, slow("", "", 1000)).await;
    ends_on(AnswerLimit::Whole, false, slow("", "", 1000)).await;
}

#[tokio::test]
async fn a_refusal_without_end_keeps_its_status() {
    let stand_in = stand_in(Script {
        head: head("401 Unauthorized", JSON),
        part: "x".repeat(4000),
        pause: Duration::ZERO,
    })
    .await;
    let error = ask(&configured(&stand_in), true).await.err().unwrap();
    assert!(matches!(error, LlmError::Api { status: 401, .. }));
}

/// 400,000 tokens, each with 500 bytes of event around it, then one call
/// whose arguments come as a single event.
#[tokio::test]
async fn the_longest_answer_a_model_gives_passes() {
    const TOKENS: usize = 400_000;
    let pad = "p".repeat(350);
    let token = event(json!({"content": "né x"})).replace("\"m\"", &format!("\"{pad}\""));
    let arguments = "x".repeat(TOKENS * 5);
    let last = event(json!({"tool_calls": call(&arguments)}));
    let body = token.repeat(TOKENS) + &last + "data: [DONE]\n\n";
    let stand_in = stand_in(Script {
        head: head("200 OK", STREAM) + &body,
        ..Script::default()
    })
    .await;
    for limits in LIMITS {
        let model = configured(&stand_in).with_answer_limits(limits);
        let answer = ask(&model, true).await.unwrap().response;
        let message = &answer.choices[0].message;
        assert_eq!(message.content, Some("né x".repeat(TOKENS)));
        let call = &message.tool_calls.as_ref().unwrap()[0];
        assert_eq!(call.function.arguments.len(), arguments.len());
    }
}

#[test]
fn telemetry_reports_a_class_its_readers_know_and_reads_one_it_does_not() {
    let error = LlmError::AnswerLimit(AnswerLimit::Line);
    assert_eq!(error.classify(), (LlmErrorClass::Other, None));
    assert_eq!(
        error.to_string(),
        "the answer passed the limit on its bytes of a line"
    );
    for (word, class) in [
        ("other", LlmErrorClass::Other),
        ("transport", LlmErrorClass::Transport),
        ("a_class_of_a_later_release", LlmErrorClass::Other),
    ] {
        assert_eq!(
            serde_json::from_value::<LlmErrorClass>(json!(word)).unwrap(),
            class
        );
    }
    assert_eq!(json!(LlmErrorClass::Other), json!("other"));
}

/// Within three seconds a call is tried twice: the third pause would be four.
#[tokio::test]
async fn a_call_that_keeps_failing_is_given_up_in_time() {
    let within = Duration::from_secs(4);
    let failing = async |status: &str, limits: AnswerLimits| {
        let head = head(status, JSON);
        let stand_in = stand_in(Script {
            head,
            ..Script::default()
        })
        .await;
        let model = configured(&stand_in).with_answer_limits(limits);
        let asked = tokio::time::timeout(within, ask(&model, false)).await;
        (asked, stand_in.requests.lock().unwrap().len())
    };
    let (asked, times) = failing("500 Internal Server Error", SMALL).await;
    let error = asked.expect("given up in time").err().unwrap();
    assert!(matches!(error, LlmError::ServerError { status: 500 }));
    assert_eq!(times, 2);
    assert!(AnswerLimits::GUARDED.retry_for.is_some());

    let (asked, _) = failing("429 Too Many Requests", SMALL).await;
    assert!(asked.is_err(), "a limit is waited for as before");
    let ours = failing("500 Internal Server Error", AnswerLimits::CONFIGURED);
    assert!(ours.await.0.is_err(), "nor is a provider of ours given up");
}
