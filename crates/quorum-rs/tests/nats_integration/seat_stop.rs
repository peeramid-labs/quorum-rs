//! A job's stop reaches its seat: the running task is dropped mid-call, the
//! seat confirms with a `stopped` marker carrying what its calls used, and a
//! task arriving later for the job is not run.

use crate::common::*;
use async_nats::jetstream;
use async_openai::types::{
    ChatChoice, ChatCompletionMessageToolCall, ChatCompletionResponseMessage,
    ChatCompletionToolType, CompletionUsage, CreateChatCompletionResponse, FinishReason,
    FunctionCall, Role,
};
use async_trait::async_trait;
use futures::StreamExt;
use quorum_rs::agents::{AgentConfig, AgentContext, Evaluation, NsedAgent, Proposal, TokenUsage};
use quorum_rs::llms::{
    AiModel, ChatCompletionResult, LlmError, ProviderUsage, RequestConfig, TimingMetadata,
};
use quorum_rs::workers::NatsNsedWorker;
use serial_test::serial;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const VALID_PROPOSAL: &str = r#"{"thought_process": "t", "solution_content": "s"}"#;

#[derive(Debug, Clone, Copy)]
enum Step {
    /// Answers text the proposal parser rejects, so the seat asks again.
    Unparseable,
    Valid,
    /// Never answers.
    Hang,
}

/// Plays one scripted step per call and records whether a hanging call was
/// dropped.
#[derive(Debug, Clone)]
struct ScriptedModel {
    steps: Arc<Mutex<VecDeque<Step>>>,
    calls: Arc<AtomicU32>,
    hanging: Arc<AtomicBool>,
    dropped: Arc<AtomicBool>,
}

struct SetOnDrop(Arc<AtomicBool>);

impl Drop for SetOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

impl ScriptedModel {
    fn new(steps: Vec<Step>) -> Self {
        Self {
            steps: Arc::new(Mutex::new(steps.into())),
            calls: Arc::default(),
            hanging: Arc::default(),
            dropped: Arc::default(),
        }
    }
}

fn reply(text: &str, proposal_args: Option<&str>) -> ChatCompletionResult {
    ChatCompletionResult {
        response: CreateChatCompletionResponse {
            id: "scripted".into(),
            object: "chat.completion".into(),
            created: 0,
            model: "scripted".into(),
            choices: vec![ChatChoice {
                index: 0,
                message: ChatCompletionResponseMessage {
                    role: Role::Assistant,
                    content: Some(text.to_string()),
                    tool_calls: proposal_args.map(|args| {
                        vec![ChatCompletionMessageToolCall {
                            id: "call_1".into(),
                            r#type: ChatCompletionToolType::Function,
                            function: FunctionCall {
                                name: "submit_proposal".into(),
                                arguments: args.into(),
                            },
                        }]
                    }),
                    #[allow(deprecated)]
                    function_call: None,
                    refusal: None,
                    audio: None,
                },
                finish_reason: Some(if proposal_args.is_some() {
                    FinishReason::ToolCalls
                } else {
                    FinishReason::Stop
                }),
                logprobs: None,
            }],
            usage: Some(CompletionUsage {
                prompt_tokens: 1000,
                completion_tokens: 100,
                total_tokens: 1100,
                prompt_tokens_details: None,
                completion_tokens_details: None,
            }),
            service_tier: None,
            system_fingerprint: None,
        },
        raw_request: String::new(),
        timing: TimingMetadata {
            ttft_ms: None,
            generation_ms: None,
        },
        provider_backend: None,
        shrink_info: None,
        provider_usage: ProviderUsage {
            cost_usd: Some(0.02),
            ..Default::default()
        },
    }
}

#[async_trait]
impl AiModel for ScriptedModel {
    async fn chat_completion(
        &self,
        _agent: &AgentConfig,
        _request_config: RequestConfig,
    ) -> Result<ChatCompletionResult, LlmError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let step = self
            .steps
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or(Step::Valid);
        match step {
            Step::Unparseable => Ok(reply("not json at all", None)),
            Step::Valid => Ok(reply("", Some(VALID_PROPOSAL))),
            Step::Hang => {
                let _guard = SetOnDrop(self.dropped.clone());
                self.hanging.store(true, Ordering::SeqCst);
                std::future::pending().await
            }
        }
    }
}

fn seat(name: &str, model: &ScriptedModel) -> quorum_rs::agents::ProposerEvaluatorAgent {
    quorum_rs::agents::ProposerEvaluatorAgent::new(
        AgentConfig {
            max_retries: Some(3),
            ..test_agent_config(name)
        },
        Box::new(model.clone()),
        Box::new(quorum_rs::prompts::defaults::DefaultPromptSet::default()),
        vec![],
        vec![],
    )
}

async fn start(worker: &NatsNsedWorker) -> tokio::task::JoinHandle<()> {
    let w = worker.clone();
    let handle = tokio::spawn(async move {
        let _ = w.run().await;
    });
    tokio::time::sleep(Duration::from_millis(500)).await;
    handle
}

async fn publish_task(js: &jetstream::Context, sp: &str, session: &str, agent: &str, round: u32) {
    let context = AgentContext {
        round_number: round,
        ..test_propose_context(session)
    };
    js.publish(
        format!("{sp}.{session}.task.{agent}.propose"),
        serde_json::to_vec(&context).unwrap().into(),
    )
    .await
    .expect("publish task")
    .await
    .expect("stream ack");
}

async fn next_json(sub: &mut async_nats::Subscriber, within: Duration) -> serde_json::Value {
    let msg = tokio::time::timeout(within, sub.next())
        .await
        .expect("message in time")
        .expect("subscription open");
    serde_json::from_slice(&msg.payload).expect("json")
}

async fn ack_pending(js: &jetstream::Context, uid: &str, agent: &str) -> u64 {
    let safe = agent.replace(|c: char| !c.is_alphanumeric(), "_");
    let stream = js
        .get_stream(format!("test_stream_{uid}"))
        .await
        .expect("stream");
    stream
        .consumer_info(format!("test_consumer_{uid}_{safe}"))
        .await
        .expect("consumer")
        .num_ack_pending as u64
}

async fn wait_until(flag: &AtomicBool, within: Duration) {
    let deadline = Instant::now() + within;
    while !flag.load(Ordering::SeqCst) {
        assert!(Instant::now() < deadline, "flag not set in time");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial]
async fn a_stop_drops_the_running_call_and_reports_what_the_seat_used() {
    let Some(client) = try_connect_nats().await else {
        return;
    };
    let js = jetstream::new(client.clone());
    let uid = unique_id();
    let agent = format!("stop_seat_{uid}");
    let (sp, ap) = (subject_prefix(&uid), api_prefix(&uid));
    create_test_stream(&js, &format!("test_stream_{uid}"), &sp, &ap)
        .await
        .expect("stream");

    let model = ScriptedModel::new(vec![Step::Unparseable, Step::Hang, Step::Valid]);
    let worker = NatsNsedWorker::new(
        seat(&agent, &model),
        test_agent_config(&agent),
        test_worker_config(&uid, &agent),
        None,
    )
    .await
    .expect("worker");
    let handle = start(&worker).await;

    let stopped = format!("stopped_{uid}");
    let mut failed = client
        .subscribe(format!("{sp}.{stopped}.result.*.{agent}.propose.failed"))
        .await
        .unwrap();

    publish_task(&js, &sp, &stopped, &agent, 1).await;
    wait_until(&model.hanging, Duration::from_secs(15)).await;

    // The broker's receipt for a message that is kept is no stop.
    let stop = format!("{sp}.{stopped}.result.event.job_stop");
    let kept = format!("{ap}.jobs.any");
    let asked = client.publish_with_reply(kept, stop.clone(), "{}".into());
    asked.await.unwrap();
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert!(!model.dropped.load(Ordering::SeqCst), "the call goes on");

    let asked = Instant::now();
    client
        .publish(
            stop,
            serde_json::to_vec(&serde_json::json!({
                "job_id": stopped,
                "round": 1,
                "requested_at": chrono::Utc::now().to_rfc3339(),
            }))
            .unwrap()
            .into(),
        )
        .await
        .unwrap();

    let marker = next_json(&mut failed, Duration::from_secs(2)).await;
    assert!(
        asked.elapsed() < Duration::from_millis(1500),
        "confirmed after {:?}",
        asked.elapsed()
    );
    assert!(
        model.dropped.load(Ordering::SeqCst),
        "the hanging call is dropped"
    );
    assert_eq!(marker["reason"], "stopped");
    assert_eq!(marker["round"], 1);
    assert_eq!(marker["usage"]["input_tokens"], 1000, "{marker}");
    assert_eq!(marker["usage"]["output_tokens"], 100);
    assert_eq!(marker["usage"]["reported_cost_usd"], 0.02);
    assert_eq!(marker["calls_in_flight"], 1);

    // A task of the stopped job delivered later is answered, not run.
    publish_task(&js, &sp, &stopped, &agent, 2).await;
    let late = next_json(&mut failed, Duration::from_secs(5)).await;
    assert_eq!(late["reason"], "stopped");
    assert_eq!(late["round"], 2);
    assert_eq!(late["usage"]["input_tokens"], 0);
    assert_eq!(late["usage"]["output_tokens"], 0);
    assert_eq!(late["calls_in_flight"], 0);
    assert_eq!(
        model.calls.load(Ordering::SeqCst),
        2,
        "the late task made no call"
    );

    // Another job on the same seat runs as before.
    let other = format!("other_{uid}");
    let mut result = client
        .subscribe(format!("{sp}.{other}.result.1.{agent}.propose"))
        .await
        .unwrap();
    publish_task(&js, &sp, &other, &agent, 1).await;
    let proposal: Proposal =
        serde_json::from_value(next_json(&mut result, Duration::from_secs(10)).await)
            .expect("a proposal");
    assert!(!proposal.content.is_empty());

    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        ack_pending(&js, &uid, &agent).await,
        0,
        "every task is acked"
    );

    handle.abort();
    let _ = handle.await;
    cleanup_nats_resources(&js, &uid, &agent).await;
}

/// Spends on a call it records itself, then fails.
#[derive(Debug, Clone)]
struct SpendsThenFails(String);

#[async_trait]
impl NsedAgent for SpendsThenFails {
    async fn propose(&self, _context: &AgentContext) -> anyhow::Result<Proposal> {
        quorum_rs::agents::record_usage(&TokenUsage {
            input_tokens: 700,
            output_tokens: 70,
            reported_cost_usd: Some(0.01),
            ..Default::default()
        });
        Err(anyhow::anyhow!("the model answered nothing usable"))
    }

    async fn evaluate(&self, _context: &AgentContext) -> anyhow::Result<Vec<(String, Evaluation)>> {
        Err(anyhow::anyhow!("unused"))
    }

    fn name(&self) -> String {
        self.0.clone()
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial]
async fn a_failed_task_reports_what_its_calls_used() {
    let Some(client) = try_connect_nats().await else {
        return;
    };
    let js = jetstream::new(client.clone());
    let uid = unique_id();
    let agent = format!("spend_seat_{uid}");
    let (sp, ap) = (subject_prefix(&uid), api_prefix(&uid));
    create_test_stream(&js, &format!("test_stream_{uid}"), &sp, &ap)
        .await
        .expect("stream");
    let worker = NatsNsedWorker::new(
        SpendsThenFails(agent.clone()),
        test_agent_config(&agent),
        test_worker_config(&uid, &agent),
        None,
    )
    .await
    .expect("worker");
    let handle = start(&worker).await;

    let session = format!("session_{uid}");
    let mut failed = client
        .subscribe(format!("{sp}.{session}.result.1.{agent}.propose.failed"))
        .await
        .unwrap();
    publish_task(&js, &sp, &session, &agent, 1).await;

    let marker = next_json(&mut failed, Duration::from_secs(10)).await;
    assert_ne!(marker["reason"], "stopped");
    assert_eq!(marker["usage"]["input_tokens"], 700, "{marker}");
    assert_eq!(marker["usage"]["output_tokens"], 70);
    assert_eq!(marker["usage"]["reported_cost_usd"], 0.01);
    assert!(marker.get("calls_in_flight").is_none());

    handle.abort();
    let _ = handle.await;
    cleanup_nats_resources(&js, &uid, &agent).await;
}
