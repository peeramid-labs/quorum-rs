//! The seat's estimate of a call's cost prices the tokens the call wrote to
//! and read from cache at the shares the route's rules state.

use super::configured_cost_usd;
use crate::agents::config::AgentConfig;
use crate::llms::ProviderUsage;
use crate::providers::cache_rules::{CacheRuleSet, CacheRuleSource};

const PROMPT_TOKENS: u32 = 10_000;
const READ_TOKENS: u32 = 6_000;
const WRITTEN_TOKENS: u32 = 3_000;
const OUTPUT_TOKENS: u32 = 500;
const OPENROUTER: &str = "https://openrouter.ai/api/v1";
const CLAUDE: &str = "anthropic/claude-opus-5.5";
const ONE_HOUR: &str = "1h";
/// A share a test rule states for both a write and a read.
const TEST_SHARE: f64 = 2.0;

fn priced(cached_per_mtok: Option<f64>) -> AgentConfig {
    AgentConfig {
        input_price_per_mtok: Some(5.0),
        output_price_per_mtok: Some(25.0),
        cached_input_price_per_mtok: cached_per_mtok,
        ..Default::default()
    }
}

fn usage(write_share: Option<f64>, read_share: Option<f64>) -> ProviderUsage {
    ProviderUsage {
        cached_tokens: Some(READ_TOKENS),
        cache_write_tokens: Some(WRITTEN_TOKENS),
        cache_write_price_share: write_share,
        cache_read_price_share: read_share,
        ..Default::default()
    }
}

fn per_token(rate: Option<f64>) -> f64 {
    rate.expect("priced") / 1_000_000.0
}

fn close(estimate: Option<f64>, expected: f64) {
    let estimate = estimate.expect("priced");
    assert!(
        (estimate - expected).abs() < 1e-12,
        "{estimate} vs {expected}"
    );
}

#[test]
fn a_route_without_shares_prices_as_before() {
    let config = priced(None);
    let input_per_token = per_token(config.input_price_per_mtok);
    let output_per_token = per_token(config.output_price_per_mtok);
    close(
        configured_cost_usd(&config, PROMPT_TOKENS, OUTPUT_TOKENS, &usage(None, None)),
        f64::from(PROMPT_TOKENS) * input_per_token + f64::from(OUTPUT_TOKENS) * output_per_token,
    );

    let config = priced(Some(0.5));
    let cached_per_token = per_token(config.cached_input_price_per_mtok);
    close(
        configured_cost_usd(&config, PROMPT_TOKENS, OUTPUT_TOKENS, &usage(None, None)),
        f64::from(PROMPT_TOKENS - READ_TOKENS) * input_per_token
            + f64::from(READ_TOKENS) * cached_per_token
            + f64::from(OUTPUT_TOKENS) * output_per_token,
    );
}

#[test]
fn written_and_read_tokens_cost_the_route_s_shares() {
    let rules = CacheRuleSet::shipped().rules(OPENROUTER, CLAUDE);
    let (write, read) = (rules.write_price_share_at(None), rules.read_price_share);
    let config = priced(None);
    let input_per_token = per_token(config.input_price_per_mtok);
    let output_per_token = per_token(config.output_price_per_mtok);
    close(
        configured_cost_usd(&config, PROMPT_TOKENS, OUTPUT_TOKENS, &usage(write, read)),
        f64::from(PROMPT_TOKENS - READ_TOKENS - WRITTEN_TOKENS) * input_per_token
            + f64::from(WRITTEN_TOKENS) * input_per_token * write.unwrap()
            + f64::from(READ_TOKENS) * input_per_token * read.unwrap()
            + f64::from(OUTPUT_TOKENS) * output_per_token,
    );
}

#[test]
fn a_write_for_the_hour_costs_the_hour_s_share() {
    let rules = CacheRuleSet::shipped().rules(OPENROUTER, CLAUDE);
    let hour = rules.write_price_share_at(Some(ONE_HOUR));
    assert_ne!(hour, rules.write_price_share_at(None));
    let config = priced(None);
    let input_per_token = per_token(config.input_price_per_mtok);
    let output_per_token = per_token(config.output_price_per_mtok);
    close(
        configured_cost_usd(&config, PROMPT_TOKENS, OUTPUT_TOKENS, &usage(hour, None)),
        f64::from(PROMPT_TOKENS - WRITTEN_TOKENS) * input_per_token
            + f64::from(WRITTEN_TOKENS) * input_per_token * hour.unwrap()
            + f64::from(OUTPUT_TOKENS) * output_per_token,
    );
}

#[test]
fn the_seat_s_own_cached_price_wins_over_the_route_s_read_share() {
    let rules = CacheRuleSet::shipped().rules(OPENROUTER, CLAUDE);
    let config = priced(Some(0.7));
    let input_per_token = per_token(config.input_price_per_mtok);
    let cached_per_token = per_token(config.cached_input_price_per_mtok);
    let output_per_token = per_token(config.output_price_per_mtok);
    close(
        configured_cost_usd(
            &config,
            PROMPT_TOKENS,
            OUTPUT_TOKENS,
            &usage(None, rules.read_price_share),
        ),
        f64::from(PROMPT_TOKENS - READ_TOKENS) * input_per_token
            + f64::from(READ_TOKENS) * cached_per_token
            + f64::from(OUTPUT_TOKENS) * output_per_token,
    );
}

#[test]
fn counts_above_the_prompt_are_held_to_it() {
    let config = priced(None);
    let input_per_token = per_token(config.input_price_per_mtok);
    let share = Some(TEST_SHARE);
    close(
        configured_cost_usd(&config, READ_TOKENS, 0, &usage(share, share)),
        f64::from(READ_TOKENS) * input_per_token * TEST_SHARE,
    );
}
