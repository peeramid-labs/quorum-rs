//! A key's entry and report: what is sealed, what the seal is bound to, and
//! what an older side makes of a newer one's.

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use quorum_rs::own_keys::conformance::{GENERATION, KEY_ID, SECRET, a_key, a_report, check};
use quorum_rs::own_keys::{
    Body, Entry, LABEL_SEAL, Report, SealError, State, VERSION, key_operator, provider_operator,
    report_subject,
};
use ring::aead::{Aad, CHACHA20_POLY1305, LessSafeKey, Nonce, UnboundKey};
use serde_json::{Value, json};

fn sealed(body: &Body) -> Entry {
    Entry::seal(&SECRET, KEY_ID, GENERATION, body).unwrap()
}

fn held() -> Body {
    Body::Held(Box::new(a_key()))
}

/// Every text and number in `value`.
fn leaves(value: &Value) -> Vec<String> {
    match value {
        Value::Object(map) => map.values().flat_map(leaves).collect(),
        Value::Array(items) => items.iter().flat_map(leaves).collect(),
        Value::String(text) => vec![text.clone()],
        other => vec![other.to_string()],
    }
}

/// An entry around `text`, sealed by hand as its form says.
fn sealed_text(text: &str) -> Entry {
    let cipher = LessSafeKey::new(UnboundKey::new(&CHACHA20_POLY1305, &SECRET).unwrap());
    let nonce = [9; 12];
    let mut body = text.as_bytes().to_vec();
    cipher
        .seal_in_place_append_tag(
            Nonce::assume_unique_for_key(nonce),
            Aad::from(format!("{VERSION}:{KEY_ID}:{GENERATION}")),
            &mut body,
        )
        .unwrap();
    Entry {
        key_id: KEY_ID.into(),
        generation: GENERATION,
        sealed: STANDARD.encode([&[VERSION], &nonce[..], &body].concat()),
    }
}

#[test]
fn an_entry_and_a_report_are_written_and_read_back_equal() {
    check();
}

#[test]
fn a_body_opens_under_its_own_id_generation_and_secret_alone() {
    let entry = sealed(&held());
    assert_eq!(entry.open(&SECRET, KEY_ID), Ok(held()));

    let moved = Entry {
        key_id: "key-2".into(),
        ..entry.clone()
    };
    assert_eq!(moved.open(&SECRET, "key-2"), Err(SealError::Open));
    assert_eq!(moved.open(&SECRET, KEY_ID), Err(SealError::Open));
    assert_eq!(entry.open(&SECRET, "key-2"), Err(SealError::Open));

    let renewed = Entry {
        generation: GENERATION + 1,
        ..entry.clone()
    };
    assert_eq!(renewed.open(&SECRET, KEY_ID), Err(SealError::Open));
    assert_eq!(entry.open(&[8; 32], KEY_ID), Err(SealError::Open));
}

#[test]
fn a_body_with_one_byte_changed_or_cut_does_not_open() {
    let entry = sealed(&held());
    let bytes = STANDARD.decode(&entry.sealed).unwrap();
    let with = |bytes: &[u8]| Entry {
        sealed: STANDARD.encode(bytes),
        ..entry.clone()
    };
    for at in 1..bytes.len() {
        let mut changed = bytes.clone();
        changed[at] ^= 1;
        assert_eq!(
            with(&changed).open(&SECRET, KEY_ID),
            Err(SealError::Open),
            "byte {at}"
        );
    }
    for len in 0..bytes.len() {
        let cut = with(&bytes[..len]).open(&SECRET, KEY_ID);
        assert_eq!(cut, Err(SealError::Open), "{len} bytes");
    }
    let mut newer = bytes.clone();
    newer[0] = VERSION + 1;
    assert_eq!(
        with(&newer).open(&SECRET, KEY_ID),
        Err(SealError::Version(VERSION + 1))
    );
}

#[test]
fn in_clear_stand_the_id_and_the_generation_alone() {
    let entry = sealed(&held());
    let clear = serde_json::to_value(&entry).unwrap();
    let names: Vec<_> = clear.as_object().unwrap().keys().collect();
    assert_eq!(names, ["key_id", "generation", "sealed"]);

    let raw = serde_json::to_string(&entry).unwrap();
    let under = STANDARD.decode(&entry.sealed).unwrap();
    let values = leaves(&serde_json::to_value(a_key()).unwrap());
    assert!(values.contains(&"dummy-key".to_string()));
    for value in values.iter().filter(|v| v.len() > 3) {
        assert!(!raw.contains(value.as_str()), "{value} in clear");
        assert!(
            !under.windows(value.len()).any(|w| w == value.as_bytes()),
            "{value} unsealed"
        );
    }
    assert_ne!(entry.sealed, sealed(&held()).sealed, "a nonce per sealing");
}

#[test]
fn a_removed_key_is_a_sealed_mark_with_a_newer_generation() {
    let mark = Entry::seal(&SECRET, KEY_ID, GENERATION + 1, &Body::Removed).unwrap();
    assert_eq!(mark.open(&SECRET, KEY_ID), Ok(Body::Removed));
    assert!(mark.generation > sealed(&held()).generation);
    assert!(!serde_json::to_string(&mark).unwrap().contains("removed"));
}

#[test]
fn debug_shows_no_secret() {
    let shown = format!("{:?} {:#?}", held(), a_key());
    assert!(shown.contains("owner-1"), "{shown}");
    assert!(!shown.contains("dummy"), "{shown}");
}

#[test]
fn a_body_of_a_newer_side_is_read_and_one_of_another_shape_is_not_quoted() {
    let mut newer = json!({ "held": a_key() });
    newer["held"]["added_later"] = json!(true);
    let read = sealed_text(&newer.to_string()).open(&SECRET, KEY_ID);
    assert_eq!(read, Ok(held()));

    let wrong = sealed_text(r#"{"held":"dummy-key"}"#).open(&SECRET, KEY_ID);
    assert_eq!(wrong, Err(SealError::Body));
    assert!(!wrong.unwrap_err().to_string().contains("dummy"));
}

#[test]
fn a_report_of_a_newer_side_is_read() {
    let newer = r#"{"generation":4,"state":"resting","reason":"night","models":["m"],"since":1}"#;
    let read: Report = serde_json::from_str(newer).unwrap();
    assert_eq!((read.generation, read.state), (4, State::Unknown));
    assert_eq!(read.reason.as_deref(), Some("night"));

    let short: Report =
        serde_json::from_str(r#"{"generation":4,"state":"out_of_credit"}"#).unwrap();
    assert_eq!(short.state, State::OutOfCredit);
    assert!(short.reason.is_none() && short.models.is_empty());

    let names = serde_json::to_value(a_report()).unwrap();
    let names: Vec<_> = names.as_object().unwrap().keys().cloned().collect();
    assert_eq!(names, ["generation", "state", "reason", "models"]);
}

#[test]
fn the_names_are_the_ones_the_broker_and_the_labels_grant() {
    assert_eq!(report_subject(KEY_ID), "ai_keys.report.key-1");
    assert_eq!(LABEL_SEAL, "keys/seal/v1");
    assert_eq!(key_operator(KEY_ID), "keys/operator/key-1/v1");
    assert_eq!(provider_operator("lab"), "providers/operator/lab/v1");
}
