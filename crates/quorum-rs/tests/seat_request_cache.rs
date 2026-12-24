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
