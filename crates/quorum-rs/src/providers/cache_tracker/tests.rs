use super::*;
use serde_json::json;
use std::time::Duration;

const LIMITS: RouteLimits = RouteLimits {
    lifetime_secs: DEFAULT_CACHE_LIFETIME_SECS,
    min_tokens: DEFAULT_MIN_CACHEABLE_TOKENS,
};

fn sized(opening: &Opening, tokens: u32) -> Opening {
    Opening {
        tokens,
        ..opening.clone()
    }
}

fn body(opening: &str, working: &str) -> Value {
    json!({"tools": [{"name": "t"}], "messages": [
        {"role": "system", "content": "s"},
        {"role": "user", "content": opening},
        {"role": "user", "content": working}
    ]})
}

#[test]
fn the_digest_follows_the_opening_and_not_the_working_content() {
    let a = opening_of(&body("task", "round 1"), 4.0);
    assert_eq!(a, opening_of(&body("task", "round 2"), 4.0));
    assert_ne!(a.bytes, opening_of(&body("tasK", "round 1"), 4.0).bytes);
}

#[test]
fn each_reason_and_the_expected_read() {
    let tracker = CacheTracker::default();
    let start = Instant::now();
    let opening = sized(&opening_of(&body("task", "w"), 4.0), LIMITS.min_tokens);
    let first = tracker.expect("s", &opening, LIMITS, start);
    assert_eq!(first.reason, Some(CacheMissReason::FirstRequest));
    let again = tracker.expect("s", &opening, LIMITS, start + Duration::from_secs(10));
    assert!(again.expected);
    assert_eq!(again.seconds_since_previous, Some(10.0));
    let changed = sized(
        &opening_of(&body("other task", "w"), 4.0),
        LIMITS.min_tokens,
    );
    let after_change = tracker.expect("s", &changed, LIMITS, start + Duration::from_secs(20));
    assert_eq!(after_change.reason, Some(CacheMissReason::OpeningChanged));
    let lifetime = LIMITS.lifetime_secs;
    let late = tracker.expect(
        "s",
        &changed,
        LIMITS,
        start + Duration::from_secs(21 + lifetime),
    );
    assert_eq!(late.reason, Some(CacheMissReason::LifetimePassed));
    let short = tracker.expect(
        "s",
        &sized(&changed, LIMITS.min_tokens - 1),
        LIMITS,
        start + Duration::from_secs(22 + lifetime),
    );
    assert_eq!(short.reason, Some(CacheMissReason::BelowMinimum));
}

#[test]
fn the_lifetime_passes_when_the_route_s_rule_says_it_does() {
    use crate::providers::cache_rules::{CacheRuleRegistry, CacheRuleSource};
    for model in [
        "vertex/claude-haiku-5-5@eu",
        "azure/gpt-5-mini@swedencentral",
        "sference/deepseek-v4-flash-0731",
        "nebius/openai/gpt-oss-120b",
    ] {
        let limits = CacheRuleRegistry::shipped()
            .rules("https://router.eu.requesty.ai/v1", model)
            .limits(None);
        let tracker = CacheTracker::default();
        let start = Instant::now();
        let opening = sized(&opening_of(&body("task", "w"), 4.0), limits.min_tokens);
        tracker.expect(model, &opening, limits, start);
        let within = start + Duration::from_secs(limits.lifetime_secs);
        let held = tracker.expect(model, &opening, limits, within);
        assert!(held.expected, "{model}");
        let late = tracker.expect(
            model,
            &opening,
            limits,
            within + Duration::from_secs(limits.lifetime_secs + 1),
        );
        assert_eq!(
            late.reason,
            Some(CacheMissReason::LifetimePassed),
            "{model}"
        );
    }
}

#[test]
fn a_pause_the_anthropic_route_outlives_and_the_others_hold() {
    use crate::providers::cache_rules::{CacheRuleRegistry, CacheRuleSource};
    let route = "https://router.eu.requesty.ai/v1";
    let anthropic = CacheRuleRegistry::shipped()
        .rules(route, "vertex/claude-haiku-5-5@eu")
        .limits(None);
    let openai = CacheRuleRegistry::shipped()
        .rules(route, "azure/gpt-5-mini@swedencentral")
        .limits(None);
    let pause = Duration::from_secs(anthropic.lifetime_secs + 1);
    let tracker = CacheTracker::default();
    let start = Instant::now();
    for (session, limits, reason) in [
        (
            "anthropic",
            anthropic,
            Some(CacheMissReason::LifetimePassed),
        ),
        ("openai", openai, None),
    ] {
        let opening = sized(&opening_of(&body("task", "w"), 4.0), limits.min_tokens);
        tracker.expect(session, &opening, limits, start);
        let after = tracker.expect(session, &opening, limits, start + pause);
        assert_eq!(after.reason, reason, "{session}");
    }
}

#[test]
fn each_outcome_against_what_the_provider_reported() {
    let tracker = CacheTracker::default();
    let expected = CacheExpectation {
        expected: true,
        reason: None,
        seconds_since_previous: Some(1.0),
    };
    let not = CacheExpectation {
        expected: false,
        reason: Some(CacheMissReason::FirstRequest),
        seconds_since_previous: None,
    };
    assert_eq!(
        tracker.settle("s", expected, Some(2048)).outcome,
        CacheOutcome::ReadAsExpected
    );
    assert_eq!(
        tracker.settle("s", expected, Some(0)).outcome,
        CacheOutcome::ExpectedNotRead
    );
    assert_eq!(
        tracker.settle("s", not, Some(0)).outcome,
        CacheOutcome::NotExpected
    );
    assert_eq!(
        tracker.settle("s", expected, None).outcome,
        CacheOutcome::NotReported
    );
    assert_eq!(
        tracker.take_report("s").map(|r| r.outcome),
        Some(CacheOutcome::NotReported)
    );
    assert_eq!(tracker.take_report("s"), None, "a report is taken once");
}

#[test]
fn the_gap_counts_from_the_end_of_the_previous_request() {
    let tracker = CacheTracker::default();
    let start = Instant::now();
    let opening = sized(&opening_of(&body("task", "w"), 4.0), LIMITS.min_tokens);
    let long_run = Duration::from_secs(LIMITS.lifetime_secs * 2);
    let wait = Duration::from_secs(LIMITS.lifetime_secs / 2);
    tracker.expect("s", &opening, LIMITS, start);
    tracker.ended("s", start + long_run);
    tracker.ended("unseen", start);
    let next = tracker.expect("s", &opening, LIMITS, start + long_run + wait);
    assert!(next.expected, "{next:?}");
    assert_eq!(next.seconds_since_previous, Some(wait.as_secs_f64()));
    assert_eq!(
        tracker.expect("unseen", &opening, LIMITS, start).reason,
        Some(CacheMissReason::FirstRequest),
        "ending a session never seen records nothing"
    );
}

#[test]
fn the_system_blocks_of_a_messages_body_are_part_of_the_opening() {
    let messages_body = |system: &str| {
        json!({"tools": [{"name": "t"}], "system": [{"type": "text", "text": system}],
               "messages": [{"role": "user", "content": "task"}, {"role": "user", "content": "w"}]})
    };
    assert_ne!(
        opening_of(&messages_body("a"), 4.0).bytes,
        opening_of(&messages_body("b"), 4.0).bytes
    );
}
