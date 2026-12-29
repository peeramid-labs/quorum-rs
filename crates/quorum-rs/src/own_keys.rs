//! What the service that keeps customers' AI keys and the host that runs them
//! say to each other: an [`Entry`] per key in a bucket, a [`Report`] per key
//! back, and the names both travel under.
//!
//! In clear an entry states the key's id and generation. All else is sealed
//! with a secret the two sides share, and bound to both, so a body copied
//! under another id or generation does not open.
//!
//! An older side reads what a newer one wrote: it ignores a field it does not
//! know. A change it must not ignore takes a new [`VERSION`], which it refuses.

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use ring::aead::{Aad, CHACHA20_POLY1305, LessSafeKey, NONCE_LEN, Nonce, UnboundKey};
use ring::error::Unspecified;
use ring::rand::{SecureRandom as _, SystemRandom};
use serde::{Deserialize, Serialize};
use zeroize::{Zeroize as _, Zeroizing};

#[cfg(feature = "conformance")]
#[path = "../tests/support/own_keys_conformance.rs"]
pub mod conformance;

/// The KV bucket with one entry per key, under the key's id.
pub const BUCKET: &str = "node_ai_keys";

/// The host reports on a key under [`report_subject`].
pub const REPORTS: &str = "ai_keys.report";

/// The host connects with this `custom_inbox_prefix`: with the default one
/// the broker refuses it every answer.
pub const HOST_INBOX: &str = "_INBOX.agent-host";

/// The label both sides derive the secret of the seal under.
pub const LABEL_SEAL: &str = "keys/seal/v1";

/// The labels of customers' keys' operators start with this.
pub const LABEL_KEY_OPERATOR: &str = "keys/operator/";

/// The labels of providers' operators start with this.
pub const LABEL_PROVIDER_OPERATOR: &str = "providers/operator/";

/// The form of a sealed body, its first byte.
pub const VERSION: u8 = 1;

/// The subject of the reports on the key `key_id`, which is one token.
pub fn report_subject(key_id: &str) -> String {
    format!("{REPORTS}.{key_id}")
}

/// The label of the operator's secret of the key `key_id`.
pub fn key_operator(key_id: &str) -> String {
    format!("{LABEL_KEY_OPERATOR}{key_id}/v1")
}

/// The label of the operator's secret of `provider`.
pub fn provider_operator(provider: &str) -> String {
    format!("{LABEL_PROVIDER_OPERATOR}{provider}/v1")
}

/// A key's entry in the bucket, as JSON.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    pub key_id: String,
    /// Grows with every change of the key, its removal included.
    pub generation: u64,
    /// Base64 of [`VERSION`], a random nonce, and the [`Body`] as JSON under
    /// ChaCha20-Poly1305.
    pub sealed: String,
}

/// What an entry holds under its seal: the key, or the mark that it was
/// removed, on which its process stops.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Body {
    Held(Box<HeldKey>),
    Removed,
}

/// A key and what the host needs to run it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HeldKey {
    /// The account whose jobs alone it serves.
    pub owner: String,
    /// The operator's part of its agents' ids.
    pub operator: String,
    pub provider: Provider,
    /// The agents its owner added to the one it has for each model.
    #[serde(default)]
    pub agents: Vec<AddedAgent>,
    #[serde(default)]
    pub limits: Limits,
    pub key: Secret,
    /// Its operator's id and its agents' keys are derived from this.
    pub operator_secret: Secret,
    /// The operator's NATS `.creds`.
    pub credential: Secret,
}

/// Who answers the key's calls: the provider whose record has this name, or
/// the address its owner typed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Provider {
    Name(String),
    Address(String),
}

/// An agent on `model` with settings of its own; one left out is the model's
/// default.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AddedAgent {
    /// The agent's part of its id.
    pub name: String,
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<i32>,
}

/// The limits the key's owner set; `None` leaves the provider's.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Limits {
    /// Requests in flight.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub concurrency: Option<usize>,
    /// Requests per second.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub qps: Option<f64>,
}

/// A text that `Debug` does not show and that is wiped when dropped.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Secret(String);

impl Secret {
    /// Takes the text over; a copy the caller keeps is the caller's to wipe.
    pub fn new(secret: impl Into<String>) -> Self {
        Self(secret.into())
    }

    /// The text itself, for the call that needs it.
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Secret(..)")
    }
}

impl Drop for Secret {
    fn drop(&mut self) {
        self.0.zeroize();
    }
}

/// Why an entry was not sealed or opened. None of them quotes the body.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SealError {
    #[error("the entry could not be sealed")]
    Seal,
    #[error("the entry has form {0}, and this side reads form {VERSION}")]
    Version(u8),
    #[error("the entry does not open under this key id, generation and secret")]
    Open,
    #[error("the entry opened, and its body is not one this side reads")]
    Body,
}

impl Entry {
    /// Seals `body` with the 32 bytes derived under [`LABEL_SEAL`].
    pub fn seal(
        secret: &[u8; 32],
        key_id: &str,
        generation: u64,
        body: &Body,
    ) -> Result<Self, SealError> {
        let mut nonce = [0; NONCE_LEN];
        SystemRandom::new()
            .fill(&mut nonce)
            .map_err(|_| SealError::Seal)?;
        let mut text = Zeroizing::new(serde_json::to_vec(body).map_err(|_| SealError::Seal)?);
        let nonce_used = Nonce::assume_unique_for_key(nonce);
        let tag = cipher(secret)
            .and_then(|c| {
                c.seal_in_place_separate_tag(nonce_used, bound_to(key_id, generation), &mut text)
            })
            .map_err(|_| SealError::Seal)?;
        Ok(Self {
            key_id: key_id.to_string(),
            generation,
            sealed: STANDARD.encode([&[VERSION], &nonce[..], &text, tag.as_ref()].concat()),
        })
    }

    /// Opens the entry read from the bucket under `key_id`.
    pub fn open(&self, secret: &[u8; 32], key_id: &str) -> Result<Body, SealError> {
        let sealed = Zeroizing::new(STANDARD.decode(&self.sealed).map_err(|_| SealError::Open)?);
        let (&version, rest) = sealed.split_first().ok_or(SealError::Open)?;
        if version != VERSION {
            return Err(SealError::Version(version));
        }
        let (nonce, text) = rest
            .split_first_chunk::<NONCE_LEN>()
            .ok_or(SealError::Open)?;
        if self.key_id != key_id {
            return Err(SealError::Open);
        }
        let mut text = Zeroizing::new(text.to_vec());
        let nonce = Nonce::assume_unique_for_key(*nonce);
        let body = cipher(secret)
            .and_then(|c| c.open_in_place(nonce, bound_to(key_id, self.generation), &mut text))
            .map_err(|_| SealError::Open)?;
        serde_json::from_slice(body).map_err(|_| SealError::Body)
    }
}

fn cipher(secret: &[u8; 32]) -> Result<LessSafeKey, Unspecified> {
    UnboundKey::new(&CHACHA20_POLY1305, secret).map(LessSafeKey::new)
}

/// The associated data: `<version>:<key id>:<generation>`.
fn bound_to(key_id: &str, generation: u64) -> Aad<String> {
    Aad::from(format!("{VERSION}:{key_id}:{generation}"))
}

/// What the host says of a key, as JSON on [`report_subject`]. It holds no
/// secret and no owner.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Report {
    /// The generation of the entry it speaks of.
    pub generation: u64,
    pub state: State,
    /// Why, in the host's words: a provider's own may quote the key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// The ids of the models the key reaches now.
    #[serde(default)]
    pub models: Vec<String>,
}

/// How a key fares.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    Starting,
    Working,
    /// It answers in part: some models only, or more slowly.
    Limited,
    /// The provider refuses the key.
    Refused,
    OutOfCredit,
    /// The provider does not answer.
    Unreachable,
    /// The entry does not open, or its body is not one the host reads.
    Unreadable,
    /// The key was removed and nothing of it runs.
    Stopped,
    /// A state only a newer side knows.
    #[serde(other)]
    Unknown,
}
