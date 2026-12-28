use super::tests::{Fake, ctx};
use crate::agents::NsedAgent;
use serde_json::Value;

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

/// One run's events: a proposal in a session named `thread`, whose running
/// totals have read `cached` input tokens from cache so far.
fn proposed(thread: &str, cached: u32) -> String {
    format!(
        "{{\"type\":\"thread.started\",\"thread_id\":\"{thread}\"}}\n\
         {{\"type\":\"item.completed\",\"item\":{{\"id\":\"item_1\",\"type\":\"mcp_tool_call\",\
         \"server\":\"nsed\",\"tool\":\"nsed_propose\",\"arguments\":{{\"thought_process\":\"why\",\
         \"content\":\"the answer\"}},\"status\":\"completed\"}}}}\n\
         {{\"type\":\"turn.completed\",\"usage\":{{\"input_tokens\":100,\
         \"cached_input_tokens\":{cached},\"output_tokens\":5}}}}\n"
    )
}

/// Two propose rounds of a Codex seat, the second resuming the first's
/// session, with telemetry on or off. Returns each
/// `deliberation_context_assembled` event the seat's id was seen on.
async fn two_rounds(client: &async_nats::Client, name: &str, telemetry: bool) -> Vec<Value> {
    use crate::telemetry::{TelemetryEmitter, TelemetryEmitterMux, TelemetrySource};
    use futures::StreamExt;

    let fake = Fake::new();
    let thread = uuid::Uuid::new_v4().to_string();
    fake.set("out.1", &proposed(&thread, 0));
    fake.set("out.2", &proposed(&thread, 70));
    let agent = fake.agent(fake.config());
    let prefix = format!("test_cli_cache_{}", uuid::Uuid::new_v4().simple());
    let mut events = client.subscribe(">").await.expect("subscribe");
    let mut first = ctx();
    first.agent_id = name.to_string();
    if telemetry {
        let source = TelemetrySource::agent(name).expect("a valid agent id");
        let emitter = TelemetryEmitter::new(client.clone(), source).with_prefix(&prefix);
        first.telemetry = Some(
            TelemetryEmitterMux::new(vec![("test".to_string(), emitter)]).expect("one endpoint"),
        );
    }
    let mut second = first.clone();
    second.round_number = 1;

    agent.propose(&first).await.expect("round 0");
    agent.propose(&second).await.expect("round 1");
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
    seen
}

#[tokio::test]
async fn a_codex_seat_reports_the_cache_use_of_each_phase_s_runs() {
    let Some(client) = nats().await else {
        return;
    };
    let events = two_rounds(&client, "Codex_Cache", true).await;
    let [fresh, resumed] = events.as_slice() else {
        panic!("one event per propose call: {events:?}");
    };
    assert_eq!(fresh["requests"], 1);
    assert_eq!(
        fresh["cache_reads_expected"], 0,
        "a new session expects none"
    );
    assert_eq!(fresh["cache_reads"], 0);
    assert!(fresh.get("longest_request_gap_ms").is_none(), "{fresh}");

    assert_eq!(resumed["requests"], 1);
    assert_eq!(
        resumed["cache_reads_expected"], 1,
        "the resumed session is within its lifetime"
    );
    assert_eq!(resumed["cache_reads"], 1);
    assert!(resumed["longest_request_gap_ms"].is_u64(), "{resumed}");
}

/// With telemetry off (`telemetry.enabled: false` builds no emitter), the
/// seat emits no event.
#[tokio::test]
async fn with_telemetry_off_a_codex_seat_sends_its_cache_use_nowhere() {
    let Some(client) = nats().await else {
        return;
    };
    let events = two_rounds(&client, "Codex_Quiet", false).await;
    assert!(events.is_empty(), "{events:?}");
}
