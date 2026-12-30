//! Built-in [`ProviderFactory`] implementations.
//!
//! Each factory reproduces one arm of the old
//! [`crate::serve::build_worker`] dispatch verbatim, including its
//! "missing config section → skip cleanly (`Ok(None)`)" behaviour.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use anyhow::Result;
use tracing::{info, warn};

use super::{Availability, ModelAvailability, ModelOffer, ProviderFactory, configured_models};
use crate::agents::codex_agent::{CodexAgent, CodexInstall, MIN_CODEX_VERSION, probe};
use crate::agents::config::{AgentConfig, ClaudeProviderConfig, CodexProviderConfig};
use crate::agents::exec_agent::ExecAgent;
use crate::agents::limits::{LimitKind, LimitSignal};
use crate::agents::mcp_agent::{ClaudeAgent, McpAgent};
use crate::agents::{NsedAgent, ProposerEvaluatorAgent};
use crate::config::ProviderEntry;
use crate::llms::simulated::SimulatedModel;
use crate::llms::{AiModel, OpenAICompatibleModel};
use crate::prompts::defaults::DefaultPromptSet;
use crate::serve::instantiate_builtin_tools;

/// Resolve the base URL for an OpenAI-compatible provider, or `None` when it
/// can't be safely defaulted. An explicit `base_url` wins; an empty one
/// defaults to `api.openai.com` ONLY for the `openai` type (or an empty type) —
/// any other type with no `base_url` returns `None` so a typoed `type:` can't
/// leak the API key to OpenAI. Shared by the provider factory and `smoke-test`.
pub(crate) fn resolve_openai_base_url(provider_type: &str, base_url: &str) -> Option<String> {
    if !base_url.is_empty() {
        return Some(base_url.to_string());
    }
    if provider_type.is_empty() || provider_type == "openai" {
        let records = super::records::ProviderRecords::shipped();
        records.get("openai").map(|record| record.base_url.clone())
    } else {
        None
    }
}

/// The limit an [`LlmError`](crate::llms::LlmError) in `error`'s chain
/// reports: `429` or `529` an overloaded provider, with the `Retry-After` the
/// provider sent; any other `5xx` an outage.
fn http_limit_signal(error: &anyhow::Error) -> Option<LimitSignal> {
    use crate::llms::LlmError;
    let llm = error
        .chain()
        .find_map(|cause| cause.downcast_ref::<LlmError>())?;
    match llm {
        LlmError::RateLimit { retry_after_ms, .. } => {
            let signal = LimitSignal::new(LimitKind::Overloaded);
            Some(match retry_after_ms {
                Some(ms) => signal.with_retry_after(std::time::Duration::from_millis(*ms)),
                None => signal,
            })
        }
        LlmError::ServerError { status: 529 } => Some(LimitSignal::new(LimitKind::Overloaded)),
        LlmError::ServerError { .. } => Some(LimitSignal::new(LimitKind::Outage)),
        _ => None,
    }
}

/// `exec` — external subprocess, no LLM.
pub struct ExecFactory;

impl ProviderFactory for ExecFactory {
    fn provider_type(&self) -> &str {
        "exec"
    }

    fn build_agent(
        &self,
        agent_config: &AgentConfig,
        _provider: &ProviderEntry,
    ) -> Result<Option<Arc<dyn NsedAgent>>> {
        let exec_cfg = match agent_config.exec.clone() {
            Some(cfg) => cfg,
            None => {
                warn!(
                    agent = %agent_config.name,
                    "provider_type=exec but no `exec` section in agent config — skipping"
                );
                return Ok(None);
            }
        };
        Ok(Some(Arc::new(ExecAgent::new(
            agent_config.name.clone(),
            exec_cfg,
        ))))
    }
}

/// `stub` — an agent with no model, answered by a human-in-the-loop hook
/// middleware. It needs no API key, lists no models and builds no agent,
/// so `serve` skips it.
pub struct StubFactory; // slop:allow naming_slop: named after the `stub` provider type

#[async_trait::async_trait]
impl ProviderFactory for StubFactory {
    fn provider_type(&self) -> &str {
        "stub"
    }

    async fn models(&self, _provider: &ProviderEntry) -> Result<Vec<ModelOffer>> {
        Ok(Vec::new())
    }

    fn build_agent(
        &self,
        agent_config: &AgentConfig,
        _provider: &ProviderEntry,
    ) -> Result<Option<Arc<dyn NsedAgent>>> {
        info!(
            agent = %agent_config.name,
            "provider_type=stub has no model to run — skipping"
        );
        Ok(None)
    }
}

/// `mcp` — external subprocess speaking Model Context Protocol.
pub struct McpFactory;

impl ProviderFactory for McpFactory {
    fn provider_type(&self) -> &str {
        "mcp"
    }

    fn build_agent(
        &self,
        agent_config: &AgentConfig,
        _provider: &ProviderEntry,
    ) -> Result<Option<Arc<dyn NsedAgent>>> {
        let mcp_cfg = match agent_config.mcp.clone() {
            Some(cfg) => cfg,
            None => {
                warn!(
                    agent = %agent_config.name,
                    "provider_type=mcp but no `mcp` section in agent config — skipping"
                );
                return Ok(None);
            }
        };
        Ok(Some(Arc::new(McpAgent::new(
            agent_config.name.clone(),
            mcp_cfg,
        ))))
    }
}

/// Detect the silent model-override trap: `claude.model` set to something other
/// than a non-empty `model_name`. Returns the `(claude_model, model_name)` pair to
/// warn about, or `None` when there is no ambiguity. Pure, so it's unit-testable.
fn model_field_conflict<'a>(
    claude_model: Option<&'a str>,
    model_name: &'a str,
) -> Option<(&'a str, &'a str)> {
    match claude_model {
        Some(m) if !model_name.is_empty() && model_name != m => Some((m, model_name)),
        _ => None,
    }
}

/// `claude` — Claude Code CLI subprocess.
///
/// Config resolution — also the reference for the generic
/// `provider_config` channel a third-party factory uses:
///
/// 1. the typed `claude:` section, if present (wins);
/// 2. else [`AgentConfig::provider_config`] deserialized into
///    [`ClaudeProviderConfig`];
/// 3. else defaults (the CLI is usable with zero config).
pub struct ClaudeFactory;

impl ProviderFactory for ClaudeFactory {
    fn provider_type(&self) -> &str {
        "claude"
    }

    /// A usage-window, rate-limit or overload notice the CLI printed, as
    /// [`ClaudeAgent::limit_signal`] reads it from the error text.
    fn limit_signal(&self, error: &anyhow::Error) -> Option<LimitSignal> {
        ClaudeAgent::limit_signal(&format!("{error:?}"))
    }

    fn build_agent(
        &self,
        agent_config: &AgentConfig,
        provider: &ProviderEntry,
    ) -> Result<Option<Arc<dyn NsedAgent>>> {
        let claude_cfg = match agent_config.claude.clone() {
            Some(cfg) => cfg,
            None if !agent_config.provider_config.is_empty() => agent_config
                .provider_config_as::<ClaudeProviderConfig>()
                .map_err(|e| {
                    anyhow::anyhow!(
                        "claude agent '{}': failed to parse `provider_config`: {e}",
                        agent_config.name
                    )
                })?,
            None => ClaudeProviderConfig::default(),
        };
        // Disambiguate the two model fields: `claude.model` wins, `model_name` is the
        // fallback. A silent divergence (e.g. `model_name: haiku` shadowed by
        // `claude.model: opus`) is a config trap — surface it loudly.
        if let Some((claude_model, model_name)) =
            model_field_conflict(claude_cfg.model.as_deref(), &agent_config.model_name)
        {
            tracing::warn!(
                agent = %agent_config.name,
                %claude_model,
                %model_name,
                "claude.model overrides model_name — model_name is IGNORED for this claude agent; set them equal or drop one to resolve the ambiguity"
            );
        }
        let cache_rules = provider.cache_rule_source().rules(
            provider.cache_route(),
            claude_cfg
                .model
                .as_deref()
                .unwrap_or(&agent_config.model_name),
        );
        let agent = ClaudeAgent::new(
            agent_config.clone(),
            claude_cfg,
            Arc::new(DefaultPromptSet::new()),
        )
        .with_cache_rules(cache_rules)
        .with_cache_lifetime(provider.cache_lifetime.as_deref())
        .map_err(|e| anyhow::anyhow!("claude agent '{}': {e}", agent_config.name))?;
        Ok(Some(Arc::new(agent)))
    }
}

/// `codex` — Codex CLI subprocess (`codex exec`) with the deliberation tools
/// over MCP. Its options come from the agent's `provider_config`, read as
/// [`CodexProviderConfig`]; an empty map works. Building the agent checks
/// once that the program exists, is at least [`MIN_CODEX_VERSION`] and has
/// a sign-in.
pub struct CodexFactory; // slop:allow naming_slop: named after the `codex` provider type

impl ProviderFactory for CodexFactory {
    fn provider_type(&self) -> &str {
        "codex"
    }

    /// Codex's plan limit, with its reset time, or a rate limit.
    fn limit_signal(&self, error: &anyhow::Error) -> Option<LimitSignal> {
        crate::agents::codex_agent::limit_signal(error)
    }

    fn build_agent(
        &self,
        agent_config: &AgentConfig,
        provider: &ProviderEntry,
    ) -> Result<Option<Arc<dyn NsedAgent>>> {
        let name = &agent_config.name;
        let codex_cfg: CodexProviderConfig = agent_config.provider_config_as().map_err(|e| {
            anyhow::anyhow!("codex agent '{name}': failed to parse `provider_config`: {e}")
        })?;
        let binary = CodexAgent::binary(&codex_cfg);
        match probe(&binary, &codex_cfg.env) {
            CodexInstall::Missing => anyhow::bail!(
                "codex agent '{name}': the Codex CLI was not found at `{}`. Install it with \
                 `npm install -g @openai/codex`, or set `provider_config.binary`",
                binary.display()
            ),
            CodexInstall::TooOld { version } => anyhow::bail!(
                "codex agent '{name}': Codex CLI {version} is older than {MIN_CODEX_VERSION}, \
                 the lowest supported version. Update it with `npm install -g @openai/codex`"
            ),
            CodexInstall::Ready { version, signed_in } => {
                if !signed_in {
                    warn!(
                        agent = %name,
                        %version,
                        "Codex is not signed in on this machine: run `codex login` (ChatGPT plan) \
                         or `codex login --with-api-key` (API key) before sending it work"
                    );
                }
                info!(agent = %name, %version, signed_in, "Codex CLI ready");
            }
        }
        let cache_rules = provider
            .cache_rule_source()
            .rules(provider.cache_route(), &agent_config.model_name);
        Ok(Some(Arc::new(
            CodexAgent::new(
                agent_config.clone(),
                codex_cfg,
                Arc::new(DefaultPromptSet::new()),
            )
            .with_cache_rules(cache_rules),
        )))
    }
}

/// OpenAI-wire-compatible HTTP provider (`openai`, `ollama`,
/// `simulated`). One instance per `provider_type`; `requires_api_key`
/// is set at construction.
pub struct OpenAiCompatibleFactory {
    provider_type: String,
    requires_api_key: bool,
    /// Throttles keyed by endpoint, so every agent pointed at one provider
    /// shares its budget. Provider limits are per account, not per agent.
    throttles: std::sync::Mutex<HashMap<String, Throttle>>,
}

#[derive(Clone, Default)]
struct Throttle {
    semaphore: Option<Arc<tokio::sync::Semaphore>>,
    rate_limiter: Option<Arc<crate::llms::RateLimiter>>,
}

impl OpenAiCompatibleFactory {
    pub fn new(provider_type: impl Into<String>, requires_api_key: bool) -> Self {
        Self {
            provider_type: provider_type.into(),
            requires_api_key,
            throttles: std::sync::Mutex::new(HashMap::new()),
        }
    }

    /// The throttle for `base_url`, created on first use. A poisoned lock
    /// falls back to an unthrottled build: losing a rate limit is worse than
    /// nothing, but not worse than refusing to start the fleet.
    fn throttle_for(&self, base_url: &str, provider: &ProviderEntry) -> Throttle {
        let Ok(mut map) = self.throttles.lock() else {
            warn!(
                base_url,
                "throttle registry poisoned — building unthrottled"
            );
            return Throttle::default();
        };
        // Keyed on the endpoint, not on how it was spelled: the budget belongs
        // to the host, so a trailing slash must not open a second one.
        map.entry(base_url.trim_end_matches('/').to_string())
            .or_insert_with(|| Throttle {
                semaphore: provider
                    .concurrency
                    .filter(|c| *c > 0)
                    .map(|c| Arc::new(tokio::sync::Semaphore::new(c))),
                rate_limiter: provider
                    .qps
                    .filter(|q| *q > 0.0)
                    .map(|q| Arc::new(crate::llms::RateLimiter::new(q))),
            })
            .clone()
    }
}

#[async_trait::async_trait]
impl ProviderFactory for OpenAiCompatibleFactory {
    fn provider_type(&self) -> &str {
        &self.provider_type
    }

    fn requires_api_key(&self) -> bool {
        self.requires_api_key
    }

    /// The HTTP status the model's own request retries ended on: `429` or
    /// `529` is an overloaded provider, any other `5xx` an outage.
    fn limit_signal(&self, error: &anyhow::Error) -> Option<LimitSignal> {
        http_limit_signal(error)
    }

    /// The in-process [`SimulatedModel`] for `simulated`, which needs no
    /// endpoint. For every other type, an OpenAI-compatible model on the
    /// resolved base URL, or `None` when there is none.
    fn direct_model(
        &self,
        agent_config: &AgentConfig,
        provider: &ProviderEntry,
    ) -> Option<Box<dyn AiModel>> {
        if self.provider_type == "simulated" {
            return Some(Box::new(SimulatedModel::new(
                agent_config.model_name.clone(),
                provider.latency_ms,
            )));
        }
        let base_url = resolve_openai_base_url(self.provider_type(), &provider.base_url)?;
        Some(Box::new(OpenAICompatibleModel::new(
            base_url,
            provider.api_key.clone(),
            provider.engine.clone(),
        )))
    }

    /// The provider's `/models` catalog with the price and retirement date
    /// it states. A price the catalog does not state comes from the
    /// `models:` block; a configured price that differs from the catalog's
    /// is kept in the offer's `configured_*` fields. A configured model the
    /// catalog omits is [`Availability::Unavailable`]. With no endpoint or
    /// an unreachable catalog, the configured models are listed as
    /// [`Availability::Unknown`].
    async fn models(&self, provider: &ProviderEntry) -> Result<Vec<ModelOffer>> {
        let configured = configured_models(provider);
        let Some(base_url) = resolve_openai_base_url(self.provider_type(), &provider.base_url)
        else {
            return Ok(configured);
        };
        let probe = ModelAvailability::new(
            format!("{}/models", base_url.trim_end_matches('/')),
            String::new(),
            Some(provider.api_key.clone()),
        );
        if let Err(e) = probe.refresh().await {
            warn!(provider_type = %self.provider_type(), error = %e, "model catalog unreachable — listing configured models");
            return Ok(configured);
        }
        let Some(catalog) = probe.catalog() else {
            return Ok(configured);
        };
        let mut offers: BTreeMap<String, ModelOffer> = catalog
            .into_iter()
            .map(|(id, entry)| {
                let offer = ModelOffer {
                    id: id.clone(),
                    context_window: entry.context_length,
                    input_price_per_mtok: entry.input_price_per_mtok,
                    output_price_per_mtok: entry.output_price_per_mtok,
                    retires_on: entry.retires_on,
                    availability: Availability::Available,
                    ..Default::default()
                };
                (id, offer)
            })
            .collect();
        for known in configured {
            match offers.get_mut(&known.id) {
                Some(offer) => {
                    offer.configured_input_price_per_mtok =
                        differing(offer.input_price_per_mtok, known.input_price_per_mtok);
                    offer.configured_output_price_per_mtok =
                        differing(offer.output_price_per_mtok, known.output_price_per_mtok);
                    offer.input_price_per_mtok =
                        offer.input_price_per_mtok.or(known.input_price_per_mtok);
                    offer.output_price_per_mtok =
                        offer.output_price_per_mtok.or(known.output_price_per_mtok);
                    offer.context_window = offer.context_window.or(known.context_window);
                }
                None => {
                    offers.insert(
                        known.id.clone(),
                        ModelOffer {
                            availability: Availability::Unavailable,
                            ..known
                        },
                    );
                }
            }
        }
        Ok(offers.into_values().collect())
    }

    fn build_agent(
        &self,
        agent_config: &AgentConfig,
        provider: &ProviderEntry,
    ) -> Result<Option<Arc<dyn NsedAgent>>> {
        let base_url = match resolve_openai_base_url(self.provider_type(), &provider.base_url) {
            Some(url) => url,
            None => {
                warn!(
                    agent = %agent_config.name,
                    provider_type = %self.provider_type(),
                    "no `base_url` set for non-openai provider type — skipping"
                );
                return Ok(None);
            }
        };

        let throttle = self.throttle_for(&base_url, provider);
        let mut llm =
            OpenAICompatibleModel::new(base_url, provider.api_key.clone(), provider.engine.clone())
                .with_cache_lifetime(provider.cache_lifetime.clone())
                .with_cache_rules(provider.cache_rule_source());
        if let Some(sem) = throttle.semaphore {
            llm = llm.with_semaphore(sem);
        }
        if let Some(limiter) = throttle.rate_limiter {
            llm = llm.with_rate_limiter(limiter);
        }

        let builtin_tools = match instantiate_builtin_tools(agent_config) {
            Ok(tools) => tools,
            Err(reason) => {
                warn!(
                    agent = %agent_config.name,
                    reason = %reason,
                    "skipping agent: failed to instantiate builtin_tools"
                );
                return Ok(None);
            }
        };
        if !builtin_tools.is_empty() {
            info!(
                agent = %agent_config.name,
                count = builtin_tools.len(),
                "attached SDK-builtin tool grants"
            );
        }

        // Checked here as well as at config load: an agent whose config came
        // from the registry rather than a file never passes through the
        // loader, and this pair is what the provider rejects.
        agent_config
            .validate_search_tools()
            .map_err(|e| anyhow::anyhow!(e))?;

        let agent = ProposerEvaluatorAgent::new(
            agent_config.clone(),
            Box::new(llm),
            Box::new(DefaultPromptSet::new()),
            vec![],
            builtin_tools,
        );
        // Refuse to start rather than serve an agent whose tools collide: the
        // provider would reject every request it made, and which of the two
        // tools was meant is not ours to guess.
        agent.validate_tool_names()?;
        Ok(Some(Arc::new(agent)))
    }
}

/// The configured price when the catalog states a different one; `None`
/// when either is unknown or the two agree.
fn differing(catalog: Option<f64>, configured: Option<f64>) -> Option<f64> {
    configured.filter(|c| catalog.is_some_and(|k| k != *c))
}

#[cfg(test)]
mod tests {
    /// The rate limit belongs to the endpoint, so two spellings of the same
    /// endpoint must not each get their own budget — a stray trailing slash in
    /// one config entry would otherwise double the traffic we send that host.
    #[test]
    fn a_trailing_slash_does_not_buy_a_second_rate_budget() {
        let factory = OpenAiCompatibleFactory::new("openai", true);
        let bare = ProviderEntry {
            provider_type: "openai".into(),
            base_url: "https://example.test/v1".into(),
            api_key: "k".into(),
            concurrency: Some(3),
            ..Default::default()
        };
        let slashed = ProviderEntry {
            base_url: "https://example.test/v1/".into(),
            ..bare.clone()
        };
        let a = factory.throttle_for(&bare.base_url, &bare);
        let b = factory.throttle_for(&slashed.base_url, &slashed);
        let (Some(sa), Some(sb)) = (a.semaphore, b.semaphore) else {
            panic!("a configured concurrency must produce a semaphore");
        };
        assert!(
            Arc::ptr_eq(&sa, &sb),
            "the same endpoint spelled two ways got two separate budgets"
        );
    }

    #[test]
    fn agents_on_one_endpoint_share_a_throttle() {
        let factory = OpenAiCompatibleFactory::new("openai", true);
        let provider = ProviderEntry {
            provider_type: "openai".into(),
            base_url: "https://example.test/v1".into(),
            api_key: "k".into(),
            concurrency: Some(3),
            qps: Some(5.0),
            ..Default::default()
        };
        let a = factory.throttle_for(&provider.base_url, &provider);
        let b = factory.throttle_for(&provider.base_url, &provider);
        let (Some(sa), Some(sb)) = (a.semaphore, b.semaphore) else {
            panic!("a configured concurrency must produce a semaphore");
        };
        assert!(
            Arc::ptr_eq(&sa, &sb),
            "one endpoint, one budget — the limit is per account, not per agent"
        );
        assert_eq!(sa.available_permits(), 3);
    }

    #[test]
    fn separate_endpoints_do_not_share_a_budget() {
        let factory = OpenAiCompatibleFactory::new("openai", true);
        let mut one = ProviderEntry {
            provider_type: "openai".into(),
            base_url: "https://one.test/v1".into(),
            concurrency: Some(2),
            ..Default::default()
        };
        let first = factory.throttle_for(&one.base_url, &one).semaphore.unwrap();
        one.base_url = "https://two.test/v1".into();
        let second = factory.throttle_for(&one.base_url, &one).semaphore.unwrap();
        assert!(!Arc::ptr_eq(&first, &second));
    }

    #[test]
    fn an_unconfigured_endpoint_stays_unthrottled() {
        let factory = OpenAiCompatibleFactory::new("openai", true);
        let provider = ProviderEntry {
            provider_type: "openai".into(),
            base_url: "https://none.test/v1".into(),
            ..Default::default()
        };
        let t = factory.throttle_for(&provider.base_url, &provider);
        assert!(t.semaphore.is_none());
        assert!(t.rate_limiter.is_none());
    }

    #[test]
    fn a_zero_limit_is_treated_as_unset_not_as_a_total_block() {
        let factory = OpenAiCompatibleFactory::new("openai", true);
        let provider = ProviderEntry {
            provider_type: "openai".into(),
            base_url: "https://zero.test/v1".into(),
            concurrency: Some(0),
            qps: Some(0.0),
            ..Default::default()
        };
        let t = factory.throttle_for(&provider.base_url, &provider);
        assert!(
            t.semaphore.is_none(),
            "a 0-permit semaphore would deadlock every request"
        );
        assert!(t.rate_limiter.is_none());
    }

    use super::*;
    use crate::providers::{Availability, ModelOffer};

    async fn catalog(body: &str) -> wiremock::MockServer {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/v1/models"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_string(body.to_string()))
            .mount(&server)
            .await;
        server
    }

    fn http_provider(base_url: &str) -> ProviderEntry {
        serde_yaml::from_str(&format!(
            r#"
type: openai
base_url: "{base_url}"
api_key: "sk-test"
models:
  big:
    model_name: vendor/big
    context_window: 8000
    input_price_per_mtok: 2.0
    output_price_per_mtok: 6.0
  gone:
    model_name: vendor/gone
"#
        ))
        .expect("provider yaml must parse")
    }

    /// The catalog says what the provider serves and its context; the
    /// configured entry adds the price it knows. A configured model the
    /// catalog omits is unavailable.
    #[tokio::test]
    async fn an_http_provider_lists_its_catalog_with_configured_prices() {
        let server = catalog(
            r#"{"data":[{"id":"vendor/big","context_length":131072},{"id":"vendor/small"}]}"#,
        )
        .await;
        let provider = http_provider(&format!("{}/v1/", server.uri()));
        let offers = OpenAiCompatibleFactory::new("openai", true)
            .models(&provider)
            .await
            .unwrap();
        assert_eq!(
            offers,
            vec![
                ModelOffer {
                    id: "vendor/big".into(),
                    context_window: Some(131_072),
                    input_price_per_mtok: Some(2.0),
                    output_price_per_mtok: Some(6.0),
                    availability: Availability::Available,
                    ..Default::default()
                },
                ModelOffer {
                    id: "vendor/gone".into(),
                    availability: Availability::Unavailable,
                    ..Default::default()
                },
                ModelOffer {
                    id: "vendor/small".into(),
                    availability: Availability::Available,
                    ..Default::default()
                },
            ]
        );
    }

    #[tokio::test]
    async fn a_catalog_without_context_keeps_the_configured_window() {
        let server = catalog(r#"{"data":[{"id":"vendor/big"}]}"#).await;
        let provider = http_provider(&format!("{}/v1", server.uri()));
        let offers = OpenAiCompatibleFactory::new("openai", true)
            .models(&provider)
            .await
            .unwrap();
        assert_eq!(offers[0].id, "vendor/big");
        assert_eq!(offers[0].context_window, Some(8000));
    }

    #[tokio::test]
    async fn an_unreachable_catalog_lists_the_configured_models_as_unknown() {
        // Port 1 refuses at once: no wall-clock cost, no network egress.
        let provider = http_provider("http://127.0.0.1:1/v1");
        let offers = OpenAiCompatibleFactory::new("openai", true)
            .models(&provider)
            .await
            .unwrap();
        let ids: Vec<&str> = offers.iter().map(|o| o.id.as_str()).collect();
        assert_eq!(ids, ["vendor/big", "vendor/gone"]);
        assert!(
            offers
                .iter()
                .all(|o| o.availability == Availability::Unknown)
        );
    }

    /// No `base_url` on a non-openai type means no endpoint to ask, the same
    /// rule that skips building it.
    #[tokio::test]
    async fn a_non_openai_type_without_base_url_lists_its_config_only() {
        let mut provider = http_provider("");
        provider.provider_type = "ollama".into();
        let offers = OpenAiCompatibleFactory::new("ollama", false)
            .models(&provider)
            .await
            .unwrap();
        assert_eq!(offers.len(), 2);
        assert!(
            offers
                .iter()
                .all(|o| o.availability == Availability::Unknown)
        );
    }

    /// The catalog's price is the live fact and wins; a configured price
    /// that differs stays visible beside it, and one that agrees is not
    /// repeated. A catalog model the config does not name carries the
    /// catalog's price and retirement date.
    #[tokio::test]
    async fn a_catalog_price_wins_and_a_differing_configured_price_stays_visible() {
        // USD per million tokens; the fixture states them per token.
        const BIG_IN: f64 = 1.5;
        const BIG_OUT: f64 = 6.0;
        const SMALL_IN: f64 = 0.25;
        const SMALL_OUT: f64 = 1.0;
        let server = catalog(
            r#"{"data":[
                {"id":"vendor/big","pricing":{"prompt":"0.0000015","completion":"0.000006"}},
                {"id":"vendor/small","pricing":{"prompt":"0.00000025","completion":"0.000001"},
                 "expiration_date":"2027-01-31"}
            ]}"#,
        )
        .await;
        let provider = http_provider(&format!("{}/v1", server.uri()));
        let configured = &provider.models["big"];
        let offers = OpenAiCompatibleFactory::new("openai", true)
            .models(&provider)
            .await
            .unwrap();
        assert_eq!(
            offers,
            vec![
                ModelOffer {
                    id: "vendor/big".into(),
                    context_window: configured.context_window.map(i64::from),
                    input_price_per_mtok: Some(BIG_IN),
                    output_price_per_mtok: Some(BIG_OUT),
                    // The input side differs from the config, the output side agrees.
                    configured_input_price_per_mtok: configured.input_price_per_mtok,
                    configured_output_price_per_mtok: None,
                    availability: Availability::Available,
                    ..Default::default()
                },
                ModelOffer {
                    id: "vendor/gone".into(),
                    availability: Availability::Unavailable,
                    ..Default::default()
                },
                ModelOffer {
                    id: "vendor/small".into(),
                    input_price_per_mtok: Some(SMALL_IN),
                    output_price_per_mtok: Some(SMALL_OUT),
                    retires_on: chrono::NaiveDate::from_ymd_opt(2027, 1, 31),
                    availability: Availability::Available,
                    ..Default::default()
                },
            ]
        );
        assert_ne!(configured.input_price_per_mtok, Some(BIG_IN));
        assert_eq!(configured.output_price_per_mtok, Some(BIG_OUT));
    }

    #[test]
    fn model_field_conflict_flags_only_a_silent_override() {
        // Both set + differ → the trap (haiku shadowed by opus).
        assert_eq!(
            model_field_conflict(Some("opus"), "haiku"),
            Some(("opus", "haiku"))
        );
        // Equal → no ambiguity.
        assert_eq!(model_field_conflict(Some("haiku"), "haiku"), None);
        // claude.model unset → model_name is authoritative, no conflict.
        assert_eq!(model_field_conflict(None, "haiku"), None);
        // model_name empty → nothing to shadow.
        assert_eq!(model_field_conflict(Some("opus"), ""), None);
    }

    #[test]
    fn resolve_openai_base_url_rules() {
        // Explicit base_url always wins.
        assert_eq!(
            resolve_openai_base_url("anything", "https://x/v1").as_deref(),
            Some("https://x/v1")
        );
        // Empty + openai (or empty type) → the OpenAI default.
        assert_eq!(
            resolve_openai_base_url("openai", "").as_deref(),
            Some("https://api.openai.com/v1")
        );
        assert_eq!(
            resolve_openai_base_url("", "").as_deref(),
            Some("https://api.openai.com/v1")
        );
        // Empty + any other type → None (don't leak the key to OpenAI).
        assert!(resolve_openai_base_url("groq", "").is_none());
    }

    fn resolve(yaml: &str, agent: &str) -> (AgentConfig, ProviderEntry) {
        let fleet: crate::config::AgentFleetConfig =
            serde_yaml::from_str(yaml).expect("fleet yaml must parse");
        crate::config::load_agent_from_config(&fleet, agent).expect("agent must resolve")
    }

    #[test]
    fn exec_without_section_skips() {
        let (cfg, provider) = resolve(
            r#"
providers:
  exec_local:
    type: exec
agents:
  - name: broken
    provider_id: exec_local
    model_name: custom
"#,
            "broken",
        );
        let built = ExecFactory.build_agent(&cfg, &provider).unwrap();
        assert!(built.is_none(), "exec without `exec:` section must skip");
    }

    #[test]
    fn exec_with_section_builds() {
        let (cfg, provider) = resolve(
            r#"
providers:
  exec_local:
    type: exec
agents:
  - name: runner
    provider_id: exec_local
    model_name: custom
    exec:
      command: ["echo", "hi"]
"#,
            "runner",
        );
        let agent = ExecFactory
            .build_agent(&cfg, &provider)
            .unwrap()
            .expect("exec with section must build");
        assert_eq!(agent.name(), "runner");
    }

    #[test]
    fn mcp_without_section_skips() {
        let (cfg, provider) = resolve(
            r#"
providers:
  mcp_local:
    type: mcp
agents:
  - name: broken
    provider_id: mcp_local
    model_name: custom
"#,
            "broken",
        );
        assert!(McpFactory.build_agent(&cfg, &provider).unwrap().is_none());
    }

    #[test]
    fn mcp_with_section_builds() {
        let (cfg, provider) = resolve(
            r#"
providers:
  mcp_local:
    type: mcp
agents:
  - name: mcp-runner
    provider_id: mcp_local
    model_name: custom
    mcp:
      command: ["my-mcp-server"]
"#,
            "mcp-runner",
        );
        let agent = McpFactory
            .build_agent(&cfg, &provider)
            .unwrap()
            .expect("mcp with section must build");
        assert_eq!(agent.name(), "mcp-runner");
    }

    #[test]
    fn claude_builds_with_or_without_section() {
        let (cfg, provider) = resolve(
            r#"
providers:
  claude_cli:
    type: claude
agents:
  - name: claude-agent
    provider_id: claude_cli
    model_name: claude-sonnet
"#,
            "claude-agent",
        );
        let agent = ClaudeFactory
            .build_agent(&cfg, &provider)
            .unwrap()
            .expect("claude must build from defaults");
        assert_eq!(agent.name(), "claude-agent");
    }

    /// The built-in `claude` provider sources its typed config from the
    /// generic `provider_config` map (no `claude:` section) — the same
    /// pattern the `codex` factory uses.
    #[test]
    fn claude_builds_from_provider_config() {
        let (cfg, provider) = resolve(
            r#"
providers:
  claude_cli:
    type: claude
agents:
  - name: claude-agent
    provider_id: claude_cli
    model_name: claude-sonnet
    provider_config:
      permission_mode: "acceptEdits"
      timeout_secs: 120
"#,
            "claude-agent",
        );
        assert!(
            cfg.claude.is_none(),
            "no typed claude: section in this fixture"
        );
        let agent = ClaudeFactory
            .build_agent(&cfg, &provider)
            .unwrap()
            .expect("claude must build from provider_config");
        assert_eq!(agent.name(), "claude-agent");
    }

    /// Precedence: a present typed `claude:` section wins, and the
    /// `provider_config` map is not even parsed (here it would fail —
    /// `timeout_secs` is a string — proving it was ignored).
    #[test]
    fn claude_section_wins_over_provider_config() {
        let (cfg, provider) = resolve(
            r#"
providers:
  claude_cli:
    type: claude
agents:
  - name: claude-agent
    provider_id: claude_cli
    model_name: claude-sonnet
    claude:
      permission_mode: "acceptEdits"
    provider_config:
      timeout_secs: "not-a-number"
"#,
            "claude-agent",
        );
        let agent = ClaudeFactory
            .build_agent(&cfg, &provider)
            .unwrap()
            .expect("typed claude: section must win, provider_config ignored");
        assert_eq!(agent.name(), "claude-agent");
    }

    /// A malformed `provider_config` (when it IS the config source) is a
    /// hard error, not a silent skip — the factory surfaces the parse
    /// failure so the operator fixes the YAML.
    #[test]
    fn claude_bad_provider_config_errors() {
        let (cfg, provider) = resolve(
            r#"
providers:
  claude_cli:
    type: claude
agents:
  - name: claude-agent
    provider_id: claude_cli
    model_name: claude-sonnet
    provider_config:
      timeout_secs: "not-a-number"
"#,
            "claude-agent",
        );
        let err = ClaudeFactory.build_agent(&cfg, &provider).unwrap_err();
        assert!(
            err.to_string()
                .contains("failed to parse `provider_config`"),
            "got: {err}"
        );
    }

    /// A `codex` stand-in that answers `--version` with `version`.
    fn fake_codex(dir: &std::path::Path, version: &str) -> std::path::PathBuf {
        let bin = dir.join("codex");
        crate::test_program::write_program(
            &bin,
            &format!("#!/bin/sh\n[ \"$1\" = --version ] && echo \"codex-cli {version}\"\nexit 0\n"),
        );
        bin
    }

    fn codex_agent_yaml(provider_config: &str) -> String {
        format!(
            r#"
providers:
  codex_cli:
    type: codex
agents:
  - name: codex-agent
    provider_id: codex_cli
    model_name: custom
    provider_config:
{provider_config}
"#
        )
    }

    #[test]
    fn codex_builds_from_provider_config() {
        let dir = tempfile::tempdir().unwrap();
        let bin = fake_codex(dir.path(), MIN_CODEX_VERSION);
        let (cfg, provider) = resolve(
            &codex_agent_yaml(&format!("      binary: \"{}\"", bin.display())),
            "codex-agent",
        );
        let agent = CodexFactory
            .build_agent(&cfg, &provider)
            .unwrap()
            .expect("codex must build when the program is there");
        assert_eq!(agent.name(), "codex-agent");
    }

    #[test]
    fn codex_without_the_program_says_how_to_install_it() {
        let (cfg, provider) = resolve(
            &codex_agent_yaml("      binary: \"/nonexistent/codex\""),
            "codex-agent",
        );
        let err = CodexFactory.build_agent(&cfg, &provider).unwrap_err();
        assert!(
            err.to_string().contains("npm install -g @openai/codex"),
            "got: {err}"
        );
    }

    #[test]
    fn codex_below_the_lowest_version_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let bin = fake_codex(dir.path(), "0.1.0");
        let (cfg, provider) = resolve(
            &codex_agent_yaml(&format!("      binary: \"{}\"", bin.display())),
            "codex-agent",
        );
        let err = CodexFactory.build_agent(&cfg, &provider).unwrap_err();
        assert!(err.to_string().contains(MIN_CODEX_VERSION), "got: {err}");
    }

    #[test]
    fn codex_bad_provider_config_errors() {
        let (cfg, provider) = resolve(
            &codex_agent_yaml("      timeout_secs: \"not-a-number\""),
            "codex-agent",
        );
        let err = CodexFactory.build_agent(&cfg, &provider).unwrap_err();
        assert!(
            err.to_string()
                .contains("failed to parse `provider_config`"),
            "got: {err}"
        );
    }

    #[test]
    fn openai_empty_base_url_defaults_to_openai_com() {
        let (cfg, provider) = resolve(
            r#"
providers:
  oai:
    type: openai
    api_key: "sk-real-key"
agents:
  - name: gpt
    provider_id: oai
    model_name: gpt-4o
"#,
            "gpt",
        );
        let factory = OpenAiCompatibleFactory::new("openai", true);
        let agent = factory
            .build_agent(&cfg, &provider)
            .unwrap()
            .expect("openai with empty base_url must default and build");
        assert_eq!(agent.name(), "gpt");
    }

    #[tokio::test]
    async fn direct_model_simulated_is_in_process_and_others_need_a_base_url() {
        let agent = AgentConfig {
            model_name: "m".to_string(),
            ..Default::default()
        };
        let provider = ProviderEntry::default();
        let simulated = OpenAiCompatibleFactory::new("simulated", false)
            .direct_model(&agent, &provider)
            .expect("simulated needs no endpoint");
        let request = crate::llms::RequestConfig {
            messages: vec![
                async_openai::types::ChatCompletionRequestUserMessage {
                    content: "hi".into(),
                    ..Default::default()
                }
                .into(),
            ],
            tools: None,
            tool_choice: None,
            presence_penalty: None,
            service_tier: None,
        };
        simulated
            .chat_completion(&agent, request)
            .await
            .expect("the simulated model answers in process");
        assert!(
            OpenAiCompatibleFactory::new("openai", true)
                .direct_model(&agent, &provider)
                .is_some(),
            "openai defaults its base URL"
        );
        assert!(
            OpenAiCompatibleFactory::new("ollama", false)
                .direct_model(&agent, &provider)
                .is_none(),
            "ollama without a base URL has no endpoint to call"
        );
    }

    #[test]
    fn non_openai_empty_base_url_skips() {
        let (cfg, provider) = resolve(
            r#"
providers:
  local_ollama:
    type: ollama
agents:
  - name: llama
    provider_id: local_ollama
    model_name: llama3
"#,
            "llama",
        );
        let factory = OpenAiCompatibleFactory::new("ollama", false);
        assert!(
            factory.build_agent(&cfg, &provider).unwrap().is_none(),
            "ollama without base_url must skip (no openai.com fallback)"
        );
    }

    #[test]
    fn ollama_with_base_url_builds() {
        let (cfg, provider) = resolve(
            r#"
providers:
  local_ollama:
    type: ollama
    base_url: "http://localhost:11434/v1"
agents:
  - name: llama
    provider_id: local_ollama
    model_name: llama3
"#,
            "llama",
        );
        let factory = OpenAiCompatibleFactory::new("ollama", false);
        let agent = factory
            .build_agent(&cfg, &provider)
            .unwrap()
            .expect("ollama with base_url must build");
        assert_eq!(agent.name(), "llama");
    }

    /// Launch-path guard, which is the one that matters in production: an
    /// agent whose config comes from the registry never passes through the
    /// loader, so the check above would never run for it.
    #[test]
    fn a_registry_config_setting_both_search_forms_never_starts() {
        let cfg = AgentConfig {
            name: "corepunk".to_string(),
            model_name: "llama3".to_string(),
            delegated_search: Some("search_web".to_string()),
            provider_executed_tools: vec!["search_web".to_string()],
            ..Default::default()
        };
        let provider = ProviderEntry {
            provider_type: "ollama".into(),
            base_url: "http://localhost:11434/v1".into(),
            ..Default::default()
        };
        let said = OpenAiCompatibleFactory::new("ollama", false)
            .build_agent(&cfg, &provider)
            .expect_err("a colliding seat must refuse to start")
            .to_string();
        assert!(said.contains("corepunk"), "{said}");
        assert!(said.contains("provider_executed_tools"), "{said}");
    }

    /// The bypass itself still starts. If this breaks, the backends that
    /// reject a mixed tool array lose their only route to search, and the
    /// failure reads as configured-and-working.
    #[test]
    fn the_delegated_search_bypass_alone_still_starts() {
        let cfg = AgentConfig {
            name: "corepunk".to_string(),
            model_name: "llama3".to_string(),
            delegated_search: Some("search_web".to_string()),
            ..Default::default()
        };
        let provider = ProviderEntry {
            provider_type: "ollama".into(),
            base_url: "http://localhost:11434/v1".into(),
            ..Default::default()
        };
        OpenAiCompatibleFactory::new("ollama", false)
            .build_agent(&cfg, &provider)
            .expect("the delegated form alone is the supported bypass")
            .expect("ollama with base_url must build");
    }

    #[test]
    fn the_http_provider_recognises_429_529_and_outages() {
        use crate::llms::LlmError;
        let factory = OpenAiCompatibleFactory::new("openai", true);
        let signal = |e: LlmError| factory.limit_signal(&anyhow::Error::from(e).context("propose"));

        let rate = signal(LlmError::RateLimit {
            retry_after_ms: None,
            status: 429,
        })
        .unwrap();
        assert_eq!((rate.kind, rate.retry_after), (LimitKind::Overloaded, None));
        let hinted = signal(LlmError::RateLimit {
            retry_after_ms: Some(1500),
            status: 429,
        })
        .unwrap();
        assert_eq!(
            hinted.retry_after,
            Some(std::time::Duration::from_millis(1500))
        );
        assert_eq!(
            signal(LlmError::ServerError { status: 529 }).unwrap().kind,
            LimitKind::Overloaded
        );
        assert_eq!(
            signal(LlmError::ServerError { status: 503 }).unwrap().kind,
            LimitKind::Outage
        );
        for other in [
            LlmError::PaymentRequired { status: 402 },
            LlmError::Api {
                status: 404,
                body: String::new(),
            },
            LlmError::Parse(Box::new(std::io::Error::other("bad json"))),
        ] {
            assert!(signal(other).is_none());
        }
        assert!(
            factory
                .limit_signal(&anyhow::anyhow!("429 in plain text"))
                .is_none(),
            "only a typed status counts"
        );
    }

    #[test]
    fn the_claude_and_codex_providers_recognise_their_own_limits() {
        let claude = ClaudeFactory.limit_signal(
            &anyhow::anyhow!("You've hit your 5-hour limit · resets 7am")
                .context("claude agent 'a': process exited with code 1"),
        );
        let claude = claude.expect("the CLI's notice is a limit");
        assert_eq!(claude.kind, LimitKind::UsageLimit);
        assert_eq!(claude.resets.as_deref(), Some("7am"));
        assert!(
            ClaudeFactory
                .limit_signal(&anyhow::anyhow!("process exited with code 1"))
                .is_none()
        );

        let codex = CodexFactory.limit_signal(&anyhow::Error::new(
            crate::agents::codex_agent::CodexFailure::RateLimited,
        ));
        assert_eq!(codex.unwrap().kind, LimitKind::Overloaded);
        assert!(
            ExecFactory
                .limit_signal(&anyhow::anyhow!("rate_limit_error"))
                .is_none(),
            "a provider without a classifier recognises nothing"
        );
    }
}

#[cfg(test)]
mod claude_cache_lifetime_tests;
