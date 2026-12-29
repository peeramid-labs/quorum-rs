//! An entry, the mark of a removed key and a report as they were written once,
//! and [`check`], which each side runs against the SDK it is built with. A
//! side's own tests take the texts and values from here. Every secret is a
//! dummy.

use super::*;

/// The secret [`ENTRY`] and [`REMOVED`] are sealed with.
pub const SECRET: [u8; 32] = [7; 32];
pub const KEY_ID: &str = "key-1";
/// The generation of [`ENTRY`] and [`REPORT`].
pub const GENERATION: u64 = 3;

/// [`a_key`], sealed.
pub const ENTRY: &str = include_str!("../fixtures/own_keys/entry.json");
/// The same key removed, one generation later.
pub const REMOVED: &str = include_str!("../fixtures/own_keys/removed.json");
/// [`a_report`].
pub const REPORT: &str = include_str!("../fixtures/own_keys/report.json");

/// A key with every field set.
pub fn a_key() -> HeldKey {
    HeldKey {
        owner: "owner-1".into(),
        operator: "operator-1".into(),
        provider: Provider::Address("https://models.example/v1".into()),
        agents: vec![AddedAgent {
            name: "careful".into(),
            model: "lab/model-1".into(),
            reasoning_effort: Some("high".into()),
            temperature: Some(0.5),
            max_tokens: Some(4096),
            context_window: Some(65536),
        }],
        limits: Limits {
            concurrency: Some(4),
            qps: Some(1.5),
        },
        key: Secret::new("dummy-key"),
        operator_secret: Secret::new("dummy-operator-secret"),
        credential: Secret::new("dummy-credential"),
    }
}

pub fn a_report() -> Report {
    Report {
        generation: GENERATION,
        state: State::Limited,
        reason: Some("one model does not answer".into()),
        models: vec!["lab/model-1".into(), "lab/model-2".into()],
    }
}

/// Panics unless the texts read as the values, and the values are written and
/// read back equal.
pub fn check() {
    let held = Body::Held(Box::new(a_key()));
    for (text, generation, body) in [
        (ENTRY, GENERATION, held),
        (REMOVED, GENERATION + 1, Body::Removed),
    ] {
        let entry: Entry = serde_json::from_str(text).expect("the entry's JSON");
        assert_eq!(entry.generation, generation);
        assert_eq!(entry.open(&SECRET, KEY_ID), Ok(body.clone()));

        let sealed = Entry::seal(&SECRET, KEY_ID, generation, &body).expect("a seal");
        let written = serde_json::to_string(&sealed).expect("the entry as JSON");
        let read: Entry = serde_json::from_str(&written).expect("the entry read back");
        assert_eq!(read.open(&SECRET, KEY_ID), Ok(body));
    }
    let report: Report = serde_json::from_str(REPORT).expect("the report's JSON");
    assert_eq!(report, a_report());
    let written = serde_json::to_string(&report).expect("the report as JSON");
    assert_eq!(written, REPORT.trim_end());
}
