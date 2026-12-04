use chrono::Utc;
use serde::{Deserialize, Serialize};

use crate::{Error, Event, State};

use std::error::Error as _;

#[derive(Serialize, Deserialize)]
struct Plain {
    n: u32,
}

impl State for Plain {
    const NAME: &'static str = "plain";
    const VERSION: u32 = 1;
}

#[test]
fn event_new_stamps_now_and_carries_its_fields() {
    let before = Utc::now();
    let event = Event::new("wf", 7, "started", serde_json::json!({ "a": 1 }));
    assert_eq!(event.workflow, "wf");
    assert_eq!(event.revision, 7);
    assert_eq!(event.kind, "started");
    assert_eq!(event.data, serde_json::json!({ "a": 1 }));
    assert!(event.at >= before && event.at <= Utc::now());
}

#[test]
fn the_default_migrate_rejects_any_other_version() {
    assert!(matches!(
        <Plain as State>::migrate(2, serde_json::json!({ "n": 1 })),
        Err(Error::Version(2))
    ));
}

#[test]
fn nats_wraps_a_display_error() {
    let error = crate::error::nats(std::io::Error::other("boom"));
    assert_eq!(error.to_string(), "nats: boom");
    assert!(error.source().is_some());
}
