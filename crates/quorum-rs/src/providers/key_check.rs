//! Checks a key with its provider and lists the models it reaches, as the
//! provider's record says.
//!
//! What a provider writes in a refusal may quote the key, so no error and no
//! log line holds it: a [`KeyFault`] is all that is told.

use std::collections::HashMap;
use std::time::Duration;

use reqwest::header::HeaderValue;
use reqwest::{Method, RequestBuilder, Response};
use serde_json::Value;

use super::ModelOffer;
use super::model_availability::{CatalogEntry, parse_catalog_ids};
use super::records::{Pages, ProviderRecord};

/// Models asked for per page of a list that comes in pages.
const PAGE_SIZE: &str = "1000";

/// Why a key is not known to work.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum KeyFault {
    /// `429`.
    #[error("the provider limits the key for now")]
    Limited,
    /// `401`, `403`, or a key no request can carry.
    #[error("the provider refuses the key")]
    Refused,
    /// `402`.
    #[error("the account behind the key is out of credit")]
    OutOfCredit,
    /// No answer within the bounds, or one that says nothing of the key.
    #[error("the provider does not answer as expected")]
    Unreachable,
}

/// The most that is read from a provider; one that sends more is unreachable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Bounds {
    /// Bytes of a whole model list.
    pub bytes: usize,
    /// Pages of a model list.
    pub pages: usize,
    /// Time for all calls together.
    pub time: Duration,
}

impl Default for Bounds {
    fn default() -> Self {
        Self {
            bytes: 8 << 20,
            pages: 20,
            time: Duration::from_secs(30),
        }
    }
}

/// A key and how to ask its provider.
pub struct KeyCheck<'a> {
    pub record: &'a ProviderRecord,
    /// Blank for a provider that takes none.
    pub key: &'a str,
    pub bounds: Bounds,
    /// Starts a request to a URL on the caller's HTTP client, or refuses the
    /// URL. The client follows no redirect: one could carry the key away.
    pub start: &'a (dyn Fn(Method, &str) -> Option<RequestBuilder> + Sync),
}

impl KeyCheck<'_> {
    /// The models of a key that works, by id, or what is wrong with it.
    ///
    /// The provider's model list tells, or the call its record names.
    pub async fn check(&self) -> Result<Vec<ModelOffer>, KeyFault> {
        self.in_time(async {
            if self.key.trim().is_empty() {
                return Err(KeyFault::Refused);
            }
            if let Some(path) = &self.record.key_check {
                self.send(Method::GET, path, |r| r).await?;
            }
            Ok(ModelOffer::of_catalog(self.pages().await?))
        })
        .await
    }

    /// The entries of the provider's model list. A list that is open to
    /// anyone says nothing of the key.
    pub(crate) async fn catalog(&self) -> Result<HashMap<String, CatalogEntry>, KeyFault> {
        self.in_time(self.pages()).await
    }

    async fn in_time<T>(
        &self,
        calls: impl Future<Output = Result<T, KeyFault>>,
    ) -> Result<T, KeyFault> {
        let timed = tokio::time::timeout(self.bounds.time, calls).await;
        timed.unwrap_or(Err(KeyFault::Unreachable))
    }

    async fn pages(&self) -> Result<HashMap<String, CatalogEntry>, KeyFault> {
        let list = &self.record.models;
        let mut found = HashMap::new();
        let mut bytes_left = self.bounds.bytes;
        let mut query = Vec::new();
        if list.pages == Pages::AfterId {
            query.push(("limit", PAGE_SIZE.to_string()));
        }
        for _ in 0..self.bounds.pages {
            let mut answer = self
                .send(Method::GET, &list.path, |r| r.query(&query))
                .await?;
            let mut body = Vec::new();
            while let Some(part) = answer.chunk().await.map_err(|_| KeyFault::Unreachable)? {
                let left = bytes_left.checked_sub(part.len());
                bytes_left = left.ok_or(KeyFault::Unreachable)?;
                body.extend_from_slice(&part);
            }
            let page: Value = serde_json::from_slice(&body).unwrap_or_default();
            found.extend(parse_catalog_ids(&page, list)?);
            if list.pages == Pages::One || page["has_more"] != true {
                return Ok(found);
            }
            let last = page["last_id"].as_str().ok_or(KeyFault::Unreachable)?;
            query.truncate(1);
            query.push(("after_id", last.to_string()));
        }
        Err(KeyFault::Unreachable)
    }

    async fn send(
        &self,
        method: Method,
        path: &str,
        fill: impl FnOnce(RequestBuilder) -> RequestBuilder,
    ) -> Result<Response, KeyFault> {
        let provider = &self.record.name;
        let url = format!("{}{path}", self.record.base_url);
        let mut request = (self.start)(method, &url).ok_or(KeyFault::Unreachable)?;
        let key = self.key.trim();
        if !key.is_empty() {
            let sent = &self.record.key;
            let text = sent.scheme.as_ref().map(|s| format!("{s} {key}"));
            let mut value = HeaderValue::from_str(text.as_deref().unwrap_or(key))
                .map_err(|_| KeyFault::Refused)?;
            value.set_sensitive(true);
            request = request.header(&sent.header, value);
        }
        for (name, value) in &self.record.headers {
            request = request.header(name, value);
        }
        let answer = fill(request).send().await.map_err(|e| {
            tracing::warn!(%provider, timeout = e.is_timeout(), "the provider did not answer");
            KeyFault::Unreachable
        })?;
        let status = answer.status().as_u16();
        let fault = match status {
            200..=299 => return Ok(answer),
            401 | 403 => KeyFault::Refused,
            402 => KeyFault::OutOfCredit,
            429 => KeyFault::Limited,
            _ => KeyFault::Unreachable,
        };
        tracing::warn!(%provider, status, "the provider refused a call");
        Err(fault)
    }
}
