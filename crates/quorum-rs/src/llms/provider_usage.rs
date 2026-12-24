//! Usage figures a provider reports outside the OpenAI chat-completions schema.
//!
//! The OpenAI `usage` object models token counts and nothing else, so
//! [`async_openai::types::CompletionUsage`] silently drops any extension a
//! provider adds. Some gateways put the *exact* charge for the call in there —
//! the money the account was actually debited, not a figure derived from a
//! price list — and prompt-cache accounting alongside it.
//!
//! Everything here is optional on purpose. Self-hosted and direct-to-vendor
//! backends report none of it, and a missing field means "unknown", never
//! "zero": billing that read a missing cost as free would give the work away.

use serde_json::Value;

/// Non-standard `usage` fields read straight from the response JSON.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct ProviderUsage {
    /// What the provider charged for this call, in USD.
    pub cost_usd: Option<f64>,
    /// Prompt tokens served from the provider's cache.
    pub cached_tokens: Option<u32>,
    /// Prompt tokens written into the provider's cache.
    pub cache_write_tokens: Option<u32>,
    /// What a call the provider did not price would cost at the agent's own
    /// configured rates ([`Self::price_unreported`]); kept apart from
    /// `cost_usd` so a total always says how much of it was measured.
    pub estimated_cost_usd: Option<f64>,
}

impl ProviderUsage {
    /// Read the extensions from a `usage` object.
    ///
    /// A cost that is negative or non-finite is dropped rather than passed on:
    /// it cannot be charged for, and letting it through would poison every sum
    /// it lands in.
    pub fn from_usage_value(usage: &Value) -> Self {
        Self {
            cost_usd: usage
                .get("cost")
                .and_then(Value::as_f64)
                .filter(|c| c.is_finite() && *c >= 0.0),
            cached_tokens: first_count(usage, CACHE_READ_FIELDS),
            cache_write_tokens: first_count(usage, CACHE_WRITE_FIELDS),
            estimated_cost_usd: None,
        }
    }

    /// Read the extensions from a whole chat-completions response body.
    ///
    /// A body that is not JSON, or that carries no `usage`, yields all-`None`.
    pub fn from_response_body(body: &str) -> Self {
        serde_json::from_str::<Value>(body)
            .ok()
            .as_ref()
            .and_then(|v| v.get("usage"))
            .map(Self::from_usage_value)
            .unwrap_or_default()
    }

    /// Whether the provider reported anything at all.
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    /// Price this call at `estimate` when the provider reported no cost for
    /// it, so a silent call is never summed as free. A reported cost is the
    /// money that moved and is never replaced.
    pub fn price_unreported(&mut self, estimate: Option<f64>) {
        if self.cost_usd.is_none() {
            self.estimated_cost_usd = estimate.filter(|c| c.is_finite() && *c >= 0.0);
        }
    }

    /// Every call's cost: reported where the provider said, estimated where it
    /// did not. `None` only when no call could be valued at all.
    pub fn resolved_cost_usd(&self) -> Option<f64> {
        match (self.cost_usd, self.estimated_cost_usd) {
            (None, None) => None,
            (reported, estimated) => Some(reported.unwrap_or(0.0) + estimated.unwrap_or(0.0)),
        }
    }

    /// Fold one more call's figures into a running total.
    ///
    /// A field stays `None` until some call reports it, and thereafter sums
    /// only the calls that did. Reported and estimated costs sum apart, so a
    /// total over calls priced each way — call by call, by
    /// [`Self::price_unreported`] — counts every call once.
    pub fn accumulate(&mut self, other: &Self) {
        add(&mut self.cost_usd, other.cost_usd, |a, b| a + b);
        add(
            &mut self.estimated_cost_usd,
            other.estimated_cost_usd,
            |a, b| a + b,
        );
        add(
            &mut self.cached_tokens,
            other.cached_tokens,
            u32::saturating_add,
        );
        add(
            &mut self.cache_write_tokens,
            other.cache_write_tokens,
            u32::saturating_add,
        );
    }
}

fn add<T: Copy>(acc: &mut Option<T>, next: Option<T>, sum: impl Fn(T, T) -> T) {
    if let Some(n) = next {
        *acc = Some(match *acc {
            Some(a) => sum(a, n),
            None => n,
        });
    }
}

const CACHE_READ_FIELDS: &[(Option<&str>, &str)] = &[
    (Some("prompt_tokens_details"), "cached_tokens"),
    (Some("input_tokens_details"), "cached_tokens"),
    (None, "cached_tokens"),
    (None, "prompt_cache_hit_tokens"),
    (None, "cache_read_input_tokens"),
];

/// Where providers report prompt tokens written into their cache, first match
/// wins.
const CACHE_WRITE_FIELDS: &[(Option<&str>, &str)] = &[
    (Some("prompt_tokens_details"), "cache_write_tokens"),
    (Some("input_tokens_details"), "cache_write_tokens"),
    (Some("prompt_tokens_details"), "caching_tokens"),
    (None, "cache_write_tokens"),
    (None, "cache_creation_input_tokens"),
];

/// The first of `fields` the usage object carries, as a token count.
fn first_count(usage: &Value, fields: &[(Option<&str>, &str)]) -> Option<u32> {
    fields.iter().find_map(|(within, field)| {
        within
            .map_or(Some(usage), |w| usage.get(w))
            .and_then(|d| d.get(*field))
            .and_then(Value::as_u64)
            .map(|n| n.min(u32::MAX as u64) as u32)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// The shape a cost-reporting gateway actually returns.
    fn gateway_body() -> &'static str {
        r#"{
            "id": "gen-1",
            "choices": [{"index": 0, "message": {"role": "assistant", "content": "hi"},
                         "finish_reason": "stop"}],
            "usage": {
                "prompt_tokens": 6, "completion_tokens": 2, "total_tokens": 8,
                "cost": 7.434e-07,
                "is_byok": false,
                "cost_details": {
                    "upstream_inference_cost": 7.434e-07,
                    "upstream_inference_prompt_cost": 4.074e-07,
                    "upstream_inference_completions_cost": 3.36e-07
                },
                "prompt_tokens_details": {"cached_tokens": 0, "cache_write_tokens": 0},
                "completion_tokens_details": {"reasoning_tokens": 0}
            }
        }"#
    }

    #[test]
    fn reads_the_exact_cost_off_a_gateway_response() {
        let usage = ProviderUsage::from_response_body(gateway_body());
        assert_eq!(usage.cost_usd, Some(7.434e-07));
        assert_eq!(usage.cached_tokens, Some(0));
        assert_eq!(usage.cache_write_tokens, Some(0));
        assert!(!usage.is_empty());
    }

    #[test]
    fn a_backend_that_reports_no_cost_yields_nothing_rather_than_zero() {
        let body = r#"{"usage": {"prompt_tokens": 10, "completion_tokens": 5,
                                 "total_tokens": 15}}"#;
        let usage = ProviderUsage::from_response_body(body);
        assert_eq!(usage.cost_usd, None);
        assert_eq!(usage.cached_tokens, None);
        assert!(usage.is_empty());
    }

    #[test]
    fn a_response_without_usage_yields_nothing() {
        let body = r#"{"id": "x", "choices": []}"#;
        assert!(ProviderUsage::from_response_body(body).is_empty());
    }

    #[test]
    fn a_body_that_is_not_json_yields_nothing() {
        assert!(ProviderUsage::from_response_body("<html>502</html>").is_empty());
    }

    #[test]
    fn a_negative_cost_is_dropped() {
        let usage = ProviderUsage::from_usage_value(&json!({"cost": -0.5}));
        assert_eq!(usage.cost_usd, None);
    }

    #[test]
    fn a_non_finite_cost_is_dropped() {
        // JSON cannot express NaN, but a string in the field must not be
        // coerced into one either.
        let usage = ProviderUsage::from_usage_value(&json!({"cost": "1e400"}));
        assert_eq!(usage.cost_usd, None);
    }

    #[test]
    fn a_zero_cost_is_reported_as_zero() {
        // A free-tier model really did cost nothing. That is a fact about the
        // call, distinct from a backend that never said.
        let usage = ProviderUsage::from_usage_value(&json!({"cost": 0.0}));
        assert_eq!(usage.cost_usd, Some(0.0));
    }

    #[test]
    fn cache_counters_are_read_from_the_usage_root_when_hoisted_there() {
        let usage = ProviderUsage::from_usage_value(&json!({"cached_tokens": 128, "cost": 0.001}));
        assert_eq!(usage.cached_tokens, Some(128));
        assert_eq!(usage.cost_usd, Some(0.001));
    }

    #[test]
    fn nested_cache_counters_win_over_a_hoisted_one() {
        let usage = ProviderUsage::from_usage_value(&json!({
            "cached_tokens": 1,
            "prompt_tokens_details": {"cached_tokens": 64}
        }));
        assert_eq!(usage.cached_tokens, Some(64));
    }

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
    fn accumulating_sums_the_calls_of_one_react_loop() {
        let mut total = ProviderUsage::default();
        total.accumulate(&ProviderUsage {
            cost_usd: Some(0.001),
            cached_tokens: Some(10),
            cache_write_tokens: None,
            estimated_cost_usd: None,
        });
        total.accumulate(&ProviderUsage {
            cost_usd: Some(0.002),
            cached_tokens: Some(5),
            cache_write_tokens: Some(7),
            estimated_cost_usd: None,
        });
        assert_eq!(total.cost_usd, Some(0.003));
        assert_eq!(total.cached_tokens, Some(15));
        assert_eq!(total.cache_write_tokens, Some(7));
    }

    #[test]
    fn an_unreported_call_is_priced_at_the_estimate_and_kept_apart() {
        let mut reported = ProviderUsage {
            cost_usd: Some(0.02),
            ..Default::default()
        };
        reported.price_unreported(Some(9.0));
        assert_eq!(
            reported.estimated_cost_usd, None,
            "a reported cost is never replaced"
        );

        let mut silent = ProviderUsage::default();
        silent.price_unreported(Some(0.008));
        assert_eq!(
            (silent.cost_usd, silent.estimated_cost_usd),
            (None, Some(0.008))
        );

        let mut total = ProviderUsage::default();
        total.accumulate(&reported);
        total.accumulate(&silent);
        assert_eq!(total.cost_usd, Some(0.02), "what the provider said, alone");
        assert_eq!(
            total.estimated_cost_usd,
            Some(0.008),
            "what was priced, alone"
        );
        assert!(
            (total.resolved_cost_usd().unwrap() - 0.028).abs() < 1e-12,
            "every call, summed"
        );
    }

    #[test]
    fn a_call_that_cannot_be_priced_leaves_the_total_unknown() {
        let mut silent = ProviderUsage::default();
        silent.price_unreported(None);
        assert_eq!(silent.resolved_cost_usd(), None);
    }

    #[test]
    fn accumulating_only_silent_calls_leaves_the_total_unknown() {
        let mut total = ProviderUsage::default();
        total.accumulate(&ProviderUsage::default());
        total.accumulate(&ProviderUsage::default());
        assert!(total.is_empty());
    }

    #[test]
    fn a_silent_call_does_not_erase_a_cost_already_reported() {
        let mut total = ProviderUsage {
            cost_usd: Some(0.5),
            ..Default::default()
        };
        total.accumulate(&ProviderUsage::default());
        assert_eq!(total.cost_usd, Some(0.5));
    }

    #[test]
    fn an_oversized_cache_counter_saturates_rather_than_wrapping() {
        let usage = ProviderUsage::from_usage_value(&json!({
            "prompt_tokens_details": {"cached_tokens": 5_000_000_000u64}
        }));
        assert_eq!(usage.cached_tokens, Some(u32::MAX));
    }
}
