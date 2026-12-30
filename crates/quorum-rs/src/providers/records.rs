//! What is known of a provider, as data: its address, how it takes a key,
//! how it lists its models and how many requests it is sent. The SDK ships
//! one as an example, `src/providers/records/shipped.yml`
//! ([`ProviderRecords::shipped`]); a user's own file has the same format.

use std::collections::BTreeMap;
use std::sync::LazyLock;

use reqwest::RequestBuilder;
use reqwest::header::{HeaderValue, InvalidHeaderValue};
use serde::Deserialize;
use serde_json::Value;

use crate::own_keys::Limits;

/// One provider. A region with an address of its own is a record of its own.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ProviderRecord {
    /// The id it is looked up by.
    pub name: String,
    /// The base URL of its OpenAI-compatible API, with no `/` at the end.
    pub base_url: String,
    /// The header a key is sent in; `Authorization: Bearer <key>` when unset.
    pub key: KeyHeader,
    /// Headers every request carries besides the key.
    pub headers: BTreeMap<String, String>,
    /// The path whose `GET` refuses a bad key, where the model list answers
    /// without one; `None` is the model list.
    pub key_check: Option<String>,
    pub models: ModelList,
    pub limits: RequestLimits,
    /// The request dialect: the `engine` of a fleet's provider entry.
    pub engine: Option<String>,
}

/// `<header>: <scheme> <key>`, or the key alone when no scheme is stated.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct KeyHeader {
    pub header: String,
    #[serde(default)]
    pub scheme: Option<String>,
}

impl Default for KeyHeader {
    fn default() -> Self {
        Self {
            header: "Authorization".into(),
            scheme: Some("Bearer".into()),
        }
    }
}

/// A model list in OpenAI's form, `{"data": [{"id": …}, …]}`. Each fact is
/// read from the first of its fields, JSON pointers into an entry, that
/// states it; the default names the fields of every known shape.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ModelList {
    /// The list's path under the base URL.
    pub path: String,
    pub pages: Pages,
    /// Context window in tokens.
    pub context: Vec<String>,
    /// USD per prompt token.
    pub input_price: Vec<String>,
    /// USD per completion token.
    pub output_price: Vec<String>,
    /// What a model takes in: modalities or `<in>-><out>`.
    pub inputs: Vec<String>,
    /// What a model answers with: modalities or `<in>-><out>`.
    pub outputs: Vec<String>,
    /// By modality, the field that says yes or no to it, for a list that
    /// states no `inputs`. Such a model takes text besides.
    pub input_flags: BTreeMap<String, String>,
    /// The same for a list that states no `outputs`.
    pub output_flags: BTreeMap<String, String>,
    /// The paths a model is called on.
    pub calls: Vec<String>,
}

impl Default for ModelList {
    fn default() -> Self {
        let fields = |pointers: &str| pointers.split(' ').map(Into::into).collect();
        let flags = |of: &[(&str, &str)]| {
            of.iter()
                .map(|(k, f)| (k.to_string(), f.to_string()))
                .collect()
        };
        Self {
            path: "/models".into(),
            pages: Pages::default(),
            context: fields(
                "/context_length /max_context_length /context_window /max_input_tokens \
                 /top_provider/context_length",
            ),
            input_price: fields("/pricing/prompt /input_price"),
            output_price: fields("/pricing/completion /output_price"),
            inputs: fields(
                "/architecture/input_modalities /input_modalities /modalities/input \
                 /architecture/modality",
            ),
            outputs: fields(
                "/architecture/output_modalities /output_modalities /modalities/output \
                 /architecture/modality",
            ),
            input_flags: flags(&[("image", "/supports_vision"), ("audio", "/supports_audio")]),
            output_flags: flags(&[
                ("text", "/supports_output_text"),
                ("image", "/supports_image_generation"),
                ("decisions", "/supports_output_questions"),
            ]),
            calls: fields("/endpoints /supported_endpoints"),
        }
    }
}

/// The first of `fields` in a list's `entry` that `read` can read.
pub(crate) fn stated<T>(
    entry: &Value,
    fields: &[String],
    read: impl Fn(&Value) -> Option<T>,
) -> Option<T> {
    fields.iter().find_map(|f| entry.pointer(f).and_then(&read))
}

/// How a model list comes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Pages {
    /// Whole, in one answer.
    #[default]
    One,
    /// In pages asked with `limit` (at most 1000) and `after_id`, the last
    /// page's `last_id`, while `has_more` is true.
    AfterId,
}

/// The most requests a provider is sent; `None` is no limit. A record that
/// states neither leaves a customer's key [`RequestLimits::CAREFUL`].
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RequestLimits {
    /// Requests in flight.
    pub concurrency: Option<usize>,
    /// Requests per second.
    pub qps: Option<f64>,
}

impl RequestLimits {
    /// For a key whose provider states no limit: a council's seats at once,
    /// and no more in a minute than the fifty some providers give a new
    /// account.
    pub const CAREFUL: Self = Self {
        concurrency: Some(8),
        qps: Some(0.8),
    };
}

impl ProviderRecord {
    /// The limits of an operator on this provider: each the operator's `own`,
    /// else the record's. Zero counts as none stated.
    pub fn limits_with(&self, own: &Limits) -> RequestLimits {
        let whole = |limit: &usize| *limit > 0;
        let rate = |limit: &f64| limit.is_finite() && *limit > 0.0;
        let mut stated = RequestLimits {
            concurrency: self.limits.concurrency.filter(whole),
            qps: self.limits.qps.filter(rate),
        };
        if stated == RequestLimits::default() {
            stated = RequestLimits::CAREFUL;
        }
        RequestLimits {
            concurrency: own.concurrency.filter(whole).or(stated.concurrency),
            qps: own.qps.filter(rate).or(stated.qps),
        }
    }

    /// The plain record of an address a person types: OpenAI-compatible, the
    /// key as a bearer, the models at `/models`, no limit stated.
    pub fn custom(base_url: &str) -> Self {
        Self {
            name: "custom".into(),
            base_url: base_url.trim_end_matches('/').into(),
            ..Default::default()
        }
    }

    /// `request` with `key` in the header it is sent in, a blank one left
    /// out, and the headers beside it. Fails on a key no header can hold.
    pub(crate) fn keyed(
        &self,
        mut request: RequestBuilder,
        key: &str,
    ) -> Result<RequestBuilder, InvalidHeaderValue> {
        let key = key.trim();
        if !key.is_empty() {
            let text = self.key.scheme.as_ref().map(|s| format!("{s} {key}"));
            let mut value = HeaderValue::from_str(text.as_deref().unwrap_or(key))?;
            value.set_sensitive(true);
            request = request.header(&self.key.header, value);
        }
        let headers = self.headers.iter();
        Ok(headers.fold(request, |request, (name, value)| {
            request.header(name, value)
        }))
    }
}

/// Provider records read from data, each name once.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(try_from = "Vec<ProviderRecord>")]
pub struct ProviderRecords(BTreeMap<String, ProviderRecord>);

impl TryFrom<Vec<ProviderRecord>> for ProviderRecords {
    type Error = String;

    fn try_from(records: Vec<ProviderRecord>) -> Result<Self, String> {
        let mut by_name = BTreeMap::new();
        for record in records {
            let name = record.name.clone();
            if name.is_empty() || record.base_url.is_empty() || record.base_url.ends_with('/') {
                return Err("a record needs `name` and `base_url`, without a final `/`".into());
            }
            if by_name.insert(name.clone(), record).is_some() {
                return Err(format!("two provider records are named `{name}`"));
            }
        }
        Ok(Self(by_name))
    }
}

/// Reads the text of a records' file, in the format of the shipped one.
impl std::str::FromStr for ProviderRecords {
    type Err = serde_yaml::Error;

    fn from_str(yaml: &str) -> Result<Self, Self::Err> {
        serde_yaml::from_str(yaml)
    }
}

static SHIPPED: LazyLock<ProviderRecords> = LazyLock::new(|| {
    include_str!("records/shipped.yml")
        .parse()
        .expect("the shipped provider records are valid record data")
});

impl ProviderRecords {
    /// The records the SDK ships, read from `records/shipped.yml`.
    pub fn shipped() -> &'static Self {
        &SHIPPED
    }

    /// Every record, by name.
    pub fn iter(&self) -> impl Iterator<Item = &ProviderRecord> {
        self.0.values()
    }

    /// The record named `name`.
    pub fn get(&self, name: &str) -> Option<&ProviderRecord> {
        self.0.get(name)
    }

    /// These records with `own` added; one of the same name is replaced.
    pub fn with(mut self, own: Self) -> Self {
        self.0.extend(own.0);
        self
    }
}

#[cfg(test)]
mod tests;
