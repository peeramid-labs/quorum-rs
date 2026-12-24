//! How a route caches a prompt prefix, as data.
//!
//! A provider bills input it has read before at a lower rate when a request
//! starts with the same tokens as an earlier one. Routes differ in who decides
//! what is cached, what the request must carry to ask for it, how long an
//! entry lives and what a read and a write cost. [`CacheRules`] holds those
//! facts for one route; [`CacheRules::for_route`] knows the routes seats use,
//! and every other route gets the default: the provider caches by itself and
//! the request carries nothing.

use serde_json::{Value, json};

/// Who places the cache breakpoint on a route.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum CacheBreakpoint {
    /// The provider caches the longest repeated prefix by itself.
    #[default]
    Provider,
    /// The route places breakpoints when the request asks it to.
    RouterOnRequest,
    /// The client marks each block it wants cached.
    ClientPerBlock,
}

/// The caching facts of one route.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct CacheRules {
    /// Who places the cache breakpoint.
    pub breakpoint: CacheBreakpoint,
    /// Top-level fields a request carries to ask the route for caching.
    pub marker: Option<Value>,
    /// The cache lifetimes the route offers, its default first.
    pub lifetimes: Vec<&'static str>,
    /// The fewest prompt tokens the route caches, when it states one.
    pub min_cacheable_tokens: Option<u32>,
    /// 1.25 is a write billed at a quarter above plain input.
    pub write_price_share: Option<f64>,
    /// 0.1 is a read billed at a tenth of plain input.
    pub read_price_share: Option<f64>,
    /// Whether a cache read starts the entry's lifetime again, when the route
    /// states it.
    pub read_renews_lifetime: Option<bool>,
    /// The request field that keeps one conversation on one upstream
    /// provider.
    pub session_field: Option<&'static str>,
}

impl CacheRules {
    /// The rules of the route at `base_url` for `model`.
    pub fn for_route(base_url: &str, model: &str) -> Self {
        let host = base_url
            .split("://")
            .nth(1)
            .unwrap_or(base_url)
            .split('/')
            .next()
            .unwrap_or_default();
        if host == "openrouter.ai" || host.ends_with(".openrouter.ai") {
            return Self::openrouter(model);
        }
        if host == "requesty.ai" || host.ends_with(".requesty.ai") {
            return Self {
                breakpoint: CacheBreakpoint::RouterOnRequest,
                marker: Some(json!({"requesty": {"auto_cache": true}})),
                lifetimes: vec!["5m"],
                ..Default::default()
            };
        }
        Self::default()
    }

    fn openrouter(model: &str) -> Self {
        let session_field = Some("session_id");
        if model.starts_with("anthropic/") {
            return Self {
                breakpoint: CacheBreakpoint::RouterOnRequest,
                marker: Some(json!({"cache_control": {"type": "ephemeral"}})),
                lifetimes: vec!["5m", "1h"],
                write_price_share: Some(1.25),
                read_price_share: Some(0.1),
                session_field,
                ..Default::default()
            };
        }
        Self {
            session_field,
            ..Default::default()
        }
    }

    /// The lifetime a request asks for: `configured` when the route offers
    /// it, else the route's default.
    pub fn lifetime<'a>(&'a self, configured: Option<&'a str>) -> Option<&'a str> {
        configured
            .filter(|l| self.lifetimes.contains(l))
            .or_else(|| self.lifetimes.first().copied())
    }

    /// Adds to a request body what this route needs to cache the prefix of
    /// a conversation that `session` names: the marker, with `lifetime` when
    /// it is not the route's default, and the session field.
    pub fn apply(&self, body: &mut Value, session: &str, lifetime: Option<&str>) {
        let Some(object) = body.as_object_mut() else {
            return;
        };
        if let Some(Value::Object(marker)) = &self.marker {
            for (key, value) in marker {
                object.insert(key.clone(), value.clone());
            }
            let chosen = self.lifetime(lifetime);
            if chosen != self.lifetimes.first().copied()
                && let Some(Value::Object(control)) = object.get_mut("cache_control")
                && let Some(ttl) = chosen
            {
                control.insert("ttl".to_string(), json!(ttl));
            }
        }
        if let Some(field) = self.session_field {
            object.insert(field.to_string(), json!(session));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_route_without_rules_caches_by_itself_and_adds_nothing() {
        let rules = CacheRules::for_route("https://inference.phala.com/v1", "openai/gpt-oss-120b");
        assert_eq!(rules, CacheRules::default());
        let mut body = json!({"model": "m"});
        rules.apply(&mut body, "s", None);
        assert_eq!(body, json!({"model": "m"}));
    }

    #[test]
    fn requesty_is_asked_to_place_breakpoints_and_gets_no_session_field() {
        for base in [
            "https://router.requesty.ai/v1",
            "https://router.eu.requesty.ai/v1",
        ] {
            let mut body = json!({"model": "m"});
            CacheRules::for_route(base, "anthropic/claude").apply(&mut body, "s", None);
            assert_eq!(body["requesty"], json!({"auto_cache": true}), "{base}");
            assert!(body.get("session_id").is_none());
            assert!(body.get("cache_control").is_none());
        }
    }

    #[test]
    fn openrouter_keeps_the_session_and_marks_only_models_that_need_it() {
        let mut body = json!({"model": "m"});
        CacheRules::for_route("https://openrouter.ai/api/v1", "qwen/qwen3.6-35b-a3b")
            .apply(&mut body, "s1", None);
        assert_eq!(body["session_id"], "s1");
        assert!(body.get("cache_control").is_none());

        let mut body = json!({"model": "m"});
        CacheRules::for_route("https://eu.openrouter.ai/api/v1", "anthropic/claude-sonnet")
            .apply(&mut body, "s1", None);
        assert_eq!(body["cache_control"], json!({"type": "ephemeral"}));
        assert_eq!(body["session_id"], "s1");
    }

    #[test]
    fn a_lifetime_the_route_offers_is_asked_for_and_another_is_not() {
        let rules = CacheRules::for_route("https://openrouter.ai/api/v1", "anthropic/claude");
        let mut long = json!({});
        rules.apply(&mut long, "s", Some(rules.lifetimes[1]));
        assert_eq!(long["cache_control"]["ttl"], rules.lifetimes[1]);
        let mut unknown = json!({});
        rules.apply(&mut unknown, "s", Some("9d"));
        assert!(unknown["cache_control"].get("ttl").is_none());
    }
}
