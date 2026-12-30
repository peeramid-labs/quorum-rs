//! A stand-in provider on the loopback that answers byte by byte as a script
//! says, and what the tests of the model client ask it.

#![allow(dead_code)]

use std::net::SocketAddr;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use async_openai::types::{
    ChatCompletionRequestUserMessage, ChatCompletionRequestUserMessageContent, ChatCompletionTool,
};
use quorum_rs::address_guard::{Guard, Resolve};
use quorum_rs::agents::AgentConfig;
use quorum_rs::llms::answer::AnswerLimits;
use quorum_rs::llms::{
    AiModel, ChatCompletionResult, LlmError, OpenAICompatibleModel, RequestConfig,
};
use quorum_rs::own_keys::{Limits, Secret};
use quorum_rs::providers::records::ProviderRecord;
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::task::JoinHandle;

pub const KEY: &str = "made-up-key-of-a-customer";

/// Limits small enough to reach in a test, all apart from each other.
pub const SMALL: AnswerLimits = AnswerLimits {
    stream_bytes: 256 << 10,
    answer_bytes: 64 << 10,
    line_bytes: 32 << 10,
    argument_bytes: 8 << 10,
    first_byte: Duration::from_millis(500),
    silence: Duration::from_millis(400),
    whole: Duration::from_millis(1500),
    retry_for: Some(Duration::from_secs(3)),
};

/// What a stand-in answers: `head`, then `part` again and again, `pause`
/// apart, until the client hangs up; an empty `part` ends the answer, or
/// holds the connection open when there is a `pause`.
#[derive(Clone, Default)]
pub struct Script {
    pub head: String,
    pub part: String,
    pub pause: Duration,
}

pub struct StandIn {
    pub port: u16,
    /// The bytes of each request, in order.
    pub requests: Arc<Mutex<Vec<String>>>,
    task: JoinHandle<()>,
}

impl Drop for StandIn {
    fn drop(&mut self) {
        self.task.abort();
    }
}

pub fn head(status: &str, kind: &str) -> String {
    format!("HTTP/1.1 {status}\r\ncontent-type: {kind}\r\nconnection: close\r\n\r\n")
}

pub async fn stand_in(script: Script) -> StandIn {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let requests = Arc::new(Mutex::new(Vec::new()));
    let seen = requests.clone();
    let task = tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let (script, seen) = (script.clone(), seen.clone());
            tokio::spawn(async move {
                let mut request = Vec::new();
                while !complete(&request) {
                    let mut part = [0; 4096];
                    match socket.read(&mut part).await {
                        Ok(n) if n > 0 => request.extend_from_slice(&part[..n]),
                        _ => break,
                    }
                }
                let request = String::from_utf8(request).unwrap();
                seen.lock().unwrap().push(request);
                let mut sent = socket.write_all(script.head.as_bytes()).await;
                while sent.is_ok() && !(script.part.is_empty() && script.pause.is_zero()) {
                    tokio::time::sleep(script.pause).await;
                    sent = socket.write_all(script.part.as_bytes()).await;
                }
            });
        }
    });
    StandIn {
        port,
        requests,
        task,
    }
}

/// Whether `request` holds its headers and the body they announce.
fn complete(request: &[u8]) -> bool {
    let text = String::from_utf8_lossy(request);
    let Some((headers, body)) = text.split_once("\r\n\r\n") else {
        return false;
    };
    let length = headers
        .lines()
        .find_map(|line| line.strip_prefix("content-length: "))
        .map_or(0, |n| n.parse().unwrap());
    body.len() >= length
}

pub fn configured(stand_in: &StandIn) -> OpenAICompatibleModel {
    let address = format!("http://127.0.0.1:{}", stand_in.port);
    OpenAICompatibleModel::new(address, KEY.into(), None)
}

pub async fn ask(model: &dyn AiModel, streamed: bool) -> Result<ChatCompletionResult, LlmError> {
    ask_offering(model, streamed, &[]).await
}

/// Asks once with these function tools offered.
pub async fn ask_offering(
    model: &dyn AiModel,
    streamed: bool,
    tools: &[&str],
) -> Result<ChatCompletionResult, LlmError> {
    let agent = AgentConfig {
        name: "seat".into(),
        model_name: "some/model".into(),
        use_streaming: streamed,
        max_tokens: 64,
        context_window: 8000,
        ..Default::default()
    };
    let message = ChatCompletionRequestUserMessage {
        content: ChatCompletionRequestUserMessageContent::Text("Hello".into()),
        ..Default::default()
    };
    let request = RequestConfig {
        messages: vec![message.into()],
        tools: (!tools.is_empty()).then(|| tools.iter().map(|t| tool(t)).collect()),
        tool_choice: None,
        presence_penalty: None,
        service_tier: None,
    };
    model.chat_completion(&agent, request).await
}

fn tool(name: &str) -> ChatCompletionTool {
    serde_json::from_value(json!({"type": "function", "function": {"name": name}})).unwrap()
}

pub fn event(delta: serde_json::Value) -> String {
    let choice = json!({"index": 0, "delta": delta, "finish_reason": null});
    let chunk = json!({"id": "c", "object": "chat.completion.chunk", "created": 1,
        "model": "m", "choices": [choice]});
    format!("data: {chunk}\n\n")
}

pub fn call(arguments: &str) -> serde_json::Value {
    json!([{"index": 0, "id": "t", "type": "function",
        "function": {"name": "f", "arguments": arguments}}])
}

pub fn whole(message: serde_json::Value) -> String {
    json!({"id": "c", "object": "chat.completion", "created": 1, "model": "m",
        "choices": [{"index": 0, "message": message, "finish_reason": "stop"}]})
    .to_string()
}

pub const STREAM: &str = "text/event-stream";
pub const JSON: &str = "application/json";

pub fn endless(kind: &str, part: String) -> Script {
    Script {
        head: head("200 OK", kind),
        part,
        pause: Duration::from_millis(1),
    }
}

pub const HOST: &str = "api.example.com";

/// Resolves every name to one address.
pub struct Always(pub &'static str);

#[async_trait::async_trait]
impl Resolve for Always {
    async fn resolve(&self, _: &str, port: u16) -> std::io::Result<Vec<SocketAddr>> {
        let ip = self.0.parse().map_err(std::io::Error::other)?;
        Ok(vec![SocketAddr::new(ip, port)])
    }
}

pub fn typed(port: u16) -> ProviderRecord {
    ProviderRecord::custom(&format!("http://{HOST}:{port}"))
}

pub fn guarded(record: &ProviderRecord, resolver: Always, loopback: bool) -> OpenAICompatibleModel {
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

pub fn customer(stand_in: &StandIn) -> OpenAICompatibleModel {
    guarded(&typed(stand_in.port), Always("127.0.0.1"), true)
}

/// What is logged while a test runs.
#[derive(Clone, Default)]
pub struct Log(pub Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Log {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Log {
    /// Captures every log line of this thread until the guard is dropped.
    pub fn capture(&self) -> tracing::subscriber::DefaultGuard {
        // While a program has one subscriber, a log line another thread is the
        // first to reach is switched off for all of them.
        static OTHER: LazyLock<tracing::Dispatch> =
            LazyLock::new(|| tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default()));
        LazyLock::force(&OTHER);
        let writer = self.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::TRACE)
            .with_writer(move || writer.clone())
            .finish();
        tracing::subscriber::set_default(subscriber)
    }

    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.lock().unwrap()).into_owned()
    }
}
