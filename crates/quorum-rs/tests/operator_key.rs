//! An operator's id and keys, and its agents' keys, as derived from the
//! operator's secret.

use quorum_crypto_core::{CryptoError, VerifierRegistry};
use quorum_rs::operator_key::{KeyAlgorithms, KeyError, OperatorKey, is_operator_id};
use quorum_rs::participant_id::{InvalidPart, ParticipantId, agent_part_for_model};
use std::collections::HashSet;

fn operator(byte: u8) -> OperatorKey {
    OperatorKey::from_secret(&[byte; 32], &KeyAlgorithms::default()).unwrap()
}

fn with_scheme(scheme: &str) -> KeyAlgorithms {
    KeyAlgorithms {
        scheme: scheme.to_string(),
        ..Default::default()
    }
}

fn agent_pubkey(operator: &OperatorKey, agent: &str) -> String {
    operator.agent_key(agent).unwrap().public_key_hex()
}

/// Made outside this crate, with Python's `hmac` and `hashlib`, with `openssl`
/// for the Ed25519 keys and the curve's formulas for the secp256k1 ones. A
/// change of these values renames every operator and gives every agent another
/// key.
#[test]
fn the_derivation_is_fixed() {
    for (scheme, byte, id, operator_pubkey, agent) in [
        (
            "ed25519",
            7,
            "op-86400d3de17bf099ac2da33bdabf5dcac136486a",
            "985d77af0de677d384f75673de3cd8293c47b592a6474f47ddb61375437798dc",
            "aa35d0bb1a76f6e06bb36d7c04dd7b04d7d0e5ca0b4b2791341b9449043db897",
        ),
        (
            "ed25519",
            8,
            "op-3657d7bf02b8e79b3426087536a116b8d319d7f5",
            "4d5cc6d1f05097179d05995af2c8399eb8b9374c8239a53636459b4bd26e1604",
            "b2c1f7e4cc35641f9a835e3c5b907a4bf2a9f6f12bff008606ff92918ddbe18d",
        ),
        (
            "secp256k1",
            7,
            "op-4d2340ebf64f7abcf415d74613029c083e6038c5",
            "0236630838ae2c8609d8945e7e162a77504f93c6679b9601e8ba58f91749a5f318",
            "032dda30b32f9933d9fb7e53d693087f1e4827709578b39502b585c04ce98da289",
        ),
    ] {
        let operator = OperatorKey::from_secret(&[byte; 32], &with_scheme(scheme)).unwrap();
        assert_eq!(operator.id(), id);
        assert_eq!(operator.key().scheme(), scheme);
        assert_eq!(operator.key().public_key_hex(), operator_pubkey);
        assert_eq!(agent_pubkey(&operator, "gpt-4o"), agent);
    }
}

#[test]
fn the_default_is_ed25519_with_hmac_sha256() {
    let algorithms = KeyAlgorithms::default();
    assert_eq!(algorithms.scheme, "ed25519");
    assert_eq!(algorithms.derivation, "hmac-sha256");
}

#[test]
fn an_algorithm_the_registry_does_not_hold_is_refused() {
    let no_derivation = KeyAlgorithms {
        derivation: "none".to_string(),
        ..Default::default()
    };
    for algorithms in [with_scheme("none"), no_derivation] {
        let refused = OperatorKey::from_secret(&[7; 32], &algorithms).unwrap_err();
        assert_eq!(refused.to_string(), "unknown algorithm: none");
        assert!(matches!(
            refused,
            KeyError::Crypto(CryptoError::UnknownAlgorithm(_))
        ));
    }
}

#[test]
fn two_starts_give_the_same_id_and_keys() {
    let (first, second) = (operator(7), operator(7));
    assert_eq!(first.id(), second.id());
    assert_eq!(first.key().public_key_hex(), second.key().public_key_hex());
    assert_eq!(
        agent_pubkey(&first, "gpt-4o"),
        agent_pubkey(&second, "gpt-4o")
    );
}

#[test]
fn every_operator_and_every_agent_has_a_key_of_its_own() {
    let mut ids = HashSet::new();
    let mut keys = HashSet::new();
    for byte in [1, 2, 3] {
        let operator = operator(byte);
        assert!(ids.insert(operator.id().to_string()));
        assert!(keys.insert(operator.key().public_key_hex()));
        for agent in ["gpt-4o", "gpt-4o-mini", "g"] {
            assert!(keys.insert(agent_pubkey(&operator, agent)), "{agent}");
        }
    }
}

#[test]
fn an_agent_whose_part_is_invalid_gets_no_key() {
    for part in ["", "GPT-4o", "a.b", "a_b"] {
        let refused = operator(7).agent_key(part).unwrap_err();
        assert!(matches!(refused, KeyError::Name(InvalidPart(name)) if name == part));
    }
}

#[test]
fn an_operator_s_id_is_a_valid_part_known_by_its_form() {
    for byte in 0..=255 {
        let operator = operator(byte);
        assert!(is_operator_id(operator.id()), "{}", operator.id());
        let agent = ParticipantId::for_model(operator.id(), "openai/gpt-4o").unwrap();
        assert_eq!(agent.operator(), Some(operator.id()));
    }
}

#[test]
fn an_ordinary_name_has_not_the_form_of_an_operator_s_id() {
    let id = operator(7).id().to_string();
    let digits = id.strip_prefix("op-").unwrap();
    let near = [
        digits.to_string(),
        id.to_uppercase(),
        id.replace("op-", "op_"),
        format!("{id}0"),
        format!("{id}.gpt-4o"),
        format!("x{id}"),
        id[..id.len() - 1].to_string(),
        format!("op-{}", "g".repeat(digits.len())),
        agent_part_for_model(&format!("openai/{id}")),
    ];
    let ordinary = [
        "",
        "Coder_1",
        "Reviewer",
        "acme",
        "agent-001",
        "gpt-4o",
        "op-",
        "op-alice",
        "op-1",
        "op_0123456789abcdef",
        "op-0123456789abcdef",
        "op-123e4567-e89b-12d3-a456-426614174000",
        "operator-eu-west-1",
    ];
    for name in near.iter().map(String::as_str).chain(ordinary) {
        assert!(!is_operator_id(name), "{name}");
    }
}

#[tokio::test]
async fn a_signature_verifies_by_the_name_of_the_scheme() {
    let verifiers = VerifierRegistry::with_defaults();
    for scheme in ["ed25519", "secp256k1"] {
        let operator = OperatorKey::from_secret(&[7; 32], &with_scheme(scheme)).unwrap();
        for key in [operator.key(), &operator.agent_key("gpt-4o").unwrap()] {
            let public = hex::decode(key.public_key_hex()).unwrap();
            let signature = key.sign(b"a list").await.unwrap();
            let valid = |message: &[u8]| {
                verifiers
                    .verify(key.scheme(), message, &signature, &public)
                    .unwrap()
            };
            assert!(valid(b"a list"));
            assert!(!valid(b"another list"));
        }
    }
}

/// Bytes print as decimal numbers in an array or as hex, so both forms of the
/// secret and of the agent's seed are looked for.
#[test]
fn debug_output_holds_no_secret() {
    use hmac::{Hmac, Mac};
    let purpose = "quorum-operator-agent-key:gpt-4o";
    for scheme in ["ed25519", "secp256k1"] {
        let mut mac = Hmac::<sha2::Sha256>::new_from_slice(&[7; 32]).unwrap();
        for text in ["quorum-seed-v1", "hmac-sha256", scheme, purpose] {
            mac.update(&(text.len() as u32).to_be_bytes());
            mac.update(text.as_bytes());
        }
        let seed: [u8; 32] = mac.finalize().into_bytes().into();

        let operator = OperatorKey::from_secret(&[7; 32], &with_scheme(scheme)).unwrap();
        let agent = operator.agent_key("gpt-4o").unwrap();
        let printed = format!("{operator:?} {operator:#?} {agent:?} {agent:#?}");
        assert!(printed.contains(operator.id()));
        assert!(printed.contains(&agent.public_key_hex()));
        for secret in [[7; 32], seed] {
            assert!(!printed.contains(&hex::encode(secret)));
            assert!(!printed.contains(&format!("{:?}", &secret[..4]).replace(']', "")));
        }
        assert!(!printed.contains("7,\n"), "{printed}");
    }
}
