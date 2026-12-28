//! A hosted seat's estimate of a call its provider did not price: tokens the
//! call wrote to cache and tokens it read from cache cost the shares the
//! route's rules state, the write at the share of the lifetime the request
//! asked for; on a route whose rules state no share they cost plain input.
//!
//! Run: `cargo test -p quorum-rs --test seat_cache_price`

use serde_json::json;
use wiremock::matchers::method;
use wiremock::{Mock, MockServer, ResponseTemplate};

use quorum_rs::agents::config::AgentConfig;
use quorum_rs::agents::{
    AgentContext, ChatCapable, DeliberationPhase, NsedAgent, ProposerEvaluatorAgent,
};
use quorum_rs::llms::OpenAICompatibleModel;
use quorum_rs::prompts::defaults::DefaultPromptSet;
use quorum_rs::providers::cache_rules::{CacheRuleRegistry, CacheRuleSource, CacheRules};

const PROMPT: u32 = 8_000;
const COMPLETION: u32 = 200;
const CACHE_TOKENS: u32 = 5_000;
const INPUT_PRICE: f64 = 3.0;
const OUTPUT_PRICE: f64 = 15.0;
const ONE_HOUR: &str = "1h";

/// A route whose rules state both shares, and one whose rules state none.
const SHARED: (&str, &str) = (
    "https://openrouter.ai/api/v1",
    "anthropic/claude-sonnet-5.5",
);
const UNSTATED: (&str, &str) = ("https://api.z.ai/api/paas/v4", "glm-5.4");

/// Which cache count the endpoint reports for the call.
#[derive(Clone, Copy)]
enum Cache {
    Wrote,
    Read,
}

async fn endpoint(cache: Cache, tool_call: bool) -> MockServer {
    let details = match cache {
        Cache::Wrote => json!({"cached_tokens": 0, "cache_write_tokens": CACHE_TOKENS}),
        Cache::Read => json!({"cached_tokens": CACHE_TOKENS, "cache_write_tokens": 0}),
    };
    let message = if tool_call {
        json!({"role": "assistant", "content": null, "tool_calls": [{
            "id": "call_1", "type": "function",
            "function": {"name": "submit_proposal", "arguments": json!({
                "thought_process": "t", "solution_content": "An hour."}).to_string()}
        }]})
    } else {
        json!({"role": "assistant", "content": "hello"})
    };
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "priced",
            "object": "chat.completion",
            "created": 0,
            "model": "scripted",
            "choices": [{"index": 0, "message": message,
                         "finish_reason": if tool_call { "tool_calls" } else { "stop" }}],
            "usage": {
                "prompt_tokens": PROMPT,
                "completion_tokens": COMPLETION,
                "total_tokens": PROMPT + COMPLETION,
                "prompt_tokens_details": details
            }
        })))
        .mount(&server)
        .await;
    server
}

fn seat(
    server: &MockServer,
    route: (&str, &str),
    lifetime: Option<&str>,
) -> ProposerEvaluatorAgent {
    let config = AgentConfig {
        name: "Seat_Priced".to_string(),
        provider_id: "scripted".to_string(),
        model_name: route.1.to_string(),
        use_streaming: false,
        input_price_per_mtok: Some(INPUT_PRICE),
        output_price_per_mtok: Some(OUTPUT_PRICE),
        ..Default::default()
    };
    ProposerEvaluatorAgent::new(
        config,
        Box::new(
            OpenAICompatibleModel::new(server.uri(), "scripted-key".to_string(), None)
                .with_cache_rules_of(route.0)
                .with_cache_lifetime(lifetime.map(str::to_string)),
        ),
        Box::new(DefaultPromptSet::new()),
        vec![],
        vec![],
    )
}

fn rules(route: (&str, &str)) -> CacheRules {
    CacheRuleRegistry::shipped().rules(route.0, route.1)
}

/// The price of a call at the seat's rates, its cache tokens at `share` of
/// plain input.
fn price(share: f64) -> f64 {
    (f64::from(PROMPT - CACHE_TOKENS) * INPUT_PRICE
        + f64::from(CACHE_TOKENS) * INPUT_PRICE * share
        + f64::from(COMPLETION) * OUTPUT_PRICE)
        / 1_000_000.0
}

/// The share of plain input a token costs on a route whose rules leave it
/// unstated.
const PLAIN_INPUT: f64 = 1.0;

async fn chat_estimate(route: (&str, &str), cache: Cache) -> f64 {
    let server = endpoint(cache, false).await;
    let reply = ChatCapable::chat_reported(&seat(&server, route, None), vec![])
        .await
        .expect("the chat is answered");
    assert_eq!(reply.cost_usd, None, "the endpoint reports no cost");
    reply.estimated_cost_usd.expect("the call is priced")
}

fn close(estimate: f64, expected: f64) {
    assert!(
        (estimate - expected).abs() < 1e-12,
        "{estimate} vs {expected}"
    );
}

#[tokio::test]
async fn a_call_that_wrote_costs_the_route_s_write_share() {
    let share = rules(SHARED).write_price_share_at(None).expect("stated");
    close(chat_estimate(SHARED, Cache::Wrote).await, price(share));
}

#[tokio::test]
async fn a_call_that_read_costs_the_route_s_read_share() {
    let share = rules(SHARED).read_price_share.expect("stated");
    close(chat_estimate(SHARED, Cache::Read).await, price(share));
}

#[tokio::test]
async fn a_route_that_states_no_share_prices_cache_tokens_as_plain_input() {
    let stated = rules(UNSTATED);
    assert_eq!(
        (stated.write_price_share_at(None), stated.read_price_share),
        (None, None)
    );
    close(
        chat_estimate(UNSTATED, Cache::Wrote).await,
        price(PLAIN_INPUT),
    );
    close(
        chat_estimate(UNSTATED, Cache::Read).await,
        price(PLAIN_INPUT),
    );
}

#[tokio::test]
async fn a_deliberation_call_that_wrote_for_the_hour_costs_the_hour_s_share() {
    let server = endpoint(Cache::Wrote, true).await;
    let context = AgentContext {
        task_description: "Pick a cache lifetime.".to_string(),
        round_number: 1,
        total_rounds: 1,
        phase: DeliberationPhase::Proposing,
        session_id: Some("job-cache-price".to_string()),
        ..Default::default()
    };
    let proposal = seat(&server, SHARED, Some(ONE_HOUR))
        .propose(&context)
        .await
        .expect("propose");
    let requests = server.received_requests().await.expect("recorded");
    assert_eq!(requests.len(), 1, "one call wrote");
    let body: serde_json::Value = serde_json::from_slice(&requests[0].body).expect("json");
    assert_eq!(body["cache_control"]["ttl"], json!(ONE_HOUR));
    let share = rules(SHARED)
        .write_price_share_at(Some(ONE_HOUR))
        .expect("stated");
    let usage = proposal.token_usage_stats.expect("usage");
    close(usage.estimated_cost_usd.expect("priced"), price(share));
}

#[tokio::test]
async fn a_streamed_call_that_wrote_costs_the_route_s_write_share() {
    let chunk = |delta: serde_json::Value, usage: serde_json::Value| {
        format!(
            "data: {}\n\n",
            json!({"id": "priced", "object": "chat.completion.chunk", "created": 0,
                   "model": "scripted",
                   "choices": [{"index": 0, "delta": delta,
                                "finish_reason": if usage.is_null() { None } else { Some("stop") }}],
                   "usage": usage})
        )
    };
    let stream = format!(
        "{}{}data: [DONE]\n\n",
        chunk(
            json!({"role": "assistant", "content": "hello"}),
            json!(null)
        ),
        chunk(
            json!({}),
            json!({"prompt_tokens": PROMPT, "completion_tokens": COMPLETION,
                   "total_tokens": PROMPT + COMPLETION,
                   "prompt_tokens_details": {"cached_tokens": 0,
                                             "cache_write_tokens": CACHE_TOKENS}})
        ),
    );
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(stream),
        )
        .mount(&server)
        .await;
    let mut streamed = seat(&server, SHARED, None);
    streamed.config.use_streaming = true;
    let reply = ChatCapable::chat_reported(&streamed, vec![])
        .await
        .expect("the stream is answered");
    let share = rules(SHARED).write_price_share_at(None).expect("stated");
    close(reply.estimated_cost_usd.expect("priced"), price(share));
}
