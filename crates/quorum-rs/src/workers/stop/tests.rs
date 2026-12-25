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
