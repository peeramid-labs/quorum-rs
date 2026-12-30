//! The tool relay takes a call from an agent that sits in the job alone. Each
//! test starts a NATS server of its own.

use super::agent_events_store::{Confined, confined};
use async_nats::jetstream;
use futures::StreamExt;
use quorum_rs::DeliberationPhase;
use quorum_rs::agents::{PendingToolCall, ToolCallStatus};
use quorum_rs::user_tools::{JobSeats, ToolCallRelay, UserToolHandler, toolcalls_bucket_name};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const NO_TOOLS: &str = "Error: this job offers no user tools to this agent";
const SEATS_UNREAD: &str = "Error: the relay could not read who sits in this job; \
    make the call again, or go on without it";

/// The agents of `job-1` and of `no-tools`, which offers no tools.
const SEATED: [&str; 2] = ["acme.gpt-4o", "Coder_1"];
/// Agents of no job. Two are spelt like a seated one, or share its operator.
const OUTSIDE: [&str; 4] = ["acme_gpt-4o", "acme.gpt-5", "coder.1", "Stranger"];

enum Store {
    Answers,
    Fails,
    Hangs,
}

struct Seats {
    store: Store,
    asked: Mutex<Vec<(String, String)>>,
}

#[async_trait::async_trait]
impl JobSeats for Seats {
    async fn seated(&self, job: &str, agent: &str) -> anyhow::Result<bool> {
        self.asked.lock().unwrap().push((job.into(), agent.into()));
        match self.store {
            Store::Answers => Ok(["job-1", "no-tools"].contains(&job) && SEATED.contains(&agent)),
            Store::Fails => anyhow::bail!("no answer from the store"),
            Store::Hangs => std::future::pending().await,
        }
    }
}

/// A relay over `job-1`, which offers user tools and whose caller answers each
/// call with `answered`.
struct Relay {
    _server: Confined,
    client: async_nats::Client,
    seats: Arc<Seats>,
    calls: jetstream::kv::Store,
    /// What the job's owner hears of.
    events: async_nats::Subscriber,
}

impl Relay {
    async fn start(store: Store) -> Option<Self> {
        let Some(server) = confined(&[]).await else {
            assert!(std::env::var("CI").is_err(), "CI has no nats-server");
            eprintln!("nats-server not available -- skipping test");
            return None;
        };
        let client = async_nats::connect(&server.url).await.unwrap();
        let js = jetstream::new(client.clone());
        let calls = js
            .create_key_value(jetstream::kv::Config {
                bucket: toolcalls_bucket_name("nsed", "job-1"),
                history: 5,
                ..Default::default()
            })
            .await
            .unwrap();
        let seats = Arc::new(Seats {
            store,
            asked: Mutex::default(),
        });
        ToolCallRelay::new(client.clone(), js, "nsed", seats.clone())
            .serve()
            .await
            .unwrap();
        let events = client.subscribe("nsed.*.result.event.>").await.unwrap();
        client.flush().await.unwrap();
        tokio::spawn(answer_every_call(calls.clone()));
        Some(Self {
            _server: server,
            client,
            seats,
            calls,
            events,
        })
    }

    /// What `agent` reads for its call in `job`.
    async fn call(&self, job: &str, agent: &str, question: &str) -> String {
        let js = jetstream::new(self.client.clone());
        let call = UserToolHandler::new(self.client.clone(), js, job.into(), agent.into(), 30.0)
            .with_finalization_reserve(1.0, 0.01);
        let arguments = serde_json::json!({ "question": question }).to_string();
        call.handle_call("user_ask", &arguments, 1, DeliberationPhase::Proposing)
            .await
    }

    async fn recorded(&self) -> usize {
        self.calls.keys().await.unwrap().count().await
    }

    /// The events published so far.
    async fn heard(&mut self) -> usize {
        self.client.flush().await.unwrap();
        let mut count = 0;
        while let Ok(Some(_)) =
            tokio::time::timeout(Duration::from_millis(200), self.events.next()).await
        {
            count += 1;
        }
        count
    }
}

async fn answer_every_call(calls: jetstream::kv::Store) {
    let mut watch = calls.watch_with_history(">").await.unwrap();
    while let Some(Ok(entry)) = watch.next().await {
        let mut call: PendingToolCall = serde_json::from_slice(&entry.value).unwrap();
        if call.status == ToolCallStatus::Pending {
            call.status = ToolCallStatus::Responded;
            call.result = Some("answered".into());
            let record = serde_json::to_vec(&call).unwrap();
            calls.put(&entry.key, record.into()).await.unwrap();
        }
    }
}

#[tokio::test]
async fn an_agent_of_the_job_has_a_new_call_answered_and_a_repeated_one() {
    for agent in SEATED {
        let Some(relay) = Relay::start(Store::Answers).await else {
            return;
        };
        for _ in ["new", "repeated"] {
            let answer = relay.call("job-1", agent, "what is the plan?").await;
            assert!(answer.contains(">answered<"), "{agent}: {answer}");
        }
        assert_eq!(relay.recorded().await, 1, "the repeated call is not asked");
        let asked = ("job-1".to_string(), agent.to_string());
        assert_eq!(*relay.seats.asked.lock().unwrap(), [asked.clone(), asked]);
    }
}

#[tokio::test]
async fn an_agent_outside_the_job_is_refused_both_and_the_job_s_owner_hears_of_neither() {
    let Some(mut relay) = Relay::start(Store::Answers).await else {
        return;
    };
    let answer = relay.call("job-1", SEATED[0], "what is the plan?").await;
    assert!(answer.contains(">answered<"), "{answer}");
    let (recorded, _) = (relay.recorded().await, relay.heard().await);

    for agent in OUTSIDE {
        for question in ["what is the plan?", "what is the budget?"] {
            let refused = relay.call("job-1", agent, question).await;
            assert_eq!(refused, NO_TOOLS, "{agent}: {question}");
        }
    }
    assert_eq!(relay.recorded().await, recorded, "no call is recorded");
    assert_eq!(relay.heard().await, 0, "no event is published");
}

#[tokio::test]
async fn a_refusal_does_not_say_whether_the_job_exists() {
    let Some(relay) = Relay::start(Store::Answers).await else {
        return;
    };
    for (job, agent) in [
        ("job-1", "Stranger"),
        ("no-tools", "Stranger"),
        ("no-tools", SEATED[0]),
        ("never-was", "Stranger"),
        ("never-was", SEATED[1]),
    ] {
        let refused = relay.call(job, agent, "what is the plan?").await;
        assert_eq!(refused, NO_TOOLS, "{agent} in {job}");
    }
}

#[tokio::test]
async fn a_call_is_refused_when_who_sits_in_the_job_cannot_be_read() {
    for store in [Store::Fails, Store::Hangs] {
        let Some(mut relay) = Relay::start(store).await else {
            return;
        };
        for agent in SEATED {
            let refused = relay.call("job-1", agent, "what is the plan?").await;
            assert_eq!(refused, SEATS_UNREAD, "{agent}");
        }
        assert_eq!(relay.recorded().await, 0);
        assert_eq!(relay.heard().await, 0);
    }
}
