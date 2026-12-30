//! An agent's tool calls, events, direct calls, telemetry and signed copies,
//! for an id of two parts and an id of one that reads alike once its dot is
//! written as `_`. Each test starts a NATS server of its own.

use super::agent_events_store::{Confined, confined};
use super::common::*;
use async_nats::jetstream;
use chrono::Utc;
use futures::StreamExt;
use quorum_rs::DeliberationPhase;
use quorum_rs::agents::{AgentConfig, ChatCapable, PendingToolCall, ToolCallStatus};
use quorum_rs::participant_id::ParticipantId;
use quorum_rs::status::agent_events::{
    AgentEvent, AgentEventKind, AgentEventStore, STREAM_NAME, read_grants, reader_name,
};
use quorum_rs::telemetry::{
    AgentEventCommon, TaskAccepted, TelemetryConfig, TelemetryEndpointConfig, TelemetryEvent,
    connect_endpoints,
};
use quorum_rs::user_tools::{
    JobSeats, RelayReply, RelayedToolCall, ToolCallRelay, UserToolHandler, toolcall_relay_subject,
};
use quorum_rs::workers::{
    NatsNsedWorker, PassthroughMessage, PassthroughRequest, PassthroughResponse,
};
use std::collections::BTreeSet;
use std::time::Duration;

const LISTED: &str = "acme.gpt-4o";
const ALONE: &str = "acme_gpt-4o";

/// A client that may publish only what its server allows an agent.
async fn connect_agent(server: &Confined) -> async_nats::Client {
    async_nats::ConnectOptions::with_user_and_password("agent".into(), "agent".into())
        .connect(&server.url)
        .await
        .unwrap()
}

/// A server that lets an agent publish `allow` alone, and a client that may
/// publish everything.
async fn broker(allow: &[String]) -> Option<(Confined, async_nats::Client)> {
    let Some(server) = confined(allow).await else {
        assert!(std::env::var("CI").is_err(), "CI has no nats-server");
        eprintln!("nats-server not available -- skipping test");
        return None;
    };
    let admin = async_nats::connect(&server.url).await.unwrap();
    Some((server, admin))
}

#[test]
fn a_one_part_id_keeps_its_names_and_a_two_part_id_gets_its_own() {
    for (id, subject, reader) in [
        ("Coder_1", "nsed.job-1.toolcall.Coder_1", "events_Coder_1"),
        (
            ALONE,
            "nsed.job-1.toolcall.acme_gpt-4o",
            "events_acme_gpt-4o",
        ),
        (
            LISTED,
            "nsed.job-1.toolcall.acme.gpt-4o",
            "events_acme=2Egpt-4o",
        ),
        // No id of a participant, so it names one token as before.
        (
            "Acme.GPT",
            "nsed.job-1.toolcall.Acme_GPT",
            "events_Acme_GPT",
        ),
    ] {
        assert_eq!(toolcall_relay_subject("nsed", "job-1", id), subject);
        assert_eq!(reader_name(id), reader);
    }
}

struct Seated;

#[async_trait::async_trait]
impl JobSeats for Seated {
    async fn seated(&self, _job: &str, _agent: &str) -> anyhow::Result<bool> {
        Ok(true)
    }
}

/// The job `job-1` with user tools, and a relay that lets an agent wait for
/// one answer at a time.
async fn job(admin: &async_nats::Client) -> jetstream::kv::Store {
    let js = jetstream::new(admin.clone());
    let store = js
        .create_key_value(jetstream::kv::Config {
            bucket: "nsed_toolcalls_job-1".into(),
            history: 5,
            ..Default::default()
        })
        .await
        .unwrap();
    ToolCallRelay::new(admin.clone(), js, "nsed", std::sync::Arc::new(Seated))
        .with_max_pending_per_agent(1)
        .serve()
        .await
        .unwrap();
    admin.flush().await.unwrap();
    store
}

/// `agent` asks `question` over `client`.
fn ask(
    client: &async_nats::Client,
    agent: &str,
    question: &str,
) -> tokio::task::JoinHandle<String> {
    let js = jetstream::new(client.clone());
    let handler = UserToolHandler::new(client.clone(), js, "job-1".into(), agent.into(), 30.0)
        .with_finalization_reserve(1.0, 0.01);
    let arguments = serde_json::json!({ "question": question }).to_string();
    tokio::spawn(async move {
        handler
            .handle_call("user_history", &arguments, 1, DeliberationPhase::Proposing)
            .await
    })
}

/// The first `count` pending calls of the job.
async fn pending(store: &jetstream::kv::Store, count: usize) -> Vec<PendingToolCall> {
    let mut watch = store.watch_with_history(">").await.unwrap();
    let mut calls = Vec::new();
    let read = async {
        while calls.len() < count {
            let entry = watch.next().await.unwrap().unwrap();
            let call: PendingToolCall = serde_json::from_slice(&entry.value).unwrap();
            if call.status == ToolCallStatus::Pending {
                calls.push(call);
            }
        }
    };
    let read = tokio::time::timeout(Duration::from_secs(10), read).await;
    assert!(read.is_ok(), "{count} calls expected, got {calls:?}");
    calls
}

/// Answers `call` with the id of the agent it is recorded under.
async fn answer(store: &jetstream::kv::Store, mut call: PendingToolCall) {
    call.status = ToolCallStatus::Responded;
    call.result = Some(format!("for {}", call.agent_id));
    let record = serde_json::to_vec(&call).unwrap();
    let key = format!("call_{}", call.call_id);
    store.put(key, record.into()).await.unwrap();
}

#[tokio::test]
async fn a_tool_call_is_answered_on_the_agent_s_own_subject_and_recorded_under_its_whole_id() {
    for (id, own) in [
        (LISTED, "nsed.*.toolcall.acme.gpt-4o"),
        (ALONE, "nsed.*.toolcall.acme_gpt-4o"),
    ] {
        let Some((server, admin)) = broker(&[own.to_string()]).await else {
            return;
        };
        let store = job(&admin).await;
        let mut events = admin.subscribe("nsed.job-1.result.event.*").await.unwrap();
        let asked = ask(&connect_agent(&server).await, id, "what was said?");
        let call = pending(&store, 1).await.remove(0);
        assert_eq!(call.agent_id, id);
        answer(&store, call).await;
        let answered = asked.await.unwrap();
        assert!(answered.contains(&format!("for {id}")), "{answered}");
        for kind in ["pending", "responded"] {
            let event = events.next().await.unwrap();
            let subject = format!("nsed.job-1.result.event.tool_call_{kind}");
            assert_eq!(event.subject.as_str(), subject);
            let event: serde_json::Value = serde_json::from_slice(&event.payload).unwrap();
            assert_eq!(event["agent_id"], id);
        }
    }
}

#[tokio::test]
async fn two_ids_that_read_alike_wait_and_are_counted_apart() {
    let Some((_server, admin)) = broker(&[]).await else {
        return;
    };
    let store = job(&admin).await;
    let asked = [
        (LISTED, ask(&admin, LISTED, "one")),
        (ALONE, ask(&admin, ALONE, "two")),
    ];
    let calls = pending(&store, 2).await;
    let agents: BTreeSet<_> = calls.iter().map(|c| c.agent_id.as_str()).collect();
    assert_eq!(agents, BTreeSet::from([LISTED, ALONE]));

    // Each has one call waiting, which is all the relay allows.
    for id in [LISTED, ALONE] {
        let refused = ask(&admin, id, "three").await.unwrap();
        assert!(refused.contains("Maximum pending"), "{id}: {refused}");
    }
    for call in calls {
        answer(&store, call).await;
    }
    for (id, asked) in asked {
        let answered = asked.await.unwrap();
        assert!(answered.contains(&format!("for {id}")), "{answered}");
    }
}

#[tokio::test]
async fn the_relay_reads_a_subject_in_one_way_or_refuses_it() {
    let Some((_server, admin)) = broker(&[]).await else {
        return;
    };
    let _store = job(&admin).await;
    let call = serde_json::to_vec(&RelayedToolCall {
        tool_name: "user_history".into(),
        arguments: serde_json::json!({}),
        round: 1,
        phase: DeliberationPhase::Proposing,
        wait_ms: 1,
        answer_to: "_INBOX.unread".into(),
    })
    .unwrap();
    for (agent, heard) in [
        ("acme.a_b", Some("malformed tool call subject")),
        ("Acme.gpt", Some("malformed tool call subject")),
        ("acme.gpt.4o", None),
    ] {
        let reply = admin
            .request(format!("nsed.job-1.toolcall.{agent}"), call.clone().into())
            .await;
        let refusal = reply.ok().map(|reply| {
            match serde_json::from_slice::<RelayReply>(&reply.payload).unwrap() {
                RelayReply::Refused { reason } => reason,
                accepted => panic!("{agent}: {accepted:?}"),
            }
        });
        assert_eq!(refusal.as_deref(), heard, "{agent}");
    }
}

#[tokio::test]
async fn an_event_is_read_back_while_the_other_id_s_reader_stays() {
    for (id, reader, other, others_reader) in [
        (LISTED, "events_acme=2Egpt-4o", ALONE, "events_acme_gpt-4o"),
        (ALONE, "events_acme_gpt-4o", LISTED, "events_acme=2Egpt-4o"),
    ] {
        let mut allow = read_grants(id);
        assert!(allow.contains(&format!(
            "$JS.API.CONSUMER.CREATE.agent_events.{reader}.agent.events.{id}"
        )));
        allow.push(format!("agent.events.{id}"));
        let Some((server, admin)) = broker(&allow).await else {
            return;
        };
        let js = jetstream::new(admin);
        AgentEventStore::ensure_stream(&js).await.unwrap();
        let stream = js.get_stream(STREAM_NAME).await.unwrap();
        stream
            .create_consumer(jetstream::consumer::pull::Config {
                name: Some(others_reader.into()),
                filter_subject: format!("agent.events.{other}"),
                ..Default::default()
            })
            .await
            .unwrap();
        AgentEventStore::new(js.clone(), other.into())
            .publish(&AgentEvent::now(other, AgentEventKind::TaskStarted))
            .await
            .unwrap();

        let own = jetstream::new(connect_agent(&server).await);
        let store = AgentEventStore::new(own, id.into());
        let event = AgentEvent::now(id, AgentEventKind::TaskStarted);
        store.publish(&event).await.unwrap();
        let since = Utc::now() - chrono::Duration::hours(1);
        let read = tokio::time::timeout(Duration::from_secs(10), store.read_since(since))
            .await
            .expect("the read answers")
            .unwrap();
        assert_eq!(read, [event]);
        stream
            .consumer_info(others_reader)
            .await
            .unwrap_or_else(|e| panic!("a read by {id} removed {others_reader}: {e}"));
    }
}

#[tokio::test]
async fn telemetry_is_published_under_the_whole_id() {
    for (id, subject) in [
        (LISTED, "telemetry.agent.acme.gpt-4o.task_accepted"),
        (ALONE, "telemetry.agent.acme_gpt-4o.task_accepted"),
    ] {
        let Some((server, admin)) = broker(&[]).await else {
            return;
        };
        let mut heard = admin.subscribe("telemetry.agent.>").await.unwrap();
        admin.flush().await.unwrap();
        let config = TelemetryConfig {
            enabled: true,
            endpoints: vec![TelemetryEndpointConfig {
                name: "own".into(),
                nats_url: Some(server.url.clone()),
                creds: None,
                subject_prefix: None,
            }],
        };
        let emitters = connect_endpoints(&config, id).await.unwrap().unwrap();
        emitters.emit(&TelemetryEvent::TaskAccepted(TaskAccepted {
            common: AgentEventCommon {
                agent_id: id.into(),
                job_id: None,
                round: None,
                phase: None,
                ts: 0,
                trace_id: String::new(),
            },
            dispatch_delay_ms: 0,
            task_publish_ts: None,
            job_age_at_accept_ms: None,
        }));
        let event = tokio::time::timeout(Duration::from_secs(5), heard.next())
            .await
            .expect("an event")
            .unwrap();
        assert_eq!(event.subject.as_str(), subject);
    }
}

/// Answers a direct call with the agent's id.
struct NamedChat(&'static str);

#[async_trait::async_trait]
impl ChatCapable for NamedChat {
    async fn chat(
        &self,
        _messages: Vec<async_openai::types::ChatCompletionRequestMessage>,
    ) -> anyhow::Result<String> {
        Ok(self.0.to_string())
    }
}

/// Both agents name a signing key in their config, and take a direct call and
/// a task side by side.
#[tokio::test]
async fn a_direct_call_arrives_and_no_signed_copy_of_an_operator_s_agent_s_result_is_sent() {
    let Some((server, admin)) = broker(&[]).await else {
        return;
    };
    let js = jetstream::new(admin.clone());
    js.create_stream(jetstream::stream::Config {
        name: "test_stream_own".into(),
        subjects: vec![
            "nsed_own.*.task.>".into(),
            "sphera_own.jobs.manifest.>".into(),
        ],
        ..Default::default()
    })
    .await
    .unwrap();
    for (id, call, sent) in [
        (
            LISTED,
            "nsed_own.agent.acme.gpt-4o.passthrough",
            vec!["nsed_own.job.result.1.acme.gpt-4o.propose"],
        ),
        (
            ALONE,
            "nsed_own.agent.acme_gpt-4o.passthrough",
            vec![
                "nsed_own.job.result.1.acme_gpt-4o.propose",
                "nsed_own.job.audit.propose",
            ],
        ),
    ] {
        let mut config = test_worker_config("own", id);
        config.nats_url = server.url.clone();
        config.consumer_name = id.parse::<ParticipantId>().unwrap().task_consumer();
        let agent = MockAgent {
            agent_name: id.into(),
        };
        let agent_config = AgentConfig {
            signing_key: Some("44".repeat(32)),
            ..test_agent_config(id)
        };
        let worker = NatsNsedWorker::new(agent, agent_config, config, None)
            .await
            .unwrap()
            .with_chat(std::sync::Arc::new(NamedChat(id)));
        let running = tokio::spawn(async move { worker.run().await });

        let request = serde_json::to_vec(&PassthroughRequest {
            session_id: "session".into(),
            messages: vec![PassthroughMessage {
                role: "user".into(),
                content: "who is there?".into(),
            }],
            operator_principal: "op".into(),
        })
        .unwrap();
        let mut reply = Err("no request sent".to_string());
        for _ in 0..100 {
            let sent = admin.request(call, request.clone().into()).await;
            reply = sent.map_err(|e| e.to_string());
            if reply.is_ok() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let reply = reply.unwrap_or_else(|e| panic!("{call}: {e}"));
        let reply: PassthroughResponse = serde_json::from_slice(&reply.payload).unwrap();
        assert_eq!(reply.content, id);

        let mut results = admin.subscribe("nsed_own.job.>").await.unwrap();
        let task = serde_json::to_vec(&test_propose_context("job")).unwrap();
        js.publish(format!("nsed_own.job.task.{id}.propose"), task.into())
            .await
            .unwrap()
            .await
            .unwrap();
        // A signed copy follows its result at once, so the wait after the
        // result is short.
        let mut subjects = Vec::new();
        let mut wait = Duration::from_secs(15);
        while let Ok(Some(message)) = tokio::time::timeout(wait, results.next()).await {
            let subject = message.subject.to_string();
            if subject.ends_with(".propose") && !subject.contains(".task.") {
                wait = Duration::from_secs(1);
                subjects.push(subject);
            }
        }
        assert_eq!(subjects, sent);
        running.abort();
    }
}
