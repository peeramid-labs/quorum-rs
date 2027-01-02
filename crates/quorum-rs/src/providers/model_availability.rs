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

use std::collections::{BTreeMap, HashMap};
use std::sync::RwLock;

use serde_json::Value;

use super::Modalities;
use super::key_check::{Bounds, KeyCheck, KeyFault};
use super::records::{ModelList, ProviderRecord, stated};
#[cfg(feature = "agent-runtime")]
use crate::config::ProviderEntry;
use crate::own_keys::Secret;

/// Availability verdict for a `(provider_id, model_name)` pair.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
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
    /// The provider, whose model list is the catalog.
    record: ProviderRecord,
    /// The provider id whose agents this catalog covers. Agents on any other
    /// provider resolve to [`Availability::Unknown`] (fail-open).
    provider_id: String,
    /// The key for the catalog request, blank when the provider needs none.
    ///
    /// OpenRouter and Phala serve `/models` to anyone; the OpenAI API answers
    /// `401` without a key. Every seat shipped before this went through a
    /// provider of the first kind, so an unauthenticated probe looked correct
    /// until the first direct-OpenAI seat, where it disabled availability
    /// checking and context-window detection on every boot.
    api_key: Secret,
    /// `None` until the first successful fetch; then, per catalog model id,
    /// the facts the catalog states for it.
    ids: RwLock<Option<HashMap<String, CatalogEntry>>>,
}

/// The facts one catalog entry states. A fact the entry does not state,
/// or states in a shape this probe does not read, is `None`.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct CatalogEntry {
    /// Context length in tokens.
    pub(crate) context_length: Option<i64>,
    /// USD per million prompt tokens.
    pub(crate) input_price_per_mtok: Option<f64>,
    /// USD per million completion tokens.
    pub(crate) output_price_per_mtok: Option<f64>,
    /// The date from which the provider says the model may be removed.
    pub(crate) retires_on: Option<chrono::NaiveDate>,
    pub(crate) modalities: Option<Modalities>,
    pub(crate) takes_chat: Option<bool>,
}

impl ModelAvailability {
    /// `catalog_url` is the provider's OpenAI-compatible `/models` endpoint;
    /// `provider_id` is the provider whose agents this catalog governs. Both are
    /// caller-supplied so the probe stays provider-agnostic. No redirect is
    /// followed.
    pub fn new(catalog_url: String, provider_id: String, api_key: Option<String>) -> Self {
        let mut record = ProviderRecord::custom(&catalog_url);
        record.models.path.clear();
        Self {
            // A probe with no timeout can hang on an endpoint that accepts the
            // connection and never answers. It runs inline before the
            // heartbeat, so a hung probe stops the agent reporting at all and
            // the orchestrator ages it out of every tier it seats.
            client: reqwest::Client::builder()
                .timeout(std::time::Duration::from_secs(10))
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .unwrap_or_default(),
            record,
            provider_id,
            api_key: Secret::new(api_key.unwrap_or_default()),
            ids: RwLock::new(None),
        }
    }

    /// The catalog of a fleet's `provider` at `base_url`, asked for as its
    /// record says when it names one.
    #[cfg(feature = "agent-runtime")]
    pub(crate) fn of(provider: &ProviderEntry, base_url: &str, provider_id: String) -> Self {
        let list = format!("{}/models", base_url.trim_end_matches('/'));
        let mut probe = Self::new(list, provider_id, Some(provider.api_key.clone()));
        if let Some(record) = provider.record_at(base_url) {
            probe.record = record;
        }
        probe
    }

    /// Fetch the catalog and replace the cached id set. On any failure the
    /// previous set is kept (fail-open) and the error is returned.
    pub async fn refresh(&self) -> Result<usize, String> {
        let list = KeyCheck {
            record: &self.record,
            key: self.api_key.expose(),
            bounds: Bounds::default(),
            start: &|method, url| Some(self.client.request(method, url)),
        };
        let ids = list.catalog().await.map_err(|e| e.to_string())?;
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
        guard.as_ref()?.get(model_name)?.context_length
    }

    /// Every model id in the last successful catalog with the facts it
    /// states, sorted by id. `None` before a successful fetch.
    #[cfg(feature = "agent-runtime")]
    pub(crate) fn catalog(&self) -> Option<Vec<(String, CatalogEntry)>> {
        let guard = self.ids.read().ok()?;
        let mut entries: Vec<(String, CatalogEntry)> = guard
            .as_ref()?
            .iter()
            .map(|(id, entry)| (id.clone(), entry.clone()))
            .collect();
        entries.sort_by(|a, b| a.0.cmp(&b.0));
        Some(entries)
    }

    /// Push an agent's `context_window` to what the catalog states for its
    /// model. The catalog wins in both directions: an understated config
    /// wastes context the provider serves (the shrink-guard clamps output
    /// against the stated window), an overstated one ships requests the
    /// provider rejects. Returns `true` when the config was changed; a probe
    /// with no verdict leaves the config untouched (fail-open).
    #[cfg(feature = "agent-runtime")]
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

/// The longest model id kept.
const MAX_ID_CHARS: usize = 200;

/// Whether `id` can name a model: neither empty nor over [`MAX_ID_CHARS`],
/// with no space and no control character.
pub(crate) fn is_model_id(id: &str) -> bool {
    let odd = |c: char| c.is_whitespace() || c.is_control();
    (1..=MAX_ID_CHARS).contains(&id.chars().count()) && !id.contains(odd)
}

/// Extract `data[].id` → [`CatalogEntry`] from an OpenAI-compatible
/// `/models` response. An id that is empty, over [`MAX_ID_CHARS`] or holds a
/// space or a control character is left out.
///
/// Context and prices are read from the fields `list` names,
/// the prices in USD per token there and stored
/// per million tokens. A negative price (OpenRouter's `-1` for a router
/// whose price varies) is no price.
///
/// The retirement date is read from `expiration_date` (OpenRouter,
/// `YYYY-MM-DD`), `retires_at` or `retires` (Requesty, ISO 8601 date-time and
/// seconds) or
/// `shutdown_date` (OpenAI); only the date part is kept.
pub(crate) fn parse_catalog_ids(
    catalog: &Value,
    list: &ModelList,
) -> Result<HashMap<String, CatalogEntry>, KeyFault> {
    let entries = catalog
        .get("data")
        .and_then(|data| data.as_array())
        .ok_or(KeyFault::Unreachable)?;
    Ok(entries
        .iter()
        .filter_map(|model| {
            let id = model.get("id").and_then(|id| id.as_str())?.trim();
            if !is_model_id(id) {
                return None;
            }
            let retires_on = ["expiration_date", "retires_at", "retires", "shutdown_date"]
                .iter()
                .find_map(|k| model.get(k).and_then(catalog_date));
            Some((
                id.to_string(),
                CatalogEntry {
                    context_length: stated(model, &list.context, |v| v.as_i64()),
                    input_price_per_mtok: stated(model, &list.input_price, price_per_mtok),
                    output_price_per_mtok: stated(model, &list.output_price, price_per_mtok),
                    retires_on,
                    modalities: modalities(model, list),
                    takes_chat: takes_chat(model, list),
                },
            ))
        })
        .collect())
}

fn modalities(model: &Value, list: &ModelList) -> Option<Modalities> {
    let side = |fields: &[String], pick: fn(Modalities) -> Vec<String>| {
        stated(model, fields, |value| match value.as_array() {
            Some(all) => Some(
                all.iter()
                    .filter_map(|m| m.as_str().map(String::from))
                    .collect(),
            ),
            None => Modalities::read(value.as_str()?).map(pick),
        })
    };
    let flagged = |flags: &BTreeMap<String, String>| {
        let said = |(kind, field): (&String, &String)| {
            Some((kind.clone(), model.pointer(field)?.as_bool()?))
        };
        let said: Vec<(String, bool)> = flags.iter().filter_map(said).collect();
        let yes = said.iter().filter(|(_, yes)| *yes);
        (!said.is_empty()).then(|| yes.map(|(kind, _)| kind.clone()).collect::<Vec<_>>())
    };
    let takes = side(&list.inputs, |both| both.input).or_else(|| {
        let mut said = flagged(&list.input_flags)?;
        said.insert(0, "text".into());
        Some(said)
    });
    let gives = side(&list.outputs, |both| both.output).or_else(|| {
        let mut said = flagged(&list.output_flags)?;
        if said.is_empty() {
            // A no to each of them is a statement too.
            said.push("other".into());
        }
        Some(said)
    });
    (takes.is_some() || gives.is_some()).then(|| Modalities {
        input: takes.unwrap_or_default(),
        output: gives.unwrap_or_default(),
    })
}

/// Whether a chat is among the calls that `list` states a model takes.
fn takes_chat(model: &Value, list: &ModelList) -> Option<bool> {
    stated(model, &list.calls, |calls| {
        let calls: Vec<&str> = calls.as_array()?.iter().filter_map(Value::as_str).collect();
        let chat = calls.iter().any(|call| call.ends_with("/chat/completions"));
        (!calls.is_empty()).then_some(chat)
    })
}

/// A per-token USD price, as a JSON number or numeric string, in USD per
/// million tokens. Rounded to nine decimals so a published per-million
/// price such as `3.0` reads back as `3.0`, not the binary product of
/// `3e-06 × 1e6`.
fn price_per_mtok(value: &serde_json::Value) -> Option<f64> {
    let per_token = match value {
        serde_json::Value::Number(n) => n.as_f64()?,
        serde_json::Value::String(s) => s.trim().parse::<f64>().ok()?,
        _ => return None,
    };
    if !per_token.is_finite() || per_token < 0.0 {
        return None;
    }
    Some((per_token * 1e15).round() / 1e9)
}

/// The date a catalog date or date-time names: its leading `YYYY-MM-DD`, or
/// the UTC day of a time in seconds.
fn catalog_date(stated: &Value) -> Option<chrono::NaiveDate> {
    if let Some(seconds) = stated.as_i64() {
        let time = chrono::DateTime::from_timestamp(seconds, 0)?;
        return (seconds > 0).then_some(time.date_naive());
    }
    chrono::NaiveDate::parse_from_str(stated.as_str()?.get(..10)?, "%Y-%m-%d").ok()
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

    fn parse_catalog_ids(body: &str) -> Result<HashMap<String, CatalogEntry>, KeyFault> {
        let page = serde_json::from_str(body).unwrap_or_default();
        super::parse_catalog_ids(&page, &ModelList::default())
    }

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

    /// USD per million tokens the catalog fixtures below state, written
    /// per token in the fixtures as the catalogs publish them.
    const ROUTER_IN_MTOK: f64 = 0.97;
    const ROUTER_OUT_MTOK: f64 = 3.04;
    const REQUESTY_IN_MTOK: f64 = 3.0;
    const REQUESTY_OUT_MTOK: f64 = 15.0;

    /// OpenRouter: `pricing.prompt` and `pricing.completion` are strings in
    /// USD per token, `expiration_date` is `YYYY-MM-DD` or null. Its auto
    /// router states `-1`, which is no price.
    const OPENROUTER_CATALOG: &str = r#"{"data":[
        {"id":"z-ai/glm-5.2","context_length":202752,
         "pricing":{"prompt":"0.00000097","completion":"0.00000304"},
         "top_provider":{"context_length":202752,"is_moderated":false},
         "expiration_date":"2027-01-31"},
        {"id":"openrouter/auto","pricing":{"prompt":"-1","completion":"-1"},
         "expiration_date":null}
    ]}"#;

    /// Requesty: top-level `input_price` and `output_price` are numbers in
    /// USD per token, `retires_at` is an ISO 8601 date-time or null. The
    /// tiered `pricing` array and `geolocation` are not read.
    const REQUESTY_CATALOG: &str = r#"{"object":"list","data":[
        {"id":"vertex/claude-sonnet-5@eu","object":"model",
         "input_price":3e-06,"output_price":1.5e-05,
         "pricing":[{"prompt_tokens_threshold":0,"input_price":3e-06,"output_price":1.5e-05}],
         "context_window":200000,"geolocation":"eu",
         "retires_at":"2027-03-01T00:00:00Z"},
        {"id":"deepinfra/tiered-only",
         "pricing":[{"prompt_tokens_threshold":0,"input_price":1.4e-07,"output_price":2.8e-07}],
         "context_window":1048576,"retires_at":null}
    ]}"#;

    /// The OpenAI API: no price and no context; `shutdown_date` when one is
    /// announced.
    const OPENAI_CATALOG: &str = r#"{"object":"list","data":[
        {"id":"gpt-5.5","object":"model","created":1,"owned_by":"openai",
         "shutdown_date":"2027-06-30"},
        {"id":"gpt-5-mini","object":"model","created":1,"owned_by":"openai"}
    ]}"#;

    fn entry(body: &str, id: &str) -> CatalogEntry {
        parse_catalog_ids(body)
            .unwrap()
            .remove(id)
            .unwrap_or_else(|| panic!("{id} must be in the catalog"))
    }

    fn date(y: i32, m: u32, d: u32) -> Option<chrono::NaiveDate> {
        chrono::NaiveDate::from_ymd_opt(y, m, d)
    }

    #[test]
    fn an_openrouter_entry_reads_price_per_mtok_and_expiration() {
        let glm = entry(OPENROUTER_CATALOG, "z-ai/glm-5.2");
        assert_eq!(glm.input_price_per_mtok, Some(ROUTER_IN_MTOK));
        assert_eq!(glm.output_price_per_mtok, Some(ROUTER_OUT_MTOK));
        assert_eq!(glm.retires_on, date(2027, 1, 31));
        assert_eq!(glm.context_length, Some(202_752));
    }

    #[test]
    fn a_negative_catalog_price_is_no_price() {
        let auto = entry(OPENROUTER_CATALOG, "openrouter/auto");
        assert_eq!(auto.input_price_per_mtok, None);
        assert_eq!(auto.output_price_per_mtok, None);
        assert_eq!(auto.retires_on, None);
    }

    #[test]
    fn a_requesty_entry_reads_top_level_price_and_retirement() {
        let sonnet = entry(REQUESTY_CATALOG, "vertex/claude-sonnet-5@eu");
        assert_eq!(sonnet.input_price_per_mtok, Some(REQUESTY_IN_MTOK));
        assert_eq!(sonnet.output_price_per_mtok, Some(REQUESTY_OUT_MTOK));
        assert_eq!(sonnet.retires_on, date(2027, 3, 1));
        assert_eq!(sonnet.context_length, Some(200_000));
    }

    /// The tier array's meaning is not documented, so only the top-level
    /// price is read.
    #[test]
    fn a_requesty_entry_with_only_tiered_pricing_has_no_price() {
        let tiered = entry(REQUESTY_CATALOG, "deepinfra/tiered-only");
        assert_eq!(tiered.input_price_per_mtok, None);
        assert_eq!(tiered.output_price_per_mtok, None);
        assert_eq!(tiered.retires_on, None);
        assert_eq!(tiered.context_length, Some(1_048_576));
    }

    #[test]
    fn an_openai_entry_reads_its_shutdown_date_and_no_price() {
        let announced = entry(OPENAI_CATALOG, "gpt-5.5");
        assert_eq!(announced.retires_on, date(2027, 6, 30));
        assert_eq!(announced.input_price_per_mtok, None);
        let plain = entry(OPENAI_CATALOG, "gpt-5-mini");
        assert_eq!(plain, CatalogEntry::default());
    }

    /// A price shape this probe does not know (here `pricing.input`) and a
    /// date it cannot read leave the facts unknown, as before.
    #[test]
    fn unknown_price_shapes_and_unreadable_dates_stay_unknown() {
        let body = r#"{"data":[
            {"id":"m","pricing":{"input":0.9,"output":0.9},"expiration_date":"soon"},
            {"id":"n","pricing":{"prompt":"free","completion":null},"retires_at":true}
        ]}"#;
        assert_eq!(entry(body, "m"), CatalogEntry::default());
        assert_eq!(entry(body, "n"), CatalogEntry::default());
    }

    #[tokio::test]
    async fn the_catalog_lists_each_entry_with_its_facts() {
        let (_server, url) = serve(200, OPENROUTER_CATALOG).await;
        let probe = ModelAvailability::new(url, PROVIDER.to_string(), None);
        probe.refresh().await.unwrap();
        let catalog = probe.catalog().unwrap();
        let ids: Vec<&str> = catalog.iter().map(|(id, _)| id.as_str()).collect();
        assert_eq!(ids, ["openrouter/auto", "z-ai/glm-5.2"]);
        assert_eq!(catalog[1].1, entry(OPENROUTER_CATALOG, "z-ai/glm-5.2"));
    }
}
