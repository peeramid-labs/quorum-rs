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

/// Anthropic's default cache lifetime. Every read of the entry renews it.
///
/// <https://platform.claude.com/docs/en/build-with-claude/prompt-caching>
pub const ANTHROPIC_LIFETIME: &str = "5m";

/// The longer lifetime Anthropic sells, asked for by `cache_control.ttl`.
pub const ANTHROPIC_LONG_LIFETIME: &str = "1h";

/// How long OpenAI and Azure OpenAI keep an unused prefix in memory, the
/// upper end of "The system typically clears caches within 5 to 10 minutes of
/// inactivity and always removes them within one hour of the cache's last
/// use."
/// <https://learn.microsoft.com/en-us/azure/foundry/openai/how-to/prompt-caching>,
/// <https://developers.openai.com/api/docs/guides/prompt-caching>
pub const OPENAI_LIFETIME: &str = "10m";

/// A lower bound: sference documents no cache lifetime.
///
/// On 2026-12-25 it read a prefix 335 s after the request that last used
/// the prefix.
pub const SFERENCE_LIFETIME_LOWER_BOUND: &str = "335s";

/// A lower bound, measured: Nebius states "How long a prefix stays cached
/// isn't guaranteed"
/// (<https://docs.tokenfactory.nebius.com/cached-tokens.md>), and on
/// 2026-12-25 it still read a prefix 332 s after the request that last used
/// it.
pub const NEBIUS_LIFETIME_LOWER_BOUND: &str = "332s";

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
            return Self::requesty(model);
        }
        Self::default()
    }

    /// Requesty caches on every upstream without a marker. Its documentation
    /// says `auto_cache: true` "instructs the router to add cache breakpoints
    /// to the largest content blocks" and leaves the default of a plain API
    /// request unstated (<https://docs.requesty.ai/features/auto-caching>).
    /// Measured on 2026-12-25 on Requesty EU, a Claude route read 73% of a
    /// tool loop from cache with no marker, and the marker added about 26,000
    /// tokens of billed cache writes, so the request carries none. The
    /// lifetime is the upstream's, named by the model id's first segment.
    ///
    /// On the Claude route a request that changes `tool_choice`, as the
    /// forced-submission step does, read nothing from cache. Nebius bills a
    /// cached read at the full input rate.
    fn requesty(model: &str) -> Self {
        let upstream = model.split('/').next().unwrap_or_default();
        let lifetime = match upstream {
            "azure" | "openai" => Some(OPENAI_LIFETIME),
            "sference" => Some(SFERENCE_LIFETIME_LOWER_BOUND),
            "nebius" => Some(NEBIUS_LIFETIME_LOWER_BOUND),
            _ if model.contains("claude") => Some(ANTHROPIC_LIFETIME),
            _ => None,
        };
        Self {
            lifetimes: lifetime.into_iter().collect(),
            read_price_share: (upstream == "nebius").then_some(1.0),
            ..Default::default()
        }
    }

    fn openrouter(model: &str) -> Self {
        let session_field = Some("session_id");
        if model.starts_with("anthropic/") {
            return Self {
                breakpoint: CacheBreakpoint::RouterOnRequest,
                marker: Some(json!({"cache_control": {"type": "ephemeral"}})),
                lifetimes: vec![ANTHROPIC_LIFETIME, ANTHROPIC_LONG_LIFETIME],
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

    /// The cache lifetime a request gets, in seconds: `configured` when the
    /// route offers it, else the route's default, else
    /// [`DEFAULT_CACHE_LIFETIME_SECS`].
    ///
    /// [`DEFAULT_CACHE_LIFETIME_SECS`]: crate::providers::cache_tracker::DEFAULT_CACHE_LIFETIME_SECS
    pub fn lifetime_secs(&self, configured: Option<&str>) -> u64 {
        self.lifetime(configured)
            .and_then(lifetime_in_secs)
            .unwrap_or(crate::providers::cache_tracker::DEFAULT_CACHE_LIFETIME_SECS)
    }

    /// The route's lifetime for `configured` and its shortest cached prefix.
    pub fn limits(&self, configured: Option<&str>) -> crate::providers::cache_tracker::RouteLimits {
        crate::providers::cache_tracker::RouteLimits {
            lifetime_secs: self.lifetime_secs(configured),
            min_tokens: self
                .min_cacheable_tokens
                .unwrap_or(crate::providers::cache_tracker::DEFAULT_MIN_CACHEABLE_TOKENS),
        }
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

/// `5m`, `1h`, `30s` in seconds.
fn lifetime_in_secs(lifetime: &str) -> Option<u64> {
    let (number, unit) = lifetime.split_at(lifetime.len().checked_sub(1)?);
    let number: u64 = number.parse().ok()?;
    match unit {
        "s" => Some(number),
        "m" => Some(number * 60),
        "h" => Some(number * 3600),
        _ => None,
    }
}

#[cfg(test)]
mod tests;
