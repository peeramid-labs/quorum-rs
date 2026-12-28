//! What a seat's route should read from its prompt cache, and whether it did.
//!
//! For each conversation a seat names ([`AgentConfig::cache_session`]) the
//! tracker remembers the stable opening it last sent, as a length and a
//! digest of its bytes, and when. Before a request it says whether the route
//! should read that opening from cache: the same opening, sent again within
//! the route's cache lifetime, at or above the route's minimum cacheable
//! length. After the response it sets that expectation against the cached
//! tokens the provider reported.
//!
//! The tracker is in-process and bounded. When the phases of one job run in
//! different processes, or a seat's entry was dropped, it reports a first
//! request more often than there was one.
//!
//! [`AgentConfig::cache_session`]: crate::agents::config::AgentConfig::cache_session

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

/// The cache lifetime assumed for a route whose rules state none, in seconds.
pub const DEFAULT_CACHE_LIFETIME_SECS: u64 = 300;

/// The shortest prompt prefix, in tokens, assumed cacheable on a route whose
/// rules state none.
pub const DEFAULT_MIN_CACHEABLE_TOKENS: u32 = 1024;

/// How many conversations the tracker holds before it drops the least
/// recently used.
const TRACKED_CONVERSATIONS: usize = 4096;

/// How a request's cache read turned out against what was expected.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CacheOutcome {
    /// A read was expected and the provider reported cached tokens.
    ReadAsExpected,
    /// A read was expected and the provider reported none.
    ExpectedNotRead,
    /// No read was expected; see [`CacheMissReason`].
    NotExpected,
    /// The route reports no cache counts.
    NotReported,
}

/// Why no cached read was expected for a request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CacheMissReason {
    /// The first request of this conversation the tracker has seen.
    FirstRequest,
    /// The stable opening differs from the one sent before.
    OpeningChanged,
    /// More time passed since the previous request than the route caches.
    LifetimePassed,
    /// The opening is shorter than the route caches.
    BelowMinimum,
}

/// What the tracker expects of one request before it is sent.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CacheExpectation {
    /// Whether the route should read the opening from cache.
    pub expected: bool,
    /// Why not, when no read is expected.
    pub reason: Option<CacheMissReason>,
    /// Seconds since the previous request of the conversation.
    pub seconds_since_previous: Option<f64>,
}

/// A request's expectation and its outcome.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CacheReport {
    pub expectation: CacheExpectation,
    pub outcome: CacheOutcome,
    /// Whether the provider reported cached tokens for the request.
    pub read: bool,
}

/// The cache use of a seat's requests in one phase, summed.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct CacheUsage {
    pub requests: u32,
    pub reads_expected: u32,
    pub reads: u32,
    pub longest_gap_secs: Option<f64>,
    pub repeated_tool_calls: u32,
}

impl CacheUsage {
    /// Counts one more request's report.
    pub fn add(&mut self, report: &CacheReport) {
        self.requests += 1;
        self.reads_expected += u32::from(report.expectation.expected);
        self.reads += u32::from(report.read);
        self.longest_gap_secs = max_gap(
            self.longest_gap_secs,
            report.expectation.seconds_since_previous,
        );
    }

    /// Folds in the requests of another attempt of the same phase.
    pub fn accumulate(&mut self, other: &Self) {
        self.requests += other.requests;
        self.reads_expected += other.reads_expected;
        self.reads += other.reads;
        self.longest_gap_secs = max_gap(self.longest_gap_secs, other.longest_gap_secs);
        self.repeated_tool_calls += other.repeated_tool_calls;
    }
}

fn max_gap(a: Option<f64>, b: Option<f64>) -> Option<f64> {
    match (a, b) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (a, b) => a.or(b),
    }
}

struct Seen {
    digest: [u8; 32],
    at: Instant,
    used: u64,
}

#[derive(Default)]
struct State {
    seen: HashMap<String, Seen>,
    reports: HashMap<String, CacheReport>,
    clock: u64,
}

/// The tracker of the process.
#[derive(Default)]
pub struct CacheTracker {
    state: Mutex<State>,
}

/// The process's tracker, shared by every route and seat.
pub fn tracker() -> &'static CacheTracker {
    static TRACKER: OnceLock<CacheTracker> = OnceLock::new();
    TRACKER.get_or_init(CacheTracker::default)
}

/// A request's stable opening: its bytes and their length in tokens.
#[derive(Debug, Clone, PartialEq)]
pub struct Opening {
    pub bytes: Vec<u8>,
    pub tokens: u32,
}

/// How long a route keeps a prefix and how long a prefix must be to be kept.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RouteLimits {
    pub lifetime_secs: u64,
    pub min_tokens: u32,
}

/// Cut from a request body at the tool block, the system blocks of a
/// Messages body and the messages through the first user message, with
/// `chars_per_token` for its length in tokens.
pub fn opening_of(body: &Value, chars_per_token: f64) -> Opening {
    let messages = body
        .get("messages")
        .or_else(|| body.get("input"))
        .and_then(Value::as_array)
        .map(|all| {
            let end = all
                .iter()
                .position(|m| m.get("role").and_then(Value::as_str) == Some("user"))
                .map_or(all.len(), |i| i + 1);
            all[..end].to_vec()
        })
        .unwrap_or_default();
    let mut bytes = serde_json::to_vec(&body.get("tools")).unwrap_or_default();
    if let Some(system) = body.get("system") {
        bytes.extend(serde_json::to_vec(system).unwrap_or_default());
    }
    bytes.extend(serde_json::to_vec(&messages).unwrap_or_default());
    let tokens = (bytes.len() as f64 / chars_per_token.max(0.1)) as u32;
    Opening { bytes, tokens }
}

impl CacheTracker {
    /// Notes the opening a request of `session` sends at `now` and says
    /// whether a route with `limits` should read it from cache.
    pub fn expect(
        &self,
        session: &str,
        opening: &Opening,
        limits: RouteLimits,
        now: Instant,
    ) -> CacheExpectation {
        let digest: [u8; 32] = Sha256::digest(&opening.bytes).into();
        let Ok(mut state) = self.state.lock() else {
            return CacheExpectation {
                expected: false,
                reason: Some(CacheMissReason::FirstRequest),
                seconds_since_previous: None,
            };
        };
        state.clock += 1;
        let used = state.clock;
        let previous = state.seen.insert(
            session.to_string(),
            Seen {
                digest,
                at: now,
                used,
            },
        );
        if state.seen.len() > TRACKED_CONVERSATIONS
            && let Some(oldest) = state
                .seen
                .iter()
                .min_by_key(|(_, s)| s.used)
                .map(|(k, _)| k.clone())
        {
            state.seen.remove(&oldest);
        }
        let seconds_since_previous = previous
            .as_ref()
            .map(|p| now.duration_since(p.at).as_secs_f64());
        let reason = match &previous {
            None => Some(CacheMissReason::FirstRequest),
            Some(_) if opening.tokens < limits.min_tokens => Some(CacheMissReason::BelowMinimum),
            Some(p) if p.digest != digest => Some(CacheMissReason::OpeningChanged),
            Some(_) if seconds_since_previous.is_some_and(|s| s > limits.lifetime_secs as f64) => {
                Some(CacheMissReason::LifetimePassed)
            }
            Some(_) => None,
        };
        CacheExpectation {
            expected: reason.is_none(),
            reason,
            seconds_since_previous,
        }
    }

    /// Moves the time of `session`'s last request to `at`, when it ended, so
    /// the gap before the next request counts from there.
    pub fn ended(&self, session: &str, at: Instant) {
        if let Ok(mut state) = self.state.lock()
            && let Some(seen) = state.seen.get_mut(session)
        {
            seen.at = at;
        }
    }

    /// Sets an expectation against the cached tokens the provider reported
    /// and keeps the report for [`Self::take_report`]. Any cached token is a
    /// read of the opening.
    pub fn settle(
        &self,
        session: &str,
        expectation: CacheExpectation,
        cached_tokens: Option<u32>,
    ) -> CacheReport {
        self.settle_read(session, expectation, cached_tokens.map(|n| n > 0))
    }

    /// Sets an expectation against whether the provider read the opening
    /// from cache, `None` when the route reports no cache counts, and keeps
    /// the report for [`Self::take_report`].
    pub fn settle_read(
        &self,
        session: &str,
        expectation: CacheExpectation,
        read: Option<bool>,
    ) -> CacheReport {
        let outcome = match (expectation.expected, read) {
            (_, None) => CacheOutcome::NotReported,
            (true, Some(true)) => CacheOutcome::ReadAsExpected,
            (true, Some(false)) => CacheOutcome::ExpectedNotRead,
            (false, Some(_)) => CacheOutcome::NotExpected,
        };
        let report = CacheReport {
            expectation,
            outcome,
            read: read.unwrap_or(false),
        };
        if let Ok(mut state) = self.state.lock() {
            if state.reports.len() > TRACKED_CONVERSATIONS {
                state.reports.clear();
            }
            state.reports.insert(session.to_string(), report);
        }
        report
    }

    /// The report of the last request of `session`, once.
    pub fn take_report(&self, session: &str) -> Option<CacheReport> {
        self.state.lock().ok()?.reports.remove(session)
    }
}

#[cfg(test)]
mod tests;
