//! Signers made from a secret, by the names of the algorithms that make them.
//!
//! A [`SigningScheme`] makes a signer from a seed. A [`SeedDerivation`] makes
//! the seed from a secret, for a stated purpose. [`SignerRegistry`] finds both
//! by name, so a caller holds names and an [`AuditSigner`], and no type of one
//! algorithm.

use crate::signer::{AuditSigner, Ed25519Signer, Secp256k1Signer};
use crate::CryptoError;
use hmac::{Hmac, Mac};
use sha2::{Digest, Sha256};
use std::collections::hash_map::{Entry, HashMap};
use std::fmt::Debug;
use std::sync::Arc;
use zeroize::Zeroizing;

/// The scheme of a key when nothing else is asked for.
pub const DEFAULT_SCHEME: &str = "ed25519";

/// The derivation of a seed when nothing else is asked for.
pub const DEFAULT_DERIVATION: &str = "hmac-sha256";

/// The hash that makes a [`fingerprint`]; its name is part of what is hashed.
pub const FINGERPRINT_HASH: &str = "sha256";

/// A signature algorithm that makes its keys from a seed.
///
/// Its keys and signatures may have any length.
pub trait SigningScheme: Send + Sync + Debug {
    /// The name its signers and its verifier have too, e.g. "ed25519".
    fn algorithm(&self) -> &str;

    /// How many bytes of seed [`Self::signer`] takes.
    fn seed_len(&self) -> usize;

    /// The signer for `seed`, the same each time. A seed of another length, or
    /// one that is no key of the algorithm, is an error.
    fn signer(&self, seed: &[u8]) -> Result<Arc<dyn AuditSigner>, CryptoError>;
}

/// A one-way function from a secret to seeds.
///
/// A seed tells nothing of the secret or of a seed for another `purpose`.
pub trait SeedDerivation: Send + Sync + Debug {
    /// Its name, e.g. "hmac-sha256".
    fn name(&self) -> &str;

    /// Fills `seed`, the same each time. A length it does not make is an error.
    fn derive(&self, secret: &[u8], purpose: &[u8], seed: &mut [u8]) -> Result<(), CryptoError>;
}

/// The schemes and derivations a program knows, by name.
///
/// A name belongs to the first that takes it. A second one is refused, because
/// it would give every key made under that name another value.
#[derive(Debug, Default)]
pub struct SignerRegistry {
    schemes: HashMap<String, Arc<dyn SigningScheme>>,
    derivations: HashMap<String, Arc<dyn SeedDerivation>>,
}

impl SignerRegistry {
    /// Create an empty registry.
    pub fn new() -> Self {
        Self::default()
    }

    /// Create a registry with Ed25519, Secp256k1 and HMAC-SHA256.
    pub fn with_defaults() -> Self {
        let schemes: [Arc<dyn SigningScheme>; 2] =
            [Arc::new(Ed25519Scheme), Arc::new(Secp256k1Scheme)];
        let derivations: [Arc<dyn SeedDerivation>; 1] = [Arc::new(HmacSha256Derivation)];
        Self {
            schemes: schemes.map(|s| (s.algorithm().to_string(), s)).into(),
            derivations: derivations.map(|d| (d.name().to_string(), d)).into(),
        }
    }

    /// Add a scheme; refused when its name is taken.
    pub fn register_scheme(&mut self, scheme: Arc<dyn SigningScheme>) -> Result<(), CryptoError> {
        let name = scheme.algorithm().to_string();
        register(&mut self.schemes, name, scheme)
    }

    /// Add a derivation; refused when its name is taken.
    pub fn register_derivation(
        &mut self,
        derivation: Arc<dyn SeedDerivation>,
    ) -> Result<(), CryptoError> {
        let name = derivation.name().to_string();
        register(&mut self.derivations, name, derivation)
    }

    /// The scheme of that name.
    pub fn scheme(&self, name: &str) -> Result<&dyn SigningScheme, CryptoError> {
        find(&self.schemes, name)
    }

    /// The derivation of that name.
    pub fn derivation(&self, name: &str) -> Result<&dyn SeedDerivation, CryptoError> {
        find(&self.derivations, name)
    }

    /// The signer that `secret` gives for `purpose`, the same each time.
    ///
    /// The derivation is handed four texts as its purpose, each after its
    /// length in bytes as a big-endian `u32`: `quorum-seed-v1`, the name of the
    /// derivation, the name of the scheme, and `purpose`. So no two schemes and
    /// no two purposes share a seed. `secret` must be as hard to guess as a key:
    /// 32 random bytes, for example.
    pub fn derive_signer(
        &self,
        scheme: &str,
        derivation: &str,
        secret: &[u8],
        purpose: &str,
    ) -> Result<Arc<dyn AuditSigner>, CryptoError> {
        let maker = self.scheme(scheme)?;
        let named =
            ["quorum-seed-v1", derivation, scheme, purpose].map(|text| framed(text.as_bytes()));
        let mut seed = Zeroizing::new(vec![0; maker.seed_len()]);
        self.derivation(derivation)?
            .derive(secret, &named.concat(), &mut seed)?;
        maker.signer(&seed)
    }
}

/// 64 hex digits that stand for `signer`'s public key where `purpose` says.
///
/// The hash of four values, each after its length as in
/// [`SignerRegistry::derive_signer`]: `purpose`, the name of the hash, the name
/// of the scheme, and the public key.
pub fn fingerprint(signer: &dyn AuditSigner, purpose: &str) -> String {
    let key = signer.public_key_bytes();
    let named = [
        purpose.as_bytes(),
        FINGERPRINT_HASH.as_bytes(),
        signer.algorithm().as_bytes(),
        &key,
    ];
    hex::encode(Sha256::digest(named.map(framed).concat()))
}

/// `value` after its length, so that values joined are told apart.
fn framed(value: &[u8]) -> Vec<u8> {
    [&(value.len() as u32).to_be_bytes(), value].concat()
}

fn register<T: ?Sized>(
    known: &mut HashMap<String, Arc<T>>,
    name: String,
    new: Arc<T>,
) -> Result<(), CryptoError> {
    match known.entry(name) {
        Entry::Occupied(taken) => Err(CryptoError::AlreadyRegistered(taken.key().clone())),
        Entry::Vacant(free) => {
            free.insert(new);
            Ok(())
        }
    }
}

fn find<'a, T: ?Sized>(
    known: &'a HashMap<String, Arc<T>>,
    name: &str,
) -> Result<&'a T, CryptoError> {
    known
        .get(name)
        .map(Arc::as_ref)
        .ok_or_else(|| CryptoError::UnknownAlgorithm(name.to_string()))
}

/// Makes an [`Ed25519Signer`] from a seed of 32 bytes.
#[derive(Debug)]
pub struct Ed25519Scheme;

impl SigningScheme for Ed25519Scheme {
    fn algorithm(&self) -> &str {
        "ed25519"
    }

    fn seed_len(&self) -> usize {
        32
    }

    fn signer(&self, seed: &[u8]) -> Result<Arc<dyn AuditSigner>, CryptoError> {
        Ok(Arc::new(Ed25519Signer::from_bytes(seed)?))
    }
}

/// Makes a [`Secp256k1Signer`] from a seed of 32 bytes, which is its secret
/// scalar. About one seed in 2^128 is out of the scalar's range and refused.
#[derive(Debug)]
pub struct Secp256k1Scheme;

impl SigningScheme for Secp256k1Scheme {
    fn algorithm(&self) -> &str {
        "secp256k1"
    }

    fn seed_len(&self) -> usize {
        32
    }

    fn signer(&self, seed: &[u8]) -> Result<Arc<dyn AuditSigner>, CryptoError> {
        Ok(Arc::new(Secp256k1Signer::from_bytes(seed)?))
    }
}

/// HMAC-SHA256 of the purpose, keyed by the secret. It makes 32 bytes.
#[derive(Debug)]
pub struct HmacSha256Derivation;

impl SeedDerivation for HmacSha256Derivation {
    fn name(&self) -> &str {
        "hmac-sha256"
    }

    fn derive(&self, secret: &[u8], purpose: &[u8], seed: &mut [u8]) -> Result<(), CryptoError> {
        if seed.len() != 32 {
            return Err(CryptoError::InvalidKey(format!(
                "hmac-sha256 makes a seed of 32 bytes, not of {}",
                seed.len()
            )));
        }
        let mut mac = Hmac::<Sha256>::new_from_slice(secret)
            .map_err(|e| CryptoError::InvalidKey(e.to_string()))?;
        mac.update(purpose);
        seed.copy_from_slice(&mac.finalize().into_bytes());
        Ok(())
    }
}
