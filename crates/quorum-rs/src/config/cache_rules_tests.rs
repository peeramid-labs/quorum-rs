use std::sync::Arc;

use super::*;
use crate::providers::ProviderRegistry;
use crate::providers::cache_rules::{CacheRuleRegistry, CacheRules};

const FLEET: &str = r#"
providers:
  acme:
    type: openai
    base_url: "https://llm.example.test/v1"
    api_key: "sk-test"
  openai:
    type: openai
    base_url: "https://api.openai.com/v1"
    api_key: "sk-test"
agents:
  - name: A
    provider_id: acme
    model_name: acme-large
  - name: O
    provider_id: openai
    model_name: gpt-5.5
"#;

const USER_RULES: &str = r#"
cache_rules:
  rules:
    - hosts: ["llm.example.test"]
      models: ["acme-*"]
      rules:
        lifetimes: ["2m"]
        session_field: conversation
"#;

fn fleet(extra: &str) -> AgentFleetConfig {
    serde_yaml::from_str(&format!("{FLEET}{extra}")).expect("the fleet parses")
}

fn rules_of(config: &AgentFleetConfig, registry: &ProviderRegistry, agent: &str) -> CacheRules {
    let (agent, provider) =
        load_agent_from_config_with_registry(config, agent, registry).expect("the agent loads");
    provider
        .cache_rule_source()
        .rules(provider.cache_route(), &agent.model_name)
}

fn shipped(base_url: &str, model: &str) -> CacheRules {
    CacheRuleRegistry::shipped().rules(base_url, model)
}

#[test]
fn a_fleet_s_rule_reaches_the_provider_of_its_agents() {
    let config = fleet(USER_RULES);
    let registry = ProviderRegistry::with_builtins();
    assert_eq!(
        rules_of(&config, &registry, "A"),
        config.cache_rules.rules.rules[0].rules
    );
    assert_eq!(
        rules_of(&config, &registry, "O"),
        shipped("https://api.openai.com/v1", "gpt-5.5"),
        "the shipped rules follow the fleet's"
    );
}

#[test]
fn a_fleet_without_cache_rules_uses_the_shipped_ones() {
    let config = fleet("");
    assert!(config.cache_rules.shipped);
    assert_eq!(
        rules_of(&config, &ProviderRegistry::with_builtins(), "O"),
        shipped("https://api.openai.com/v1", "gpt-5.5")
    );
}

#[test]
fn with_shipped_off_the_fleet_s_rules_are_the_whole_set() {
    let config = fleet(&format!("{USER_RULES}  shipped: false\n"));
    let registry = ProviderRegistry::with_builtins();
    assert_eq!(rules_of(&config, &registry, "O"), CacheRules::default());
    assert_eq!(
        rules_of(&config, &registry, "A"),
        config.cache_rules.rules.rules[0].rules
    );
}

/// A source that covers every route with one rule.
#[derive(Debug)]
struct Everywhere(CacheRules);

impl CacheRuleSource for Everywhere {
    fn rules_for(&self, _base_url: &str, _model: &str) -> Option<CacheRules> {
        Some(self.0.clone())
    }
}

#[test]
fn a_source_registered_in_code_comes_before_the_fleet_s_rules() {
    let config = fleet(USER_RULES);
    let mine = CacheRules {
        session_field: Some("thread".to_string()),
        ..Default::default()
    };
    let mut registry = ProviderRegistry::with_builtins();
    registry.register_cache_rules(Arc::new(Everywhere(mine.clone())));
    assert_eq!(rules_of(&config, &registry, "A"), mine);
    assert_eq!(rules_of(&config, &registry, "O"), mine);
}

#[test]
fn malformed_cache_rules_refuse_the_fleet() {
    for (block, named) in [
        (
            "cache_rules:\n  rules:\n    - hosts: [h]\n      rules: {lifetimes: [soon]}\n",
            "lifetimes",
        ),
        ("cache_rules:\n  rule: []\n", "rule"),
    ] {
        let err = serde_yaml::from_str::<AgentFleetConfig>(&format!("{FLEET}{block}"))
            .expect_err(block)
            .to_string();
        assert!(err.contains(named), "{block}: {err}");
    }
}

#[test]
#[serial_test::serial]
fn an_overlay_s_cache_rules_replace_the_base_s() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("default.yml"),
        format!("{FLEET}{USER_RULES}"),
    )
    .unwrap();
    unsafe { std::env::set_var("NSED_ENV", "cache_rules_overlay") };
    std::fs::write(
        dir.path().join("cache_rules_overlay.yml"),
        "cache_rules:\n  shipped: false\n",
    )
    .unwrap();
    let config = load_config(dir.path()).unwrap();
    unsafe { std::env::remove_var("NSED_ENV") };
    assert!(!config.cache_rules.shipped);
    assert!(config.cache_rules.rules.rules.is_empty());
}
