//! Provider registry + factory pattern.
//!
//! A [`ProviderFactory`] is the integration for one provider type: it
//! lists the models the provider offers ([`ProviderFactory::models`]) and
//! builds an agent for one of them ([`ProviderFactory::build_agent`]).
//!
//! Adding a new agent provider used to mean editing the
//! `match provider.provider_type { … }` dispatch in
//! [`crate::serve::build_worker`], plus scattered `matches!()` checks
//! for things like "is this provider local (no API key needed)?".
//! That closed the provider set to whatever the SDK shipped.
//!
//! This module inverts the dependency: every provider is a
//! [`ProviderFactory`] registered in a [`ProviderRegistry`]. The
//! dispatch becomes a single map lookup, and a third-party crate can
//! `register()` its own factory before calling
//! [`crate::serve::serve_fleet`] — no SDK code change required.
//!
//! ```text
//!   provider.provider_type ─► ProviderRegistry::build_agent
//!                                   │
//!                                   ▼
//!                          ProviderFactory::build_agent
//!                                   │
//!                                   ▼
//!                           Arc<dyn NsedAgent>
//! ```
//!
//! The built-in factories (`exec`, `mcp`, `claude`, `codex`, `openai`,
//! `ollama`, `simulated`, `stub`) preserve the exact behaviour of the old
//! hard-coded dispatch, including the "skip this agent cleanly
//! (`Ok(None)`)" semantics when a config section is missing.

/// Built-in [`ProviderFactory`] implementations registered by
/// [`ProviderRegistry::with_builtins`].
#[cfg(feature = "agent-runtime")]
pub mod builtins;
#[cfg(feature = "agent-runtime")]
pub mod cache_rules;
#[cfg(feature = "agent-runtime")]
pub mod cache_tracker;
pub mod chat_models;
/// Shared subprocess spawn + timeout helpers for CLI-agent providers.
/// Public so third-party `ProviderFactory` crates can reuse the exact
/// spawn/timeout plumbing the built-in `exec` / `mcp` providers use,
/// instead of reimplementing it.
#[cfg(feature = "agent-runtime")]
pub mod cli_base;
#[cfg(feature = "agent-runtime")]
pub mod key_agents;
pub mod key_check;
pub mod model_availability;
pub mod records;
pub use model_availability::{Availability, ModelAvailability};

#[cfg(feature = "agent-runtime")]
use std::collections::HashMap;
#[cfg(feature = "agent-runtime")]
use std::sync::Arc;

#[cfg(feature = "agent-runtime")]
use anyhow::Result;
#[cfg(feature = "agent-runtime")]
use tracing::warn;

#[cfg(feature = "agent-runtime")]
use crate::agents::NsedAgent;
#[cfg(feature = "agent-runtime")]
use crate::agents::config::AgentConfig;
#[cfg(feature = "agent-runtime")]
use crate::agents::limits::{LimitRetry, LimitSignal};
#[cfg(feature = "agent-runtime")]
use crate::config::ProviderEntry;
#[cfg(feature = "agent-runtime")]
use crate::llms::AiModel;

/// One model a provider offers, with the facts the provider integration
/// knows about it. A fact the integration does not know is `None` and is
/// left out of the JSON form.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct ModelOffer {
    /// The model name sent to the provider in requests.
    pub id: String,
    /// Context window in tokens.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_window: Option<i64>,
    /// USD charged per million prompt tokens: the provider catalog's price
    /// when it states one, otherwise the configured price.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input_price_per_mtok: Option<f64>,
    /// USD charged per million completion tokens: the provider catalog's
    /// price when it states one, otherwise the configured price.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_price_per_mtok: Option<f64>,
    /// The configured USD per million prompt tokens, set only when it
    /// differs from the catalog's price in `input_price_per_mtok`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub configured_input_price_per_mtok: Option<f64>,
    /// The configured USD per million completion tokens, set only when it
    /// differs from the catalog's price in `output_price_per_mtok`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub configured_output_price_per_mtok: Option<f64>,
    /// The date from which the provider's catalog says the model may be
    /// removed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retires_on: Option<chrono::NaiveDate>,
    /// Region the provider serves the model from.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub region: Option<String>,
    /// Whether the provider serves the model now.
    pub availability: Availability,
    /// What the model takes in and gives out.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub modalities: Option<Modalities>,
    /// Whether the provider's list names a chat among the calls it takes.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub takes_chat: Option<bool>,
}

/// What a model takes in and gives out, in the provider's words, such as
/// `text`, `image` or `embeddings`. A side it does not state is empty.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct Modalities {
    pub input: Vec<String>,
    pub output: Vec<String>,
}

impl Modalities {
    /// Reads `<in>-><out>`, each side one kind or more with a `+` between.
    pub(crate) fn read(text: &str) -> Option<Self> {
        let (takes, gives) = text.split_once("->")?;
        let side = |kinds: &str| {
            kinds
                .split('+')
                .map(|kind| kind.trim().to_string())
                .collect()
        };
        let read = Self {
            input: side(takes),
            output: side(gives),
        };
        let blank = |kind: &String| kind.is_empty() || kind.contains(char::is_whitespace);
        (!read.input.iter().chain(&read.output).any(blank)).then_some(read)
    }
}

impl ModelOffer {
    /// The offers of a provider's catalog, by id.
    pub(crate) fn of_catalog(
        catalog: impl IntoIterator<Item = (String, model_availability::CatalogEntry)>,
    ) -> Vec<Self> {
        let offer = |(id, entry): (String, model_availability::CatalogEntry)| Self {
            id,
            context_window: entry.context_length,
            input_price_per_mtok: entry.input_price_per_mtok,
            output_price_per_mtok: entry.output_price_per_mtok,
            retires_on: entry.retires_on,
            modalities: entry.modalities,
            takes_chat: entry.takes_chat,
            availability: Availability::Available,
            ..Default::default()
        };
        let mut offers: Vec<Self> = catalog.into_iter().map(offer).collect();
        offers.sort_by(|a, b| a.id.cmp(&b.id));
        offers
    }
}

/// A provider integration for one `provider_type`: it lists the models
/// the provider offers and builds an [`NsedAgent`] for one of them.
/// Register implementations in a [`ProviderRegistry`].
///
/// Returning `Ok(None)` from [`ProviderFactory::build_agent`] means "skip
/// this agent cleanly" — e.g. the `provider_type` is `exec` but the agent
/// has no `exec:` config section. The fleet keeps booting its other
/// agents. Return `Err` only for failures that are worth surfacing as the
/// worker-build error (they don't currently abort the whole fleet either;
/// the caller logs and continues).
#[cfg(feature = "agent-runtime")]
#[async_trait::async_trait]
pub trait ProviderFactory: Send + Sync {
    /// The `provider.type` string this factory handles (e.g. `"exec"`,
    /// `"codex"`). The registry keys factories by this value.
    fn provider_type(&self) -> &str;

    /// Whether a *remote* deployment of this provider needs a real API
    /// key. Local providers (subprocess agents, the local simulator)
    /// return `false`, which exempts them from placeholder-API-key
    /// validation. Defaults to `false`.
    fn requires_api_key(&self) -> bool {
        false
    }

    /// The models `provider` offers, sorted by id. Defaults to the
    /// entries of the provider's `models:` block, each with
    /// [`Availability::Unknown`].
    async fn models(&self, provider: &ProviderEntry) -> Result<Vec<ModelOffer>> {
        Ok(configured_models(provider))
    }

    /// The model `quorum smoke` calls directly for `provider`, without the
    /// agent around it. Defaults to `None`: the provider has no model to
    /// call directly, as for subprocess agents.
    fn direct_model(
        &self,
        _agent_config: &AgentConfig,
        _provider: &ProviderEntry,
    ) -> Option<Box<dyn AiModel>> {
        None
    }

    /// Whether `error`, from a phase of an agent this factory built, reports
    /// a usage limit, an overloaded provider or an outage. A recognised limit
    /// makes the phase wait and run again under the agent's
    /// [`LimitPolicy`](crate::agents::limits::LimitPolicy), then report the
    /// agent [`Unavailable`](crate::agents::limits::Unavailable). Defaults to
    /// `None`: every error reaches the worker as the agent returned it.
    fn limit_signal(&self, _error: &anyhow::Error) -> Option<LimitSignal> {
        None
    }

    /// Build the agent from its resolved [`AgentConfig`] and the
    /// [`ProviderEntry`] it points at.
    fn build_agent(
        &self,
        agent_config: &AgentConfig,
        provider: &ProviderEntry,
    ) -> Result<Option<Arc<dyn NsedAgent>>>;
}

/// The entries of `provider`'s `models:` block, sorted by id. The id is
/// the entry's `model_name`, or its key when that is unset, as the agent
/// loader resolves it.
#[cfg(feature = "agent-runtime")]
fn configured_models(provider: &ProviderEntry) -> Vec<ModelOffer> {
    let mut offers: Vec<ModelOffer> = provider
        .models
        .iter()
        .map(|(key, def)| ModelOffer {
            id: def
                .model_name
                .clone()
                .filter(|name| !name.is_empty())
                .unwrap_or_else(|| key.clone()),
            context_window: def.context_window.map(i64::from),
            input_price_per_mtok: def.input_price_per_mtok,
            output_price_per_mtok: def.output_price_per_mtok,
            ..Default::default()
        })
        .collect();
    offers.sort_by(|a, b| a.id.cmp(&b.id));
    offers
}

/// Maps `provider_type` → [`ProviderFactory`]. Built-ins are
/// registered via [`ProviderRegistry::with_builtins`]; third parties
/// add their own with [`ProviderRegistry::register`].
#[cfg(feature = "agent-runtime")]
pub struct ProviderRegistry {
    factories: HashMap<String, Arc<dyn ProviderFactory>>,
    cache_rule_sources: Vec<Arc<dyn cache_rules::CacheRuleSource>>,
}

#[cfg(feature = "agent-runtime")]
impl ProviderRegistry {
    /// An empty registry. Use [`ProviderRegistry::with_builtins`]
    /// unless you want to opt out of the SDK's built-in providers.
    pub fn empty() -> Self {
        Self {
            factories: HashMap::new(),
            cache_rule_sources: Vec::new(),
        }
    }

    /// A registry preloaded with every built-in provider: `exec`,
    /// `mcp`, `claude`, `codex`, `openai`, `ollama`, `simulated`, `stub`.
    pub fn with_builtins() -> Self {
        let mut registry = Self::empty();
        registry.register(Arc::new(builtins::ExecFactory));
        registry.register(Arc::new(builtins::McpFactory));
        registry.register(Arc::new(builtins::ClaudeFactory));
        registry.register(Arc::new(builtins::CodexFactory));
        // One OpenAI-compatible factory per wire-compatible type. Only
        // `openai` requires an API key; `ollama` and `simulated` are
        // local (the old dispatch exempted them via `is_local`).
        registry.register(Arc::new(builtins::OpenAiCompatibleFactory::new(
            "openai", true,
        )));
        registry.register(Arc::new(builtins::OpenAiCompatibleFactory::new(
            "ollama", false,
        )));
        registry.register(Arc::new(builtins::OpenAiCompatibleFactory::new(
            "simulated",
            false,
        )));
        registry.register(Arc::new(builtins::StubFactory));
        registry
    }

    /// Register (or replace) the factory for its `provider_type`.
    pub fn register(&mut self, factory: Arc<dyn ProviderFactory>) {
        self.factories
            .insert(factory.provider_type().to_string(), factory);
    }

    /// Adds `source` to the cache rule sources asked before a fleet's
    /// `cache_rules` and the shipped rules, after those registered earlier.
    pub fn register_cache_rules(&mut self, source: Arc<dyn cache_rules::CacheRuleSource>) {
        self.cache_rule_sources.push(source);
    }

    pub(crate) fn cache_rule_sources(&self) -> &[Arc<dyn cache_rules::CacheRuleSource>] {
        &self.cache_rule_sources
    }

    /// The factory for `provider_type`, if registered.
    pub fn get(&self, provider_type: &str) -> Option<&Arc<dyn ProviderFactory>> {
        self.factories.get(provider_type)
    }

    /// Sorted list of registered `provider_type`s — for diagnostics.
    pub fn provider_types(&self) -> Vec<String> {
        let mut types: Vec<String> = self.factories.keys().cloned().collect();
        types.sort();
        types
    }

    /// Whether `provider_type` is a local provider (registered and not
    /// requiring an API key). Unknown types are not local.
    pub fn is_local(&self, provider_type: &str) -> bool {
        self.factories
            .get(provider_type)
            .map(|factory| !factory.requires_api_key())
            .unwrap_or(false)
    }

    /// Dispatch to the matching factory. Unknown `provider_type`s are
    /// skipped (`Ok(None)`) with a warning that lists the supported
    /// set — mirroring the old catch-all arm. The agent built waits out the
    /// limits its factory recognises ([`ProviderFactory::limit_signal`])
    /// under [`AgentConfig::limit_policy`].
    pub fn build_agent(
        &self,
        provider_type: &str,
        agent_config: &AgentConfig,
        provider: &ProviderEntry,
    ) -> Result<Option<Arc<dyn NsedAgent>>> {
        match self.factories.get(provider_type) {
            Some(factory) => Ok(factory.build_agent(agent_config, provider)?.map(|agent| {
                LimitRetry::wrap(agent, agent_config.limit_policy(), Arc::clone(factory))
            })),
            None => {
                warn!(
                    agent = %agent_config.name,
                    provider_type = %provider_type,
                    supported = ?self.provider_types(),
                    "unknown provider_type — skipping"
                );
                Ok(None)
            }
        }
    }
}

#[cfg(feature = "agent-runtime")]
impl Default for ProviderRegistry {
    fn default() -> Self {
        Self::with_builtins()
    }
}

#[cfg(feature = "agent-runtime")]
impl std::fmt::Debug for ProviderRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProviderRegistry")
            .field("provider_types", &self.provider_types())
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Build a fleet from YAML and resolve one agent's
    /// `(AgentConfig, ProviderEntry)` — same fixture style as the
    /// `serve` tests, immune to field additions on the config structs.
    fn resolve(yaml: &str, agent: &str) -> (AgentConfig, ProviderEntry) {
        let fleet: crate::config::AgentFleetConfig =
            serde_yaml::from_str(yaml).expect("fleet yaml must parse");
        crate::config::load_agent_from_config(&fleet, agent).expect("agent must resolve")
    }

    #[test]
    fn builtins_registers_all_provider_types() {
        let registry = ProviderRegistry::with_builtins();
        assert_eq!(
            registry.provider_types(),
            vec![
                "claude",
                "codex",
                "exec",
                "mcp",
                "ollama",
                "openai",
                "simulated",
                "stub"
            ]
        );
    }

    /// A `stub` agent has no model: it needs no API key, lists no models
    /// even when its config names some, and `serve` skips building it.
    #[tokio::test]
    async fn stub_is_a_registered_provider_with_no_model() {
        let registry = ProviderRegistry::with_builtins();
        let stub = registry.get("stub").expect("stub is registered");
        assert!(!stub.requires_api_key());
        assert!(registry.is_local("stub"));
        let entry = provider("type: stub\nmodels:\n  human: {}\n");
        assert!(stub.models(&entry).await.unwrap().is_empty());

        let (cfg, entry) = resolve(
            r#"
providers:
  people:
    type: stub
    base_url: "http://stub"
agents:
  - name: reviewer
    provider_id: people
    model_name: human
"#,
            "reviewer",
        );
        assert!(stub.direct_model(&cfg, &entry).is_none());
        let built = registry
            .build_agent("stub", &cfg, &entry)
            .expect("stub must not error");
        assert!(built.is_none(), "serve skips a stub agent");
    }

    #[test]
    fn is_local_matches_old_dispatch_exemptions() {
        let registry = ProviderRegistry::with_builtins();
        // Local providers (no API key) — exempt from key validation.
        for local in [
            "exec",
            "mcp",
            "claude",
            "codex",
            "ollama",
            "simulated",
            "stub",
        ] {
            assert!(registry.is_local(local), "{local} must be local");
        }
        // Remote — needs a key.
        assert!(!registry.is_local("openai"));
        // Unknown — not local.
        assert!(!registry.is_local("definitely-not-a-provider"));
    }

    #[test]
    fn requires_api_key_only_for_openai() {
        let registry = ProviderRegistry::with_builtins();
        assert!(registry.get("openai").unwrap().requires_api_key());
        for local in ["exec", "mcp", "claude", "ollama", "simulated", "stub"] {
            assert!(!registry.get(local).unwrap().requires_api_key());
        }
    }

    #[test]
    fn unknown_provider_type_skips_cleanly() {
        let registry = ProviderRegistry::with_builtins();
        let (cfg, provider) = resolve(
            r#"
providers:
  bogus:
    type: not-a-real-provider
    api_key: "sk-real-key"
agents:
  - name: ghost
    provider_id: bogus
    model_name: custom
"#,
            "ghost",
        );
        let result = registry
            .build_agent("not-a-real-provider", &cfg, &provider)
            .expect("unknown type must not error");
        assert!(result.is_none(), "unknown provider_type must skip (None)");
    }

    fn provider(yaml: &str) -> ProviderEntry {
        serde_yaml::from_str(yaml).expect("provider yaml must parse")
    }

    /// A subprocess provider has no catalog to ask, so it lists the models
    /// its `models:` block names, with no availability verdict.
    #[tokio::test]
    async fn subprocess_providers_list_the_models_their_config_names() {
        let registry = ProviderRegistry::with_builtins();
        let entry = provider(
            r#"
type: claude
models:
  fast:
    model_name: claude-haiku
    context_window: 200000
    input_price_per_mtok: 1.0
    output_price_per_mtok: 5.0
  deep: {}
"#,
        );
        for provider_type in ["exec", "mcp", "claude"] {
            let offers = registry
                .get(provider_type)
                .unwrap()
                .models(&entry)
                .await
                .unwrap();
            assert_eq!(
                offers,
                vec![
                    ModelOffer {
                        id: "claude-haiku".into(),
                        context_window: Some(200_000),
                        input_price_per_mtok: Some(1.0),
                        output_price_per_mtok: Some(5.0),
                        ..Default::default()
                    },
                    // No `model_name`: the key is the name sent, as the loader does.
                    ModelOffer {
                        id: "deep".into(),
                        ..Default::default()
                    },
                ],
                "{provider_type}"
            );
            assert!(
                offers
                    .iter()
                    .all(|o| o.availability == Availability::Unknown && o.region.is_none())
            );
        }
    }

    /// An offer goes on the wire as JSON: unknown facts are left out, and
    /// an entry with only an id reads back with every fact unknown.
    #[test]
    fn a_model_offer_round_trips_through_json() {
        let offer = ModelOffer {
            id: "vendor/big".into(),
            context_window: Some(131_072),
            input_price_per_mtok: Some(1.5),
            output_price_per_mtok: Some(6.0),
            configured_input_price_per_mtok: Some(2.0),
            retires_on: chrono::NaiveDate::from_ymd_opt(2027, 1, 31),
            availability: Availability::Available,
            ..Default::default()
        };
        let json = serde_json::to_value(&offer).unwrap();
        assert_eq!(
            json,
            serde_json::json!({
                "id": "vendor/big",
                "context_window": 131072,
                "input_price_per_mtok": 1.5,
                "output_price_per_mtok": 6.0,
                "configured_input_price_per_mtok": 2.0,
                "retires_on": "2027-01-31",
                "availability": "available",
            })
        );
        assert_eq!(serde_json::from_value::<ModelOffer>(json).unwrap(), offer);

        let bare: ModelOffer = serde_json::from_str(r#"{"id":"m"}"#).unwrap();
        assert_eq!(
            bare,
            ModelOffer {
                id: "m".into(),
                ..Default::default()
            }
        );
        assert_eq!(bare.availability, Availability::Unknown);
        assert_eq!(
            serde_json::to_value(Availability::Unavailable).unwrap(),
            "unavailable"
        );
    }

    #[tokio::test]
    async fn a_provider_with_no_models_block_lists_none() {
        let registry = ProviderRegistry::with_builtins();
        let offers = registry
            .get("exec")
            .unwrap()
            .models(&provider("type: exec"))
            .await
            .unwrap();
        assert!(offers.is_empty());
    }

    #[tokio::test]
    async fn a_registered_integration_lists_several_models_and_builds() {
        struct Gateway;
        #[async_trait::async_trait]
        impl ProviderFactory for Gateway {
            fn provider_type(&self) -> &str {
                "gateway_cli"
            }
            async fn models(&self, _provider: &ProviderEntry) -> Result<Vec<ModelOffer>> {
                Ok(["lite", "auto", "ultimate"]
                    .into_iter()
                    .map(|id| ModelOffer {
                        id: id.into(),
                        availability: Availability::Available,
                        ..Default::default()
                    })
                    .collect())
            }
            fn build_agent(
                &self,
                agent_config: &AgentConfig,
                _provider: &ProviderEntry,
            ) -> Result<Option<Arc<dyn NsedAgent>>> {
                let exec: crate::agents::config::ExecProviderConfig = serde_yaml::from_str(
                    &format!("command: [gateway, {}]", agent_config.model_name),
                )?;
                Ok(Some(Arc::new(crate::agents::exec_agent::ExecAgent::new(
                    agent_config.name.clone(),
                    exec,
                ))))
            }
        }

        let mut registry = ProviderRegistry::with_builtins();
        registry.register(Arc::new(Gateway));
        let (cfg, entry) = resolve(
            r#"
providers:
  gw:
    type: gateway_cli
    api_key: "sk-real-key"
agents:
  - name: gw-agent
    provider_id: gw
    model_name: ultimate
"#,
            "gw-agent",
        );
        let ids: Vec<String> = registry
            .get("gateway_cli")
            .unwrap()
            .models(&entry)
            .await
            .unwrap()
            .into_iter()
            .map(|o| o.id)
            .collect();
        assert_eq!(ids, ["lite", "auto", "ultimate"]);
        let agent = registry
            .build_agent("gateway_cli", &cfg, &entry)
            .unwrap()
            .expect("a listed model builds");
        assert_eq!(agent.name(), "gw-agent");
    }

    #[test]
    fn register_overrides_existing_factory() {
        struct Fake;
        impl ProviderFactory for Fake {
            fn provider_type(&self) -> &str {
                "exec"
            }
            fn requires_api_key(&self) -> bool {
                true
            }
            fn build_agent(
                &self,
                _agent_config: &AgentConfig,
                _provider: &ProviderEntry,
            ) -> Result<Option<Arc<dyn NsedAgent>>> {
                Ok(None)
            }
        }
        let mut registry = ProviderRegistry::with_builtins();
        assert!(registry.is_local("exec"));
        registry.register(Arc::new(Fake));
        // The replacement now owns the "exec" key and requires a key.
        assert!(!registry.is_local("exec"));
    }

    #[test]
    fn third_party_factory_is_dispatchable() {
        #[derive(Debug, Clone)]
        struct CustomAgent;
        #[async_trait::async_trait]
        impl NsedAgent for CustomAgent {
            async fn propose(
                &self,
                _context: &crate::agents::AgentContext,
            ) -> Result<crate::agents::Proposal> {
                unreachable!("not exercised in this test")
            }
            async fn evaluate(
                &self,
                _context: &crate::agents::AgentContext,
            ) -> Result<Vec<(String, crate::agents::Evaluation)>> {
                unreachable!("not exercised in this test")
            }
            fn name(&self) -> String {
                "custom-agent".to_string()
            }
        }
        struct CustomFactory;
        impl ProviderFactory for CustomFactory {
            fn provider_type(&self) -> &str {
                "custom"
            }
            fn build_agent(
                &self,
                _agent_config: &AgentConfig,
                _provider: &ProviderEntry,
            ) -> Result<Option<Arc<dyn NsedAgent>>> {
                Ok(Some(Arc::new(CustomAgent)))
            }
        }

        let mut registry = ProviderRegistry::empty();
        registry.register(Arc::new(CustomFactory));
        let (cfg, provider) = resolve(
            r#"
providers:
  mine:
    type: custom
    api_key: "sk-real-key"
agents:
  - name: my-agent
    provider_id: mine
    model_name: custom
"#,
            "my-agent",
        );
        let agent = registry
            .build_agent("custom", &cfg, &provider)
            .expect("custom factory must build")
            .expect("custom factory must yield an agent");
        assert_eq!(agent.name(), "custom-agent");
    }

    /// A third-party agent whose every phase fails with "quota spent".
    #[derive(Debug, Clone, Default)]
    struct QuotaBoundAgent(Arc<std::sync::atomic::AtomicU32>);

    #[async_trait::async_trait]
    impl NsedAgent for QuotaBoundAgent {
        async fn propose(
            &self,
            _context: &crate::agents::AgentContext,
        ) -> Result<crate::agents::Proposal> {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            anyhow::bail!("quota spent")
        }
        async fn evaluate(
            &self,
            _context: &crate::agents::AgentContext,
        ) -> Result<Vec<(String, crate::agents::Evaluation)>> {
            unreachable!("not exercised in this test")
        }
        fn name(&self) -> String {
            "spent".to_string()
        }
    }

    /// A third-party provider of [`QuotaBoundAgent`]; `classifies` says whether
    /// it overrides [`ProviderFactory::limit_signal`].
    struct QuotaBoundProvider {
        runs: Arc<std::sync::atomic::AtomicU32>,
        classifies: bool,
    }

    impl ProviderFactory for QuotaBoundProvider {
        fn provider_type(&self) -> &str {
            "spent"
        }
        fn limit_signal(&self, error: &anyhow::Error) -> Option<LimitSignal> {
            use crate::agents::limits::LimitKind;
            (self.classifies && error.to_string() == "quota spent")
                .then(|| LimitSignal::new(LimitKind::UsageLimit).with_resets("tomorrow"))
        }
        fn build_agent(
            &self,
            _agent_config: &AgentConfig,
            _provider: &ProviderEntry,
        ) -> Result<Option<Arc<dyn NsedAgent>>> {
            Ok(Some(Arc::new(QuotaBoundAgent(self.runs.clone()))))
        }
    }

    /// Builds the `spent` agent through a registry, its policy two retries
    /// of no wait, proposes once; returns the error and the run count.
    async fn spent_propose(classifies: bool) -> (anyhow::Error, u32) {
        let runs = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let mut registry = ProviderRegistry::empty();
        registry.register(Arc::new(QuotaBoundProvider {
            runs: runs.clone(),
            classifies,
        }));
        let (cfg, provider) = resolve(
            r#"
providers:
  mine:
    type: spent
    api_key: "sk-real-key"
agents:
  - name: my-agent
    provider_id: mine
    model_name: m
    limits:
      retries: 2
      wait_secs: 0
"#,
            "my-agent",
        );
        let built = registry
            .build_agent("spent", &cfg, &provider)
            .unwrap()
            .unwrap();
        let err = built
            .propose(&crate::agents::AgentContext::default())
            .await
            .unwrap_err();
        (err, runs.load(std::sync::atomic::Ordering::SeqCst))
    }

    #[tokio::test]
    async fn a_third_party_factory_with_no_classifier_gets_its_errors_unchanged() {
        let (err, runs) = spent_propose(false).await;
        assert_eq!(runs, 1);
        assert_eq!(format!("{err:#}"), "quota spent");
        assert!(
            err.downcast_ref::<crate::agents::limits::Unavailable>()
                .is_none()
        );
    }

    #[tokio::test]
    async fn a_third_party_classifier_gets_the_shared_retries_and_notice() {
        use crate::agents::limits::Unavailable;
        let (err, runs) = spent_propose(true).await;
        assert_eq!(runs, 3, "one run and two retries");
        assert_eq!(
            err.downcast_ref::<Unavailable>(),
            Some(&Unavailable::LimitReached {
                resets: Some("tomorrow".into())
            })
        );
        assert_eq!(
            err.to_string(),
            "the model account reached its usage limit, which resets tomorrow"
        );
    }
}
