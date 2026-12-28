//! How a route caches a prompt prefix, as data.
//!
//! A provider bills input it has read before at a lower rate when a request
//! starts with the same tokens as an earlier one. Routes differ in who decides
//! what is cached, what the request must carry to ask for it, how long an
//! entry lives and what a read and a write cost. [`CacheRules`] holds those
//! facts for one route.
//!
//! A [`CacheRuleSource`] answers which rules a route has. [`CacheRuleSet`] is
//! the source read from rule data: the set the SDK ships is the file
//! `src/providers/cache_rules/shipped.yml`, embedded at build time
//! ([`CacheRuleSet::shipped`]), and a fleet's `cache_rules` block adds its
//! own. [`CacheRuleRegistry`] asks an ordered list of sources and the first
//! that covers a route decides; a route no source covers gets
//! [`CacheRules::default`]: the provider caches by itself and the request
//! carries nothing.

use std::collections::BTreeMap;
use std::sync::{Arc, LazyLock};

use serde::Deserialize;
use serde_json::{Value, json};

/// Who places the cache breakpoint on a route.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CacheBreakpoint {
    /// The provider caches the longest repeated prefix by itself.
    #[default]
    Provider,
    /// The route places breakpoints when the request asks it to.
    RouterOnRequest,
    /// The client marks each block it wants cached.
    ClientPerBlock,
    /// The route caches nothing.
    Unavailable,
}

/// Where a request carries a route's cache marker.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MarkerPlacement {
    #[default]
    Request,
    /// The marker's fields sit on every content block of every message that
    /// has content; a message whose content is text becomes one text block.
    /// Every request marks the same blocks of the messages it repeats, so a
    /// request still starts with the previous one, byte for byte.
    EachBlock,
    /// The marker's fields sit on the last content block of the stable
    /// opening, the messages through the first user message, and on the
    /// last content block of the request; each sits on the last message at
    /// or before that point that holds a block. Every message whose content
    /// is text becomes one text block, so a request repeats the previous
    /// one's blocks and only the previous request's last marker is gone.
    OpeningAndLastBlock,
}

/// The caching facts of one route. A field left `None` or empty is one the
/// route does not state.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CacheRules {
    /// Who places the cache breakpoint.
    pub breakpoint: CacheBreakpoint,
    /// The fields a request carries to ask the route for caching, a JSON
    /// object, placed where [`marker_on`](Self::marker_on) says.
    pub marker: Option<Value>,
    /// `request`, the default, `each_block` or `opening_and_last_block`:
    /// the body itself, every content block of every message, or the last
    /// block of the stable opening and of the request.
    pub marker_on: MarkerPlacement,
    /// The top-level request fields the route needs beside the marker,
    /// written into each request as they stand.
    pub body_fields: Option<Value>,
    /// The cache lifetimes the route offers, its default first, each a
    /// number followed by `s`, `m` or `h`.
    pub lifetimes: Vec<String>,
    /// The fewest prompt tokens the route caches.
    pub min_cacheable_tokens: Option<u32>,
    /// The price of a cache write as a share of plain input: 1.25 is a write
    /// billed at a quarter above plain input.
    pub write_price_share: Option<f64>,
    /// The price of a cache write as a share of plain input for each lifetime
    /// it names, one of [`lifetimes`](Self::lifetimes), in place of
    /// [`write_price_share`](Self::write_price_share): `{1h: 2.0}` is an
    /// hour's write billed at twice plain input.
    pub write_price_share_by_lifetime: BTreeMap<String, f64>,
    /// The price of a cache read as a share of plain input: 0.1 is a read
    /// billed at a tenth of plain input.
    pub read_price_share: Option<f64>,
    /// Whether a cache read starts the entry's lifetime again.
    pub read_renews_lifetime: Option<bool>,
    /// The request field that keeps one conversation on one upstream
    /// provider or cache.
    pub session_field: Option<String>,
}

impl CacheRules {
    /// The lifetime a request asks for: `configured` when the route offers
    /// it, else the route's default.
    pub fn lifetime<'a>(&'a self, configured: Option<&'a str>) -> Option<&'a str> {
        configured
            .filter(|l| self.lifetimes.iter().any(|offered| offered == l))
            .or_else(|| self.lifetimes.first().map(String::as_str))
    }

    /// The price of a cache write as a share of plain input, for a request
    /// that asks for `configured`: the share
    /// [`write_price_share_by_lifetime`](Self::write_price_share_by_lifetime)
    /// states for the lifetime the request gets, else
    /// [`write_price_share`](Self::write_price_share).
    pub fn write_price_share_at(&self, configured: Option<&str>) -> Option<f64> {
        self.lifetime(configured)
            .and_then(|lifetime| self.write_price_share_by_lifetime.get(lifetime).copied())
            .or(self.write_price_share)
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
    /// a conversation that `session` names: the marker where
    /// [`marker_on`](Self::marker_on) puts it, with `lifetime` as the
    /// marker's `ttl` when it is not the route's default, the route's
    /// [`body_fields`](Self::body_fields) and the session field.
    pub fn apply(&self, body: &mut Value, session: &str, lifetime: Option<&str>) {
        let Some(object) = body.as_object_mut() else {
            return;
        };
        if let Some(Value::Object(marker)) = &self.marker {
            let chosen = self.lifetime(lifetime);
            let ttl = chosen.filter(|_| chosen != self.lifetimes.first().map(String::as_str));
            let mut fields = marker.clone();
            for value in fields.values_mut() {
                if let (Some(ttl), Value::Object(options)) = (ttl, value) {
                    options.insert("ttl".to_string(), json!(ttl));
                }
            }
            match self.marker_on {
                MarkerPlacement::Request => object.extend(fields),
                MarkerPlacement::EachBlock => mark_each_block(object, &fields),
                MarkerPlacement::OpeningAndLastBlock => {
                    mark_opening_and_last_block(object, &fields)
                }
            }
        }
        if let Some(Value::Object(fields)) = &self.body_fields {
            object.extend(fields.clone());
        }
        if let Some(field) = &self.session_field {
            object.insert(field.clone(), json!(session));
        }
    }
}

/// A source of cache rules: given a route's base URL and a model, the rules
/// of that route, when the source covers it. Register one in front of the
/// shipped rules with
/// [`ProviderRegistry::register_cache_rules`](crate::providers::ProviderRegistry::register_cache_rules).
pub trait CacheRuleSource: Send + Sync + std::fmt::Debug {
    /// The rules of the route at `base_url` for `model`, or `None` when this
    /// source does not cover the route. A seat with no base URL, such as one
    /// that runs a CLI, passes its provider type as `base_url`.
    fn rules_for(&self, base_url: &str, model: &str) -> Option<CacheRules>;

    /// The rules of the route at `base_url` for `model`, or
    /// [`CacheRules::default`] when this source does not cover it.
    fn rules(&self, base_url: &str, model: &str) -> CacheRules {
        self.rules_for(base_url, model).unwrap_or_default()
    }
}

/// One entry of rule data: the routes it covers and their rules.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(try_from = "RawCacheRule")]
pub struct CacheRule {
    /// Patterns for the host of a route's base URL, or for the provider type
    /// of a seat with no base URL; `*` stands for any run of characters.
    pub hosts: Vec<String>,
    /// Patterns for the model id; an empty list covers every model.
    pub models: Vec<String>,
    /// The rules of the routes this entry covers.
    pub rules: CacheRules,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawCacheRule {
    hosts: Vec<String>,
    #[serde(default)]
    models: Vec<String>,
    #[serde(default)]
    rules: CacheRules,
}

impl TryFrom<RawCacheRule> for CacheRule {
    type Error = String;

    fn try_from(raw: RawCacheRule) -> Result<Self, String> {
        if raw.hosts.is_empty() || raw.hosts.iter().any(String::is_empty) {
            return Err("a cache rule needs `hosts`, a list of non-empty patterns".into());
        }
        if raw.models.iter().any(String::is_empty) {
            return Err("a cache rule's `models` holds an empty pattern".into());
        }
        let rules = &raw.rules;
        if let Some(bad) = rules
            .lifetimes
            .iter()
            .find(|l| lifetime_in_secs(l).is_none())
        {
            return Err(format!(
                "`lifetimes` holds `{bad}`; a lifetime is a number followed by `s`, `m` or `h`"
            ));
        }
        if rules.marker.as_ref().is_some_and(|m| !m.is_object()) {
            return Err("`marker` must be an object of request fields".into());
        }
        if rules.body_fields.as_ref().is_some_and(|f| !f.is_object()) {
            return Err("`body_fields` must be an object of request fields".into());
        }
        for (field, share) in [
            ("write_price_share", rules.write_price_share),
            ("read_price_share", rules.read_price_share),
        ] {
            if let Some(share) = share.filter(|s| !(s.is_finite() && *s >= 0.0)) {
                return Err(format!(
                    "`{field}` is {share}; a price share is a number of at least 0"
                ));
            }
        }
        for (lifetime, share) in &rules.write_price_share_by_lifetime {
            if !rules.lifetimes.contains(lifetime) {
                return Err(format!(
                    "`write_price_share_by_lifetime` names `{lifetime}`, a lifetime `lifetimes` does not offer"
                ));
            }
            if !(share.is_finite() && *share >= 0.0) {
                return Err(format!(
                    "`write_price_share_by_lifetime` gives `{lifetime}` a share of {share}; a price share is a number of at least 0"
                ));
            }
        }
        if rules.session_field.as_deref() == Some("") {
            return Err("`session_field` must name a request field".into());
        }
        Ok(Self {
            hosts: raw.hosts,
            models: raw.models,
            rules: raw.rules,
        })
    }
}

impl CacheRule {
    fn covers(&self, host: &str, model: &str) -> bool {
        self.hosts.iter().any(|p| glob(p, host))
            && (self.models.is_empty() || self.models.iter().any(|p| glob(p, model)))
    }
}

/// Cache rules read from data, consulted in order: the first entry that
/// covers a route decides.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(transparent)]
pub struct CacheRuleSet {
    /// The entries, in the order they are consulted.
    pub rules: Vec<CacheRule>,
}

static SHIPPED: LazyLock<Arc<CacheRuleSet>> = LazyLock::new(|| {
    Arc::new(
        serde_yaml::from_str(include_str!("cache_rules/shipped.yml"))
            .expect("the shipped cache rules are valid rule data"),
    )
});

impl CacheRuleSet {
    /// The rules the SDK ships, read from `cache_rules/shipped.yml`.
    pub fn shipped() -> Arc<Self> {
        Arc::clone(&SHIPPED)
    }
}

impl CacheRuleSource for CacheRuleSet {
    fn rules_for(&self, base_url: &str, model: &str) -> Option<CacheRules> {
        let host = host_of(base_url);
        self.rules
            .iter()
            .find(|rule| rule.covers(host, model))
            .map(|rule| rule.rules.clone())
    }
}

/// An ordered list of cache rule sources: the first that covers a route
/// decides.
#[derive(Debug, Clone)]
pub struct CacheRuleRegistry {
    sources: Vec<Arc<dyn CacheRuleSource>>,
}

impl CacheRuleRegistry {
    /// A registry that asks `sources` in order.
    pub fn new(sources: Vec<Arc<dyn CacheRuleSource>>) -> Self {
        Self { sources }
    }

    /// A registry of the shipped rules alone.
    pub fn shipped() -> Self {
        Self::new(vec![CacheRuleSet::shipped()])
    }
}

impl Default for CacheRuleRegistry {
    fn default() -> Self {
        Self::shipped()
    }
}

impl CacheRuleSource for CacheRuleRegistry {
    fn rules_for(&self, base_url: &str, model: &str) -> Option<CacheRules> {
        self.sources
            .iter()
            .find_map(|source| source.rules_for(base_url, model))
    }
}

/// Puts `fields` on every content block of every message in `body`. Text
/// content becomes one text block; a message with no content, or empty text,
/// is left as it is.
fn mark_each_block(
    body: &mut serde_json::Map<String, Value>,
    fields: &serde_json::Map<String, Value>,
) {
    let Some(Value::Array(messages)) = body.get_mut("messages") else {
        return;
    };
    for content in messages
        .iter_mut()
        .filter_map(|message| message.get_mut("content"))
    {
        text_as_block(content);
        // slop:allow naming_slop: `content` is the message field of that name
        if let Value::Array(content_blocks) = content {
            for content_block in content_blocks.iter_mut().filter_map(Value::as_object_mut) {
                content_block.extend(fields.clone());
            }
        }
    }
}

/// Puts `fields` on the last content block of the stable opening of `body`
/// and on the last content block of the request, each on the last message at
/// or before that point that holds a block. Text content becomes one text
/// block; a message with no content, or empty text, is left as it is.
fn mark_opening_and_last_block(
    body: &mut serde_json::Map<String, Value>,
    fields: &serde_json::Map<String, Value>,
) {
    let Some(Value::Array(messages)) = body.get_mut("messages") else {
        return;
    };
    for content in messages
        .iter_mut()
        .filter_map(|message| message.get_mut("content"))
    {
        text_as_block(content);
    }
    let opening = crate::providers::cache_tracker::opening_len(messages);
    for end in [opening, messages.len()] {
        if let Some(last_block) = messages[..end].iter_mut().rev().find_map(|message| {
            message
                .get_mut("content")?
                .as_array_mut()?
                .last_mut()?
                .as_object_mut()
        }) {
            last_block.extend(fields.clone());
        }
    }
}

fn text_as_block(content: &mut Value) {
    if let Some(message_text) = content.as_str().filter(|written| !written.is_empty()) {
        *content = json!([{"type": "text", "text": message_text}]);
    }
}

/// The host of `base_url`, or `base_url` itself when it names no scheme.
fn host_of(base_url: &str) -> &str {
    base_url
        .split("://")
        .nth(1)
        .unwrap_or(base_url)
        .split('/')
        .next()
        .unwrap_or_default()
}

/// Whether `text` matches `pattern`, where `*` stands for any run of
/// characters.
fn glob(pattern: &str, text: &str) -> bool {
    let mut parts = pattern.split('*');
    let first = parts.next().unwrap_or_default();
    let Some(mut rest) = text.strip_prefix(first) else {
        return false;
    };
    let mut middle: Vec<&str> = parts.collect();
    let Some(last) = middle.pop() else {
        return rest.is_empty();
    };
    for part in middle {
        let Some(at) = rest.find(part) else {
            return false;
        };
        rest = &rest[at + part.len()..];
    }
    rest.len() >= last.len() && rest.ends_with(last)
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
