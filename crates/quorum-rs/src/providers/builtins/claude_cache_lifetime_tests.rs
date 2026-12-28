use super::ClaudeFactory;
use crate::agents::AgentConfig;
use crate::config::ProviderEntry;
use crate::providers::ProviderFactory;
use crate::providers::cache_rules::{CacheRuleRegistry, CacheRuleSource};

fn offered() -> Vec<String> {
    CacheRuleRegistry::shipped()
        .rules("claude", "sonnet")
        .lifetimes
}

fn claude_seat() -> AgentConfig {
    AgentConfig {
        name: "claude-seat".into(),
        provider_id: "claude_cli".into(),
        model_name: "sonnet".into(),
        ..Default::default()
    }
}

fn provider(cache_lifetime: Option<&str>) -> ProviderEntry {
    ProviderEntry {
        provider_type: "claude".into(),
        cache_lifetime: cache_lifetime.map(str::to_string),
        ..Default::default()
    }
}

#[test]
fn a_claude_seat_builds_with_each_lifetime_claude_code_accepts() {
    for lifetime in std::iter::once(None).chain(offered().into_iter().map(Some)) {
        let built = ClaudeFactory.build_agent(&claude_seat(), &provider(lifetime.as_deref()));
        assert!(matches!(built, Ok(Some(_))), "{lifetime:?}");
    }
}

#[test]
fn a_claude_seat_with_another_lifetime_is_refused_when_built() {
    let err = match ClaudeFactory.build_agent(&claude_seat(), &provider(Some("10m"))) {
        Err(err) => format!("{err:#}"),
        Ok(_) => panic!("a lifetime Claude Code does not accept was built"),
    };
    for named in ["claude-seat".to_string(), "cache_lifetime".to_string()]
        .into_iter()
        .chain(offered())
    {
        assert!(err.contains(&named), "{named} in {err}");
    }
}
