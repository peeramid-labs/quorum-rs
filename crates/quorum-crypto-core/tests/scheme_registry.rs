//! A signer made by the name of its scheme, from a secret or from a seed.

use quorum_crypto_core::scheme::{
    fingerprint, SeedDerivation, SignerRegistry, SigningScheme, DEFAULT_DERIVATION, DEFAULT_SCHEME,
};
use quorum_crypto_core::{AuditSigner, AuditVerifier, CryptoError, VerifierRegistry};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::sync::Arc;

const SECRET: [u8; 32] = [7; 32];

const LONG_KEY: usize = 1952;

/// A scheme with keys and signatures as long as a post-quantum one's. It signs
/// with a hash of its public key and the message, which anyone could make: it is
/// here for its lengths.
#[derive(Debug)]
struct LongScheme {
    name: &'static str,
    seed_len: usize,
}

#[derive(Debug)]
struct LongSigner {
    name: &'static str,
    public_key: Vec<u8>,
}

fn long(name: &'static str, seed_len: usize) -> Arc<LongScheme> {
    Arc::new(LongScheme { name, seed_len })
}

fn long_signature(public_key: &[u8], message: &[u8]) -> Vec<u8> {
    Sha256::digest([public_key, message].concat()).repeat(100)
}

impl SigningScheme for LongScheme {
    fn algorithm(&self) -> &str {
        self.name
    }

    fn seed_len(&self) -> usize {
        self.seed_len
    }

    fn signer(&self, seed: &[u8]) -> Result<Arc<dyn AuditSigner>, CryptoError> {
        Ok(Arc::new(LongSigner {
            name: self.name,
            public_key: Sha256::digest(seed).repeat(LONG_KEY / 32),
        }))
    }
}

#[async_trait::async_trait]
impl AuditSigner for LongSigner {
    fn algorithm(&self) -> &str {
        self.name
    }

    fn public_key_bytes(&self) -> Vec<u8> {
        self.public_key.clone()
    }

    fn public_key_display(&self) -> String {
        hex::encode(&self.public_key)
    }

    async fn sign(&self, message: &[u8]) -> Result<Vec<u8>, CryptoError> {
        Ok(long_signature(&self.public_key, message))
    }
}

impl AuditVerifier for LongScheme {
    fn algorithm(&self) -> &str {
        self.name
    }

    fn verify(&self, message: &[u8], sig: &[u8], key: &[u8]) -> Result<bool, CryptoError> {
        Ok(sig == long_signature(key, message))
    }
}

/// Makes seeds of any length.
#[derive(Debug)]
struct Stretch;

impl SeedDerivation for Stretch {
    fn name(&self) -> &str {
        "stretch"
    }

    fn derive(&self, secret: &[u8], purpose: &[u8], seed: &mut [u8]) -> Result<(), CryptoError> {
        let block = Sha256::digest([secret, purpose].concat());
        for (to, from) in seed.iter_mut().zip(block.iter().cycle()) {
            *to = *from;
        }
        Ok(())
    }
}

/// HMAC-SHA256 under a second name.
#[derive(Debug)]
struct Renamed;

impl SeedDerivation for Renamed {
    fn name(&self) -> &str {
        "renamed"
    }

    fn derive(&self, secret: &[u8], purpose: &[u8], seed: &mut [u8]) -> Result<(), CryptoError> {
        SignerRegistry::with_defaults()
            .derivation(DEFAULT_DERIVATION)?
            .derive(secret, purpose, seed)
    }
}

fn public_key(registry: &SignerRegistry, scheme: &str, derivation: &str, purpose: &str) -> String {
    let signer = registry
        .derive_signer(scheme, derivation, &SECRET, purpose)
        .unwrap();
    hex::encode(signer.public_key_bytes())
}

fn error<T>(result: Result<T, CryptoError>) -> CryptoError {
    result.err().expect("an error")
}

#[tokio::test]
async fn a_signer_of_every_scheme_is_made_by_name_and_verifies_by_name() {
    let mut signers = SignerRegistry::with_defaults();
    let mut verifiers = VerifierRegistry::with_defaults();
    signers.register_scheme(long("long", 32)).unwrap();
    verifiers.register(long("long", 32));

    for scheme in ["ed25519", "secp256k1", "long"] {
        let signer = signers
            .derive_signer(scheme, DEFAULT_DERIVATION, &SECRET, "a purpose")
            .unwrap();
        assert_eq!(signer.algorithm(), scheme);
        let signature = signer.sign(b"a message").await.unwrap();
        let key = signer.public_key_bytes();
        let verifies = |message: &[u8]| {
            verifiers
                .verify(signer.algorithm(), message, &signature, &key)
                .unwrap()
        };
        assert!(verifies(b"a message"), "{scheme}");
        assert!(!verifies(b"another message"), "{scheme}");
    }
}

#[test]
fn a_seed_of_another_length_comes_from_a_derivation_that_makes_it() {
    let mut registry = SignerRegistry::with_defaults();
    registry.register_scheme(long("long-48", 48)).unwrap();
    registry.register_derivation(Arc::new(Stretch)).unwrap();

    let key = public_key(&registry, "long-48", "stretch", "a purpose");
    assert_eq!(key.len(), 2 * LONG_KEY);
    let refused = error(registry.derive_signer("long-48", DEFAULT_DERIVATION, &SECRET, "p"));
    assert!(refused.to_string().contains("not of 48"), "{refused}");
}

/// Made outside this crate, with Python's `hmac`, `openssl` for Ed25519 and the
/// curve's formulas for Secp256k1. Another value means that every key derived
/// before is lost.
#[test]
fn the_derivation_is_fixed() {
    let registry = SignerRegistry::with_defaults();
    for (scheme, key) in [
        (
            DEFAULT_SCHEME,
            "2da85050dc436bcdfedf3b650c8600191b70da650b9b645f540d47a98540bc39",
        ),
        (
            "secp256k1",
            "03877e6b79a8f52509542cb7d33ac235f09de8af4f793dedf3560f6a814469a6e1",
        ),
    ] {
        let derived = public_key(&registry, scheme, DEFAULT_DERIVATION, "a purpose");
        assert_eq!(derived, key);
    }
}

/// The two long schemes make one key of one seed, so only the name differs.
#[test]
fn a_fingerprint_is_of_the_purpose_the_scheme_and_the_public_key() {
    let mut prints = HashSet::new();
    for scheme in ["long-a", "long-ab"] {
        for seed in [1, 2] {
            let signer = long(scheme, 32).signer(&[seed; 32]).unwrap();
            for purpose in ["p", "pp"] {
                let print = fingerprint(&*signer, purpose);
                assert_eq!(print, fingerprint(&*signer, purpose));
                assert_eq!(print.len(), 64);
                assert!(prints.insert(print), "{scheme} {seed} {purpose}");
            }
        }
    }
}

/// The two schemes here make one key of one seed, and so do the two
/// derivations, so only the names keep their keys apart.
#[test]
fn every_purpose_scheme_and_derivation_has_a_seed_of_its_own() {
    let mut registry = SignerRegistry::with_defaults();
    registry.register_derivation(Arc::new(Renamed)).unwrap();
    for name in ["long-a", "long-ab"] {
        registry.register_scheme(long(name, 32)).unwrap();
    }
    let mut keys = HashSet::new();
    for scheme in ["long-a", "long-ab"] {
        for derivation in [DEFAULT_DERIVATION, "renamed"] {
            for purpose in ["", "a", "b", "bb"] {
                let key = public_key(&registry, scheme, derivation, purpose);
                assert!(keys.insert(key), "{scheme} {derivation} {purpose}");
            }
        }
    }
}

#[test]
fn an_unknown_name_is_refused() {
    let registry = SignerRegistry::with_defaults();
    for (scheme, derivation) in [("none", DEFAULT_DERIVATION), (DEFAULT_SCHEME, "none")] {
        let refused = error(registry.derive_signer(scheme, derivation, &SECRET, "p"));
        assert!(matches!(refused, CryptoError::UnknownAlgorithm(name) if name == "none"));
    }
}

#[test]
fn a_seed_a_scheme_can_not_use_is_refused() {
    let registry = SignerRegistry::with_defaults();
    for name in ["ed25519", "secp256k1"] {
        let scheme = registry.scheme(name).unwrap();
        assert!(scheme.signer(&vec![1; scheme.seed_len()]).is_ok());
        for len in [0, 31, 33] {
            let refused = error(scheme.signer(&vec![1; len]));
            assert!(matches!(refused, CryptoError::InvalidKey(_)), "{name}");
        }
    }
    // Zero, and a number above the order of the curve's group.
    let scheme = registry.scheme("secp256k1").unwrap();
    for byte in [0x00, 0xff] {
        assert!(scheme.signer(&[byte; 32]).is_err());
    }
}

#[test]
fn a_name_that_is_taken_is_refused_and_keeps_its_first_algorithm() {
    let mut registry = SignerRegistry::with_defaults();
    let before = public_key(&registry, "ed25519", DEFAULT_DERIVATION, "p");
    let refused = error(registry.register_scheme(long("ed25519", 32)));
    assert!(matches!(refused, CryptoError::AlreadyRegistered(name) if name == "ed25519"));
    registry.register_derivation(Arc::new(Stretch)).unwrap();
    assert!(registry.register_derivation(Arc::new(Stretch)).is_err());
    let after = public_key(&registry, "ed25519", DEFAULT_DERIVATION, "p");
    assert_eq!(after, before);
}
