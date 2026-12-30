use super::*;

/// How many jobs `stops` remembers.
fn len(stops: &JobStops) -> usize {
    stops.lock().len()
}

#[test]
fn a_stop_cancels_running_and_later_tasks_of_its_job_only() {
    let stops = JobStops::new(Duration::from_secs(60));
    let running = stops.start("j1");
    let other = stops.start("j2");
    stops.stop("j1");
    assert!(running.token.is_cancelled());
    assert!(!other.token.is_cancelled());
    assert!(stops.start("j1").token.is_cancelled());
}

#[test]
fn an_unstopped_job_is_forgotten_when_its_last_task_ends() {
    let stops = JobStops::new(Duration::from_secs(60));
    let a = stops.start("j1");
    let b = stops.start("j1");
    drop(a);
    assert_eq!(len(&stops), 1);
    drop(b);
    assert_eq!(len(&stops), 0);
}

#[test]
fn a_stopped_job_is_forgotten_after_the_retention() {
    let stops = JobStops::new(Duration::ZERO);
    stops.stop("j1");
    assert!(!stops.start("j1").token.is_cancelled());
}

#[test]
fn a_message_stops_the_job_its_subject_and_its_text_both_name() {
    let stopped = |job: &str, text: &str| {
        let message = async_nats::Message {
            subject: format!("nsed.{job}.result.event.job_stop").into(),
            reply: None,
            payload: text.to_string().into(),
            headers: None,
            status: None,
            description: None,
            length: 0,
        };
        stopped_job(&message, "nsed")
    };
    assert_eq!(stopped("j1", r#"{"job_id":"j1"}"#).as_deref(), Some("j1"));
    let more = r#"{"job_id":"room 1.b","round":2}"#;
    assert_eq!(stopped("room_1_b", more).as_deref(), Some("room_1_b"));
    let receipt = r#"{"stream":"jobs","seq":1}"#;
    for text in [receipt, r#"{"job_id":"j2"}"#, "{}", ""] {
        assert_eq!(stopped("j1", text), None, "{text}");
    }
}
