//! An operator's agents come, go and are marked down while its worker runs.

#[path = "support/broker.rs"]
mod broker;

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Result;
use async_nats::Subscriber;
use async_nats::jetstream::{self, consumer::PullConsumer};
use async_trait::async_trait;
use broker::{API, Broker, STREAM, broker};
use futures::{Stream, StreamExt};
use quorum_rs::agents::{AgentConfig, AgentContext, ChatCapable, Evaluation, NsedAgent, Proposal};
use quorum_rs::llms::{AiModel, LlmError, StubModel};
use quorum_rs::operator_key::{KeyAlgorithms, OperatorKey};
use quorum_rs::operator_list::{ListError, OperatorBeat, OperatorList, beat_subject, watch_lists};
use quorum_rs::providers::key_agents::KeyAgent;
use quorum_rs::workers::OperatorWorker;
use serde_json::Value;
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;

const WAIT: Duration = Duration::from_secs(25);

/// What each agent's next tasks end in; one with nothing left to do answers.
type Script = Arc<Mutex<HashMap<String, Vec<fn() -> LlmError>>>>;

#[derive(Debug, Clone)]
struct Agent {
    config: AgentConfig,
    script: Script,
    /// An agent called `slow` answers when it is let.
    gate: Arc<Semaphore>,
    started: Arc<AtomicUsize>,
}

#[async_trait]
impl NsedAgent for Agent {
    async fn propose(&self, _: &AgentContext) -> Result<Proposal> {
        let name = self.config.name.rsplit('.').next().unwrap();
        self.started.fetch_add(1, Ordering::SeqCst);
        if name == "slow" {
            self.gate.acquire().await?.forget();
        }
        let failure = self.script.lock().unwrap().get_mut(name).and_then(Vec::pop);
        if let Some(failure) = failure {
            return Err(failure().into());
        }
        Ok(Proposal {
            content: format!("{name} on {}", self.config.context_window),
            ..Default::default()
        })
    }
    async fn evaluate(&self, _: &AgentContext) -> Result<Vec<(String, Evaluation)>> {
        Ok(Vec::new())
    }
    fn name(&self) -> String {
        self.config.name.clone()
    }
}

#[async_trait]
impl ChatCapable for Agent {
    async fn chat(
        &self,
        _: Vec<async_openai::types::ChatCompletionRequestMessage>,
    ) -> Result<String> {
        Ok("hi".into())
    }
}

fn key() -> OperatorKey {
    OperatorKey::from_secret(&[7; 32], &KeyAlgorithms::default()).unwrap()
}

fn id(agent: &str) -> String {
    format!("{}.{agent}", key().id())
}

fn agent(name: &str) -> KeyAgent {
    KeyAgent {
        config: AgentConfig {
            name: id(name),
            model_name: format!("vendor/{name}"),
            ..Default::default()
        },
        model: Box::new(StubModel::new("stub".into())),
    }
}

struct Running {
    _broker: Broker,
    worker: Arc<OperatorWorker>,
    script: Script,
    gate: Arc<Semaphore>,
    started: Arc<AtomicUsize>,
    js: jetstream::Context,
    results: Subscriber,
    beats: Subscriber,
    lists: std::pin::Pin<Box<dyn Stream<Item = Result<OperatorList, ListError>>>>,
}

impl Running {
    /// `None` without a broker.
    async fn with(names: &[&str]) -> Option<Self> {
        let broker = broker().await?;
        let client = broker.client().await;
        let js = jetstream::new(client.clone());
        let worker = OperatorWorker::connect(key(), broker.worker_config(), None)
            .await
            .unwrap();
        let beats = client.subscribe(beat_subject(API, key().id())).await;
        let running = Self {
            worker: Arc::new(worker),
            script: Script::default(),
            gate: Arc::new(Semaphore::new(0)),
            started: Arc::default(),
            results: client.subscribe("nsed.*.result.*.>").await.unwrap(),
            beats: beats.unwrap(),
            lists: Box::pin(watch_lists(&js, API).await.unwrap()),
            js,
            _broker: broker,
        };
        client.flush().await.unwrap();
        running.set(names.iter().map(|name| agent(name)).collect());
        let worker = running.worker.clone();
        tokio::spawn(async move { worker.run(CancellationToken::new()).await.unwrap() });
        Some(running)
    }

    fn set(&self, agents: Vec<KeyAgent>) {
        let make = |config: AgentConfig, _: Box<dyn AiModel>| {
            Ok(Agent {
                config,
                script: self.script.clone(),
                gate: self.gate.clone(),
                started: self.started.clone(),
            })
        };
        assert!(
            self.worker
                .set_each(agents, make, |worker| worker)
                .is_empty()
        );
    }

    async fn list(&mut self) -> (u64, Vec<String>) {
        let list = tokio::time::timeout(WAIT, self.lists.next()).await;
        let list = list.expect("a list in time").unwrap().unwrap();
        let names = list.agents.into_iter().map(|agent| agent.agent_id);
        (list.revision, names.collect())
    }

    async fn beat(&mut self) -> OperatorBeat {
        let beat = tokio::time::timeout(WAIT, self.beats.next()).await;
        serde_json::from_slice(&beat.expect("a beat in time").unwrap().payload).unwrap()
    }

    /// Lets two beats pass that were made before the change was seen.
    async fn is_down(&mut self, names: &[&str]) {
        let mut down = Vec::new();
        for _ in 0..3 {
            down = self.beat().await.down;
            if down == names {
                return;
            }
        }
        panic!("down are {down:?}, not {names:?}");
    }

    async fn give(&self, job: &str, agent: &str) {
        let context = AgentContext {
            session_id: Some(job.into()),
            round_number: 1,
            ..Default::default()
        };
        let subject = format!("nsed.{job}.task.{}.propose", id(agent));
        let task = serde_json::to_vec(&context).unwrap();
        self.js
            .publish(subject, task.into())
            .await
            .unwrap()
            .await
            .unwrap();
    }

    /// The next proposal's content, or `None` for a task that failed.
    async fn result(&mut self) -> Option<String> {
        loop {
            let result = tokio::time::timeout(WAIT, self.results.next()).await;
            let result = result.expect("a result in time").unwrap();
            let body: Value = serde_json::from_slice(&result.payload).unwrap();
            if result.subject.ends_with(".propose") {
                return Some(body["content"].as_str().unwrap().to_string());
            }
            if result.subject.ends_with(".propose.failed") {
                return None;
            }
        }
    }

    async fn fails(&mut self, agent: &str, failures: &[fn() -> LlmError]) {
        let script = failures.to_vec();
        self.script.lock().unwrap().insert(agent.into(), script);
        for (n, _) in failures.iter().enumerate() {
            self.give(&format!("{agent}-{n}"), agent).await;
            assert_eq!(self.result().await, None);
        }
    }
}

#[tokio::test]
async fn agents_come_and_go_while_the_others_and_the_consumer_stay() {
    let Some(mut running) = Running::with(&["one", "slow"]).await else {
        return;
    };
    let (first, names) = running.list().await;
    assert_eq!(names, ["one", "slow"]);
    let consumer = format!("agent_{}", key().id());
    let created = async |js: &jetstream::Context| {
        let stream = js.get_stream(STREAM).await.unwrap();
        let mut consumer: PullConsumer = stream.get_consumer(&consumer).await.unwrap();
        consumer.info().await.unwrap().created
    };
    running.give("job", "slow").await;
    while running.started.load(Ordering::SeqCst) == 0 {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let before = created(&running.js).await;

    running.set(vec![agent("one"), agent("two")]);
    let (second, names) = running.list().await;
    assert!(second > first);
    assert_eq!(names, ["one", "two"]);
    for name in ["one", "two"] {
        running.give("job", name).await;
        let answer = running.result().await.unwrap();
        assert!(answer.starts_with(name), "{answer}");
    }
    running.give("later", "slow").await;
    assert_eq!(running.result().await, None, "it takes no new task");
    running.gate.add_permits(1);
    let answer = running.result().await.unwrap();
    assert!(answer.starts_with("slow"), "it finishes the one it has");
    assert_eq!(created(&running.js).await, before);
}

#[tokio::test]
async fn a_list_goes_out_when_an_agent_s_settings_change_and_not_when_nothing_did() {
    let Some(mut running) = Running::with(&["one"]).await else {
        return;
    };
    let (first, _) = running.list().await;
    running.set(vec![agent("one")]);
    let mut wider = agent("one");
    wider.config.context_window = 77_777;
    running.set(vec![wider]);
    let (second, _) = running.list().await;
    assert!(second > first);
    running.give("job", "one").await;
    assert_eq!(running.result().await.as_deref(), Some("one on 77777"));
    let more = tokio::time::timeout(Duration::from_secs(1), running.lists.next()).await;
    assert!(
        more.is_err(),
        "two lists for two changes, the start among them"
    );
}

#[tokio::test]
async fn a_list_too_large_for_the_broker_ends_no_operator() {
    let Some(mut running) = Running::with(&["one"]).await else {
        return;
    };
    let (first, _) = running.list().await;
    let mut huge = agent("two");
    huge.config.description = Some("x".repeat(2 << 20));
    running.set(vec![huge]);
    running.is_down(&["one"]).await;
    assert_eq!(
        running.beat().await.revision,
        first,
        "the list it has stays"
    );
    running.set(vec![agent("one"), agent("two")]);
    let (second, names) = running.list().await;
    assert!(second > first);
    assert_eq!(names, ["one", "two"]);
}

fn broken() -> LlmError {
    LlmError::ServerError { status: 500 }
}

fn unknown_model() -> LlmError {
    LlmError::Api {
        status: 404,
        body: String::new(),
    }
}

fn limited() -> LlmError {
    LlmError::RateLimit {
        retry_after_ms: None,
        status: 429,
    }
}

#[tokio::test]
async fn an_agent_whose_calls_fail_is_down_until_one_works_and_the_others_are_not() {
    let Some(mut running) = Running::with(&["bad", "gone", "good", "limited"]).await else {
        return;
    };
    running.list().await;
    running.fails("gone", &[unknown_model]).await;
    running
        .fails("limited", &[limited, limited, limited, || LlmError::NoRoom])
        .await;
    running.fails("bad", &[broken, broken]).await;
    running.give("between", "bad").await;
    assert!(running.result().await.is_some());
    running.fails("bad", &[broken, broken]).await;
    running.is_down(&["gone"]).await;
    running.fails("bad", &[broken]).await;
    running.is_down(&["bad", "gone"]).await;

    // What was learned of a model outlives a change of the agent's settings.
    let mut bad = agent("bad");
    bad.config.context_window = 77_777;
    running.set(vec![bad, agent("gone"), agent("good"), agent("limited")]);
    let (revision, _) = running.list().await;
    let beat = running.beat().await;
    assert_eq!(
        (beat.revision, beat.down),
        (revision, vec!["bad".into(), "gone".into()])
    );

    running.give("again", "bad").await;
    assert!(running.result().await.is_some());
    running.is_down(&["gone"]).await;
}
