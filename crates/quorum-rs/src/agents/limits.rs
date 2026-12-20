//! Usage limits and provider outages, handled one way for every agent.
//!
//! Each provider recognises a limit in its own errors with
//! [`ProviderFactory::limit_signal`], which returns a [`LimitSignal`]. The
//! [`ProviderRegistry`](crate::providers::ProviderRegistry) wraps every agent
//! it builds, so a phase that fails with a recognised limit waits and runs
//! again under the agent's [`LimitPolicy`]. When the retries run out, the
//! phase fails with an [`Unavailable`] notice attached to its error, which the
//! worker reports with the failure.

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use super::{AgentContext, Evaluation, NsedAgent, Proposal, TaskDisposition};
use crate::providers::ProviderFactory;

/// Default [`LimitPolicy::retries`]: eight waits of
/// [`DEFAULT_LIMIT_WAIT_SECS`] outlast a 5-hour usage window.
pub const DEFAULT_LIMIT_RETRIES: u32 = 8;

/// Default [`LimitPolicy::wait_secs`]: 45 minutes.
pub const DEFAULT_LIMIT_WAIT_SECS: u64 = 2700;

/// The first wait for an overloaded or down provider that names no retry
/// time. Each further wait doubles it, up to eight times as long.
const BACKOFF_BASE_SECS: u64 = 30;

/// How an agent rides out a usage limit or an outage of its provider: how
/// many times a phase waits and runs again, and how long a wait for a usage
/// limit lasts.
///
/// Set per agent as `limits:` in the fleet YAML. The keys `limit_retries` and
/// `limit_wait_secs` are read as `retries` and `wait_secs`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(default)]
pub struct LimitPolicy {
    /// How many times a phase waits and runs again before the agent reports
    /// itself unavailable. `0` reports it at the first limit.
    #[serde(alias = "limit_retries")]
    pub retries: u32,
    /// Seconds a wait for a usage limit lasts when the provider names no
    /// retry time.
    #[serde(alias = "limit_wait_secs")]
    pub wait_secs: u64,
}

impl Default for LimitPolicy {
    fn default() -> Self {
        Self {
            retries: DEFAULT_LIMIT_RETRIES,
            wait_secs: DEFAULT_LIMIT_WAIT_SECS,
        }
    }
}

impl LimitPolicy {
    /// The wait before the next run after the `attempt`-th limit (counted
    /// from 0): the provider's retry time when it gave one, else
    /// [`Self::wait_secs`] for a usage limit, else 30 s doubling per attempt
    /// up to 240 s. The phase's work budget does not shorten it: the wait is
    /// for the provider, not work the agent does.
    fn wait(&self, signal: &LimitSignal, attempt: u32) -> Duration {
        if let Some(after) = signal.retry_after {
            return after;
        }
        match signal.kind {
            LimitKind::UsageLimit => Duration::from_secs(self.wait_secs),
            LimitKind::Overloaded | LimitKind::Outage => {
                Duration::from_secs(BACKOFF_BASE_SECS << attempt.min(3))
            }
        }
    }
}

/// What kind of limit a provider reported.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum LimitKind {
    /// The model account reached a usage, plan or quota limit.
    UsageLimit,
    /// HTTP 429 or 529, or the provider's own words for them: waits back off
    /// from 30 seconds.
    Overloaded,
    /// The provider is down.
    Outage,
}

/// A limit or outage a provider reported in an agent's error, as
/// [`ProviderFactory::limit_signal`] recognises it.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct LimitSignal {
    /// What the provider reported.
    pub kind: LimitKind,
    /// How long the provider asked the caller to wait, when it said.
    pub retry_after: Option<Duration>,
    /// When the limit resets, in the provider's own words, e.g.
    /// `7am (Europe/Madrid)`.
    pub resets: Option<String>,
}

impl LimitSignal {
    /// A signal of `kind` with no retry time and no reset time.
    pub fn new(kind: LimitKind) -> Self {
        Self {
            kind,
            retry_after: None,
            resets: None,
        }
    }

    /// The signal with the provider's retry time.
    pub fn with_retry_after(mut self, wait: Duration) -> Self {
        self.retry_after = Some(wait);
        self
    }

    /// The signal with the reset time in the provider's own words.
    pub fn with_resets(mut self, resets: impl Into<String>) -> Self {
        self.resets = Some(resets.into());
        self
    }
}

/// Why an agent cannot answer now. Attached as context to the error a phase
/// fails with once its limit retries run out; its `Display` is the sentence
/// a person reads.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Unavailable {
    /// The model account reached its usage limit. `resets` is the reset
    /// time in the provider's words, when it gave one.
    LimitReached { resets: Option<String> },
    /// The model is overloaded or down and did not answer.
    NotAnswering,
}

impl Unavailable {
    /// The reason the worker sends with the failure: `limit_reached` or
    /// `model_unavailable`.
    pub fn reason(&self) -> &'static str {
        match self {
            Self::LimitReached { .. } => "limit_reached",
            Self::NotAnswering => "model_unavailable",
        }
    }

    /// When the usage limit resets, when the provider said.
    pub fn resets(&self) -> Option<&str> {
        match self {
            Self::LimitReached { resets } => resets.as_deref(),
            Self::NotAnswering => None,
        }
    }
}

impl From<&LimitSignal> for Unavailable {
    fn from(signal: &LimitSignal) -> Self {
        match signal.kind {
            LimitKind::UsageLimit => Self::LimitReached {
                resets: signal.resets.clone(),
            },
            LimitKind::Overloaded | LimitKind::Outage => Self::NotAnswering,
        }
    }
}

impl std::fmt::Display for Unavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::LimitReached { resets: Some(at) } => write!(
                f,
                "the model account reached its usage limit, which resets {at}"
            ),
            Self::LimitReached { resets: None } => {
                write!(f, "the model account reached its usage limit")
            }
            Self::NotAnswering => write!(f, "the model is not answering"),
        }
    }
}

/// Runs `call` until it succeeds, fails with an error `classify` does not
/// recognise as a limit, or has waited `policy.retries` times. The last
/// limit error comes back with an [`Unavailable`] notice as its outermost
/// context.
async fn retry_on_limit<T, Fut>(
    agent: &str,
    phase: &str,
    policy: &LimitPolicy,
    classify: impl Fn(&anyhow::Error) -> Option<LimitSignal>,
    mut call: impl FnMut() -> Fut,
) -> Result<T>
where
    Fut: Future<Output = Result<T>>,
{
    let mut attempt: u32 = 0;
    loop {
        let err = match call().await {
            Ok(value) => return Ok(value),
            Err(err) => err,
        };
        let Some(signal) = classify(&err) else {
            return Err(err);
        };
        if attempt >= policy.retries {
            tracing::error!(
                agent,
                phase,
                attempt,
                kind = ?signal.kind,
                "limit retries exhausted; reporting the agent unavailable"
            );
            return Err(err
                .context(format!(
                    "agent '{agent}': {phase} limited; gave up after {attempt} retries"
                ))
                .context(Unavailable::from(&signal)));
        }
        let sleep = policy.wait(&signal, attempt);
        tracing::warn!(
            agent,
            phase,
            attempt,
            kind = ?signal.kind,
            sleep_secs = sleep.as_secs(),
            "provider limit: waiting, then running the phase again"
        );
        tokio::time::sleep(sleep).await;
        attempt += 1;
    }
}

/// An agent whose phases wait out the limits its provider recognises,
/// under its [`LimitPolicy`]. The registry wraps every agent it builds.
#[derive(Clone)]
pub(crate) struct LimitRetry {
    inner: Arc<dyn NsedAgent>,
    policy: LimitPolicy,
    provider: Arc<dyn ProviderFactory>,
}

impl LimitRetry {
    /// `inner`, its phases retried under `policy` on the limits `provider`
    /// recognises.
    pub(crate) fn wrap(
        inner: Arc<dyn NsedAgent>,
        policy: LimitPolicy,
        provider: Arc<dyn ProviderFactory>,
    ) -> Arc<dyn NsedAgent> {
        Arc::new(Self {
            inner,
            policy,
            provider,
        })
    }
}

impl std::fmt::Debug for LimitRetry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LimitRetry")
            .field("inner", &self.inner)
            .field("policy", &self.policy)
            .field("provider_type", &self.provider.provider_type())
            .finish()
    }
}

#[async_trait]
impl NsedAgent for LimitRetry {
    async fn propose(&self, context: &AgentContext) -> Result<Proposal> {
        retry_on_limit(
            &self.inner.name(),
            "propose",
            &self.policy,
            |e| self.provider.limit_signal(e),
            || self.inner.propose(context),
        )
        .await
    }

    async fn evaluate(&self, context: &AgentContext) -> Result<Vec<(String, Evaluation)>> {
        retry_on_limit(
            &self.inner.name(),
            "evaluate",
            &self.policy,
            |e| self.provider.limit_signal(e),
            || self.inner.evaluate(context),
        )
        .await
    }

    fn name(&self) -> String {
        self.inner.name()
    }

    fn task_disposition(&self, context: &AgentContext, action: &str) -> TaskDisposition {
        self.inner.task_disposition(context, action)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::time::Instant;

    const QUICK: Duration = Duration::from_millis(5);

    /// Recognises errors whose text starts with `limit`.
    fn classify(err: &anyhow::Error) -> Option<LimitSignal> {
        err.to_string()
            .starts_with("limit")
            .then(|| LimitSignal::new(LimitKind::UsageLimit).with_resets("7am"))
    }

    fn policy(retries: u32) -> LimitPolicy {
        LimitPolicy {
            retries,
            wait_secs: 0,
        }
    }

    /// Runs the loop over `outcomes`, one per call; returns the result and
    /// the number of calls.
    async fn run(policy: LimitPolicy, outcomes: &[&'static str]) -> (Result<&'static str>, u32) {
        let calls = AtomicU32::new(0);
        let result = retry_on_limit("Avatar", "propose", &policy, classify, || {
            let n = calls.fetch_add(1, Ordering::SeqCst) as usize;
            let outcome = outcomes[n.min(outcomes.len() - 1)];
            async move {
                match outcome {
                    "ok" => Ok("answer"),
                    failure => Err(anyhow::anyhow!(failure)),
                }
            }
        })
        .await;
        (result, calls.load(Ordering::SeqCst))
    }

    #[tokio::test]
    async fn a_limit_is_retried_then_reported_unavailable() {
        let (result, calls) = run(policy(2), &["limit hit"]).await;
        let err = result.unwrap_err();
        assert_eq!(calls, 3, "one run and two retries");
        let notice = err.downcast_ref::<Unavailable>().expect("notice attached");
        assert_eq!(notice.reason(), "limit_reached");
        assert_eq!(
            err.to_string(),
            "the model account reached its usage limit, which resets 7am"
        );
        assert!(format!("{err:#}").contains("gave up after 2 retries"));
        assert!(format!("{err:#}").contains("limit hit"));
    }

    #[tokio::test]
    async fn a_limit_that_clears_returns_the_answer() {
        let (result, calls) = run(policy(3), &["limit hit", "ok"]).await;
        assert_eq!(result.unwrap(), "answer");
        assert_eq!(calls, 2);
    }

    #[tokio::test]
    async fn no_retries_reports_the_first_limit() {
        let (result, calls) = run(policy(0), &["limit hit"]).await;
        assert!(result.unwrap_err().downcast_ref::<Unavailable>().is_some());
        assert_eq!(calls, 1);
    }

    #[tokio::test]
    async fn an_error_that_is_no_limit_passes_through_unchanged() {
        let (result, calls) = run(policy(5), &["process crashed"]).await;
        let err = result.unwrap_err();
        assert_eq!(calls, 1);
        assert_eq!(format!("{err:#}"), "process crashed");
        assert!(err.downcast_ref::<Unavailable>().is_none());
    }

    /// Fails every phase with "overloaded"; counts its runs.
    #[derive(Debug, Clone, Default)]
    struct Busy(Arc<AtomicU32>);

    #[async_trait]
    impl NsedAgent for Busy {
        async fn propose(&self, _context: &AgentContext) -> Result<Proposal> {
            self.0.fetch_add(1, Ordering::SeqCst);
            anyhow::bail!("overloaded")
        }
        async fn evaluate(&self, _context: &AgentContext) -> Result<Vec<(String, Evaluation)>> {
            self.0.fetch_add(1, Ordering::SeqCst);
            anyhow::bail!("overloaded")
        }
        fn name(&self) -> String {
            "Busy".into()
        }
    }

    /// Recognises "overloaded" with a retry time of `RETRY_AFTER`.
    struct BusyProvider;
    const RETRY_AFTER: Duration = Duration::from_millis(150);

    impl ProviderFactory for BusyProvider {
        fn provider_type(&self) -> &str {
            "busy"
        }
        fn build_agent(
            &self,
            _agent_config: &crate::agents::config::AgentConfig,
            _provider: &crate::config::ProviderEntry,
        ) -> Result<Option<Arc<dyn NsedAgent>>> {
            Ok(None)
        }
        fn limit_signal(&self, error: &anyhow::Error) -> Option<LimitSignal> {
            (error.to_string() == "overloaded")
                .then(|| LimitSignal::new(LimitKind::Overloaded).with_retry_after(RETRY_AFTER))
        }
    }

    #[tokio::test]
    async fn the_providers_retry_time_is_waited_beyond_the_phase_budget() {
        let runs = Arc::new(AtomicU32::new(0));
        let agent = LimitRetry::wrap(
            Arc::new(Busy(runs.clone())),
            policy(1),
            Arc::new(BusyProvider),
        );
        let ctx = AgentContext {
            phase_budget_remaining_secs: 0.001,
            ..Default::default()
        };
        let started = Instant::now();
        let err = agent.evaluate(&ctx).await.unwrap_err();
        assert!(
            started.elapsed() >= RETRY_AFTER,
            "waited {:?}",
            started.elapsed()
        );
        assert_eq!(runs.load(Ordering::SeqCst), 2);
        assert_eq!(
            err.downcast_ref::<Unavailable>(),
            Some(&Unavailable::NotAnswering)
        );
        assert_eq!(agent.name(), "Busy");
        assert_eq!(
            agent.task_disposition(&ctx, "propose"),
            TaskDisposition::Work
        );
        assert!(format!("{agent:?}").contains("busy"));
    }

    #[test]
    fn the_wait_is_the_retry_time_else_the_policy_else_a_backoff() {
        let policy = LimitPolicy::default();
        let usage = LimitSignal::new(LimitKind::UsageLimit);
        assert_eq!(
            policy.wait(&usage, 5),
            Duration::from_secs(DEFAULT_LIMIT_WAIT_SECS)
        );
        assert_eq!(
            policy.wait(&usage.clone().with_retry_after(QUICK), 0),
            QUICK
        );
        let busy = LimitSignal::new(LimitKind::Outage);
        let waits: Vec<u64> = (0..6).map(|n| policy.wait(&busy, n).as_secs()).collect();
        assert_eq!(waits, [30, 60, 120, 240, 240, 240]);
        assert_eq!(
            policy.wait(
                &LimitSignal::new(LimitKind::Overloaded).with_retry_after(QUICK),
                3
            ),
            QUICK
        );
    }

    #[test]
    fn a_policy_reads_its_keys_and_the_legacy_names() {
        let unset: LimitPolicy = serde_yaml::from_str("{}").unwrap();
        assert_eq!(unset, LimitPolicy::default());
        let new: LimitPolicy = serde_yaml::from_str("retries: 0\nwait_secs: 5\n").unwrap();
        let legacy: LimitPolicy =
            serde_yaml::from_str("limit_retries: 0\nlimit_wait_secs: 5\n").unwrap();
        assert_eq!(new, legacy);
        assert_eq!((new.retries, new.wait_secs), (0, 5));
    }

    #[test]
    fn a_notice_reads_as_one_plain_sentence() {
        let limited = Unavailable::LimitReached {
            resets: Some("7am (Europe/Madrid)".into()),
        };
        assert_eq!(limited.resets(), Some("7am (Europe/Madrid)"));
        assert_eq!(
            limited.to_string(),
            "the model account reached its usage limit, which resets 7am (Europe/Madrid)"
        );
        let no_reset = Unavailable::LimitReached { resets: None };
        assert_eq!(no_reset.resets(), None);
        assert_eq!(
            no_reset.to_string(),
            "the model account reached its usage limit"
        );
        assert_eq!(Unavailable::NotAnswering.reason(), "model_unavailable");
        assert_eq!(Unavailable::NotAnswering.resets(), None);
        assert_eq!(
            Unavailable::NotAnswering.to_string(),
            "the model is not answering"
        );
    }

    #[test]
    fn every_kind_maps_to_one_notice() {
        let usage = LimitSignal::new(LimitKind::UsageLimit).with_resets("3pm");
        assert_eq!(
            Unavailable::from(&usage),
            Unavailable::LimitReached {
                resets: Some("3pm".into())
            }
        );
        for kind in [LimitKind::Overloaded, LimitKind::Outage] {
            assert_eq!(
                Unavailable::from(&LimitSignal::new(kind).with_resets("ignored")),
                Unavailable::NotAnswering
            );
        }
    }
}
