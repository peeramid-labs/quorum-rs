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
use quorum_rs::providers::cache_rules::{CacheRuleRegistry, CacheRuleSource, CacheRules};

const CYCLES: u32 = 3;
const JOB: &str = "job-cache-3c";

/// A route a seat may sit on, with a model the route serves.
struct Route {
    base_url: &'static str,
    model: &'static str,
}

const ROUTES: [Route; 13] = [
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
    Route {
        base_url: "https://api.anthropic.com/v1/",
        model: "claude-sonnet-5-5",
    },
    Route {
        base_url: "https://api.openai.com/v1",
        model: "gpt-5.6",
    },
    Route {
        base_url: "https://api.openai.com/v1",
        model: "gpt-5.5",
    },
    Route {
        base_url: "https://ws-1.ap-southeast-1.maas.aliyuncs.com/compatible-mode/v1",
        model: "qwen3.7-plus",
    },
    Route {
        base_url: "https://api.deepseek.com",
        model: "deepseek-v4-pro",
    },
    Route {
        base_url: "https://api.z.ai/api/paas/v4",
        model: "glm-5.4",
    },
    Route {
        base_url: "https://api.moonshot.ai/v1",
        model: "kimi-k3.1-pro",
    },
    Route {
        base_url: "https://router.requesty.ai/v1",
        model: "vertex/claude-haiku-5-5@eu",
    },
    Route {
        base_url: "https://openrouter.ai/api/v1",
        model: "qwen/qwen3.6-plus",
    },
];

/// The OpenRouter route whose upstream caches only blocks that carry a
/// marker.
const MARKED_BLOCK_ROUTE: &Route = &ROUTES[12];

fn seat(endpoint: &ScriptedEndpoint, route: &Route, name: &str) -> ProposerEvaluatorAgent {
    let config = AgentConfig {
        name: name.to_string(),
        provider_id: "scripted".to_string(),
        model_name: route.model.to_string(),
        use_streaming: false,
        max_retries: Some(3),
        ..Default::default()
    };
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
        "prompt_cache_key": body.get("prompt_cache_key"),
        "prompt_cache_options": body.get("prompt_cache_options"),
    })
}

#[tokio::test]
async fn each_route_gets_its_marker_and_session_field_on_every_deliberation_request() {
    for route in &ROUTES {
        let endpoint = ScriptedEndpoint::start(false).await;
        run(&endpoint, &[seat(&endpoint, route, "Seat_One")]).await;
        let rules = CacheRuleRegistry::shipped().rules(route.base_url, route.model);
        let bodies = endpoint.bodies();
        assert_eq!(bodies.len(), 2 * CYCLES as usize);

        let session = rules
            .session_field
            .as_deref()
            .and_then(|field| bodies[0].get(field).cloned());
        for body in &bodies {
            let mut expected = json!({"model": route.model});
            rules.apply(
                &mut expected,
                session.as_ref().and_then(Value::as_str).unwrap_or(""),
                None,
            );
            if rules.session_field.as_deref() != Some("session_id") {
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
                rules
                    .session_field
                    .as_deref()
                    .and_then(|field| body.get(field).cloned()),
                session,
                "one id per seat and job"
            );
        }
    }
}

/// The cache fields a seat's deliberation requests carry on each route; a
/// route that caches by itself is sent none.
const SENT: [(&str, &str, &[&str]); 14] = [
    (
        "https://openrouter.ai/api/v1",
        "qwen/qwen3.6-35b-a3b",
        &["session_id"],
    ),
    (
        "https://eu.openrouter.ai/api/v1",
        "anthropic/claude-sonnet",
        &["cache_control", "session_id"],
    ),
    (
        "https://router.eu.requesty.ai/v1",
        "openai/gpt-oss-120b",
        &[],
    ),
    ("https://inference.phala.com/v1", "openai/gpt-oss-120b", &[]),
    ("https://api.anthropic.com/v1/", "claude-sonnet-5-5", &[]),
    ("https://api.openai.com/v1", "gpt-5.6", &[]),
    ("https://api.openai.com/v1", "gpt-5.5", &[]),
    (
        "https://ws-1.ap-southeast-1.maas.aliyuncs.com/compatible-mode/v1",
        "qwen3.7-plus",
        &[],
    ),
    ("https://api.deepseek.com", "deepseek-v4-pro", &[]),
    ("https://api.z.ai/api/paas/v4", "glm-5.4", &[]),
    ("https://api.moonshot.ai/v1", "kimi-k3.1-pro", &[]),
    (
        "https://router.requesty.ai/v1",
        "vertex/claude-haiku-5-5@eu",
        &["requesty"],
    ),
    (
        "https://router.eu.requesty.ai/v1",
        "vertex/claude-sonnet-5@eu",
        &["requesty"],
    ),
    (
        "https://openrouter.ai/api/v1",
        "qwen/qwen3.6-plus",
        &["session_id"],
    ),
];

/// The `(message, block)` positions of the content blocks that carry a
/// `cache_control` field.
fn marked_blocks(body: &Value) -> Vec<(usize, usize)> {
    let mut marked = Vec::new();
    for (m, message) in body["messages"]
        .as_array()
        .into_iter()
        .flatten()
        .enumerate()
    {
        for (b, block) in message["content"]
            .as_array()
            .into_iter()
            .flatten()
            .enumerate()
        {
            if block.get("cache_control").is_some() {
                marked.push((m, b));
            }
        }
    }
    marked
}

/// The position of the last block of the last message at or before
/// `message` that holds a block.
fn last_block_through(body: &Value, message: usize) -> (usize, usize) {
    let messages = body["messages"].as_array().expect("messages");
    (0..=message)
        .rev()
        .find_map(|m| {
            let blocks = messages[m]["content"].as_array()?.len();
            blocks.checked_sub(1).map(|b| (m, b))
        })
        .expect("a message with a block")
}

#[tokio::test]
async fn each_route_s_requests_carry_only_the_cache_fields_it_needs() {
    for (base_url, model, sent) in SENT {
        let route = Route { base_url, model };
        let endpoint = ScriptedEndpoint::start(false).await;
        run(&endpoint, &[seat(&endpoint, &route, "Seat_One")]).await;
        for body in endpoint.bodies() {
            let carried: Vec<String> = cache_fields(&body)
                .as_object()
                .expect("an object")
                .iter()
                .filter(|(_, value)| !value.is_null())
                .map(|(key, _)| key.clone())
                .collect();
            assert_eq!(carried, sent, "{base_url} {model}");
            let marked = marked_blocks(&body);
            if sent.contains(&"requesty") {
                assert_eq!(body["requesty"], json!({"auto_cache": false}), "{body}");
                let messages = body["messages"].as_array().expect("messages");
                let task = messages
                    .iter()
                    .position(|m| m["role"] == "user")
                    .expect("the task");
                assert_eq!(
                    marked,
                    [
                        last_block_through(&body, task),
                        last_block_through(&body, messages.len() - 1)
                    ],
                    "the opening's and the request's last block: {body}"
                );
            } else if (base_url, model) != (MARKED_BLOCK_ROUTE.base_url, MARKED_BLOCK_ROUTE.model) {
                assert_eq!(marked, [], "{base_url} {model}: no block marker");
            }
            assert_ne!(
                body.pointer("/requesty/auto_cache"),
                Some(&json!(true)),
                "{base_url} {model}"
            );
        }
    }
}

#[tokio::test]
async fn every_content_block_of_a_deliberation_request_carries_the_block_marker() {
    let route = MARKED_BLOCK_ROUTE;
    let rules = CacheRuleRegistry::shipped().rules(route.base_url, route.model);
    let marker = rules.marker.clone().expect("the route marks blocks");
    let endpoint = ScriptedEndpoint::start(false).await;
    run(&endpoint, &[seat(&endpoint, route, "Seat_One")]).await;
    let bodies = endpoint.bodies();
    assert_eq!(bodies.len(), 2 * CYCLES as usize);
    for body in &bodies {
        assert!(body.get("cache_control").is_none(), "{body}");
        assert!(body["session_id"].is_string(), "{body}");
        let mut blocks = 0;
        for message in body["messages"].as_array().expect("messages") {
            for block in message["content"].as_array().into_iter().flatten() {
                for (key, value) in marker.as_object().expect("an object") {
                    assert_eq!(&block[key], value, "{message}");
                }
                blocks += 1;
            }
            assert!(
                !message["content"].is_string(),
                "text content is a marked block: {message}"
            );
        }
        assert!(blocks > 0, "{body}");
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
        json!({"cache_control": null, "requesty": null, "session_id": null,
               "prompt_cache_key": null, "prompt_cache_options": null})
    );
}

/// A source that gives every route one rule, as an SDK user's own impl.
#[derive(Debug)]
struct Everywhere(CacheRules);

impl CacheRuleSource for Everywhere {
    fn rules_for(&self, _base_url: &str, _model: &str) -> Option<CacheRules> {
        Some(self.0.clone())
    }
}

#[tokio::test]
async fn a_seat_s_requests_follow_a_source_its_builder_was_given() {
    let route = &ROUTES[3];
    let rules: CacheRules = serde_yaml::from_str(
        "marker: {cache: {mode: on}}\nlifetimes: [2m]\nsession_field: conversation\n",
    )
    .expect("the rules parse");
    let endpoint = ScriptedEndpoint::start(false).await;
    let config = AgentConfig {
        name: "Seat_Own".to_string(),
        provider_id: "scripted".to_string(),
        model_name: route.model.to_string(),
        use_streaming: false,
        max_retries: Some(3),
        ..Default::default()
    };
    let seat = ProposerEvaluatorAgent::new(
        config,
        Box::new(
            OpenAICompatibleModel::new(endpoint.server.uri(), "scripted-key".to_string(), None)
                .with_cache_rules(std::sync::Arc::new(Everywhere(rules.clone()))),
        ),
        Box::new(DefaultPromptSet::new()),
        vec![],
        vec![],
    );
    run(&endpoint, &[seat]).await;
    for body in endpoint.bodies() {
        let mut expected = json!({});
        rules.apply(
            &mut expected,
            body["conversation"].as_str().expect("a session"),
            None,
        );
        assert_eq!(body["cache"], expected["cache"]);
    }
}

#[tokio::test]
async fn a_fleet_s_cache_rule_reaches_the_requests_of_a_seat_it_builds() {
    let endpoint = ScriptedEndpoint::start(false).await;
    let fleet: quorum_rs::config::AgentFleetConfig = serde_yaml::from_str(&format!(
        r#"
providers:
  local:
    type: openai
    base_url: "{}"
    api_key: "sk-test"
agents:
  - name: Seat_Fleet
    provider_id: local
    model_name: acme-large
    use_streaming: false
cache_rules:
  rules:
    - hosts: ["127.0.0.1:*", "localhost:*"]
      models: ["acme-*"]
      rules:
        marker: {{cache: {{mode: on}}}}
        session_field: conversation
"#,
        endpoint.server.uri()
    ))
    .expect("the fleet parses");
    let registry = quorum_rs::providers::ProviderRegistry::with_builtins();
    let (agent, provider) =
        quorum_rs::config::load_agent_from_config_with_registry(&fleet, "Seat_Fleet", &registry)
            .expect("the agent loads");
    let seat = registry
        .build_agent(&provider.provider_type, &agent, &provider)
        .expect("the seat builds")
        .expect("a seat");
    let rules = &fleet.cache_rules.rules.rules[0].rules;
    endpoint.script([Reply::Call(
        "submit_proposal",
        json!({"thought_process": "t", "solution_content": "Five minutes."}).to_string(),
    )]);
    seat.propose(&context(1, DeliberationPhase::Proposing))
        .await
        .expect("propose");
    let body = &endpoint.bodies()[0];
    assert_eq!(
        body["cache"],
        rules.marker.as_ref().expect("a marker")["cache"]
    );
    assert!(body["conversation"].is_string(), "{body}");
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
        provider_on(AUTOMATIC_ROUTE, usage).await
    }

    /// A provider on the cache rules of `route` answering every request with
    /// this recorded usage block.
    async fn provider_on(route: &str, usage: Value) -> (MockServer, OpenAICompatibleModel) {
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
            .with_cache_rules_of(route);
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
        send_as(model, "m", session, opening, working).await
    }

    async fn send_as(
        model: &OpenAICompatibleModel,
        model_name: &str,
        session: &str,
        opening: &str,
        working: &str,
    ) -> CacheReport {
        let agent = AgentConfig {
            name: "Seat_Track".to_string(),
            model_name: model_name.to_string(),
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
    async fn the_first_request_of_a_phase_on_a_marked_opening_is_expected_to_read() {
        const ROUTE: &str = "https://router.eu.requesty.ai/v1";
        const MODEL: &str = "vertex/claude-sonnet-5@eu";
        let (server, model) = provider_on(ROUTE, usage(Some(2048))).await;
        let session = "tracking-marked-opening";
        let opening = cacheable("sort");
        let first = send_as(&model, MODEL, session, &opening, "propose").await;
        assert_eq!(
            first.expectation.reason,
            Some(CacheMissReason::FirstRequest)
        );
        let next_phase = send_as(&model, MODEL, session, &opening, "evaluate").await;
        assert_eq!(next_phase.outcome, CacheOutcome::ReadAsExpected);
        let requests = server.received_requests().await.expect("recorded");
        let body: Value = serde_json::from_slice(&requests[1].body).expect("a JSON body");
        assert_eq!(
            body["messages"][1]["content"][0]["cache_control"],
            json!({"type": "ephemeral"}),
            "the opening carries the route's marker"
        );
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
