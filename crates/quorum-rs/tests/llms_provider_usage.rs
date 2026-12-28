//! How a provider's usage block is read.

use quorum_rs::llms::ProviderUsage;
use serde_json::json;

/// What a provider that names its cache hits its own way reports.
#[test]
fn cache_hits_named_the_deepseek_way_are_read() {
    let usage = ProviderUsage::from_response_body(
        r#"{"usage": {"prompt_tokens": 1200, "completion_tokens": 40, "total_tokens": 1240,
                       "prompt_cache_hit_tokens": 1024, "prompt_cache_miss_tokens": 176}}"#,
    );
    assert_eq!(usage.cached_tokens, Some(1024));
    assert_eq!(usage.cache_write_tokens, None);
}

/// What an Anthropic-style usage block reports: reads and writes apart.
#[test]
fn cache_reads_and_writes_named_the_anthropic_way_are_read() {
    let usage = ProviderUsage::from_response_body(
        r#"{"usage": {"input_tokens": 50, "output_tokens": 12,
                       "cache_read_input_tokens": 3000, "cache_creation_input_tokens": 800}}"#,
    );
    assert_eq!(usage.cached_tokens, Some(3000));
    assert_eq!(usage.cache_write_tokens, Some(800));
}

#[test]
fn a_router_s_cache_write_and_read_are_read_from_the_prompt_details() {
    let wrote = ProviderUsage::from_response_body(
        r#"{"usage": {"prompt_tokens": 4100, "completion_tokens": 90, "total_tokens": 4190,
                       "cost": 0.0061,
                       "prompt_tokens_details": {"cached_tokens": 0, "cache_write_tokens": 4096}}}"#,
    );
    assert_eq!(
        (wrote.cached_tokens, wrote.cache_write_tokens),
        (Some(0), Some(4096))
    );
    let read = ProviderUsage::from_response_body(
        r#"{"usage": {"prompt_tokens": 4300, "completion_tokens": 70, "total_tokens": 4370,
                       "cost": 0.0012,
                       "prompt_tokens_details": {"cached_tokens": 4096, "cache_write_tokens": 0}}}"#,
    );
    assert_eq!(
        (read.cached_tokens, read.cache_write_tokens),
        (Some(4096), Some(0))
    );
}

/// What Requesty's manual-caching example reads: cached and caching
/// tokens beside each other in the prompt details.
#[test]
fn a_requesty_cache_write_is_read_from_its_caching_count() {
    let usage = ProviderUsage::from_response_body(
        r#"{"usage": {"prompt_tokens": 3000, "completion_tokens": 20, "total_tokens": 3020,
                       "prompt_tokens_details": {"cached_tokens": 0, "caching_tokens": 2900}}}"#,
    );
    assert_eq!(
        (usage.cached_tokens, usage.cache_write_tokens),
        (Some(0), Some(2900))
    );
}

/// The responses wire reports the same counts under `input_tokens_details`.
#[test]
fn cache_counts_on_the_responses_wire_are_read() {
    let usage = ProviderUsage::from_usage_value(&json!({
        "input_tokens": 5000,
        "input_tokens_details": {"cached_tokens": 4608}
    }));
    assert_eq!(usage.cached_tokens, Some(4608));
}

/// A body that carries two families reads the chat-completions one.
#[test]
fn the_nested_family_wins_over_another_provider_s_names() {
    let usage = ProviderUsage::from_usage_value(&json!({
        "prompt_tokens_details": {"cached_tokens": 64, "cache_write_tokens": 8},
        "prompt_cache_hit_tokens": 1,
        "cache_creation_input_tokens": 2
    }));
    assert_eq!(
        (usage.cached_tokens, usage.cache_write_tokens),
        (Some(64), Some(8))
    );
}

#[test]
fn a_route_s_price_shares_are_no_report() {
    let usage = ProviderUsage {
        cache_write_price_share: Some(1.25),
        cache_read_price_share: Some(0.1),
        ..Default::default()
    };
    assert!(usage.is_empty());
}
