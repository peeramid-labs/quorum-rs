use super::*;

#[test]
fn a_route_s_lifetime_is_its_offer_and_others_get_the_default() {
    let anthropic = CacheRules::for_route("https://openrouter.ai/api/v1", "anthropic/claude");
    assert_eq!(
        Some(anthropic.lifetime_secs(None)),
        lifetime_in_secs(ANTHROPIC_LIFETIME)
    );
    assert_eq!(
        Some(anthropic.lifetime_secs(Some(ANTHROPIC_LONG_LIFETIME))),
        lifetime_in_secs(ANTHROPIC_LONG_LIFETIME)
    );
    assert_eq!(
        CacheRules::default().lifetime_secs(Some("1h")),
        crate::providers::cache_tracker::DEFAULT_CACHE_LIFETIME_SECS
    );
}

#[test]
fn a_route_without_rules_caches_by_itself_and_adds_nothing() {
    let rules = CacheRules::for_route("https://inference.phala.com/v1", "openai/gpt-oss-120b");
    assert_eq!(rules, CacheRules::default());
    let mut body = json!({"model": "m"});
    rules.apply(&mut body, "s", None);
    assert_eq!(body, json!({"model": "m"}));
}

#[test]
fn a_requesty_request_carries_nothing_on_any_upstream() {
    for base in [
        "https://router.requesty.ai/v1",
        "https://router.eu.requesty.ai/v1",
    ] {
        for model in REQUESTY_ROUTES.map(|(model, _)| model) {
            let mut body = json!({"model": "m"});
            CacheRules::for_route(base, model).apply(&mut body, "s", None);
            assert_eq!(body, json!({"model": "m"}), "{base} {model}");
        }
    }
}

/// The Requesty routes seats use and the lifetime each upstream's rule
/// names.
const REQUESTY_ROUTES: [(&str, Option<&str>); 5] = [
    ("vertex/claude-haiku-5-5@eu", Some(ANTHROPIC_LIFETIME)),
    ("azure/gpt-5-mini@swedencentral", Some(OPENAI_LIFETIME)),
    (
        "sference/deepseek-v4-flash-0731",
        Some(SFERENCE_LIFETIME_LOWER_BOUND),
    ),
    (
        "nebius/openai/gpt-oss-120b",
        Some(NEBIUS_LIFETIME_LOWER_BOUND),
    ),
    ("mistral/mistral-small", None),
];

#[test]
fn each_requesty_upstream_has_its_own_lifetime() {
    for (model, lifetime) in REQUESTY_ROUTES {
        let rules = CacheRules::for_route("https://router.eu.requesty.ai/v1", model);
        assert_eq!(rules.lifetime(None), lifetime, "{model}");
        assert_eq!(rules.breakpoint, CacheBreakpoint::Provider, "{model}");
    }
}

#[test]
fn a_nebius_read_is_billed_at_the_full_input_rate() {
    let route = "https://router.eu.requesty.ai/v1";
    let nebius = CacheRules::for_route(route, "nebius/openai/gpt-oss-120b");
    assert_eq!(nebius.read_price_share, Some(1.0));
    let sference = CacheRules::for_route(route, "sference/deepseek-v4-flash-0731");
    assert_eq!(sference.read_price_share, None);
}

#[test]
fn openrouter_s_anthropic_lifetimes_are_anthropic_s() {
    let rules = CacheRules::for_route("https://openrouter.ai/api/v1", "anthropic/claude");
    assert_eq!(rules.lifetime(None), Some(ANTHROPIC_LIFETIME));
    assert_eq!(
        rules.lifetime(Some(ANTHROPIC_LONG_LIFETIME)),
        Some(ANTHROPIC_LONG_LIFETIME)
    );
}

#[test]
fn openrouter_keeps_the_session_and_marks_only_models_that_need_it() {
    let mut body = json!({"model": "m"});
    CacheRules::for_route("https://openrouter.ai/api/v1", "qwen/qwen3.6-35b-a3b")
        .apply(&mut body, "s1", None);
    assert_eq!(body["session_id"], "s1");
    assert!(body.get("cache_control").is_none());

    let mut body = json!({"model": "m"});
    CacheRules::for_route("https://eu.openrouter.ai/api/v1", "anthropic/claude-sonnet")
        .apply(&mut body, "s1", None);
    assert_eq!(body["cache_control"], json!({"type": "ephemeral"}));
    assert_eq!(body["session_id"], "s1");
}

#[test]
fn a_lifetime_the_route_offers_is_asked_for_and_another_is_not() {
    let rules = CacheRules::for_route("https://openrouter.ai/api/v1", "anthropic/claude");
    let mut long = json!({});
    rules.apply(&mut long, "s", Some(rules.lifetimes[1]));
    assert_eq!(long["cache_control"]["ttl"], rules.lifetimes[1]);
    let mut unknown = json!({});
    rules.apply(&mut unknown, "s", Some("9d"));
    assert!(unknown["cache_control"].get("ttl").is_none());
}
