use super::{CliRun, DEFAULT_CLI_RESUME_READ_SHARE, RunUsage, SessionStore, UsageTotals};
use crate::providers::cache_rules::{ANTHROPIC_LIFETIME, CacheRules};
use std::time::{Duration, Instant};

fn lifetime() -> Duration {
    Duration::from_secs(
        CacheRules {
            lifetimes: vec![ANTHROPIC_LIFETIME],
            ..Default::default()
        }
        .lifetime_secs(None),
    )
}

fn cached(read: u64) -> UsageTotals {
    UsageTotals {
        cached_tokens: read,
        ..Default::default()
    }
}

/// A run's totals: `input` tokens in all, `read` of them from cache.
fn ran(input: u64, read: u64) -> UsageTotals {
    UsageTotals {
        input_tokens: input,
        cached_tokens: read,
        ..Default::default()
    }
}

/// The input a seat's earlier run of the session sent, as test data.
const PREVIOUS_INPUT: u64 = 40_000;

fn run(started: Instant, took: Duration, resumed: bool) -> CliRun {
    CliRun {
        started,
        ended: started + took,
        resumed,
        cache_lifetime: ANTHROPIC_LIFETIME,
    }
}

fn usage(dir: &tempfile::TempDir) -> RunUsage {
    RunUsage::new(SessionStore::with_path(dir.path().join("s.json")))
}

#[tokio::test]
async fn a_fresh_session_expects_no_read_and_a_resumed_one_within_the_lifetime_does() {
    let dir = tempfile::tempdir().unwrap();
    let usage = usage(&dir);
    let session = uuid::Uuid::new_v4().to_string();
    let took = lifetime() * 2;
    let wait = lifetime() / 2;
    let first = Instant::now();
    let second = first + took + wait;

    usage
        .record("phase", &session, "a", cached(0), run(first, took, false))
        .await;
    let fresh = usage.take_cache("phase");
    assert_eq!(
        (fresh.requests, fresh.reads_expected, fresh.reads),
        (1, 0, 0)
    );
    assert_eq!(fresh.longest_gap_secs, None);

    usage
        .record("phase", &session, "a", cached(40), run(second, took, true))
        .await;
    let resumed = usage.take_cache("phase");
    assert_eq!(
        (resumed.requests, resumed.reads_expected, resumed.reads),
        (1, 1, 1),
        "the gap counts from the end of the previous run"
    );
    assert_eq!(resumed.longest_gap_secs, Some(wait.as_secs_f64()));
}

#[tokio::test]
async fn a_resumed_session_past_the_lifetime_expects_no_read() {
    let dir = tempfile::tempdir().unwrap();
    let usage = usage(&dir);
    let session = uuid::Uuid::new_v4().to_string();
    let took = Duration::from_secs(1);
    let wait = lifetime() + took;
    let first = Instant::now();

    usage
        .record("phase", &session, "a", cached(0), run(first, took, false))
        .await;
    usage
        .record(
            "phase",
            &session,
            "a",
            cached(0),
            run(first + took + wait, took, true),
        )
        .await;
    let phase = usage.take_cache("phase");
    assert_eq!(
        (phase.requests, phase.reads_expected, phase.reads),
        (2, 0, 0)
    );
    assert_eq!(phase.longest_gap_secs, Some(wait.as_secs_f64()));
    assert_eq!(usage.take_cache("phase"), Default::default(), "taken once");
}

#[tokio::test]
async fn a_restarted_session_expects_no_read_whatever_the_gap() {
    let dir = tempfile::tempdir().unwrap();
    let usage = usage(&dir);
    let session = uuid::Uuid::new_v4().to_string();
    let took = Duration::from_secs(1);
    let first = Instant::now();

    usage
        .record("phase", &session, "a", cached(0), run(first, took, false))
        .await;
    usage
        .record(
            "phase",
            &session,
            "a",
            cached(0),
            run(first + took, took, false),
        )
        .await;
    let phase = usage.take_cache("phase");
    assert_eq!((phase.requests, phase.reads_expected), (2, 0));
}

/// Runs a first run of `PREVIOUS_INPUT` tokens and a resumed run within the
/// lifetime that reports `read` cached tokens; returns the resumed run's use.
async fn resumed_reading(read: u64) -> crate::providers::cache_tracker::CacheUsage {
    let dir = tempfile::tempdir().unwrap();
    let usage = usage(&dir);
    let session = uuid::Uuid::new_v4().to_string();
    let took = Duration::from_secs(1);
    let first = Instant::now();
    usage
        .record(
            "phase",
            &session,
            "a",
            ran(PREVIOUS_INPUT, 0),
            run(first, took, false),
        )
        .await;
    usage.take_cache("phase");
    usage
        .record(
            "phase",
            &session,
            "a",
            ran(PREVIOUS_INPUT + read, read),
            run(first + took * 2, took, true),
        )
        .await;
    usage.take_cache("phase")
}

#[tokio::test]
async fn a_resumed_run_reading_only_a_small_prefix_is_expected_but_not_read() {
    let small = (PREVIOUS_INPUT as f64 * DEFAULT_CLI_RESUME_READ_SHARE / 2.0) as u64;
    let phase = resumed_reading(small).await;
    assert_eq!(
        (phase.requests, phase.reads_expected, phase.reads),
        (1, 1, 0),
        "a cold resume reads only the CLI's own prefix"
    );
}

#[tokio::test]
async fn a_resumed_run_reading_about_the_previous_run_s_input_is_read() {
    let phase = resumed_reading(PREVIOUS_INPUT).await;
    assert_eq!(
        (phase.requests, phase.reads_expected, phase.reads),
        (1, 1, 1)
    );
}

#[tokio::test]
async fn a_first_run_reporting_cached_tokens_expects_none_and_reads_none() {
    let dir = tempfile::tempdir().unwrap();
    let usage = usage(&dir);
    let session = uuid::Uuid::new_v4().to_string();
    usage
        .record(
            "phase",
            &session,
            "a",
            ran(PREVIOUS_INPUT, PREVIOUS_INPUT),
            run(Instant::now(), Duration::from_secs(1), false),
        )
        .await;
    let phase = usage.take_cache("phase");
    assert_eq!(
        (phase.requests, phase.reads_expected, phase.reads),
        (1, 0, 0),
        "a new session has no prefix of its own to read"
    );
}
