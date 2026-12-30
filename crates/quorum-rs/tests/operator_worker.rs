//! One worker for every agent of an operator, over a broker of the test's own.

use anyhow::Result;
use async_nats::jetstream::{self, stream};
use async_trait::async_trait;
use futures::StreamExt;
use quorum_rs::agents::{
    AgentConfig, AgentContext, ChatCapable, Evaluation, NsedAgent, PersistenceStore, Proposal,
};
use quorum_rs::nats_utils::inbox_prefix;
use quorum_rs::operator_key::{KeyAlgorithms, OperatorKey};
use quorum_rs::operator_lease::{
    LEASE, LeaseError, LeaseLost, OperatorLease, RENEW_INTERVAL, STOP_AFTER, lease_bucket,
    lease_grants, lease_subject, make_lease_bucket,
};
use quorum_rs::operator_list::{OperatorBeat, beat_subject, watch_lists};
use quorum_rs::passthrough::{
    PASSTHROUGH_SUBJECT_SUFFIX, PassthroughError, PassthroughMessage, PassthroughRequest,
    PassthroughResponse,
};
use quorum_rs::workers::{OPERATOR_TASKS_AT_ONCE, OperatorWorker, WorkerConfig};
use serde_json::Value;
use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

const STREAM: &str = "jobs";
const API: &str = "api";
const WAIT: Duration = Duration::from_secs(20);
/// A task is given out again this long after its worker died, and a little.
const REDELIVERY: Duration = Duration::from_secs(45);

struct Broker {
    child: Option<std::process::Child>,
    port: u16,
    monitor: u16,
    dir: tempfile::TempDir,
}

impl Drop for Broker {
    fn drop(&mut self) {
        self.stop();
    }
}

fn free_port() -> u16 {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.local_addr().unwrap().port()
}

/// `None` without `nats-server`.
async fn broker() -> Option<Broker> {
    let mut broker = Broker {
        child: None,
        port: free_port(),
        monitor: free_port(),
        dir: tempfile::tempdir().unwrap(),
    };
    if !broker.start("first").await {
        eprintln!("nats-server not available -- skipping test");
        return None;
    }
    Some(broker)
}

impl Broker {
    /// Starts it with the store named `store`; `false` without `nats-server`.
    async fn start(&mut self, store: &str) -> bool {
        let child = std::process::Command::new("nats-server")
            .args(["-a", "127.0.0.1", "-js", "-p", &self.port.to_string()])
            .args(["-m", &self.monitor.to_string(), "-sd"])
            .arg(self.dir.path().join(store))
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn();
        let Ok(child) = child else {
            return false;
        };
        self.child = Some(child);
        for _ in 0..100 {
            if let Ok(client) = async_nats::connect(self.url()).await {
                make_jobs_stream(&jetstream::new(client)).await;
                return true;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        panic!("nats-server did not start");
    }

    fn stop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }

    fn url(&self) -> String {
        format!("nats://127.0.0.1:{}", self.port)
    }

    async fn client(&self) -> async_nats::Client {
        async_nats::connect(self.url()).await.unwrap()
    }

    /// The subjects under `_INBOX` that a connection listens on.
    async fn inboxes(&self) -> Vec<String> {
        let url = format!("http://127.0.0.1:{}/subsz?subs=1", self.monitor);
        let subsz: Value = reqwest::get(url).await.unwrap().json().await.unwrap();
        let subjects = subsz["subscriptions_list"].as_array().unwrap().iter();
        subjects
            .map(|sub| sub["subject"].as_str().unwrap().to_string())
            .filter(|subject| subject.starts_with("_INBOX."))
            .collect()
    }

    async fn connections(&self) -> u64 {
        let url = format!("http://127.0.0.1:{}/connz", self.monitor);
        let connz: Value = reqwest::get(url).await.unwrap().json().await.unwrap();
        connz["num_connections"].as_u64().unwrap()
    }

    fn worker_config(&self) -> WorkerConfig {
        WorkerConfig::new(self.url(), STREAM.into(), "named by the operator".into())
            .with_api_prefix(API.into())
    }

    async fn operator(&self, agents: &[(&str, Does)]) -> OperatorWorker {
        operator(self.worker_config(), agents).await
    }
}

async fn operator(config: WorkerConfig, agents: &[(&str, Does)]) -> OperatorWorker {
    let mut worker = OperatorWorker::connect(key(), config, None).await.unwrap();
    for (name, does) in agents {
        let agent = Arc::new(Agent {
            id: id(name),
            does: *does,
        });
        let chat = agent.clone();
        worker
            .add(agent, AgentConfig::default(), |w| w.with_chat(chat))
            .unwrap();
    }
    worker
}

async fn make_jobs_stream(js: &jetstream::Context) {
    js.get_or_create_stream(stream::Config {
        name: STREAM.into(),
        subjects: vec!["nsed.*.task.>".into(), format!("{API}.jobs.>")],
        ..Default::default()
    })
    .await
    .unwrap();
}

fn key() -> OperatorKey {
    OperatorKey::from_secret(&[7; 32], &KeyAlgorithms::default()).unwrap()
}

fn id(agent: &str) -> String {
    format!("{}.{agent}", key().id())
}

#[derive(Debug, Clone, Copy)]
enum Does {
    Answer,
    Hang,
    MissItsModel,
    /// Adds its name to its notes and answers with them.
    TakeNotes,
}

#[derive(Debug, Clone)]
struct Agent {
    id: String,
    does: Does,
}

#[async_trait]
impl NsedAgent for Agent {
    async fn propose(&self, context: &AgentContext) -> Result<Proposal> {
        let content = match self.does {
            Does::Answer => format!("from {}", self.id),
            Does::Hang => std::future::pending().await,
            Does::MissItsModel => anyhow::bail!("model not found"),
            Does::TakeNotes => {
                let store: &Arc<dyn PersistenceStore> = context.store.as_ref().unwrap();
                store.append("scratchpad", &self.id).await?;
                store.get("scratchpad").await?.unwrap()
            }
        };
        Ok(Proposal {
            content,
            ..Default::default()
        })
    }

    async fn evaluate(&self, _: &AgentContext) -> Result<Vec<(String, Evaluation)>> {
        Ok(Vec::new())
    }

    fn name(&self) -> String {
        self.id.clone()
    }
}

#[async_trait]
impl ChatCapable for Agent {
    async fn chat(
        &self,
        _: Vec<async_openai::types::ChatCompletionRequestMessage>,
    ) -> Result<String> {
        Ok(format!("from {}", self.id))
    }
}

async fn give_task(js: &jetstream::Context, job: &str, agent: &str, round: u32) {
    let context = AgentContext {
        round_number: round,
        ..Default::default()
    };
    let subject = format!("nsed.{job}.task.{}.propose", id(agent));
    js.publish(subject, serde_json::to_vec(&context).unwrap().into())
        .await
        .unwrap()
        .await
        .unwrap();
}

async fn next(messages: &mut async_nats::Subscriber, wait: Duration) -> (String, Value) {
    let message = tokio::time::timeout(wait, messages.next())
        .await
        .expect("a message in time")
        .unwrap();
    let body = serde_json::from_slice(&message.payload).unwrap();
    (message.subject.to_string(), body)
}

fn run(worker: OperatorWorker) -> tokio::task::JoinHandle<Result<()>> {
    tokio::spawn(async move { worker.run(CancellationToken::new()).await })
}

#[tokio::test]
async fn three_agents_answer_one_job_over_one_connection_and_one_consumer() {
    let Some(broker) = broker().await else {
        return;
    };
    let client = broker.client().await;
    let js = jetstream::new(client.clone());
    let mut proposals = client.subscribe("nsed.job.result.*.*.*.*").await.unwrap();
    client.flush().await.unwrap();
    let before = broker.connections().await;

    let names = ["one", "two", "three"];
    let running = run(broker
        .operator(&names.map(|name| (name, Does::Answer)))
        .await);
    let mut expected = HashSet::new();
    for round in [1, 2] {
        for name in names {
            give_task(&js, "job", name, round).await;
            let subject = format!("nsed.job.result.{round}.{}.propose", id(name));
            expected.insert((subject, format!("from {}", id(name))));
        }
    }
    let mut answered = HashSet::new();
    for _ in 0..expected.len() {
        let (subject, proposal) = next(&mut proposals, WAIT).await;
        answered.insert((subject, proposal["content"].as_str().unwrap().to_string()));
    }
    assert_eq!(answered, expected);

    assert_eq!(broker.connections().await, before + 1);
    let own = format!("{}.", inbox_prefix(key().id()));
    let inboxes = broker.inboxes().await;
    assert!(inboxes.iter().any(|i| i.starts_with(&own)), "{inboxes:?}");
    assert!(!inboxes.iter().any(|i| i.contains("absent")), "{inboxes:?}");
    let mut jobs = js.get_stream(STREAM).await.unwrap();
    assert_eq!(jobs.info().await.unwrap().state.consumer_count, 1);
    let consumer = jobs
        .consumer_info(format!("agent_{}", key().id()))
        .await
        .unwrap();
    assert_eq!(
        consumer.config.filter_subject,
        format!("nsed.*.task.{}.>", key().id())
    );
    assert_eq!(
        consumer.config.max_ack_pending,
        OPERATOR_TASKS_AT_ONCE as i64
    );
    running.abort();
}

#[tokio::test]
async fn a_slow_agent_holds_no_other_and_an_unlisted_or_paused_one_fails_at_once() {
    let Some(broker) = broker().await else {
        return;
    };
    let client = broker.client().await;
    let js = jetstream::new(client.clone());
    let mut results = client.subscribe("nsed.*.result.1.>").await.unwrap();
    let mut errors = client
        .subscribe("nsed.*.result.event.agent_error")
        .await
        .unwrap();
    let agents = [("slow", Does::Hang), ("quick", Does::Answer)];
    let mut worker = broker.operator(&agents).await;
    let paused = Arc::new(Agent {
        id: id("paused"),
        does: Does::Answer,
    });
    worker
        .add(paused, AgentConfig::default(), |w| {
            w.pause();
            w
        })
        .unwrap();
    let running = run(worker);

    for job in 0..20 {
        give_task(&js, &format!("slow-{job}"), "slow", 1).await;
    }
    give_task(&js, "job", "quick", 1).await;
    let (subject, _) = next(&mut results, WAIT).await;
    assert_eq!(
        subject,
        format!("nsed.job.result.1.{}.propose", id("quick"))
    );

    give_task(&js, "job", "gone", 1).await;
    let (subject, marker) = next(&mut results, WAIT).await;
    assert_eq!(
        subject,
        format!("nsed.job.result.1.{}.propose.failed", id("gone"))
    );
    assert_eq!(marker["agent_id"], id("gone"));
    assert_eq!(marker["round"], 1);
    let error = marker["error"].as_str().unwrap();
    assert!(error.contains("lists no agent 'gone'"), "{error}");
    assert_eq!(next(&mut errors, WAIT).await.1, marker);

    give_task(&js, "job", "paused", 1).await;
    let (_, marker) = next(&mut results, WAIT).await;
    assert_eq!(marker["error"], "agent 'paused' is paused");
    running.abort();
}

#[tokio::test]
async fn a_stop_reaches_every_agent_of_its_job_and_no_other_job() {
    let Some(broker) = broker().await else {
        return;
    };
    let client = broker.client().await;
    let js = jetstream::new(client.clone());
    let mut working = client
        .subscribe("nsed.*.result.event.agent_working")
        .await
        .unwrap();
    let mut results = client.subscribe("nsed.*.result.1.>").await.unwrap();
    let agents = [("one", Does::Hang), ("two", Does::Hang)];
    let running = run(broker.operator(&agents).await);
    for (job, agent) in [("stopped", "one"), ("stopped", "two"), ("other", "one")] {
        give_task(&js, job, agent, 1).await;
        next(&mut working, WAIT).await;
    }
    let stop = "nsed.stopped.result.event.job_stop";
    // The broker's receipt for a message that is kept, and a stop of another job.
    let kept = format!("{API}.jobs.any");
    let asked = client.publish_with_reply(kept, stop, "{}".into());
    asked.await.unwrap();
    let another = r#"{"job_id":"other"}"#;
    client.publish(stop, another.into()).await.unwrap();
    let early = tokio::time::timeout(Duration::from_secs(1), results.next()).await;
    assert!(
        early.is_err(),
        "stopped by a message that is no stop: {early:?}"
    );
    let named = r#"{"job_id":"stopped"}"#;
    client.publish(stop, named.into()).await.unwrap();

    let mut confirmed = HashSet::new();
    for _ in 0..2 {
        let (subject, marker) = next(&mut results, WAIT).await;
        assert_eq!(marker["reason"], "stopped");
        confirmed.insert(subject);
    }
    let marker = |name| format!("nsed.stopped.result.1.{}.propose.failed", id(name));
    assert_eq!(confirmed, ["one", "two"].map(marker).into());
    let more = tokio::time::timeout(Duration::from_secs(1), results.next()).await;
    assert!(more.is_err(), "another job was stopped: {more:?}");
    running.abort();
}

#[tokio::test]
async fn two_agents_in_one_job_keep_their_own_notes() {
    let Some(broker) = broker().await else {
        return;
    };
    let client = broker.client().await;
    let js = jetstream::new(client.clone());
    let mut results = client.subscribe("nsed.*.result.*.>").await.unwrap();
    let agents = [("one", Does::TakeNotes), ("two", Does::TakeNotes)];
    let running = run(broker.operator(&agents).await);
    for (agent, round, notes) in [
        ("one", 1, id("one")),
        ("two", 1, id("two")),
        ("one", 2, id("one").repeat(2)),
    ] {
        give_task(&js, "job", agent, round).await;
        loop {
            let (subject, proposal) = next(&mut results, WAIT).await;
            if subject.ends_with(".propose") {
                assert_eq!(proposal["content"], notes);
                break;
            }
        }
    }
    running.abort();
}

#[tokio::test]
async fn a_direct_call_reaches_the_agent_it_names() {
    let Some(broker) = broker().await else {
        return;
    };
    let client = broker.client().await;
    let running = run(broker.operator(&[("one", Does::Answer)]).await);
    let call = |name: &str| {
        let request = PassthroughRequest {
            session_id: "s".into(),
            operator_principal: "caller".into(),
            messages: vec![PassthroughMessage {
                role: "user".into(),
                content: "hello".into(),
            }],
        };
        let subject = format!("nsed.agent.{}.{PASSTHROUGH_SUBJECT_SUFFIX}", id(name));
        let client = client.clone();
        async move {
            let body: bytes::Bytes = serde_json::to_vec(&request).unwrap().into();
            for _ in 0..50 {
                if let Ok(reply) = client.request(subject.clone(), body.clone()).await {
                    return reply.payload;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            panic!("nobody answers {subject}");
        }
    };
    let reply: PassthroughResponse = serde_json::from_slice(&call("one").await).unwrap();
    assert_eq!(reply.content, format!("from {}", id("one")));
    let refused: PassthroughError = serde_json::from_slice(&call("gone").await).unwrap();
    assert!(refused.error.contains("lists no agent 'gone'"));
    running.abort();
}

#[tokio::test]
async fn a_list_is_kept_before_a_beat_and_sent_again_when_the_broker_lost_it() {
    let Some(mut broker) = broker().await else {
        return;
    };
    let client = broker.client().await;
    let mut beats = client.subscribe(beat_subject(API, "*")).await.unwrap();
    client.flush().await.unwrap();
    let running = run(broker.operator(&[("one", Does::Answer)]).await);
    let early = tokio::time::timeout(Duration::from_secs(2), beats.next()).await;
    assert!(early.is_err(), "a beat before the list is kept: {early:?}");

    let mut lists = Box::pin(watch_lists(&jetstream::new(client), API).await.unwrap());
    let kept = tokio::time::timeout(WAIT, lists.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(kept.agents[0].agent_id, "one");
    let derived = key().agent_key("one").unwrap().public_key_hex();
    assert_eq!(kept.agents[0].agent_pubkey, Some(derived));
    let beat = tokio::time::timeout(WAIT, beats.next())
        .await
        .unwrap()
        .unwrap();
    let beat = OperatorBeat::read(&beat.subject, &beat.payload).unwrap();
    assert_eq!((beat.revision, beat.down), (kept.revision, Vec::new()));

    broker.stop();
    assert!(broker.start("second").await);
    let js = jetstream::new(broker.client().await);
    let mut lists = Box::pin(watch_lists(&js, API).await.unwrap());
    let again = tokio::time::timeout(WAIT * 2, lists.next())
        .await
        .expect("the list again")
        .unwrap()
        .unwrap();
    assert_eq!(again, kept);
    running.abort();
}

#[tokio::test]
async fn a_beat_names_the_paused_agent_and_the_one_whose_model_is_gone() {
    let Some(broker) = broker().await else {
        return;
    };
    let client = broker.client().await;
    let js = jetstream::new(client.clone());
    drop(watch_lists(&js, API).await.unwrap());
    let mut errors = client
        .subscribe("nsed.*.result.event.agent_error")
        .await
        .unwrap();
    let agents = [("up", Does::Answer), ("gone", Does::MissItsModel)];
    let mut worker = broker.operator(&agents).await;
    let paused = Arc::new(Agent {
        id: id("paused"),
        does: Does::Answer,
    });
    worker
        .add(paused, AgentConfig::default(), |w| {
            w.pause();
            w
        })
        .unwrap();
    let running = run(worker);
    give_task(&js, "job", "gone", 1).await;
    next(&mut errors, WAIT).await;

    let mut beats = client.subscribe(beat_subject(API, "*")).await.unwrap();
    let beat = tokio::time::timeout(WAIT, beats.next())
        .await
        .expect("a beat")
        .unwrap();
    let beat = OperatorBeat::read(&beat.subject, &beat.payload).unwrap();
    assert_eq!(beat.down, ["gone", "paused"]);
    running.abort();
}

#[tokio::test]
async fn an_agent_says_once_per_job_that_it_is_in_it() {
    let Some(broker) = broker().await else {
        return;
    };
    let client = broker.client().await;
    let js = jetstream::new(client.clone());
    let mut accepted = client
        .subscribe("nsed.*.result.event.agent_accepted")
        .await
        .unwrap();
    let mut acks = client.subscribe(format!("{API}.jobs.ack.>")).await.unwrap();
    let agents = [("one", Does::Answer), ("two", Does::Answer)];
    let running = run(broker.operator(&agents).await);
    let tasks = [("job", "one", 1), ("job", "two", 1), ("other", "one", 1)];
    for (job, agent, round) in tasks
        .into_iter()
        .chain([("job", "one", 2), ("job", "gone", 1)])
    {
        give_task(&js, job, agent, round).await;
    }

    let mut said = HashSet::new();
    let mut acked = HashSet::new();
    for _ in tasks {
        let (subject, event) = next(&mut accepted, WAIT).await;
        said.insert((subject, event["agent_id"].as_str().unwrap().to_string()));
        let (subject, ack) = next(&mut acks, WAIT).await;
        assert_eq!(ack["status"], "Accepted");
        acked.insert(subject);
    }
    let event = |(job, agent, _)| {
        let subject = format!("nsed.{job}.result.event.agent_accepted");
        (subject, id(agent))
    };
    assert_eq!(said, tasks.map(event).into());
    let ack = |(job, agent, _)| format!("{API}.jobs.ack.{job}.{}", id(agent));
    assert_eq!(acked, tasks.map(ack).into());
    let more = tokio::time::timeout(Duration::from_secs(1), accepted.next()).await;
    assert!(
        more.is_err(),
        "said again, or for an unlisted agent: {more:?}"
    );
    running.abort();
}

#[tokio::test]
async fn a_task_a_killed_process_held_is_answered_once_by_the_next_one() {
    let Some(broker) = broker().await else {
        return;
    };
    let client = broker.client().await;
    let js = jetstream::new(client.clone());
    let mut working = client
        .subscribe("nsed.*.result.event.agent_working")
        .await
        .unwrap();
    let mut results = client.subscribe("nsed.*.result.1.>").await.unwrap();

    // A runtime of its own, so that dropping it ends the running task too.
    let first = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .unwrap();
    let config = broker.worker_config();
    first.spawn(async move {
        operator(config, &[("one", Does::Hang)])
            .await
            .run(CancellationToken::new())
            .await
    });
    give_task(&js, "job", "one", 1).await;
    next(&mut working, WAIT).await;
    first.shutdown_background();

    let running = run(broker.operator(&[("one", Does::Answer)]).await);
    let (subject, _) = next(&mut results, REDELIVERY).await;
    assert_eq!(subject, format!("nsed.job.result.1.{}.propose", id("one")));

    let twice = tokio::time::timeout(Duration::from_secs(1), results.next()).await;
    assert!(twice.is_err(), "answered twice: {twice:?}");
    let jobs = js.get_stream(STREAM).await.unwrap();
    let consumer = jobs
        .consumer_info(format!("agent_{}", key().id()))
        .await
        .unwrap();
    assert_eq!((consumer.num_ack_pending, consumer.num_pending), (0, 0));
    running.abort();
}

#[tokio::test]
async fn an_agent_is_added_once_under_its_operator_with_nothing_the_worker_ignores() {
    let Some(broker) = broker().await else {
        return;
    };
    let mut worker = broker.operator(&[("one", Does::Answer)]).await;
    let mut add = |id: String, config: AgentConfig, hold: bool| {
        let does = Does::Answer;
        let held = |w: quorum_rs::NatsNsedWorker| w.with_response_buffer(Duration::ZERO);
        let agent = Arc::new(Agent { id, does });
        let added = if hold {
            worker.add(agent, config, held)
        } else {
            worker.add(agent, config, |w| w)
        };
        added.err().map(|e| e.to_string()).unwrap_or_default()
    };
    let capped = AgentConfig {
        max_concurrent_jobs: Some(1),
        ..Default::default()
    };
    let plain = AgentConfig::default;
    assert!(add(id("one"), plain(), false).contains("twice"));
    assert!(add("other.one".into(), plain(), false).contains("no agent of operator"));
    assert!(add(id("two"), capped, false).contains("max_concurrent_jobs"));
    assert!(add(id("two"), plain(), true).contains("response buffer"));
    assert_eq!(add(id("two"), plain(), false), "");
}

/// A way to the broker that can be cut: the connections stay open and nothing
/// passes any more.
struct Cable {
    port: u16,
    cut: tokio::sync::watch::Sender<bool>,
}

impl Cable {
    async fn to(broker: &Broker) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (cut, is_cut) = tokio::sync::watch::channel(false);
        let to = broker.port;
        tokio::spawn(async move {
            while let Ok((near, _)) = listener.accept().await {
                let far = tokio::net::TcpStream::connect(("127.0.0.1", to)).await;
                let Ok(far) = far else { continue };
                let (near_read, near_write) = near.into_split();
                let (far_read, far_write) = far.into_split();
                tokio::spawn(pass(near_read, far_write, is_cut.clone()));
                tokio::spawn(pass(far_read, near_write, is_cut.clone()));
            }
        });
        Self { port, cut }
    }

    fn config(&self, broker: &Broker) -> WorkerConfig {
        WorkerConfig {
            nats_url: format!("nats://127.0.0.1:{}", self.port),
            ..broker.worker_config()
        }
    }
}

async fn pass(
    mut from: tokio::net::tcp::OwnedReadHalf,
    mut to: tokio::net::tcp::OwnedWriteHalf,
    mut is_cut: tokio::sync::watch::Receiver<bool>,
) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut bytes = vec![0; 64 * 1024];
    while let Ok(read @ 1..) = from.read(&mut bytes).await {
        if is_cut.wait_for(|cut| !cut).await.is_err() {
            return;
        }
        if to.write_all(&bytes[..read]).await.is_err() {
            return;
        }
    }
}

fn lease(js: &jetstream::Context) -> OperatorLease {
    OperatorLease::new(js.clone(), API, key().id())
}

/// The time in which another process takes over, with a little for a slow host.
const TAKEOVER: Duration = Duration::from_secs(30);

#[tokio::test]
async fn a_second_process_does_nothing_until_the_first_is_killed_and_then_takes_over() {
    let Some(broker) = broker().await else {
        return;
    };
    let client = broker.client().await;
    let js = jetstream::new(client.clone());
    let mut lists = Box::pin(watch_lists(&js, API).await.unwrap());
    let first = run(broker.operator(&[("one", Does::Answer)]).await);
    let list = tokio::time::timeout(WAIT, lists.next()).await;
    let list = list.unwrap().unwrap().unwrap();

    let second = run(broker.operator(&[("two", Does::Answer)]).await);
    let longer_than_a_lease = LEASE + RENEW_INTERVAL;
    let early = tokio::time::timeout(longer_than_a_lease, lists.next()).await;
    assert!(early.is_err(), "announced beside the first: {early:?}");
    give_task(&js, "job", "one", 1).await;
    let refused = lease(&js).hold().await.unwrap_err();
    let LeaseError::Held { host } = &refused else {
        panic!("{refused}");
    };
    assert!(refused.to_string().contains(host.as_str()), "{refused}");

    let killed = std::time::Instant::now();
    first.abort();
    let next = tokio::time::timeout(TAKEOVER, lists.next()).await;
    let next = next.expect("a takeover").unwrap().unwrap();
    println!("taken over after {:?}", killed.elapsed());
    assert_eq!(next.agents[0].agent_id, "two");
    assert!(next.revision > list.revision);
    second.abort();
}

#[tokio::test]
async fn a_process_cut_off_stops_before_its_lease_lapses_and_its_task_is_answered_once() {
    let Some(broker) = broker().await else {
        return;
    };
    let client = broker.client().await;
    let js = jetstream::new(client.clone());
    let mut working = client
        .subscribe("nsed.*.result.event.agent_working")
        .await
        .unwrap();
    let mut results = client.subscribe("nsed.*.result.1.>").await.unwrap();
    let cable = Cable::to(&broker).await;
    let first = operator(cable.config(&broker), &[("one", Does::Hang)]).await;
    let first = run(first);
    give_task(&js, "job", "one", 1).await;
    next(&mut working, WAIT).await;
    let second = run(broker.operator(&[("one", Does::Answer)]).await);

    let cut = std::time::Instant::now();
    cable.cut.send(true).unwrap();
    let ended = tokio::time::timeout(LEASE, first).await;
    let ended = ended.expect("ends before the lease lapses");
    println!("stopped after {:?}", cut.elapsed());
    assert!(cut.elapsed() >= STOP_AFTER - RENEW_INTERVAL - Duration::from_secs(1));
    let error = ended.unwrap().unwrap_err();
    assert_eq!(
        error.downcast_ref(),
        Some(&LeaseLost(key().id().to_string()))
    );
    cable.cut.send(false).unwrap();

    let (subject, _) = next(&mut results, REDELIVERY).await;
    println!("answered after {:?}", cut.elapsed());
    assert_eq!(subject, format!("nsed.job.result.1.{}.propose", id("one")));
    let twice = tokio::time::timeout(Duration::from_secs(5), results.next()).await;
    assert!(twice.is_err(), "answered twice: {twice:?}");
    second.abort();
}

#[tokio::test]
async fn a_renewal_whose_confirmation_was_lost_does_not_end_the_lease() {
    let Some(broker) = broker().await else {
        return;
    };
    let js = jetstream::new(broker.client().await);
    let mut mine = lease(&js);
    mine.hold().await.unwrap();
    // The broker took the same entry again and this process has not heard.
    let entries = js.get_key_value(lease_bucket(API)).await.unwrap();
    let entry = entries.get(key().id()).await.unwrap().unwrap();
    entries.put(key().id(), entry).await.unwrap();

    mine.hold().await.unwrap();
    let other = lease(&js).hold().await;
    assert!(matches!(other, Err(LeaseError::Held { .. })), "{other:?}");
}

#[tokio::test]
async fn an_operator_needs_its_two_subjects_alone_and_reads_no_other_s_host() {
    let Some(broker) = broker().await else {
        return;
    };
    let js = jetstream::new(broker.client().await);
    make_lease_bucket(&js, API).await.unwrap();
    OperatorLease::new(js, API, "other").hold().await.unwrap();

    let allow = format!("{:?}", lease_grants(API, key().id()));
    let port = free_port();
    let conf = broker.dir.path().join("narrow.conf");
    let store = broker.dir.path().join("first");
    std::fs::write(
        &conf,
        format!(
            "listen: \"127.0.0.1:{port}\"\njetstream {{ store_dir: {store:?} }}\n\
             authorization {{ users: [{{ user: op, password: op, permissions: {{ \
             publish: {allow}, subscribe: [\"_INBOX.>\"] }} }}] }}\n"
        ),
    )
    .unwrap();
    // The same store under a server that holds the operator to its grants.
    let mut broker = broker;
    broker.stop();
    broker.port = port;
    broker.child = Some(
        std::process::Command::new("nats-server")
            .arg("-c")
            .arg(&conf)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap(),
    );
    let mut narrow = None;
    for _ in 0..100 {
        let options = async_nats::ConnectOptions::with_user_and_password("op".into(), "op".into());
        narrow = options.connect(broker.url()).await.ok();
        if narrow.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let mut js = jetstream::new(narrow.expect("a connection"));
    js.set_timeout(Duration::from_secs(1));

    let mut own = lease(&js);
    own.hold().await.unwrap();
    own.hold().await.unwrap();
    let second = lease(&js).hold().await;
    assert!(matches!(second, Err(LeaseError::Held { .. })), "{second:?}");
    // Neither written nor read, so its host is not told.
    let other = OperatorLease::new(js, API, "other").hold().await;
    assert!(matches!(other, Err(LeaseError::Nats(_))), "{other:?}");
}

#[test]
fn the_names_a_credential_holds_are_fixed() {
    assert_eq!(lease_bucket("a.b"), "a_b_operator_leases");
    let subject = lease_subject("api", "acme");
    assert_eq!(subject, "$KV.api_operator_leases.acme");
    let read = "$JS.API.DIRECT.GET.KV_api_operator_leases.$KV.api_operator_leases.acme";
    assert_eq!(lease_grants("api", "acme"), [subject, read.to_string()]);
}

#[tokio::test]
async fn a_process_that_is_shut_down_lets_the_next_one_take_over_at_once() {
    let Some(broker) = broker().await else {
        return;
    };
    let client = broker.client().await;
    let js = jetstream::new(client.clone());
    let mut working = client
        .subscribe("nsed.*.result.event.agent_working")
        .await
        .unwrap();
    let mut results = client.subscribe("nsed.*.result.1.>").await.unwrap();
    let mut lists = Box::pin(watch_lists(&js, API).await.unwrap());
    let shutdown = CancellationToken::new();
    let (first, signal) = (
        broker.operator(&[("one", Does::Hang)]).await,
        shutdown.clone(),
    );
    let first = tokio::spawn(async move { first.run(signal).await });
    tokio::time::timeout(WAIT, lists.next()).await.unwrap();
    give_task(&js, "job", "one", 1).await;
    next(&mut working, WAIT).await;
    let second = run(broker.operator(&[("one", Does::Answer)]).await);

    shutdown.cancel();
    let released = std::time::Instant::now();
    first.await.unwrap().unwrap();
    let list = tokio::time::timeout(RENEW_INTERVAL * 2, lists.next()).await;
    list.expect("a takeover").unwrap().unwrap();
    println!("taken over after {:?}", released.elapsed());

    let (subject, _) = next(&mut results, REDELIVERY).await;
    assert_eq!(subject, format!("nsed.job.result.1.{}.propose", id("one")));
    second.abort();
}

#[tokio::test]
async fn a_process_that_waits_for_the_lease_can_be_shut_down_and_releases_no_other_s() {
    let Some(broker) = broker().await else {
        return;
    };
    let js = jetstream::new(broker.client().await);
    lease(&js).hold().await.unwrap();
    let shutdown = CancellationToken::new();
    let (waiting, signal) = (broker.operator(&[]).await, shutdown.clone());
    let waiting = tokio::spawn(async move { waiting.run(signal).await });
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert!(!waiting.is_finished());
    shutdown.cancel();
    let ended = tokio::time::timeout(Duration::from_secs(1), waiting).await;
    ended.expect("ends at once").unwrap().unwrap();
    let other = lease(&js).hold().await;
    assert!(matches!(other, Err(LeaseError::Held { .. })), "{other:?}");
}
