use super::*;

/// The values the shipped rule data states, each named for what the
/// provider's page says.
mod stated {
    pub const ANTHROPIC_LIFETIME: &str = "5m";
    pub const ANTHROPIC_LONG_LIFETIME: &str = "1h";
    pub const OPENAI_LIFETIME: &str = "10m";
    pub const SFERENCE_LIFETIME_LOWER_BOUND: &str = "335s";
    pub const NEBIUS_LIFETIME_LOWER_BOUND: &str = "332s";
    pub const OPENAI_LIFETIME_FROM_GPT_5_6: &str = "30m";
    pub const MOONSHOT_LIFETIME: &str = "5m";
    pub const OPENAI_MIN_CACHEABLE_TOKENS_FROM_GPT_5_6: u32 = 1024;
    pub const OPENAI_WRITE_SHARE_FROM_GPT_5_6: f64 = 1.25;
    pub const OPENAI_READ_SHARE_FROM_GPT_5_6: f64 = 0.1;
    pub const OPENAI_DISCOUNTED_READ_MODELS: [&str; 5] = [
        "gpt-6.3-astra",
        "gpt-6.2-astra",
        "gpt-6.2-sol",
        "gpt-6.1-sol",
        "gpt-6.1-terra",
    ];
    pub const OPENAI_DISCOUNTED_READ_SHARE: f64 = 0.05;
    pub const PLAIN_INPUT_SHARE: f64 = 1.0;
    pub const MODEL_STUDIO_MIN_CACHEABLE_TOKENS: u32 = 1024;
    pub const MODEL_STUDIO_WRITE_SHARE: f64 = 1.0;
    pub const DEEPSEEK_FLASH_READ_SHARE: f64 = 0.003 / 0.15;
    pub const DEEPSEEK_PRO_READ_SHARE: f64 = 0.022 / 0.66;
    pub const MOONSHOT_K3_1_PRO_READ_SHARE: f64 = 0.20 / 2.00;
    pub const MOONSHOT_CACHE_WRITE_MODELS: [&str; 3] =
        ["kimi-k3.1-pro", "kimi-k3.1-pro-highspeed", "kimi-k3"];
    pub const OPENROUTER_ANTHROPIC_WRITE_SHARE: f64 = 1.25;
    pub const ANTHROPIC_WRITE_SHARE: f64 = 1.25;
    /// "Cache write tokens with a 1-hour TTL are 2 times the base input
    /// tokens price".
    pub const ANTHROPIC_HOUR_WRITE_SHARE: f64 = 2.0;
    pub const ANTHROPIC_READ_SHARE: f64 = 0.1;
    pub const ANTHROPIC_READ_SHARES_BY_MODEL: [(f64, &[&str]); 2] = [
        (
            0.025,
            &[
                "claude-fable-5-2",
                "claude-mythos-5-2",
                "claude-fable-5-1",
                "claude-mythos-5-1",
            ],
        ),
        (
            0.05,
            &[
                "claude-opus-5-6",
                "claude-opus-5-5",
                "claude-sonnet-5-6",
                "claude-sonnet-5-5",
            ],
        ),
    ];
    pub const OPENROUTER_ANTHROPIC_READ_SHARE: f64 = 0.1;
    /// "Cache writes (1-hour TTL): charged at 2x".
    pub const OPENROUTER_ANTHROPIC_HOUR_WRITE_SHARE: f64 = 2.0;
    pub const REQUESTY_HOSTS: [&str; 2] = [
        "https://router.requesty.ai/v1",
        "https://router.eu.requesty.ai/v1",
    ];
    pub const ALIBABA_LIFETIME: &str = "5m";
    pub const ALIBABA_MIN_CACHEABLE_TOKENS: u32 = 1024;
    pub const ALIBABA_WRITE_SHARE: f64 = 1.25;
    pub const ALIBABA_READ_SHARE: f64 = 0.1;
    pub const OPENROUTER_ALIBABA_MODELS: [&str; 6] = [
        "deepseek/deepseek-v3.2",
        "qwen/qwen3-max",
        "qwen/qwen-plus",
        "qwen/qwen3.6-plus",
        "qwen/qwen3-coder-plus",
        "qwen/qwen3-coder-flash",
    ];
    pub const OPENROUTER_ALIBABA_SNAPSHOTS: [&str; 2] =
        ["qwen/qwen3.5-plus-02-15", "qwen/qwen3.5-flash-02-23"];
    pub const OPENROUTER_OPENAI_MIN_CACHEABLE_TOKENS: u32 = 1024;
    pub const ANTHROPIC_MINIMUMS: [(u32, &[&str]); 4] = [
        (
            512,
            &[
                "anthropic/claude-fable-5.1",
                "anthropic/claude-opus-5.6",
                "anthropic/claude-opus-5.5",
                "anthropic/claude-opus-5",
                "anthropic/claude-sonnet-5.6",
                "anthropic/claude-sonnet-5.5",
                "anthropic/claude-fable-5",
                "anthropic/claude-haiku-5.5",
            ],
        ),
        (
            4096,
            &[
                "anthropic/claude-opus-4.6",
                "anthropic/claude-opus-4.5",
                "anthropic/claude-haiku-4.5",
            ],
        ),
        (
            2048,
            &["anthropic/claude-opus-4.7", "anthropic/claude-3.5-haiku"],
        ),
        (
            1024,
            &[
                "anthropic/claude-opus-4.8",
                "anthropic/claude-sonnet-5",
                "anthropic/claude-sonnet-4.6",
                "anthropic/claude-sonnet-4.5",
                "anthropic/claude-opus-4.1",
                "anthropic/claude-opus-4",
                "anthropic/claude-sonnet-4",
            ],
        ),
    ];
}

/// The marker Anthropic-style routes put on a block.
fn ephemeral() -> Value {
    json!({"type": "ephemeral"})
}
use stated::*;

fn shipped(base_url: &str, model: &str) -> CacheRules {
    CacheRuleRegistry::shipped().rules(base_url, model)
}

fn rule_set(yaml: &str) -> CacheRuleSet {
    serde_yaml::from_str(yaml).expect("the rule data parses")
}

#[test]
fn a_route_s_lifetime_is_its_offer_and_others_get_the_default() {
    let anthropic = shipped("https://openrouter.ai/api/v1", "anthropic/claude");
    assert_eq!(
        Some(anthropic.lifetime_secs(None)),
        lifetime_in_secs(ANTHROPIC_LIFETIME)
    );
    assert_eq!(
        Some(anthropic.lifetime_secs(Some(ANTHROPIC_LONG_LIFETIME))),
        lifetime_in_secs(ANTHROPIC_LONG_LIFETIME)
    );
    assert_eq!(
        CacheRules::default().lifetime_secs(Some(ANTHROPIC_LONG_LIFETIME)),
        crate::providers::cache_tracker::DEFAULT_CACHE_LIFETIME_SECS
    );
}

#[test]
fn phala_has_its_own_entry_and_the_request_carries_nothing() {
    let route = "https://inference.phala.com/v1";
    let rules = CacheRuleSet::shipped().rules_for(route, "openai/gpt-oss-120b");
    assert_eq!(rules, Some(CacheRules::default()));
    let mut body = json!({"model": "m", "messages": [{"role": "user", "content": "q"}]});
    let unchanged = body.clone();
    shipped(route, "anthropic/claude-sonnet-5.5").apply(&mut body, "s", None);
    assert_eq!(body, unchanged);
}

#[test]
fn a_requesty_request_carries_nothing_on_any_upstream() {
    for base in REQUESTY_HOSTS {
        for model in REQUESTY_ROUTES.map(|(model, _)| model) {
            let mut body = json!({"model": "m"});
            shipped(base, model).apply(&mut body, "s", None);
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
    for base in REQUESTY_HOSTS {
        for (model, lifetime) in REQUESTY_ROUTES {
            let rules = shipped(base, model);
            assert_eq!(rules.lifetime(None), lifetime, "{base} {model}");
            assert_eq!(
                rules.breakpoint,
                CacheBreakpoint::Provider,
                "{base} {model}"
            );
        }
    }
}

#[test]
fn openrouter_marks_each_block_on_alibaba_models_and_keeps_the_session() {
    for model in OPENROUTER_ALIBABA_MODELS {
        let rules = shipped("https://openrouter.ai/api/v1", model);
        assert_eq!(rules.breakpoint, CacheBreakpoint::ClientPerBlock, "{model}");
        assert_eq!(rules.marker_on, MarkerPlacement::EachBlock, "{model}");
        assert_eq!(rules.lifetimes, vec![ALIBABA_LIFETIME], "{model}");
        assert_eq!(
            rules.min_cacheable_tokens,
            Some(ALIBABA_MIN_CACHEABLE_TOKENS)
        );
        assert_eq!(rules.write_price_share, Some(ALIBABA_WRITE_SHARE));
        assert_eq!(rules.read_price_share, Some(ALIBABA_READ_SHARE));
        let mut body = json!({"model": model, "messages": [
            {"role": "system", "content": "s"},
            {"role": "user", "content": "q"}
        ]});
        rules.apply(&mut body, "s1", None);
        assert_eq!(body["session_id"], "s1");
        assert!(body.get("cache_control").is_none(), "{model}");
        assert_eq!(
            body["messages"],
            json!([
                {"role": "system", "content": [{"type": "text", "text": "s", "cache_control": ephemeral()}]},
                {"role": "user", "content": [{"type": "text", "text": "q", "cache_control": ephemeral()}]}
            ]),
            "{model}"
        );
    }
    for model in OPENROUTER_ALIBABA_SNAPSHOTS {
        let rules = shipped("https://openrouter.ai/api/v1", model);
        assert_eq!(rules.marker, None, "{model}");
        assert_eq!(rules.session_field.as_deref(), Some("session_id"));
    }
}

#[test]
fn openrouter_states_each_anthropic_model_s_minimum_and_openai_s() {
    for (minimum, models) in ANTHROPIC_MINIMUMS {
        for model in models {
            let rules = shipped("https://openrouter.ai/api/v1", model);
            assert_eq!(rules.min_cacheable_tokens, Some(minimum), "{model}");
            assert_eq!(
                CacheRules {
                    min_cacheable_tokens: None,
                    ..rules
                },
                shipped("https://openrouter.ai/api/v1", "anthropic/claude"),
                "{model} keeps the other Anthropic rules"
            );
        }
    }
    let openai = shipped("https://openrouter.ai/api/v1", "openai/gpt-5.5");
    assert_eq!(
        openai.min_cacheable_tokens,
        Some(OPENROUTER_OPENAI_MIN_CACHEABLE_TOKENS)
    );
    assert_eq!(openai.session_field.as_deref(), Some("session_id"));
    assert_eq!(openai.marker, None);
}

#[test]
fn each_block_marking_keeps_every_repeated_message_byte_for_byte() {
    let rules = rule_set(
        "- hosts: [h]\n  rules: {marker: {cache_control: {type: ephemeral}}, marker_on: each_block, lifetimes: [5m, 1h]}\n",
    )
    .rules
    .remove(0)
    .rules;
    let turn = |n: usize| {
        let mut messages = vec![json!({"role": "system", "content": "s"})];
        for i in 0..n {
            messages.push(json!({"role": "user", "content": format!("q{i}")}));
            messages.push(json!({"role": "assistant", "content": null,
                                 "tool_calls": [{"id": format!("c{i}")}]}));
            messages.push(
                json!({"role": "tool", "content": [{"type": "text", "text": "r"}],
                                 "tool_call_id": format!("c{i}")}),
            );
            messages.push(json!({"role": "assistant", "content": ""}));
        }
        json!({"model": "m", "messages": messages})
    };
    let (mut earlier, mut later) = (turn(1), turn(3));
    rules.apply(&mut earlier, "s", None);
    rules.apply(&mut later, "s", None);
    let (earlier, later) = (
        earlier["messages"].as_array().unwrap().clone(),
        later["messages"].as_array().unwrap().clone(),
    );
    assert_eq!(later[..earlier.len()], earlier[..]);
    assert_eq!(earlier[2]["content"], json!(null), "no content stays none");
    assert_eq!(
        earlier[4]["content"],
        json!(""),
        "empty text stays as it is"
    );
    assert_eq!(
        earlier[3]["content"],
        json!([{"type": "text", "text": "r", "cache_control": ephemeral()}])
    );

    let mut long = turn(1);
    rules.apply(&mut long, "s", Some(&rules.lifetimes[1]));
    assert_eq!(
        long["messages"][0]["content"][0]["cache_control"]["ttl"],
        rules.lifetimes[1]
    );
    assert!(long.get("cache_control").is_none());
}

#[test]
fn a_nebius_read_is_billed_at_the_full_input_rate() {
    let route = "https://router.eu.requesty.ai/v1";
    let nebius = shipped(route, "nebius/openai/gpt-oss-120b");
    assert_eq!(nebius.read_price_share, Some(PLAIN_INPUT_SHARE));
    let sference = shipped(route, "sference/deepseek-v4-flash-0731");
    assert_eq!(sference.read_price_share, None);
}

#[test]
fn openrouter_s_anthropic_lifetimes_and_prices_are_anthropic_s() {
    let rules = shipped("https://openrouter.ai/api/v1", "anthropic/claude");
    assert_eq!(rules.lifetime(None), Some(ANTHROPIC_LIFETIME));
    assert_eq!(
        rules.lifetime(Some(ANTHROPIC_LONG_LIFETIME)),
        Some(ANTHROPIC_LONG_LIFETIME)
    );
    assert_eq!(rules.breakpoint, CacheBreakpoint::RouterOnRequest);
    assert_eq!(
        rules.write_price_share,
        Some(OPENROUTER_ANTHROPIC_WRITE_SHARE)
    );
    assert_eq!(
        rules.read_price_share,
        Some(OPENROUTER_ANTHROPIC_READ_SHARE)
    );
}

#[test]
fn openrouter_s_anthropic_writes_for_the_hour_cost_the_hour_s_share() {
    for model in ["anthropic/claude", "anthropic/claude-opus-5.5"] {
        let rules = shipped("https://openrouter.ai/api/v1", model);
        assert_eq!(
            rules.write_price_share_at(Some(ANTHROPIC_LONG_LIFETIME)),
            Some(OPENROUTER_ANTHROPIC_HOUR_WRITE_SHARE),
            "{model}"
        );
        assert_eq!(
            rules.write_price_share_at(None),
            Some(OPENROUTER_ANTHROPIC_WRITE_SHARE),
            "{model}"
        );
        assert_eq!(
            rules.write_price_share_at(Some(ANTHROPIC_LIFETIME)),
            Some(OPENROUTER_ANTHROPIC_WRITE_SHARE),
            "{model}"
        );
    }
}

#[test]
fn a_rule_s_write_share_per_lifetime_applies_to_the_lifetime_a_request_gets() {
    let rules = &rule_set(
        r#"
- hosts: [h]
  rules:
    lifetimes: ["2m", "20m"]
    write_price_share: 1.5
    write_price_share_by_lifetime: {"20m": 3.0}
"#,
    )
    .rules[0]
        .rules;
    let long = &rules.lifetimes[1];
    let stated = rules.write_price_share_by_lifetime[long];
    assert_eq!(rules.write_price_share_at(Some(long)), Some(stated));
    assert_eq!(
        rules.write_price_share_at(Some(&rules.lifetimes[0])),
        rules.write_price_share
    );
    assert_eq!(
        rules.write_price_share_at(Some("9h")),
        rules.write_price_share,
        "a lifetime the route does not offer gets the default's share"
    );
    assert_eq!(CacheRules::default().write_price_share_at(Some(long)), None);
}

#[test]
fn openrouter_keeps_the_session_and_marks_only_models_that_need_it() {
    let mut body = json!({"model": "m"});
    shipped("https://openrouter.ai/api/v1", "qwen/qwen3.6-35b-a3b").apply(&mut body, "s1", None);
    assert_eq!(body["session_id"], "s1");
    assert!(body.get("cache_control").is_none());

    let mut body = json!({"model": "m"});
    shipped("https://eu.openrouter.ai/api/v1", "anthropic/claude-sonnet")
        .apply(&mut body, "s1", None);
    assert_eq!(body["cache_control"], json!({"type": "ephemeral"}));
    assert_eq!(body["session_id"], "s1");
}

#[test]
fn a_lifetime_the_route_offers_is_asked_for_and_another_is_not() {
    let rules = shipped("https://openrouter.ai/api/v1", "anthropic/claude");
    let mut long = json!({});
    rules.apply(&mut long, "s", Some(&rules.lifetimes[1]));
    assert_eq!(long["cache_control"]["ttl"], rules.lifetimes[1]);
    let mut unknown = json!({});
    rules.apply(&mut unknown, "s", Some("9d"));
    assert!(unknown["cache_control"].get("ttl").is_none());
}

#[test]
fn anthropic_s_compatible_endpoint_caches_nothing_and_carries_nothing() {
    let rules = shipped("https://api.anthropic.com/v1/", "claude-sonnet-5-5");
    assert_eq!(
        rules,
        CacheRules {
            breakpoint: CacheBreakpoint::Unavailable,
            ..Default::default()
        }
    );
    let mut body = json!({"model": "m"});
    rules.apply(&mut body, "s", Some(ANTHROPIC_LONG_LIFETIME));
    assert_eq!(body, json!({"model": "m"}));
}

#[test]
fn anthropic_s_compatible_endpoint_path_caches_nothing() {
    let rules = shipped(
        "https://api.anthropic.com/v1/chat/completions",
        "claude-sonnet-5-5",
    );
    assert_eq!(rules.breakpoint, CacheBreakpoint::Unavailable);
    assert_eq!(rules.marker, None);
}

#[test]
fn anthropic_s_messages_endpoint_takes_the_top_level_marker_and_both_lifetimes() {
    let rules = shipped("https://api.anthropic.com/v1/messages", "claude-haiku-5-5");
    assert_eq!(rules.breakpoint, CacheBreakpoint::RouterOnRequest);
    assert_eq!(rules.marker, Some(json!({"cache_control": ephemeral()})));
    assert_eq!(rules.marker_on, MarkerPlacement::Request);
    assert_eq!(
        rules.lifetimes,
        vec![ANTHROPIC_LIFETIME, ANTHROPIC_LONG_LIFETIME]
    );
    assert_eq!(rules.write_price_share, Some(ANTHROPIC_WRITE_SHARE));
    assert_eq!(
        rules.write_price_share_at(Some(ANTHROPIC_LONG_LIFETIME)),
        Some(ANTHROPIC_HOUR_WRITE_SHARE)
    );
    assert_eq!(rules.read_price_share, Some(ANTHROPIC_READ_SHARE));
    assert_eq!(rules.read_renews_lifetime, Some(true));
    assert_eq!(rules.session_field, None);
    let mut body = json!({"model": "m"});
    rules.apply(&mut body, "s", Some(ANTHROPIC_LONG_LIFETIME));
    assert_eq!(
        body,
        json!({"model": "m", "cache_control": {"type": "ephemeral", "ttl": ANTHROPIC_LONG_LIFETIME}})
    );
}

#[test]
fn anthropic_s_messages_endpoint_states_each_model_s_read_share() {
    for (share, models) in ANTHROPIC_READ_SHARES_BY_MODEL {
        for model in models {
            let rules = shipped("https://api.anthropic.com/v1/messages", model);
            assert_eq!(rules.read_price_share, Some(share), "{model}");
            assert_eq!(rules.write_price_share, Some(ANTHROPIC_WRITE_SHARE));
            assert_eq!(
                rules.write_price_share_at(Some(ANTHROPIC_LONG_LIFETIME)),
                Some(ANTHROPIC_HOUR_WRITE_SHARE),
                "{model}"
            );
            assert_eq!(rules.breakpoint, CacheBreakpoint::RouterOnRequest);
        }
    }
}

#[test]
fn a_rule_with_paths_covers_only_endpoints_whose_path_matches() {
    let set = rule_set(
        r#"
- hosts: ["llm.example.test"]
  paths: ["*/generate"]
  rules: {session_field: conversation}
"#,
    );
    let covered = set.rules_for("https://llm.example.test/v2/generate", "m");
    assert_eq!(covered, Some(set.rules[0].rules.clone()));
    for other in [
        "https://llm.example.test/v2/chat/completions",
        "https://llm.example.test",
        "llm.example.test",
    ] {
        assert_eq!(set.rules_for(other, "m"), None, "{other}");
    }
}

#[test]
fn openai_from_gpt_5_6_caches_thirty_minutes_without_a_key() {
    for model in ["gpt-5.6", "gpt-5.6-mini", "gpt-6.2", "gpt-6.2-sol"] {
        let rules = shipped("https://api.openai.com/v1", model);
        assert_eq!(rules.breakpoint, CacheBreakpoint::Provider, "{model}");
        assert_eq!(
            rules.lifetimes,
            vec![OPENAI_LIFETIME_FROM_GPT_5_6],
            "{model}"
        );
        assert_eq!(
            rules.min_cacheable_tokens,
            Some(OPENAI_MIN_CACHEABLE_TOKENS_FROM_GPT_5_6)
        );
        assert_eq!(
            rules.write_price_share,
            Some(OPENAI_WRITE_SHARE_FROM_GPT_5_6)
        );
        assert_eq!(rules.read_renews_lifetime, Some(true));
        let mut body = json!({"model": model});
        rules.apply(&mut body, "s", None);
        assert_eq!(body, json!({"model": model}), "{model}");
    }
    let read = |model| shipped("https://api.openai.com/v1", model).read_price_share;
    assert_eq!(read("gpt-5.6"), Some(OPENAI_READ_SHARE_FROM_GPT_5_6));
    for model in OPENAI_DISCOUNTED_READ_MODELS {
        assert_eq!(read(model), Some(OPENAI_DISCOUNTED_READ_SHARE), "{model}");
    }
}

#[test]
fn openai_before_gpt_5_6_carries_nothing_and_writes_at_the_input_rate() {
    for model in ["gpt-5.5", "gpt-5", "gpt-4.1", "gpt-4o", "o3"] {
        let rules = shipped("https://api.openai.com/v1", model);
        assert_eq!(rules.lifetimes, vec![OPENAI_LIFETIME], "{model}");
        assert_eq!(rules.min_cacheable_tokens, None, "{model}");
        assert_eq!(rules.write_price_share, Some(PLAIN_INPUT_SHARE));
        assert_eq!(rules.read_price_share, None, "{model}");
        assert_eq!(rules.session_field, None, "{model}");
        let mut body = json!({"model": model});
        rules.apply(&mut body, "s1", None);
        assert_eq!(body, json!({"model": model}));
    }
}

#[test]
fn model_studio_caches_implicitly_on_every_documented_host() {
    for base in [
        "https://ws-1.ap-southeast-1.maas.aliyuncs.com/compatible-mode/v1",
        "https://ws-1.cn-beijing.maas.aliyuncs.com/compatible-mode/v1",
        "https://ws-1.us-east-1.maas.aliyuncs.com/compatible-mode/v1",
        "https://ws-1.eu-central-1.maas.aliyuncs.com/compatible-mode/v1",
        "https://ws-1.ap-northeast-1.maas.aliyuncs.com/compatible-mode/v1",
        "https://ws-1.cn-hongkong.maas.aliyuncs.com/compatible-mode/v1",
        "https://trial.ap-southeast-1.maas.aliyuncs.com/compatible-mode/v1",
        "https://dashscope.aliyuncs.com/compatible-mode/v1",
        "https://dashscope-intl.aliyuncs.com/compatible-mode/v1",
        "https://cn-hongkong.dashscope.aliyuncs.com/compatible-mode/v1",
    ] {
        let rules = shipped(base, "qwen3.7-plus");
        assert_eq!(
            rules,
            CacheRules {
                min_cacheable_tokens: Some(MODEL_STUDIO_MIN_CACHEABLE_TOKENS),
                write_price_share: Some(MODEL_STUDIO_WRITE_SHARE),
                ..Default::default()
            },
            "{base}"
        );
        let mut body = json!({"model": "m"});
        rules.apply(&mut body, "s", None);
        assert_eq!(body, json!({"model": "m"}), "{base}");
    }
    let glm = shipped(
        "https://dashscope-intl.aliyuncs.com/compatible-mode/v1",
        "glm-5.1",
    );
    assert_eq!(glm.min_cacheable_tokens, None);
    assert_eq!(glm.write_price_share, Some(MODEL_STUDIO_WRITE_SHARE));
}

#[test]
fn deepseek_caches_by_itself_and_prices_reads_per_model() {
    let base = "https://api.deepseek.com";
    for (model, read) in [
        ("deepseek-flash", Some(DEEPSEEK_FLASH_READ_SHARE)),
        ("deepseek-v4-flash", Some(DEEPSEEK_FLASH_READ_SHARE)),
        ("deepseek-v4-pro", Some(DEEPSEEK_PRO_READ_SHARE)),
        ("deepseek-chat", None),
    ] {
        let rules = shipped(base, model);
        assert_eq!(rules.breakpoint, CacheBreakpoint::Provider, "{model}");
        assert!(rules.lifetimes.is_empty(), "{model}");
        assert_eq!(rules.write_price_share, Some(PLAIN_INPUT_SHARE));
        assert_eq!(rules.read_price_share, read, "{model}");
        let mut body = json!({"model": model});
        rules.apply(&mut body, "s", None);
        assert_eq!(body, json!({"model": model}));
    }
}

#[test]
fn zhipu_caches_by_itself_and_states_no_price() {
    for base in [
        "https://api.z.ai/api/paas/v4",
        "https://api.z.ai/api/coding/paas/v4",
        "https://open.bigmodel.cn/api/paas/v4",
    ] {
        assert_eq!(shipped(base, "glm-5.4"), CacheRules::default(), "{base}");
    }
}

#[test]
fn moonshot_caches_by_itself_and_carries_nothing() {
    for base in ["https://api.moonshot.ai/v1", "https://api.moonshot.cn/v1"] {
        for model in MOONSHOT_CACHE_WRITE_MODELS {
            let rules = shipped(base, model);
            assert_eq!(rules.lifetimes, vec![MOONSHOT_LIFETIME]);
            assert_eq!(rules.read_renews_lifetime, Some(true));
            let mut body = json!({"model": model});
            rules.apply(&mut body, "s", Some(MOONSHOT_LIFETIME));
            assert_eq!(body, json!({"model": model}));
        }
    }
    let pro = shipped("https://api.moonshot.ai/v1", "kimi-k3.1-pro");
    assert_eq!(pro.write_price_share, Some(PLAIN_INPUT_SHARE));
    assert_eq!(pro.read_price_share, Some(MOONSHOT_K3_1_PRO_READ_SHARE));
    let k3 = shipped("https://api.moonshot.ai/v1", "kimi-k3");
    assert_eq!((k3.write_price_share, k3.read_price_share), (None, None));
    assert_eq!(
        shipped("https://api.moonshot.ai/v1", "kimi-k2.5"),
        CacheRules::default()
    );
}

#[test]
fn a_cli_seat_is_matched_by_its_provider_type() {
    assert_eq!(
        shipped("claude", "sonnet").lifetimes,
        vec![ANTHROPIC_LIFETIME, ANTHROPIC_LONG_LIFETIME]
    );
    assert_eq!(shipped("codex", "gpt-5").lifetimes, vec![OPENAI_LIFETIME]);
}

#[test]
fn the_shipped_data_parses_and_names_every_route() {
    assert!(!CacheRuleSet::shipped().rules.is_empty());
}

#[test]
fn a_user_rule_for_an_unknown_host_and_model_is_applied() {
    let user = rule_set(
        r#"
- hosts: ["llm.example.test"]
  models: ["acme-*"]
  rules:
    breakpoint: router_on_request
    marker: {cache: {on: true}}
    lifetimes: ["2m", "20m"]
    min_cacheable_tokens: 256
    write_price_share: 1.5
    read_price_share: 0.25
    read_renews_lifetime: false
    session_field: conversation
"#,
    );
    let registry = CacheRuleRegistry::new(vec![Arc::new(user.clone()), CacheRuleSet::shipped()]);
    let rules = registry.rules("https://llm.example.test/v1", "acme-large");
    assert_eq!(rules, user.rules[0].rules);
    let mut body = json!({"model": "acme-large"});
    rules.apply(&mut body, "s", Some(&rules.lifetimes[1]));
    assert_eq!(
        body,
        json!({"model": "acme-large", "cache": {"on": true, "ttl": rules.lifetimes[1]},
               "conversation": "s"})
    );
    assert_eq!(
        registry.rules("https://llm.example.test/v1", "other"),
        CacheRules::default()
    );
}

#[test]
fn a_user_rule_overrides_a_shipped_one() {
    let user = rule_set(
        r#"
- hosts: ["api.openai.com"]
  models: ["gpt-5.6*"]
  rules:
    lifetimes: ["24h"]
    session_field: prompt_cache_key
"#,
    );
    let registry = CacheRuleRegistry::new(vec![Arc::new(user.clone()), CacheRuleSet::shipped()]);
    assert_eq!(
        registry.rules("https://api.openai.com/v1", "gpt-5.6-mini"),
        user.rules[0].rules
    );
    assert_eq!(
        registry.rules("https://api.openai.com/v1", "gpt-6.2"),
        shipped("https://api.openai.com/v1", "gpt-6.2"),
        "a route the user rule does not cover keeps the shipped rules"
    );
}

#[test]
fn malformed_rule_data_is_refused_with_the_field_named() {
    for (yaml, named) in [
        ("- hosts: []\n", "hosts"),
        ("- hosts: [\"\"]\n", "hosts"),
        ("- models: [\"m\"]\n", "hosts"),
        (
            "- hosts: [h]\n  rules: {lifetimes: [\"5 minutes\"]}\n",
            "lifetimes",
        ),
        ("- hosts: [h]\n  rules: {marker: \"cache\"}\n", "marker"),
        (
            "- hosts: [h]\n  rules: {read_price_share: -0.1}\n",
            "read_price_share",
        ),
        (
            "- hosts: [h]\n  rules: {write_price_share: .nan}\n",
            "write_price_share",
        ),
        (
            "- hosts: [h]\n  rules: {lifetimes: [\"5m\"], write_price_share_by_lifetime: {\"5m\": -1}}\n",
            "`write_price_share_by_lifetime` gives `5m`",
        ),
        (
            "- hosts: [h]\n  rules: {lifetimes: [\"5m\"], write_price_share_by_lifetime: {\"1h\": 2}}\n",
            "`write_price_share_by_lifetime` names `1h`",
        ),
        (
            "- hosts: [h]\n  rules: {session_field: \"\"}\n",
            "session_field",
        ),
        (
            "- hosts: [h]\n  rules: {breakpoint: sometimes}\n",
            "sometimes",
        ),
        (
            "- hosts: [h]\n  rules: {marker_on: everywhere}\n",
            "everywhere",
        ),
        ("- hosts: [h]\n  rules: {lifetime: \"5m\"}\n", "lifetime"),
        ("- hosts: [h]\n  model: [m]\n", "model"),
        ("- hosts: [h]\n  paths: [\"\"]\n", "paths"),
    ] {
        let err = serde_yaml::from_str::<CacheRuleSet>(yaml)
            .expect_err(yaml)
            .to_string();
        assert!(err.contains(named), "{yaml}: {err}");
    }
}

#[test]
fn a_pattern_star_stands_for_any_run_of_characters() {
    for (pattern, text, matched) in [
        ("*", "", true),
        ("a", "a", true),
        ("a", "ab", false),
        ("a*", "abc", true),
        ("*c", "abc", true),
        ("*.x.com", "a.b.x.com", true),
        ("*.x.com", "x.com", false),
        ("*claude*", "vertex/claude-haiku", true),
        ("a*b*c", "aXbYc", true),
        ("a*b*c", "aXcYb", false),
        ("ab*ba", "aba", false),
    ] {
        assert_eq!(glob(pattern, text), matched, "{pattern} {text}");
    }
}

/// A source that covers one host, whatever the model.
#[derive(Debug)]
struct OneHost(&'static str, CacheRules);

impl CacheRuleSource for OneHost {
    fn rules_for(&self, base_url: &str, _model: &str) -> Option<CacheRules> {
        (host_of(base_url) == self.0).then(|| self.1.clone())
    }
}

fn marked(field: &str) -> CacheRules {
    CacheRules {
        session_field: Some(field.to_string()),
        ..Default::default()
    }
}

#[test]
fn a_registered_impl_for_an_unknown_host_wins_over_the_fallback() {
    let registry = CacheRuleRegistry::new(vec![
        Arc::new(OneHost("llm.example.test", marked("thread"))),
        CacheRuleSet::shipped(),
    ]);
    assert_eq!(
        registry.rules("https://llm.example.test/v1", "m"),
        marked("thread")
    );
    assert_eq!(
        registry.rules("https://other.test/v1", "m"),
        CacheRules::default()
    );
}

#[test]
fn an_impl_in_front_overrides_a_shipped_rule() {
    let registry = CacheRuleRegistry::new(vec![
        Arc::new(OneHost("api.openai.com", marked("thread"))),
        CacheRuleSet::shipped(),
    ]);
    assert_eq!(
        registry.rules("https://api.openai.com/v1", "gpt-5.5"),
        marked("thread")
    );
}

#[test]
fn the_registry_asks_its_sources_in_order() {
    let first = OneHost("h.test", marked("first"));
    let second = OneHost("h.test", marked("second"));
    let registry = CacheRuleRegistry::new(vec![Arc::new(first), Arc::new(second)]);
    assert_eq!(registry.rules("https://h.test", "m"), marked("first"));
    assert_eq!(registry.rules_for("https://none.test", "m"), None);
}
