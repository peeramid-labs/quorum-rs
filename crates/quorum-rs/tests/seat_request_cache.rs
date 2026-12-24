//! What a hosted seat's requests carry for a route's prompt cache: the marker
//! and the session field exactly where the route's rules ask for them, the
//! same session id on every request of a seat in a job, and nothing on a
//! one-shot call.
//!
//! Run: `cargo test -p quorum-rs --test seat_request_cache`

mod common;

use serde_json::{Value, json};

use common::{Reply, ScriptedEndpoint};
use quorum_rs::agents::config::AgentConfig;
use quorum_rs::agents::{
    AgentContext, CandidateProposal, ChatCapable, DeliberationPhase, NsedAgent, Proposal,
    ProposerEvaluatorAgent,
};
use quorum_rs::llms::OpenAICompatibleModel;
use quorum_rs::prompts::defaults::DefaultPromptSet;
use quorum_rs::providers::cache_rules::CacheRules;

const CYCLES: u32 = 3;
const JOB: &str = "job-cache-3c";

/// A route a seat may sit on, with a model the route serves.
struct Route {
    base_url: &'static str,
    model: &'static str,
}

const ROUTES: [Route; 4] = [
    Route {
        base_url: "https://openrouter.ai/api/v1",
        model: "qwen/qwen3.6-35b-a3b",
    },
    Route {
        base_url: "https://eu.openrouter.ai/api/v1",
        model: "anthropic/claude-sonnet",
    },
    Route {
        base_url: "https://router.eu.requesty.ai/v1",
        model: "openai/gpt-oss-120b",
    },
    Route {
        base_url: "https://inference.phala.com/v1",
        model: "openai/gpt-oss-120b",
    },
];

fn seat(endpoint: &ScriptedEndpoint, route: &Route, name: &str) -> ProposerEvaluatorAgent {
    let mut config = AgentConfig {
        name: name.to_string(),
        provider_id: "scripted".to_string(),
        model_name: route.model.to_string(),
        use_streaming: false,
        max_retries: Some(3),
        ..Default::default()
    };
    config.conversation.append_only_requests = true;
    ProposerEvaluatorAgent::new(
        config,
        Box::new(
            OpenAICompatibleModel::new(endpoint.server.uri(), "scripted-key".to_string(), None)
                .with_cache_rules_of(route.base_url),
        ),
        Box::new(DefaultPromptSet::new()),
        vec![],
        vec![],
    )
}

fn context(cycle: u32, phase: DeliberationPhase) -> AgentContext {
    let mut context = AgentContext {
        task_description: "Pick a cache lifetime.".to_string(),
        round_number: cycle,
        total_rounds: CYCLES,
        phase,
        session_id: Some(JOB.to_string()),
        ..Default::default()
    };
    if phase == DeliberationPhase::Evaluating {
        context.candidates = vec![CandidateProposal {
            id: "Candidate_A".to_string(),
            proposal: Proposal {
                thought_process: "t".to_string(),
                content: "Five minutes covers a round.".to_string(),
                ..Default::default()
            },
        }];
    }
    context
}

/// Runs `seats` through every cycle on one endpoint, in turn.
async fn run(endpoint: &ScriptedEndpoint, seats: &[ProposerEvaluatorAgent]) {
    for cycle in 1..=CYCLES {
        for seat in seats {
            endpoint.script([Reply::Call(
                "submit_proposal",
                json!({"thought_process": "t", "solution_content": "Five minutes."}).to_string(),
            )]);
            seat.propose(&context(cycle, DeliberationPhase::Proposing))
                .await
                .expect("propose");
            endpoint.script([Reply::Call(
                "submit_batch_evaluation",
                json!({"evaluations": [{"agent_id": "Candidate_A", "endorsement_weight": 10,
                       "justification": "j", "claim_assessments": [], "disagreements": []}]})
                .to_string(),
            )]);
            seat.evaluate(&context(cycle, DeliberationPhase::Evaluating))
                .await
                .expect("evaluate");
        }
    }
}

/// The body's fields beside the ones every request carries.
fn cache_fields(body: &Value) -> Value {
    json!({
        "cache_control": body.get("cache_control"),
        "requesty": body.get("requesty"),
        "session_id": body.get("session_id"),
    })
}

#[tokio::test]
async fn each_route_gets_its_marker_and_session_field_on_every_deliberation_request() {
    for route in &ROUTES {
        let endpoint = ScriptedEndpoint::start(false).await;
        run(&endpoint, &[seat(&endpoint, route, "Seat_One")]).await;
        let rules = CacheRules::for_route(route.base_url, route.model);
        let bodies = endpoint.bodies();
        assert_eq!(bodies.len(), 2 * CYCLES as usize);

        let session = bodies[0].get("session_id").cloned();
        for body in &bodies {
            let mut expected = json!({"model": route.model});
            rules.apply(
                &mut expected,
                session.as_ref().and_then(Value::as_str).unwrap_or(""),
                None,
            );
            if rules.session_field.is_none() {
                assert!(body.get("session_id").is_none(), "{}", route.base_url);
            }
            assert_eq!(
                cache_fields(body),
                cache_fields(&expected),
                "{} {}",
                route.base_url,
                route.model
            );
            assert_eq!(
                body.get("session_id").cloned(),
                session,
                "one id per seat and job"
            );
        }
    }
}

#[tokio::test]
async fn two_seats_in_one_job_name_different_conversations() {
    let route = &ROUTES[0];
    let endpoint = ScriptedEndpoint::start(false).await;
    run(
        &endpoint,
        &[
            seat(&endpoint, route, "Seat_One"),
            seat(&endpoint, route, "Seat_Two"),
        ],
    )
    .await;
    let sessions: std::collections::BTreeSet<String> = endpoint
        .bodies()
        .iter()
        .filter_map(|b| b["session_id"].as_str().map(str::to_string))
        .collect();
    assert_eq!(sessions.len(), 2, "{sessions:?}");
    for id in &sessions {
        assert!(
            !id.contains(JOB) && !id.contains("Seat"),
            "the id is opaque: {id}"
        );
    }
}

#[tokio::test]
async fn a_one_shot_chat_carries_no_marker_and_no_session() {
    let route = &ROUTES[1];
    let endpoint = ScriptedEndpoint::start(false).await;
    endpoint.script([Reply::Text("hello".to_string())]);
    let seat = seat(&endpoint, route, "Seat_One");
    ChatCapable::chat(&seat, vec![])
        .await
        .expect("the chat is answered");
    let body = &endpoint.bodies()[0];
    assert_eq!(
        cache_fields(body),
        json!({"cache_control": null, "requesty": null, "session_id": null})
    );
}

mod tracking {
    use async_openai::types::{
        ChatCompletionRequestMessage, ChatCompletionRequestSystemMessage,
        ChatCompletionRequestUserMessage,
    };
    use quorum_rs::agents::config::AgentConfig;
    use quorum_rs::llms::{AiModel, OpenAICompatibleModel, RequestConfig};
    use quorum_rs::providers::cache_tracker::{
        CacheMissReason, CacheOutcome, CacheReport, DEFAULT_MIN_CACHEABLE_TOKENS, tracker,
    };
    use serde_json::{Value, json};
    use wiremock::matchers::method;
    use wiremock::{Mock, MockServer, ResponseTemplate};

    /// A route whose rules are left at the default: it still tracks.
    const AUTOMATIC_ROUTE: &str = "https://inference.phala.com/v1";

    /// A provider answering every request with this recorded usage block.
    async fn provider(usage: Value) -> (MockServer, OpenAICompatibleModel) {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "recorded", "object": "chat.completion", "created": 0, "model": "m",
                "choices": [{"index": 0, "message": {"role": "assistant", "content": "ok"},
                             "finish_reason": "stop"}],
                "usage": usage
            })))
            .mount(&server)
            .await;
        let model = OpenAICompatibleModel::new(server.uri(), "scripted-key".to_string(), None)
            .with_cache_rules_of(AUTOMATIC_ROUTE);
        (server, model)
    }

    fn usage(cached: Option<u32>) -> Value {
        let mut usage =
            json!({"prompt_tokens": 2000, "completion_tokens": 5, "total_tokens": 2005});
        if let Some(cached) = cached {
            usage["prompt_tokens_details"] = json!({"cached_tokens": cached});
        }
        usage
    }

    /// An opening long enough for the route to cache it.
    fn cacheable(task: &str) -> String {
        format!("<task>{task}</task> ").repeat(DEFAULT_MIN_CACHEABLE_TOKENS as usize)
    }

    async fn send(
        model: &OpenAICompatibleModel,
        session: &str,
        opening: &str,
        working: &str,
    ) -> CacheReport {
        let agent = AgentConfig {
            name: "Seat_Track".to_string(),
            model_name: "m".to_string(),
            use_streaming: false,
            cache_session: Some(session.to_string()),
            ..Default::default()
        };
        let messages: Vec<ChatCompletionRequestMessage> = vec![
            ChatCompletionRequestSystemMessage {
                content: "system".to_string().into(),
                ..Default::default()
            }
            .into(),
            ChatCompletionRequestUserMessage {
                content: opening.to_string().into(),
                ..Default::default()
            }
            .into(),
            ChatCompletionRequestUserMessage {
                content: working.to_string().into(),
                ..Default::default()
            }
            .into(),
        ];
        model
            .chat_completion(
                &agent,
                RequestConfig {
                    messages,
                    tools: None,
                    tool_choice: None,
                    presence_penalty: None,
                    service_tier: None,
                },
            )
            .await
            .expect("the provider answers");
        tracker()
            .take_report(session)
            .expect("every request is reported")
    }

    #[tokio::test]
    async fn the_outcomes_and_reasons_on_recorded_usage() {
        let ((_a, read), (_b, unread), (_c, silent)) = (
            provider(usage(Some(2048))).await,
            provider(usage(Some(0))).await,
            provider(usage(None)).await,
        );
        let session = "tracking-outcomes";
        let opening = cacheable("sort");

        let first = send(&unread, session, &opening, "round 1").await;
        assert_eq!(first.outcome, CacheOutcome::NotExpected);
        assert_eq!(
            first.expectation.reason,
            Some(CacheMissReason::FirstRequest)
        );

        let again = send(&read, session, &opening, "round 2").await;
        assert_eq!(
            again.outcome,
            CacheOutcome::ReadAsExpected,
            "only the working content changed"
        );
        assert!(again.expectation.seconds_since_previous.is_some());

        let missed = send(&unread, session, &opening, "round 3").await;
        assert_eq!(missed.outcome, CacheOutcome::ExpectedNotRead);

        let changed = send(&read, session, &cacheable("search"), "round 3").await;
        assert_eq!(changed.outcome, CacheOutcome::NotExpected);
        assert_eq!(
            changed.expectation.reason,
            Some(CacheMissReason::OpeningChanged)
        );

        let unreported = send(&silent, session, &cacheable("search"), "round 4").await;
        assert_eq!(unreported.outcome, CacheOutcome::NotReported);
    }

    #[tokio::test]
    async fn an_opening_below_the_route_s_minimum_is_not_expected_to_read() {
        let (_server, model) = provider(usage(Some(0))).await;
        let session = "tracking-short";
        send(&model, session, "<task>short</task>", "round 1").await;
        let short = send(&model, session, "<task>short</task>", "round 2").await;
        assert_eq!(
            short.expectation.reason,
            Some(CacheMissReason::BelowMinimum)
        );
    }
}

/// The NATS server the tests run against, or `None` to skip when none is
/// reachable and `REQUIRE_NATS` is unset.
async fn nats() -> Option<async_nats::Client> {
    let url = std::env::var("NATS_URL").unwrap_or_else(|_| "nats://127.0.0.1:4222".to_string());
    match async_nats::connect(&url).await {
        Ok(client) => Some(client),
        Err(e) if std::env::var_os("REQUIRE_NATS").is_some() => panic!("NATS at {url}: {e}"),
        Err(_) => None,
    }
}

/// The cache counters of `deliberation_context_assembled`.
const COUNTERS: &[&str] = &[
    "requests",
    "cache_reads_expected",
    "cache_reads",
    "longest_request_gap_ms",
    "repeated_tool_calls",
];

/// A propose phase of three requests on a caching route, with the seat's
/// telemetry on or off. Returns the proposal and every
/// `deliberation_context_assembled` event the seat's id was seen on.
async fn propose_three_requests(
    client: &async_nats::Client,
    name: &str,
    telemetry: bool,
) -> (Proposal, Vec<Value>) {
    use futures::StreamExt;
    use quorum_rs::telemetry::{TelemetryEmitter, TelemetryEmitterMux, TelemetrySource};

    let endpoint = ScriptedEndpoint::start(false).await;
    let seat = seat(&endpoint, &ROUTES[3], name);
    endpoint.script([
        Reply::Call(
            "update_scratchpad",
            json!({"content": "note", "mode": "append"}).to_string(),
        ),
        Reply::Call(
            "update_scratchpad",
            json!({"content": "more", "mode": "append"}).to_string(),
        ),
        Reply::Call(
            "submit_proposal",
            json!({"thought_process": "t", "solution_content": "Five minutes."}).to_string(),
        ),
    ]);
    let prefix = format!("test_seat_cache_{}", uuid::Uuid::new_v4().simple());
    let mut events = client.subscribe(">").await.expect("subscribe");
    let mut context = context(1, DeliberationPhase::Proposing);
    context.agent_id = name.to_string();
    context.session_id = Some(format!("job-{name}"));
    if telemetry {
        let source = TelemetrySource::agent(name).expect("a valid agent id");
        let emitter = TelemetryEmitter::new(client.clone(), source).with_prefix(&prefix);
        context.telemetry = Some(
            TelemetryEmitterMux::new(vec![("test".to_string(), emitter)]).expect("one endpoint"),
        );
    }
    let proposal = seat.propose(&context).await.expect("propose");
    client.flush().await.expect("flush");
    let wanted = format!(".{name}.deliberation_context_assembled");
    let mut seen = Vec::new();
    while let Ok(Some(msg)) =
        tokio::time::timeout(std::time::Duration::from_millis(500), events.next()).await
    {
        if msg.subject.as_str().ends_with(&wanted) {
            seen.push(serde_json::from_slice(&msg.payload).expect("an event"));
        }
    }
    (proposal, seen)
}

#[tokio::test]
async fn a_phase_reports_the_cache_use_of_its_requests() {
    let Some(client) = nats().await else {
        return;
    };
    let (proposal, events) = propose_three_requests(&client, "Seat_Usage", true).await;
    let [event] = events.as_slice() else {
        panic!("one event per propose call: {events:?}");
    };
    assert_eq!(event["requests"], 3);
    assert_eq!(
        event["cache_reads_expected"], 2,
        "every request after the first"
    );
    assert_eq!(
        event["cache_reads"], 2,
        "the endpoint counts the shared prefix"
    );
    assert!(event["longest_request_gap_ms"].is_u64());
    assert_eq!(event["repeated_tool_calls"], 0, "one cycle repeats nothing");
    let usage = proposal.token_usage_stats.expect("usage");
    assert!(usage.cached_tokens.is_some_and(|n| n > 0));
}

/// With telemetry off (`telemetry.enabled: false` builds no emitter), the
/// seat emits no event and the work it submits carries none of the counters.
#[tokio::test]
async fn with_telemetry_off_the_cache_use_is_sent_nowhere() {
    let Some(client) = nats().await else {
        return;
    };
    let (proposal, events) = propose_three_requests(&client, "Seat_Quiet", false).await;
    assert!(events.is_empty(), "{events:?}");
    let work = serde_json::to_value(&proposal).expect("the work serialises");
    let usage = &work["token_usage_stats"];
    assert!(usage.is_object(), "{work}");
    for counter in COUNTERS {
        assert!(usage.get(counter).is_none(), "{counter} in {usage}");
    }
}
