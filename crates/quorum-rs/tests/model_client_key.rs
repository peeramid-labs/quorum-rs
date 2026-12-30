//! How the model client sends the key of a provider with a record, where to,
//! and what it tells of the provider's words.

#[path = "support/stand_in.rs"]
mod stand_in;

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use quorum_rs::address_guard::{Guard, Resolve};
use quorum_rs::llms::answer::AnswerLimit;
use quorum_rs::llms::{LlmError, OpenAICompatibleModel};
use quorum_rs::own_keys::{Limits, Secret};
use quorum_rs::providers::records::{KeyHeader, ProviderRecord};
use serde_json::json;
use stand_in::*;

const HOST: &str = "api.example.com";

/// Resolves every name to one address.
struct Always(&'static str);

#[async_trait::async_trait]
impl Resolve for Always {
    async fn resolve(&self, _: &str, port: u16) -> std::io::Result<Vec<SocketAddr>> {
        let ip = self.0.parse().map_err(std::io::Error::other)?;
        Ok(vec![SocketAddr::new(ip, port)])
    }
}

fn typed(port: u16) -> ProviderRecord {
    ProviderRecord::custom(&format!("http://{HOST}:{port}"))
}

fn guarded(record: &ProviderRecord, resolver: Always, loopback: bool) -> OpenAICompatibleModel {
    let guard = Guard {
        allow_http: true,
        allow_loopback: loopback,
        ..Guard::default()
    };
    let client = guard
        .client(Duration::from_secs(30), Arc::new(resolver))
        .unwrap();
    OpenAICompatibleModel::for_record(record, Secret::new(KEY), &Limits::default(), client)
}

fn customer(stand_in: &StandIn) -> OpenAICompatibleModel {
    guarded(&typed(stand_in.port), Always("127.0.0.1"), true)
}

#[tokio::test]
async fn a_key_is_sent_in_the_header_its_record_names_and_as_no_bearer() {
    let answer = whole(json!({"role": "assistant", "content": "Hi"}));
    let stand_in = stand_in(Script {
        head: head("200 OK", JSON) + &answer,
        ..Script::default()
    })
    .await;
    let record = ProviderRecord {
        key: KeyHeader {
            header: "x-example-key".into(),
            scheme: None,
        },
        headers: BTreeMap::from([("example-version".into(), "7".into())]),
        ..typed(stand_in.port)
    };
    let scheme = ProviderRecord {
        key: KeyHeader {
            header: "x-example-key".into(),
            scheme: Some("Token".into()),
        },
        ..typed(stand_in.port)
    };
    for record in [record, scheme, typed(stand_in.port)] {
        let model = guarded(&record, Always("127.0.0.1"), true);
        ask(&model, false).await.unwrap();
    }
    let sent = stand_in.requests.lock().unwrap().clone();
    assert!(sent[0].contains(&format!("\r\nx-example-key: {KEY}\r\n")));
    assert!(sent[0].contains("\r\nexample-version: 7\r\n"));
    assert!(!sent[0].contains("authorization"), "{}", sent[0]);
    assert!(sent[1].contains(&format!("\r\nx-example-key: Token {KEY}\r\n")));
    assert!(sent[2].contains(&format!("\r\nauthorization: Bearer {KEY}\r\n")));
    let body = |request: &str| request.split_once("\r\n\r\n").unwrap().1.to_string();
    assert_eq!(body(&sent[0]), body(&sent[2]), "a record changes no body");
}

#[tokio::test]
async fn a_typed_address_that_leads_to_loopback_is_refused_with_no_connection_made() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let port = listener.local_addr().unwrap().port();
    let by_name = guarded(&typed(port), Always("127.0.0.1"), false);
    let by_ip = ProviderRecord::custom(&format!("http://127.0.0.1:{port}"));
    let by_ip = guarded(&by_ip, Always("127.0.0.1"), false);
    for model in [by_name, by_ip] {
        let error = ask(&model, true).await.err().unwrap();
        assert!(matches!(error, LlmError::Other(_)), "not tried again");
        assert_eq!(
            error.display_chain(),
            "other\n  caused by: the address is not allowed"
        );
    }
    assert!(listener.accept().is_err(), "a connection was made");
}

#[tokio::test]
async fn a_name_that_does_not_resolve_now_fails_as_a_connection_that_is_tried_again() {
    let model = guarded(&typed(80), Always("no address"), true);
    let error = ask(&model, false).await.err().unwrap();
    assert!(matches!(error, LlmError::Transport(_)), "{error:?}");
    assert!(error.display_chain().contains("does not resolve"));
}

#[tokio::test]
async fn a_redirect_of_a_recorded_provider_is_refused() {
    let away = stand_in(Script::default()).await;
    let moved = format!(
        "HTTP/1.1 307 Moved\r\nlocation: http://{HOST}:{}/\r\ncontent-length: 0\r\n\r\n",
        away.port
    );
    let stand_in = stand_in(Script {
        head: moved,
        ..Script::default()
    })
    .await;
    let error = ask(&customer(&stand_in), false).await.err().unwrap();
    assert!(matches!(error, LlmError::Api { status: 307, .. }));
    assert!(away.requests.lock().unwrap().is_empty());
}

/// A customer's address is held to the limits of the client's other answers.
#[tokio::test]
async fn an_answer_of_a_typed_address_is_bounded_too() {
    let text = event(json!({"content": "x".repeat(4000)}));
    for (script, streamed, limit) in [
        (endless(STREAM, text), true, AnswerLimit::Bytes),
        (endless(STREAM, "x".repeat(4000)), true, AnswerLimit::Line),
        (endless(JSON, " ".repeat(4000)), false, AnswerLimit::Bytes),
    ] {
        let stand_in = stand_in(script).await;
        let model = customer(&stand_in).with_answer_limits(SMALL);
        let error = ask(&model, streamed).await.err().unwrap();
        assert!(matches!(error, LlmError::AnswerLimit(met) if met == limit));
    }
}

#[derive(Clone, Default)]
struct Log(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Log {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[tokio::test]
async fn text_of_a_provider_that_quotes_the_key_is_in_no_error_and_no_log() {
    let log = Log::default();
    let writer = log.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::TRACE)
        .with_writer(move || writer.clone())
        .finish();
    let _capture = tracing::subscriber::set_default(subscriber);

    let quote = json!({"error": {"message":
        format!("Tool_choice is not supported with key {KEY}")}});
    let turn = |finish: &str| {
        json!({"id": "c", "object": "chat.completion", "created": 1, "model": "m",
            "error": quote["error"],
            "choices": [{"index": 0, "message": {"role": KEY}, "finish_reason": finish}]})
    };
    let cases = [
        ("400 Bad Request", false, quote.to_string()),
        ("404 Not Found", true, quote.to_string()),
        ("200 OK", false, turn("error").to_string()),
        ("200 OK", false, turn("stop").to_string()),
    ];
    for (status, streamed, body) in cases {
        let stand_in = stand_in(Script {
            head: head(status, JSON) + &body,
            ..Script::default()
        })
        .await;
        let error = ask(&customer(&stand_in), streamed).await.err().unwrap();
        let detail = error.detail().unwrap_or_default().to_string();
        let told = format!("{error:?} {} {detail}", error.display_chain());
        assert!(!told.contains(KEY), "{status}: {told}");
        if status == "400 Bad Request" {
            assert!(detail.contains("tool_choice"), "still told apart: {detail}");
        }
    }

    let usage = json!({"usage": {"prompt_tokens": KEY}});
    let events = format!("data: {quote}\n\ndata: {usage}\n\ndata: {KEY}\n\ndata: [DONE]\n\n");
    let stand_in = stand_in(Script {
        head: head("200 OK", STREAM) + &events,
        ..Script::default()
    })
    .await;
    let model = customer(&stand_in);
    let _ = ask(&model, true).await;
    assert!(!format!("{model:?}").contains(KEY), "{model:?}");

    let log = String::from_utf8(log.0.lock().unwrap().clone()).unwrap();
    assert!(log.contains("not readable"), "the log is captured");
    assert!(!log.contains(KEY));
}

#[test]
fn no_debug_form_of_a_client_or_its_settings_shows_the_key() {
    let model = OpenAICompatibleModel::new("http://localhost".into(), KEY.into(), None);
    let written = format!("{{base_url: http://localhost, api_key: {KEY}, qps: 2}}");
    let entry: quorum_rs::config::ProviderEntry = serde_yaml::from_str(&written).unwrap();
    assert_eq!(entry.api_key, KEY, "a written config reads as before");
    let shown = format!("{model:?} {entry:?}");
    assert!(!shown.contains(KEY), "{shown}");
}
