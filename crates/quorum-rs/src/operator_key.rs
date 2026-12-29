//! The keys of an operator and its agents, all made from one secret.
//!
//! From a secret of 32 random bytes come the operator's signing key and id, and
//! a signing key for each of its agents, the same on every start and every
//! host, so the secret is the only thing to store.
//!
//! [`KeyAlgorithms`] names what the keys are and how they are derived. The
//! crypto core finds both by name, so another scheme is another name.
//!
//! ```
//! use quorum_rs::operator_key::{KeyAlgorithms, OperatorKey, is_operator_id};
//!
//! let operator = OperatorKey::from_secret(&[7; 32], &KeyAlgorithms::default())?;
//! assert!(is_operator_id(operator.id()));
//!
//! let agent = operator.agent_key("gpt-4o")?;
//! println!("{} {}", agent.scheme(), agent.public_key_hex());
//! # Ok::<(), quorum_rs::operator_key::KeyError>(())
//! ```

pub use crate::participant_id::is_operator_id;

use crate::participant_id::{InvalidPart, OPERATOR_ID_HEX_LEN, OPERATOR_ID_PREFIX, valid_part};
use quorum_crypto_core::scheme::{DEFAULT_DERIVATION, DEFAULT_SCHEME, fingerprint};
use quorum_crypto_core::{AuditSigner, CryptoError, SignerRegistry};
use std::fmt;
use std::sync::Arc;
use zeroize::Zeroizing;

// Deployed ids and keys depend on these texts.
const OPERATOR_KEY: &str = "quorum-operator-key";
const AGENT_KEY: &str = "quorum-operator-agent-key";
const OPERATOR_ID: &str = "quorum-operator-id-v1";

/// The algorithms of an operator's keys, by their names in `registry`.
///
/// An operator with other algorithms has another id and other keys.
#[derive(Debug, Clone)]
pub struct KeyAlgorithms {
    /// The signature scheme of the keys.
    pub scheme: String,
    /// What makes their seeds from the operator's secret.
    pub derivation: String,
    /// Where the two are found. Register a scheme of your own here.
    pub registry: Arc<SignerRegistry>,
}

impl Default for KeyAlgorithms {
    fn default() -> Self {
        Self {
            scheme: DEFAULT_SCHEME.to_string(),
            derivation: DEFAULT_DERIVATION.to_string(),
            registry: Arc::new(SignerRegistry::with_defaults()),
        }
    }
}

impl KeyAlgorithms {
    fn derive(&self, secret: &[u8; 32], purpose: &str) -> Result<DerivedKey, CryptoError> {
        self.registry
            .derive_signer(&self.scheme, &self.derivation, secret, purpose)
            .map(DerivedKey)
    }
}

/// Why a key was not made.
#[derive(Debug, thiserror::Error)]
pub enum KeyError {
    #[error(transparent)]
    Name(#[from] InvalidPart),
    #[error(transparent)]
    Crypto(#[from] CryptoError),
}

/// A signing key made from an operator's secret.
///
/// It is not an [`AuditSigner`], which the hooks that send signed copies of an
/// agent's results take, so a derived key never sends any. Its private half is
/// left out of `Debug`, and wiped on drop as its scheme's signer does it.
///
/// ```compile_fail
/// # use quorum_rs::{crypto::AuditTrailHook, operator_key::*};
/// # use std::sync::Arc;
/// # let operator = OperatorKey::from_secret(&[7; 32], &KeyAlgorithms::default())?;
/// AuditTrailHook::new(Arc::new(operator.agent_key("gpt-4o")?), "gpt-4o".to_string());
/// # Ok::<(), KeyError>(())
/// ```
pub struct DerivedKey(Arc<dyn AuditSigner>);

impl DerivedKey {
    /// The name of the key's signature scheme, by which a verifier is found.
    pub fn scheme(&self) -> &str {
        self.0.algorithm()
    }

    /// The public key in hex, as a heartbeat's `agent_pubkey` carries it. Its
    /// length depends on the scheme.
    pub fn public_key_hex(&self) -> String {
        hex::encode(self.0.public_key_bytes())
    }

    /// The signature over `message`.
    pub async fn sign(&self, message: &[u8]) -> Result<Vec<u8>, CryptoError> {
        self.0.sign(message).await
    }
}

impl fmt::Debug for DerivedKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "DerivedKey({} {})", self.scheme(), self.public_key_hex())
    }
}

/// An operator's secret, with the signing key and the id that come from it.
///
/// The secret is left out of `Debug` and wiped when this is dropped.
pub struct OperatorKey {
    secret: Zeroizing<[u8; 32]>,
    algorithms: KeyAlgorithms,
    key: DerivedKey,
    id: String,
}

impl OperatorKey {
    /// `secret` is 32 random bytes that belong to this operator alone, for
    /// example what a key store derives under a label that names the operator.
    ///
    /// Fails when `algorithms` names one its registry does not hold, or when
    /// the two do not fit each other.
    pub fn from_secret(secret: &[u8; 32], algorithms: &KeyAlgorithms) -> Result<Self, KeyError> {
        let key = algorithms.derive(secret, OPERATOR_KEY)?;
        let print = fingerprint(&*key.0, OPERATOR_ID);
        Ok(Self {
            secret: Zeroizing::new(*secret),
            algorithms: algorithms.clone(),
            id: format!("{OPERATOR_ID_PREFIX}{}", &print[..OPERATOR_ID_HEX_LEN]),
            key,
        })
    }

    /// The operator's part of its agents' ids, a fingerprint of its scheme's
    /// name and its public key. [`is_operator_id`] knows it by its form.
    pub fn id(&self) -> &str {
        &self.id
    }

    /// The key whose public half [`Self::id`] is made from.
    pub fn key(&self) -> &DerivedKey {
        &self.key
    }

    /// The key of the agent this operator calls `agent`, the second part of
    /// the agent's id.
    pub fn agent_key(&self, agent: &str) -> Result<DerivedKey, KeyError> {
        let purpose = format!("{AGENT_KEY}:{}", valid_part(agent)?);
        Ok(self.algorithms.derive(&self.secret, &purpose)?)
    }
}

impl fmt::Debug for OperatorKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "OperatorKey({})", self.id)
    }
}
