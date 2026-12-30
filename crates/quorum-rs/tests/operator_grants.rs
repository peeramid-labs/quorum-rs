//! An operator's worker on a broker that holds it to its grants, whose buckets
//! the grantor made.

use anyhow::Result;
use async_nats::jetstream::{self, stream};
use async_trait::async_trait;
use futures::StreamExt;
use quorum_rs::agents::{AgentConfig, AgentContext, Evaluation, NsedAgent, Proposal};
use quorum_rs::nats_utils::NatsAuth;
use quorum_rs::operator_grants::{OperatorGrants, make_operator_buckets, operator_grants};
use quorum_rs::operator_key::{KeyAlgorithms, OperatorKey};
use quorum_rs::operator_lease::{LEASE, RENEW_INTERVAL, lease_bucket};
use quorum_rs::operator_list::{OperatorList, watch_lists};
use quorum_rs::workers::{OperatorWorker, WorkerConfig};
use std::sync::Arc;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

const STREAM: &str = "jobs";
const API: &str = "api";
const WAIT: Duration = Duration::from_secs(20);

fn key() -> OperatorKey {
    OperatorKey::from_secret(&[7; 32], &KeyAlgorithms::default()).unwrap()
}

fn grants() -> OperatorGrants {
    operator_grants("nsed", API, STREAM, key().id()).unwrap()
}

/// A broker with a user that may do everything and one, `op`, that has the
/// operator's grants.
struct Broker {
    child: std::process::Child,
    url: String,
    dir: tempfile::TempDir,
    all: async_nats::Client,
}

impl Drop for Broker {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// `None` without `nats-server`.
async fn broker() -> Option<Broker> {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    let dir = tempfile::tempdir().unwrap();
    let OperatorGrants {
        publish,
        subscribe,
        answer_within,
    } = grants();
    let conf = dir.path().join("conf");
    std::fs::write(
        &conf,
        format!(
            "listen: \"127.0.0.1:{port}\"\njetstream {{ store_dir: {:?} }}\n\
             authorization {{ users: [ {{ user: all, password: x }}, {{ user: op, password: x, \
             permissions: {{ publish: {publish:?}, subscribe: {subscribe:?}, \
             allow_responses: {{ max: 1, expires: \"{}s\" }} }} }} ] }}\n",
            dir.path().join("store"),
            answer_within.as_secs(),
        ),
    )
    .unwrap();
    let started = std::process::Command::new("nats-server")
        .arg("-c")
        .arg(&conf)
        .arg("-l")
        .arg(dir.path().join("log"))
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
    let Ok(child) = started else {
        eprintln!("nats-server not available -- skipping test");
        return None;
    };
    let url = format!("nats://127.0.0.1:{port}");
    for _ in 0..100 {
        let user = async_nats::ConnectOptions::with_user_and_password("all".into(), "x".into());
        if let Ok(all) = user.connect(&url).await {
            let jobs = stream::Config {
                name: STREAM.into(),
                subjects: vec!["nsed.*.task.>".into(), format!("{API}.jobs.>")],
                ..Default::default()
            };
            let js = jetstream::new(all.clone());
            js.create_stream(jobs).await.unwrap();
            make_operator_buckets(&js, API, key().id()).await.unwrap();
            return Some(Broker {
                child,
                url,
                dir,
                all,
            });
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("nats-server did not start");
}

impl Broker {
    async fn worker(&self, agent: &str) -> Result<OperatorWorker> {
        let mut config = WorkerConfig::new(self.url.clone(), STREAM.into(), String::new())
            .with_api_prefix(API.into());
        config.nats_auth = Some(NatsAuth {
            username: Some("op".into()),
            password: Some("x".into()),
            ..Default::default()
        });
        let mut worker = OperatorWorker::connect(key(), config, None).await?;
        let agent = Arc::new(Agent(format!("{}.{agent}", key().id())));
        worker.add(agent, AgentConfig::default(), |w| w)?;
        Ok(worker)
    }

    /// Gives `agent` a task and waits for its result.
    async fn answers(&self, agent: &str) {
        let id = format!("{}.{agent}", key().id());
        let result = format!("nsed.job.result.0.{id}.propose");
        let mut results = self.all.subscribe(result).await.unwrap();
        let task = serde_json::to_vec(&AgentContext::default()).unwrap();
        let subject = format!("nsed.job.task.{id}.propose");
        self.all.publish(subject, task.into()).await.unwrap();
        let answer = tokio::time::timeout(WAIT, results.next()).await;
        answer.expect("an answer").unwrap();
    }

    /// What the broker refused the operator.
    fn refused(&self) -> Vec<String> {
        let log = std::fs::read_to_string(self.dir.path().join("log")).unwrap();
        let refused = log.lines().filter(|line| line.contains("Violation"));
        refused.map(str::to_string).collect()
    }
}

#[derive(Debug, Clone)]
struct Agent(String);

#[async_trait]
impl NsedAgent for Agent {
    async fn propose(&self, _: &AgentContext) -> Result<Proposal> {
        Ok(Proposal {
            content: "a plan".into(),
            ..Default::default()
        })
    }

    async fn evaluate(&self, _: &AgentContext) -> Result<Vec<(String, Evaluation)>> {
        Ok(Vec::new())
    }

    fn name(&self) -> String {
        self.0.clone()
    }
}

#[tokio::test]
async fn a_worker_on_its_grants_works_renews_its_lease_and_hands_over_when_it_is_shut_down() {
    let Some(broker) = broker().await else {
        return;
    };
    let js = jetstream::new(broker.all.clone());
    let mut lists = Box::pin(watch_lists(&js, API).await.unwrap());
    let mut next = async |wait: Duration| {
        let list = tokio::time::timeout(wait, lists.next()).await.ok()?;
        let list: OperatorList = list.unwrap().unwrap();
        Some(list.agents[0].agent_id.clone())
    };
    let shutdown = CancellationToken::new();
    let (first, signal) = (broker.worker("one").await.unwrap(), shutdown.clone());
    let first = tokio::spawn(async move { first.run(signal).await });
    assert_eq!(next(WAIT).await.as_deref(), Some("one"));
    broker.answers("one").await;

    let second = broker.worker("two").await.unwrap();
    let second = tokio::spawn(async move { second.run(CancellationToken::new()).await });
    assert_eq!(next(LEASE + RENEW_INTERVAL).await, None);
    broker.answers("one").await;
    let call = format!("nsed.agent.{}.one.passthrough", key().id());
    let answer = broker.all.request(call, "{}".into()).await.unwrap();
    assert!(String::from_utf8_lossy(&answer.payload).contains("error"));

    shutdown.cancel();
    first.await.unwrap().unwrap();
    assert_eq!(next(RENEW_INTERVAL * 2).await.as_deref(), Some("two"));
    broker.answers("two").await;
    assert_eq!(broker.refused(), Vec::<String>::new());
    second.abort();
}

#[tokio::test]
async fn a_worker_says_which_of_its_buckets_is_missing() {
    let Some(broker) = broker().await else {
        return;
    };
    let js = jetstream::new(broker.all.clone());
    let operator = key().id().to_string();
    for bucket in [
        lease_bucket(API, &operator),
        format!("nsed_proc_{operator}"),
        format!("nsed_local_mem_{operator}"),
    ] {
        js.delete_key_value(&bucket).await.unwrap();
        let error = format!("{:#}", broker.worker("one").await.err().unwrap());
        assert!(error.contains(&format!("'{bucket}' is missing")), "{error}");
        make_operator_buckets(&js, API, &operator).await.unwrap();
    }
    broker.worker("one").await.unwrap();
}

#[test]
fn the_grants_name_the_operator_in_all_but_the_stop_of_a_job() {
    let OperatorGrants {
        publish, subscribe, ..
    } = grants();
    let without: Vec<_> = publish
        .iter()
        .chain(&subscribe)
        .filter(|subject| !subject.contains(key().id()))
        .collect();
    assert_eq!(without, ["nsed.*.result.event.job_stop"]);
    let too_much = ["STREAM.CREATE", "STREAM.UPDATE", "DIRECT.GET"];
    assert!(
        !publish
            .iter()
            .any(|s| too_much.iter().any(|t| s.contains(t)))
    );
    for name in ["", "acme", "*", ">", "op-1"] {
        assert!(operator_grants("nsed", API, STREAM, name).is_err());
    }
}
