use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::checkpoints::{Applied, Armed, Effects, Pending, TimerOp, encode};
use crate::{Error, State};

#[derive(Serialize, Deserialize)]
struct St {
    n: u32,
}

impl State for St {
    const NAME: &'static str = "st";
    const VERSION: u32 = 3;
}

#[derive(Serialize, Deserialize)]
struct BadState {
    map: std::collections::HashMap<(u8, u8), u8>,
}

impl State for BadState {
    const NAME: &'static str = "bad";
    const VERSION: u32 = 1;
}

fn at() -> DateTime<Utc> {
    "2026-11-29T00:00:00Z".parse().unwrap()
}

#[test]
fn encode_round_trips_state_events_timers_and_armed() {
    let when = at();
    let effects = Effects {
        events: vec![Pending {
            kind: "advanced".into(),
            at: when,
            data: serde_json::json!({ "n": 2 }),
        }],
        timers: vec![
            TimerOp::Set {
                timer: "t".into(),
                at: when,
            },
            TimerOp::Cancel { timer: "c".into() },
        ],
        done: false,
    };
    let mut armed: Armed = BTreeMap::new();
    armed.insert("t".into(), when);

    let applied: Applied = ["round:1".to_string()].into();

    let body = encode(Some(&St { n: 2 }), &effects, &armed, &applied).unwrap();
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();

    assert_eq!(json["v"], 3);
    assert_eq!(json["state"], serde_json::json!({ "n": 2 }));
    assert_eq!(
        json["events"],
        serde_json::json!([{ "kind": "advanced", "at": "2026-11-29T00:00:00Z", "data": { "n": 2 } }])
    );
    assert_eq!(
        json["timers"],
        serde_json::json!([
            { "set": { "timer": "t", "at": "2026-11-29T00:00:00Z" } },
            { "cancel": { "timer": "c" } }
        ])
    );
    assert_eq!(
        json["armed"],
        serde_json::json!({ "t": "2026-11-29T00:00:00Z" })
    );
    assert_eq!(json["applied"], serde_json::json!(["round:1"]));
    assert!(
        json.get("done").is_none(),
        "a step that is not a finish must omit `done`"
    );
}

#[test]
fn encode_omits_done_until_a_finish_marks_it() {
    let body = encode::<St>(None, &Effects::default(), &BTreeMap::new(), &Applied::new()).unwrap();
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert!(json.get("done").is_none());
    assert!(json["state"].is_null());
    assert_eq!(json["events"], serde_json::json!([]));
    assert_eq!(json["timers"], serde_json::json!([]));
    assert_eq!(json["armed"], serde_json::json!({}));

    let done = Effects {
        done: true,
        ..Default::default()
    };
    let body = encode::<St>(None, &done, &BTreeMap::new(), &Applied::new()).unwrap();
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(json["done"], true);
}

#[test]
fn encode_fails_when_the_state_does_not_serialize() {
    let state = BadState {
        map: [((1, 2), 3)].into_iter().collect(),
    };
    assert!(matches!(
        encode(
            Some(&state),
            &Effects::default(),
            &BTreeMap::new(),
            &Applied::new()
        ),
        Err(Error::Encoding(_))
    ));
}
