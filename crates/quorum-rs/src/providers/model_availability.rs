//! Model-availability probe over a provider's model catalog.
//!
//! A roster pins per-agent `model_name`s on a provider. Providers retire and
//! rename models, and a dead id then fails *every* request. This probe fetches
//! the provider's model catalog — the standard OpenAI-compatible `/models` list
//! (`{ "data": [ { "id": ... }, ... ] }`) — and answers
//! [`ModelAvailability::is_available`] so serving/selection surfaces can
//! auto-exclude an agent whose model is gone, and restore it when the model
//! returns, without a human editing config.
//!
//! Both the catalog URL and the provider the catalog covers are supplied by the
//! caller (config-driven) — nothing here is tied to a specific vendor.
//!
//! Fail-open is the invariant: only a *successful* catalog that omits an id
//! reports [`Availability::Unavailable`]. A fetch failure, an agent on a
//! different provider, or a not-yet-refreshed cache reports
//! [`Availability::Unknown`] so a network blip can never mass-deactivate the
//! fleet.

use std::collections::HashMap;
use std::sync::RwLock;

/// Availability verdict for a `(provider_id, model_name)` pair.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Availability {
    /// The model is present in the last successfully fetched catalog.
    Available,
    /// The catalog was fetched successfully and does NOT contain the model.
    Unavailable,
    /// No verdict: the agent is on a provider this probe doesn't cover, the
    /// catalog was never fetched, or the last fetch failed. Callers MUST treat
    /// this as "keep serving" (fail-open).
    #[default]
    Unknown,
}

/// Fetches and caches a provider's model catalog to answer availability queries.
///
/// The cache holds the id set from the last *successful* fetch; a failed
/// [`ModelAvailability::refresh`] leaves the previous set intact (fail-open) and
/// surfaces the error. A background poller drives `refresh` on an interval;
/// `is_available` is a cheap synchronous read.
#[derive(Debug)]
pub struct ModelAvailability {
    client: reqwest::Client,
    /// The provider's model-catalog endpoint (OpenAI-compatible `/models`).
    catalog_url: String,
    /// The provider id whose agents this catalog covers. Agents on any other
    /// provider resolve to [`Availability::Unknown`] (fail-open).
    provider_id: String,
    /// Bearer for the catalog request, when the provider needs one.
    ///
    /// OpenRouter and Phala serve `/models` to anyone; the OpenAI API answers
    /// `401` without a key. Every seat shipped before this went through a
    /// provider of the first kind, so an unauthenticated probe looked correct
    /// until the first direct-OpenAI seat, where it disabled availability
    /// checking and context-window detection on every boot.
    api_key: Option<String>,
    /// `None` until the first successful fetch; then, per catalog model id,
    /// the context length the catalog states for it (`None` when the entry
    /// carries no context field).
    ids: RwLock<Option<HashMap<String, Option<i64>>>>,
}

impl ModelAvailability {
    /// `catalog_url` is the provider's OpenAI-compatible `/models` endpoint;
    /// `provider_id` is the provider whose agents this catalog governs. Both are
    /// caller-supplied so the probe stays provider-agnostic.
    pub fn new(catalog_url: String, provider_id: String, api_key: Option<String>) -> Self {
        Self {
            // A probe with no timeout can hang on an endpoint that accepts the
            // connection and never answers. It runs inline before the
            // heartbeat, so a hung probe stops the agent reporting at all and
            // the orchestrator ages it out of every tier it seats.
            client: reqwest::Client::builder()
                .timeout(std::time::Duration::from_secs(10))
                .build()
                .unwrap_or_default(),
            catalog_url,
            provider_id,
            api_key: api_key.filter(|k| !k.trim().is_empty()),
            ids: RwLock::new(None),
        }
    }

    /// Fetch the catalog and replace the cached id set. On any failure the
    /// previous set is kept (fail-open) and the error is returned.
    pub async fn refresh(&self) -> Result<usize, String> {
        let mut request = self.client.get(&self.catalog_url);
        if let Some(key) = &self.api_key {
            request = request.bearer_auth(key);
        }
        let body = request
            .send()
            .await
            .map_err(|e| format!("catalog request failed: {e}"))?;
        if !body.status().is_success() {
            return Err(format!("catalog returned status {}", body.status()));
        }
        let text = body.text().await.map_err(|e| e.to_string())?;
        let ids = parse_catalog_ids(&text)?;
        let count = ids.len();
        *self
            .ids
            .write()
            .map_err(|_| "model-availability lock poisoned".to_string())? = Some(ids);
        Ok(count)
    }

    /// Availability verdict for an agent's `(provider_id, model_name)`.
    ///
    /// Only agents on the provider this catalog covers are checked; everything
    /// else — and any state before a successful refresh — is
    /// [`Availability::Unknown`] (fail-open).
    pub fn is_available(&self, provider_id: &str, model_name: &str) -> Availability {
        if provider_id != self.provider_id {
            return Availability::Unknown;
        }
        // A poisoned lock is unrecoverable — fail open to Unknown rather than
        // panic, consistent with the never-mass-deactivate invariant.
        let Ok(guard) = self.ids.read() else {
            return Availability::Unknown;
        };
        match &*guard {
            None => Availability::Unknown,
            Some(ids) if ids.contains_key(model_name) => Availability::Available,
            Some(_) => Availability::Unavailable,
        }
    }

    /// Context length the last successful catalog states for an agent's
    /// `(provider_id, model_name)`. `None` when the probe covers a different
    /// provider, no catalog was fetched yet, the model is absent, or its entry
    /// carries no context field — all fail-open (the config value then stands).
    pub fn context_length(&self, provider_id: &str, model_name: &str) -> Option<i64> {
        if provider_id != self.provider_id {
            return None;
        }
        let guard = self.ids.read().ok()?;
        guard.as_ref()?.get(model_name).copied().flatten()
    }

    /// Every model id in the last successful catalog with the context length
    /// it states, sorted by id. `None` before a successful fetch.
    pub(crate) fn catalog(&self) -> Option<Vec<(String, Option<i64>)>> {
        let guard = self.ids.read().ok()?;
        let mut entries: Vec<(String, Option<i64>)> = guard
            .as_ref()?
            .iter()
            .map(|(id, context)| (id.clone(), *context))
            .collect();
        entries.sort();
        Some(entries)
    }

    /// Push an agent's `context_window` to what the catalog states for its
    /// model. The catalog wins in both directions: an understated config
    /// wastes context the provider serves (the shrink-guard clamps output
    /// against the stated window), an overstated one ships requests the
    /// provider rejects. Returns `true` when the config was changed; a probe
    /// with no verdict leaves the config untouched (fail-open).
    pub fn apply_catalog_context(&self, cfg: &mut crate::agents::AgentConfig) -> bool {
        let Some(catalog) = self.context_length(&cfg.provider_id, &cfg.model_name) else {
            return false;
        };
        let catalog = i32::try_from(catalog).unwrap_or(i32::MAX);
        if catalog <= 0 || catalog == cfg.context_window {
            return false;
        }
        tracing::info!(
            agent = %cfg.name,
            model = %cfg.model_name,
            configured = cfg.context_window,
            catalog,
            "context_window set from provider catalog"
        );
        cfg.context_window = catalog;
        true
    }
}

/// Extract `data[].id` → stated context length from an OpenAI-compatible
/// `/models` response. Context is read from `context_length` (OpenRouter),
/// then `max_context_length`, then `context_window`, then
/// `top_provider.context_length` (OpenRouter's serving-provider limit) —
/// `None` when an entry states none of them.
fn parse_catalog_ids(body: &str) -> Result<HashMap<String, Option<i64>>, String> {
    let catalog: serde_json::Value =
        serde_json::from_str(body).map_err(|e| format!("catalog json parse: {e}"))?;
    let entries = catalog
        .get("data")
        .and_then(|data| data.as_array())
        .ok_or("catalog json missing `data` array")?;
    Ok(entries
        .iter()
        .filter_map(|model| {
            let id = model.get("id").and_then(|id| id.as_str())?;
            let context = ["context_length", "max_context_length", "context_window"]
                .iter()
                .find_map(|k| model.get(k).and_then(|v| v.as_i64()))
                .or_else(|| {
                    model
                        .get("top_provider")
                        .and_then(|tp| tp.get("context_length"))
                        .and_then(|v| v.as_i64())
                });
            Some((id.to_string(), context))
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    const PROVIDER: &str = "prov";

    const CATALOG: &str = r#"{"data":[
        {"id":"vendor/model-a"},
        {"id":"vendor/model-b"},
        {"id":"vendor/model-c"}
    ]}"#;

    async fn serve(status: u16, body: &str) -> (MockServer, String) {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(ResponseTemplate::new(status).set_body_string(body.to_string()))
            .mount(&server)
            .await;
        let url = format!("{}/v1/models", server.uri());
        (server, url)
    }

    /// The OpenAI API answers `401` on `/models` without a key, so a probe
    /// that sends none disables availability checking and context-window
    /// detection for every direct-OpenAI seat — silently, because the probe
    /// fails open. OpenRouter and Phala serve the catalog anonymously, which
    /// is why no shipped seat caught this.
    #[tokio::test]
    async fn the_catalog_request_carries_the_provider_key() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .and(wiremock::matchers::header(
                "authorization",
                "Bearer sk-probe",
            ))
            .respond_with(ResponseTemplate::new(200).set_body_string(CATALOG))
            .mount(&server)
            .await;
        // Anything without the header 401s, as the real API does.
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(401))
            .mount(&server)
            .await;

        let url = format!("{}/v1/models", server.uri());
        let probe = ModelAvailability::new(
            url.clone(),
            PROVIDER.to_string(),
            Some("sk-probe".to_string()),
        );
        assert!(
            probe.refresh().await.is_ok(),
            "the key must reach the catalog"
        );

        // And a probe with no key still gets the unauthenticated answer,
        // so providers that need none are unaffected.
        let bare = ModelAvailability::new(url, PROVIDER.to_string(), None);
        assert!(bare.refresh().await.is_err(), "no key, no catalog");
    }

    /// A blank key is the same as none: an empty `${VAR}` expansion must not
    /// send `Authorization: Bearer `, which some providers reject outright.
    #[tokio::test]
    async fn a_blank_key_sends_no_header() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(ResponseTemplate::new(200).set_body_string(CATALOG))
            .mount(&server)
            .await;
        let probe = ModelAvailability::new(
            format!("{}/v1/models", server.uri()),
            PROVIDER.to_string(),
            Some("   ".to_string()),
        );
        probe.refresh().await.expect("blank key is simply no key");
    }

    #[test]
    fn before_refresh_everything_is_unknown() {
        // Fail-open: never deactivate an agent just because we haven't polled yet.
        let probe = ModelAvailability::new("http://unused".to_string(), PROVIDER.to_string(), None);
        assert_eq!(
            probe.is_available(PROVIDER, "vendor/model-a"),
            Availability::Unknown
        );
    }

    #[tokio::test]
    async fn refresh_marks_present_available_and_absent_unavailable() {
        let (_server, url) = serve(200, CATALOG).await;
        let probe = ModelAvailability::new(url, PROVIDER.to_string(), None);
        let n = probe.refresh().await.unwrap();
        assert_eq!(n, 3);

        assert_eq!(
            probe.is_available(PROVIDER, "vendor/model-b"),
            Availability::Available,
            "a live id is Available"
        );
        // A withdrawn id → Unavailable → agent auto-excluded.
        assert_eq!(
            probe.is_available(PROVIDER, "vendor/withdrawn"),
            Availability::Unavailable,
            "a withdrawn id is Unavailable"
        );
    }

    #[tokio::test]
    async fn failed_first_fetch_stays_unknown_never_unavailable() {
        // A 5xx on the very first fetch must NOT flip agents to Unavailable — a
        // network blip can't mass-deactivate the fleet.
        let (_server, url) = serve(500, "upstream down").await;
        let probe = ModelAvailability::new(url, PROVIDER.to_string(), None);
        assert!(probe.refresh().await.is_err());
        assert_eq!(
            probe.is_available(PROVIDER, "vendor/some-model"),
            Availability::Unknown,
            "a failed first fetch stays Unknown (fail-open), never Unavailable"
        );
    }

    #[tokio::test]
    async fn failed_refresh_retains_last_good_catalog() {
        // Good fetch, then a failing refresh: the previous good set survives so a
        // transient outage doesn't drop a live agent.
        let (_ok_server, ok_url) = serve(200, CATALOG).await;
        let probe = ModelAvailability::new(ok_url, PROVIDER.to_string(), None);
        probe.refresh().await.unwrap();

        let (_bad_server, bad_url) = serve(500, "upstream down").await;
        let probe = ModelAvailability::new(bad_url, PROVIDER.to_string(), None);
        {
            // Simulate a poller that already holds a good catalog.
            *probe.ids.write().unwrap() = parse_catalog_ids(CATALOG).ok();
        }
        assert!(probe.refresh().await.is_err());
        assert_eq!(
            probe.is_available(PROVIDER, "vendor/model-b"),
            Availability::Available,
            "a failed refresh retains the previous good catalog"
        );
    }

    #[tokio::test]
    async fn other_provider_is_unknown() {
        let (_server, url) = serve(200, CATALOG).await;
        let probe = ModelAvailability::new(url, PROVIDER.to_string(), None);
        probe.refresh().await.unwrap();
        // Only the covered provider is checked; others fail-open.
        assert_eq!(
            probe.is_available("some-other-provider", "vendor/model-a"),
            Availability::Unknown
        );
    }

    #[test]
    fn parse_catalog_ids_extracts_ids_and_rejects_garbage() {
        let ids = parse_catalog_ids(CATALOG).unwrap();
        assert!(ids.contains_key("vendor/model-b"));
        assert_eq!(ids.len(), 3);
        assert!(parse_catalog_ids("not json").is_err());
        assert!(parse_catalog_ids(r#"{"no_data":1}"#).is_err());
    }

    const CATALOG_WITH_CONTEXT: &str = r#"{"data":[
        {"id":"vendor/model-a","context_length":131072},
        {"id":"vendor/model-b","max_context_length":32768},
        {"id":"vendor/model-c","top_provider":{"context_length":200000}},
        {"id":"vendor/model-d"}
    ]}"#;

    /// The catalog is the authority on how much context a model serves.
    /// OpenRouter puts it in `context_length`, others in
    /// `max_context_length`; OpenRouter also mirrors the serving
    /// provider's real limit in `top_provider.context_length`.
    #[tokio::test]
    async fn refresh_captures_context_length_per_model() {
        let (_server, url) = serve(200, CATALOG_WITH_CONTEXT).await;
        let probe = ModelAvailability::new(url, PROVIDER.to_string(), None);
        probe.refresh().await.unwrap();

        assert_eq!(
            probe.context_length(PROVIDER, "vendor/model-a"),
            Some(131_072)
        );
        assert_eq!(
            probe.context_length(PROVIDER, "vendor/model-b"),
            Some(32_768)
        );
        assert_eq!(
            probe.context_length(PROVIDER, "vendor/model-c"),
            Some(200_000)
        );
        assert_eq!(
            probe.context_length(PROVIDER, "vendor/model-d"),
            None,
            "a catalog entry with no context field reports None"
        );
        assert_eq!(
            probe.context_length(PROVIDER, "vendor/withdrawn"),
            None,
            "an absent model reports None"
        );
        assert_eq!(
            probe.context_length("other-provider", "vendor/model-a"),
            None,
            "another provider's agents are not covered (fail-open)"
        );
    }

    #[test]
    fn before_refresh_context_length_is_none() {
        let probe = ModelAvailability::new("http://unused".to_string(), PROVIDER.to_string(), None);
        assert_eq!(probe.context_length(PROVIDER, "vendor/model-a"), None);
    }

    /// The catalog wins in both directions: a config understating the window
    /// wastes context the provider serves (a shrink-guard clamps output
    /// against the stated window), and a config overstating it ships
    /// requests the provider 400s.
    #[tokio::test]
    async fn apply_catalog_context_pushes_config_to_the_catalog_value() {
        let (_server, url) = serve(200, CATALOG_WITH_CONTEXT).await;
        let probe = ModelAvailability::new(url, PROVIDER.to_string(), None);
        probe.refresh().await.unwrap();

        // Understated config → pushed up.
        let mut cfg = crate::agents::AgentConfig {
            provider_id: PROVIDER.to_string(),
            model_name: "vendor/model-a".to_string(),
            context_window: 21_000,
            ..Default::default()
        };
        assert!(probe.apply_catalog_context(&mut cfg));
        assert_eq!(cfg.context_window, 131_072);

        // Overstated config → pulled down to what the provider serves.
        let mut cfg = crate::agents::AgentConfig {
            provider_id: PROVIDER.to_string(),
            model_name: "vendor/model-b".to_string(),
            context_window: 128_000,
            ..Default::default()
        };
        assert!(probe.apply_catalog_context(&mut cfg));
        assert_eq!(cfg.context_window, 32_768);

        // No context in the catalog → config untouched.
        let mut cfg = crate::agents::AgentConfig {
            provider_id: PROVIDER.to_string(),
            model_name: "vendor/model-d".to_string(),
            context_window: 128_000,
            ..Default::default()
        };
        assert!(!probe.apply_catalog_context(&mut cfg));
        assert_eq!(cfg.context_window, 128_000);

        // Already at the catalog value → reported as no change.
        let mut cfg = crate::agents::AgentConfig {
            provider_id: PROVIDER.to_string(),
            model_name: "vendor/model-a".to_string(),
            context_window: 131_072,
            ..Default::default()
        };
        assert!(!probe.apply_catalog_context(&mut cfg));
    }

    /// Health is read from the catalog only. A completion is a billed
    /// request, and a fleet confirming its models on every tick paid a token
    /// per seat per interval.
    #[tokio::test]
    async fn the_probe_never_sends_a_completion() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/v1/models"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_string(r#"{"data":[{"id":"vendor/model-a"}]}"#),
            )
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .respond_with(wiremock::ResponseTemplate::new(200))
            .expect(0)
            .mount(&server)
            .await;
        let probe = ModelAvailability::new(
            format!("{}/v1/models", server.uri()),
            PROVIDER.to_string(),
            None,
        );

        probe.refresh().await.unwrap();
        assert_eq!(
            probe.is_available(PROVIDER, "vendor/model-a"),
            Availability::Available
        );
        server.verify().await;
    }
}
