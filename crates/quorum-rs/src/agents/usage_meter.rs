//! What the model calls behind one task have used so far, held outside the
//! task so the worker can still read it after the task is dropped.

use super::TokenUsage;
use std::future::Future;
use std::sync::{Arc, Mutex};

tokio::task_local! {
    static METER: Arc<UsageMeter>;
}

/// The usage of one task's model calls and how many of them are unanswered.
#[derive(Debug, Default)]
pub(crate) struct UsageMeter(Mutex<MeterReading>);

/// A [`UsageMeter`] at one moment.
#[derive(Debug, Default, Clone)]
pub(crate) struct MeterReading {
    /// What the answered calls used; `None` before the first one answers.
    pub usage: Option<TokenUsage>,
    /// Calls issued that have not answered.
    pub calls_in_flight: u32,
}

impl UsageMeter {
    /// Runs `fut` with this meter counting the model calls made inside it.
    pub(crate) async fn measure<F: Future>(self: &Arc<Self>, fut: F) -> F::Output {
        METER.scope(self.clone(), fut).await
    }

    pub(crate) fn reading(&self) -> MeterReading {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    fn update(&self, f: impl FnOnce(&mut MeterReading)) {
        f(&mut self.0.lock().unwrap_or_else(|e| e.into_inner()));
    }
}

/// One model call on the current task's meter, counted in flight from
/// [`MeteredCall::begin`] until [`MeteredCall::end`]. A call dropped before it
/// ends stays counted in flight.
#[derive(Debug)]
pub(crate) struct MeteredCall(Option<Arc<UsageMeter>>);

impl MeteredCall {
    pub(crate) fn begin() -> Self {
        let meter = METER.try_with(Arc::clone).ok();
        if let Some(m) = &meter {
            m.update(|r| r.calls_in_flight += 1);
        }
        Self(meter)
    }

    /// The call answered; `usage` is what it used, `None` when it failed.
    pub(crate) fn end(self, usage: Option<&TokenUsage>) {
        if let Some(m) = self.0 {
            m.update(|r| {
                r.calls_in_flight = r.calls_in_flight.saturating_sub(1);
                if let Some(u) = usage {
                    add(r.usage.get_or_insert_with(TokenUsage::default), u);
                }
            });
        }
    }
}

/// Adds `usage` to what the current task has spent on its model calls.
///
/// The worker reports this spend on the task's `.failed` marker when the task
/// fails or its job is stopped before the task answers. Calls made through an
/// [`AiModel`](crate::llms::AiModel) client inside
/// [`ProposerEvaluatorAgent`](crate::agents::ProposerEvaluatorAgent) are counted
/// already; an agent that calls a model by other means calls this once per
/// answered call. Outside a worker task it does nothing.
pub fn record_usage(usage: &TokenUsage) {
    let _ = METER
        .try_with(|m| m.update(|r| add(r.usage.get_or_insert_with(TokenUsage::default), usage)));
}

fn add(total: &mut TokenUsage, call: &TokenUsage) {
    fn sum<T: Copy>(a: Option<T>, b: Option<T>, f: impl Fn(T, T) -> T) -> Option<T> {
        match (a, b) {
            (Some(a), Some(b)) => Some(f(a, b)),
            (a, b) => a.or(b),
        }
    }
    total.input_tokens = total.input_tokens.saturating_add(call.input_tokens);
    total.output_tokens = total.output_tokens.saturating_add(call.output_tokens);
    total.reported_cost_usd = sum(total.reported_cost_usd, call.reported_cost_usd, |a, b| {
        a + b
    });
    total.estimated_cost_usd = sum(total.estimated_cost_usd, call.estimated_cost_usd, |a, b| {
        a + b
    });
    total.cached_tokens = sum(total.cached_tokens, call.cached_tokens, u32::saturating_add);
    total.cache_write_tokens = sum(
        total.cache_write_tokens,
        call.cache_write_tokens,
        u32::saturating_add,
    );
    total.own_account_cost_usd = sum(
        total.own_account_cost_usd,
        call.own_account_cost_usd,
        |a, b| a + b,
    );
}
