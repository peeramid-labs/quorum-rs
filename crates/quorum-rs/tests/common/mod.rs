//! A scripted chat-completions endpoint for tests that drive a hosted seat
//! through the real `OpenAICompatibleModel`.
//!
//! The endpoint answers each request with the next scripted reply and keeps
//! every request body it received, so a test reads what the request builders
//! put on the wire. Its usage block reports a cached count computed from the
//! prefix the request shares with the one before it, the way a provider's
//! prefix cache counts it.

#![allow(dead_code)]

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use serde_json::{Value, json};
use wiremock::matchers::method;
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

use quorum_rs::agents::{PersistenceStore, Proposal, ProposalRecord};

/// Characters a scripted token stands for.
pub const CHARS_PER_TOKEN: usize = 4;

/// One scripted answer: a call to the named tool with these arguments, plain
/// text, or a `400` refusal with this message.
#[derive(Clone, Debug)]
pub enum Reply {
    Call(&'static str, String),
    Text(String),
    Refuse(&'static str),
}

#[derive(Default)]
struct State {
    replies: VecDeque<Reply>,
    bodies: Vec<Value>,
    calls: u32,
}

/// The endpoint and what it has seen.
pub struct ScriptedEndpoint {
    pub server: MockServer,
    state: Arc<Mutex<State>>,
}

struct Responder {
    state: Arc<Mutex<State>>,
    text_calls: bool,
}

impl Respond for Responder {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let body: Value = serde_json::from_slice(&request.body).unwrap_or(Value::Null);
        let mut state = self.state.lock().expect("lock");
        let cached = state
            .bodies
            .last()
            .map(|previous| common_prefix(&prompt_text(previous), &prompt_text(&body)))
            .unwrap_or(0);
        let prompt_chars = prompt_text(&body).len();
        state.bodies.push(body);
        state.calls += 1;
        let id = format!("call_{}", state.calls);
        let reply = state
            .replies
            .pop_front()
            .unwrap_or_else(|| Reply::Text("the script has no reply for this request".into()));
        let (content, tool_calls, finish) = match reply {
            Reply::Refuse(message) => {
                return ResponseTemplate::new(400)
                    .set_body_json(json!({"error": {"message": message}}));
            }
            Reply::Text(text) => (json!(text), Value::Null, "stop"),
            Reply::Call(name, arguments) if self.text_calls => {
                let call = format!(
                    "<tool_call>\n{{\"name\": \"{name}\", \"arguments\": {arguments}}}\n</tool_call>"
                );
                (json!(call), Value::Null, "stop")
            }
            Reply::Call(name, arguments) => (
                Value::Null,
                json!([{
                    "id": id,
                    "type": "function",
                    "function": {"name": name, "arguments": arguments}
                }]),
                "tool_calls",
            ),
        };
        let mut message = json!({"role": "assistant", "content": content});
        if !tool_calls.is_null() {
            message["tool_calls"] = tool_calls;
        }
        let prompt_tokens = prompt_chars / CHARS_PER_TOKEN;
        ResponseTemplate::new(200).set_body_json(json!({
            "id": "scripted",
            "object": "chat.completion",
            "created": 0,
            "model": "scripted",
            "choices": [{"index": 0, "message": message, "finish_reason": finish}],
            "usage": {
                "prompt_tokens": prompt_tokens,
                "completion_tokens": 10,
                "total_tokens": prompt_tokens + 10,
                "prompt_tokens_details": {"cached_tokens": cached / CHARS_PER_TOKEN}
            }
        }))
    }
}

impl ScriptedEndpoint {
    /// Starts an endpoint; `text_calls` writes tool calls into the reply text.
    pub async fn start(text_calls: bool) -> Self {
        let server = MockServer::start().await;
        let state = Arc::new(Mutex::new(State::default()));
        Mock::given(method("POST"))
            .respond_with(Responder {
                state: state.clone(),
                text_calls,
            })
            .mount(&server)
            .await;
        Self { server, state }
    }

    /// Queues the replies for the next requests.
    pub fn script(&self, replies: impl IntoIterator<Item = Reply>) {
        self.state.lock().expect("lock").replies.extend(replies);
    }

    /// Every request body received so far.
    pub fn bodies(&self) -> Vec<Value> {
        self.state.lock().expect("lock").bodies.clone()
    }
}

/// The part of a body a provider's prompt cache is keyed on: the tool block,
/// then the messages.
pub fn prompt_text(body: &Value) -> String {
    format!(
        "{}{}",
        serialised(body, "tools"),
        serialised(body, "messages")
    )
}

/// A field of the body serialised alone, or empty when absent.
pub fn serialised(body: &Value, field: &str) -> String {
    body.get(field)
        .map(|v| serde_json::to_string(v).unwrap_or_default())
        .unwrap_or_default()
}

/// Length in bytes of the common prefix of two strings.
pub fn common_prefix(a: &str, b: &str) -> usize {
    a.bytes().zip(b.bytes()).take_while(|(x, y)| x == y).count()
}

pub fn messages(body: &Value) -> Vec<Value> {
    body.get("messages")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
}

/// A job's store: the seat's scratchpad and the history of finished rounds.
#[derive(Debug, Default)]
pub struct JobStore {
    values: Mutex<HashMap<String, String>>,
    rounds: Mutex<HashMap<u32, Vec<ProposalRecord>>>,
}

impl JobStore {
    pub fn finish_round(&self, round: u32, proposals: &[(&str, &str)]) {
        let records = proposals
            .iter()
            .map(|(author, content)| ProposalRecord {
                round,
                author_agent_id: (*author).to_string(),
                proposal: Proposal {
                    thought_process: format!("{author} reasoned in round {round}."),
                    content: (*content).to_string(),
                    ..Default::default()
                },
                evaluations: vec![],
                aggregated_score: 0.0,
            })
            .collect();
        self.rounds.lock().expect("lock").insert(round, records);
    }
}

#[async_trait]
impl PersistenceStore for JobStore {
    async fn get(&self, key: &str) -> anyhow::Result<Option<String>> {
        Ok(self.values.lock().expect("lock").get(key).cloned())
    }
    async fn append(&self, key: &str, content: &str) -> anyhow::Result<()> {
        let mut values = self.values.lock().expect("lock");
        let entry = values.entry(key.to_string()).or_default();
        if !entry.is_empty() {
            entry.push('\n');
        }
        entry.push_str(content);
        Ok(())
    }
    async fn set(&self, key: &str, content: &str) -> anyhow::Result<()> {
        self.values
            .lock()
            .expect("lock")
            .insert(key.to_string(), content.to_string());
        Ok(())
    }
    async fn get_round_history(&self, round: u32) -> anyhow::Result<Option<Vec<ProposalRecord>>> {
        Ok(self.rounds.lock().expect("lock").get(&round).cloned())
    }
}
