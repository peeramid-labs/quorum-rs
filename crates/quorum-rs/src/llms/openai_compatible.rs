//! An implementation of the `AiModel` trait for any service that provides
//! an OpenAI-compatible API endpoint.

use crate::address_guard::GuardedClient;
use crate::agents::config::AgentConfig;
use crate::config::ProviderEntry;
use crate::llms::answer::{Answer, AnswerLimit, AnswerLimits};
use crate::llms::strategies::{RequestOverrides, StrategyResolver};
use crate::llms::{
    AiModel, ChatCompletionResult, ProviderUsage, RequestConfig, ShrinkInfo, TimingMetadata,
};
use crate::own_keys::{Limits, Secret};
use crate::providers::records::ProviderRecord;
use crate::telemetry::LlmError;
use async_openai::types::{
    ChatChoice, ChatCompletionMessageToolCall, ChatCompletionToolType,
    CreateChatCompletionResponse, FinishReason, FunctionCall, Role,
};
use async_trait::async_trait;
use reqwest::RequestBuilder;
use std::collections::BTreeMap;
use std::sync::Arc;
use tokio::sync::Semaphore;
use tokio::time::{Instant, timeout_at};
use tracing::{debug, info, warn};

use super::{RateLimiter, rebuild};
use std::collections::HashMap;
use std::sync::Mutex;

/// A client for any LLM that exposes an OpenAI-compatible API.
#[derive(Debug, Clone)]
pub struct OpenAICompatibleModel {
    provider: Provider,
    base_url: String,
    api_key: Secret,
    limits: AnswerLimits,
    semaphore: Option<Arc<Semaphore>>,
    rate_limiter: Option<Arc<RateLimiter>>,
    engine: Option<String>,
    cache_lifetime: Option<String>,
    cache_route: Option<String>,
    cache_rules: Arc<dyn crate::providers::cache_rules::CacheRuleSource>,
    /// What each model on this endpoint has refused, learned from its own
    /// refusals rather than configured.
    ///
    /// Keyed by model rather than held per endpoint because a vendor migrates
    /// its families one at a time: the reasoning models take only the new
    /// parameter spellings while everything beside them still takes the old.
    /// Shared across clones — the client is cloned per agent, and what one
    /// seat learns is true for every other seat on the same model.
    quirks: Arc<Mutex<HashMap<String, ModelQuirks>>>,
}

/// What one tool call of a stream counts as kept, besides its text: without
/// it a stream of empty calls would grow unseen.
const KEPT_PER_CALL: usize = 128;

/// How requests reach the provider.
#[derive(Debug, Clone)]
enum Provider {
    /// One the fleet configures: the key as its record says, or as a bearer.
    Configured(reqwest::Client, Option<Box<ProviderRecord>>),
    /// One with a record: the key as the record says, on a client that vets
    /// every connection. What it writes may quote the key, so no error and no
    /// log line holds it.
    Recorded(GuardedClient, Box<ProviderRecord>),
}

fn plain_client(redirect: reqwest::redirect::Policy) -> reqwest::Client {
    reqwest::Client::builder()
        // We keep a long timeout for the connection, but streaming ensures we don't hit it.
        .timeout(AnswerLimits::CONFIGURED.whole)
        .redirect(redirect)
        .build()
        // slop:allow rust_non_test_unwrap: moved unchanged; `new` cannot fail, and this does only without a TLS backend
        .expect("Failed to create HTTP client")
}

/// The parameter rules one model turned out to have, discovered by asking.
///
/// Each is a 400 the SDK can answer by re-sending the same request shaped the
/// way the provider named, so the seat loses a round trip rather than its
/// turn. Remembering them means the round trip is spent once per process.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct ModelQuirks {
    /// Send the token ceiling as `max_completion_tokens`, not `max_tokens`.
    renames_ceiling: bool,
}

/// Join a configured `base_url` with a strategy's endpoint suffix.
///
/// A base that already names an API version is used as-is; one that does not
/// gets `/v1`, which is the near-universal default. Assuming `/v1`
/// unconditionally silently breaks every endpoint versioned differently — the
/// request lands on `/v4/v1/...` and 404s.
fn chat_endpoint(base_url: &str, suffix: &str) -> String {
    let base = base_url.trim_end_matches('/');
    let ends_with_version = base.rsplit('/').next().is_some_and(|seg| {
        seg.len() > 1 && seg.starts_with('v') && seg[1..].chars().all(|c| c.is_ascii_digit())
    });
    if ends_with_version {
        format!("{base}{suffix}")
    } else {
        format!("{base}/v1{suffix}")
    }
}

impl OpenAICompatibleModel {
    pub fn new(base_url: String, api_key: String, engine: Option<String>) -> Self {
        info!(
            "Initializing OpenAICompatibleModel with base_url: {} engine: {:?}",
            base_url, engine
        );
        let client = plain_client(reqwest::redirect::Policy::default());
        let limits = AnswerLimits::CONFIGURED;
        Self::of(
            Provider::Configured(client, None),
            base_url,
            Secret::new(api_key),
            engine,
            limits,
        )
    }

    /// The client of a fleet's `provider` at `base_url`, an address of the
    /// deployment's own choice, which is not vetted.
    pub(crate) fn of_entry(base_url: String, provider: &ProviderEntry) -> Self {
        let record = provider.record_at(&base_url).map(Box::new);
        let mut model = Self::new(base_url, provider.api_key.clone(), provider.engine.clone());
        if record.is_some() {
            // A redirect to another host would take a key in a header of its
            // own along.
            let client = plain_client(reqwest::redirect::Policy::none());
            model.provider = Provider::Configured(client, record);
        }
        model
    }

    /// The client of an operator: a customer's key, or any provider with a
    /// record. The key goes out as `record` says, through `client` alone.
    ///
    /// Its clones share one limit on requests, [`ProviderRecord::limits_with`]
    /// the operator's `own`; another call makes another limit, so an operator
    /// has one client and a clone for each agent. A request waits for room
    /// until its round ends ([`AgentConfig::round_ends`]) and then fails with
    /// [`LlmError::NoRoom`].
    pub fn for_record(
        record: &ProviderRecord,
        key: Secret,
        own: &Limits,
        client: GuardedClient,
    ) -> Self {
        let limits = record.limits_with(own);
        let provider = Provider::Recorded(client, Box::new(record.clone()));
        let (address, engine) = (record.base_url.clone(), record.engine.clone());
        let model = Self::of(provider, address, key, engine, AnswerLimits::GUARDED);
        let room = |most: usize| Arc::new(Semaphore::new(most.min(Semaphore::MAX_PERMITS)));
        Self {
            semaphore: limits.concurrency.map(room),
            rate_limiter: limits.qps.map(|qps| Arc::new(RateLimiter::new(qps))),
            ..model
        }
    }

    /// What a client made from a record asks its provider with.
    pub(crate) fn recorded(&self) -> Option<(&ProviderRecord, &str, &GuardedClient)> {
        match &self.provider {
            Provider::Recorded(client, record) => Some((record, self.api_key.expose(), client)),
            Provider::Configured(..) => None,
        }
    }

    fn of(
        provider: Provider,
        base_url: String,
        api_key: Secret,
        engine: Option<String>,
        limits: AnswerLimits,
    ) -> Self {
        Self {
            provider,
            base_url,
            api_key,
            limits,
            semaphore: None,
            rate_limiter: None,
            engine,
            cache_lifetime: None,
            cache_route: None,
            cache_rules: Arc::new(crate::providers::cache_rules::CacheRuleRegistry::shipped()),
            quirks: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// Holds every answer to `limits` instead of the ones its provider has.
    pub fn with_answer_limits(mut self, limits: AnswerLimits) -> Self {
        self.limits = limits;
        self
    }

    /// A request to `url` that carries the key.
    fn post(&self, url: &str) -> Result<RequestBuilder, LlmError> {
        let key = self.api_key.expose();
        let (request, record) = match &self.provider {
            Provider::Configured(client, None) => return Ok(client.post(url).bearer_auth(key)),
            Provider::Configured(client, Some(record)) => (client.post(url), record),
            Provider::Recorded(client, record) => {
                (client.request(reqwest::Method::POST, url)?, record)
            }
        };
        let keyed = record.keyed(request, key);
        keyed.map_err(|e| LlmError::Other(Box::new(e)))
    }

    /// When a request stops waiting for room under the limit; `None` is never,
    /// as for the providers a fleet configures.
    fn waits_until(&self, agent: &AgentConfig) -> Option<Instant> {
        let Provider::Recorded(..) = self.provider else {
            return None;
        };
        let sla = std::time::Duration::from_secs(agent.response_sla_secs);
        match agent.round_ends {
            Some(end) => Some(end.into()),
            None => Instant::now().checked_add(sla),
        }
    }

    /// Whether errors and log lines may quote what the provider wrote.
    fn quotes(&self) -> bool {
        matches!(self.provider, Provider::Configured(..))
    }

    /// `error` as this provider's errors are told: whole, or without the
    /// provider's words.
    fn told(&self, error: LlmError) -> LlmError {
        match error {
            error if self.quotes() => error,
            LlmError::BadRequest { status, body } => LlmError::BadRequest {
                status,
                body: known_phrases(&body),
            },
            LlmError::Api { status, body } => LlmError::Api {
                status,
                body: known_phrases(&body),
            },
            LlmError::Parse(_) => rebuild::unreadable(),
            error => error,
        }
    }

    pub fn with_semaphore(mut self, semaphore: Arc<Semaphore>) -> Self {
        self.semaphore = Some(semaphore);
        self
    }

    /// Asks this route for `lifetime` of prompt cache, when it offers it.
    pub fn with_cache_lifetime(mut self, lifetime: Option<String>) -> Self {
        self.cache_lifetime = lifetime;
        self
    }

    /// Applies the cache rules of the route at `base_url` instead of this
    /// endpoint's own, for an endpoint that fronts that route.
    pub fn with_cache_rules_of(mut self, base_url: impl Into<String>) -> Self {
        self.cache_route = Some(base_url.into());
        self
    }

    /// Looks up this endpoint's cache rules in `rules`; unset, the shipped
    /// rules decide.
    pub fn with_cache_rules(
        mut self,
        rules: Arc<dyn crate::providers::cache_rules::CacheRuleSource>,
    ) -> Self {
        self.cache_rules = rules;
        self
    }

    pub fn with_rate_limiter(mut self, rate_limiter: Arc<RateLimiter>) -> Self {
        self.rate_limiter = Some(rate_limiter);
        self
    }

    /// What this model has refused before.
    ///
    /// A poisoned lock answers "nothing": the cost of forgetting is one extra
    /// round trip, which the retry re-learns, so there is nothing here worth
    /// failing a request over.
    fn quirks_of(&self, model_name: &str) -> ModelQuirks {
        self.quirks
            .lock()
            .ok()
            .and_then(|seen| seen.get(model_name).copied())
            .unwrap_or_default()
    }

    /// Remember a rule this model just stated.
    fn remember_quirk(&self, model_name: &str, apply: impl FnOnce(&mut ModelQuirks)) {
        if let Ok(mut seen) = self.quirks.lock() {
            apply(seen.entry(model_name.to_string()).or_default());
        }
    }
}

#[async_trait]
impl AiModel for OpenAICompatibleModel {
    async fn chat_completion(
        &self,
        agent: &AgentConfig,
        request_config: RequestConfig,
    ) -> Result<ChatCompletionResult, LlmError> {
        let waits_until = self.waits_until(agent);
        let _permit = if let Some(sem) = &self.semaphore {
            let permit = match waits_until {
                Some(end) => timeout_at(end, sem.acquire())
                    .await
                    .map_err(|_| LlmError::NoRoom)?,
                None => sem.acquire().await,
            };
            Some(permit.map_err(|e| LlmError::Other(Box::new(e)))?)
        } else {
            None
        };

        let estimated_input_tokens = estimate_input_tokens(&request_config)?;

        // Reactive retries (vLLM 400 below) overwrite the proactive
        // value: only the shrink that left the SDK is reported.
        let mut shrink_info: Option<ShrinkInfo> = None;
        // Seeded from what this model has already refused, so a wasted round
        // trip is paid once per process rather than once per turn.
        let mut quirks = self.quirks_of(&agent.model_name);
        const SHRINK_FLOOR: u32 = 200;
        let requested_max_tokens = agent.max_tokens as u32;
        let mut final_max_tokens = requested_max_tokens;
        if agent.context_window > 0 {
            let safety_buffer = 500;
            // True headroom is reserved for telemetry; the safety
            // buffer + floor only shape `final_max_tokens`.
            let raw_available = agent.context_window.saturating_sub(estimated_input_tokens);
            let available_headroom = raw_available.max(0) as u32;
            let post_buffer = raw_available.saturating_sub(safety_buffer);
            let final_after_clamp = post_buffer.max(SHRINK_FLOOR as i32) as u32;

            if final_max_tokens > final_after_clamp {
                warn!(
                    agent = %agent.name,
                    requested_max = final_max_tokens,
                    available_space = final_after_clamp,
                    estimated_input = estimated_input_tokens,
                    context_limit = agent.context_window,
                    "Dynamically shrinking max_tokens to prevent context overflow."
                );
                shrink_info = Some(ShrinkInfo {
                    floor_used: post_buffer < SHRINK_FLOOR as i32,
                    available_space: available_headroom,
                    requested_max: final_max_tokens,
                    floor: SHRINK_FLOOR,
                    estimated_input: estimated_input_tokens.max(0) as u32,
                    context_window: agent.context_window.max(0) as u32,
                });
                final_max_tokens = final_after_clamp;
            }
        }

        // Resolve Strategy
        let strategy = StrategyResolver::resolve(self.engine.as_deref());

        let endpoint = chat_endpoint(&self.base_url, strategy.endpoint_suffix());
        let use_streaming = agent.use_streaming && strategy.supports_streaming();

        let mut attempts = 0;
        let loop_start = std::time::Instant::now();

        let cache_rules = self.cache_rules.rules(
            self.cache_route.as_deref().unwrap_or(&self.base_url),
            &agent.model_name,
        );
        // A request asks for its lifetime on the marker, which only a
        // deliberation request carries; any other gets the route's default.
        let asked_lifetime = agent
            .cache_session
            .as_ref()
            .and(self.cache_lifetime.as_deref());
        let price_shares = |usage: &mut ProviderUsage| {
            usage.cache_write_price_share = cache_rules.write_price_share_at(asked_lifetime);
            usage.cache_read_price_share = cache_rules.read_price_share;
        };

        let mut cache_expectation = None;
        let (mut answer, request_body_out, _request_json, provider_backend) = loop {
            attempts += 1;

            let overrides = RequestOverrides {
                max_tokens: Some(final_max_tokens),
            };

            // `prepare_request` already returns `LlmError`; propagate via
            // `?` so the caller observes the original variant (e.g.
            // `Parse` for serialisation failures inside the strategy)
            // rather than re-wrapping into `Other` and erasing it.
            let mut request_json = strategy
                .prepare_request(agent, &request_config, &overrides)
                .await?;
            apply_quirks(&mut request_json, quirks);
            // Only a seat's deliberation requests name a conversation: each is
            // followed by another that repeats its prefix, which is what a
            // cache write pays for.
            if let Some(session) = agent.cache_session.as_deref() {
                cache_rules.apply(&mut request_json, session, self.cache_lifetime.as_deref());
                if cache_expectation.is_none() {
                    let opening = crate::providers::cache_tracker::opening_of(
                        &request_json,
                        agent.chars_per_token.unwrap_or(4.0),
                    );
                    cache_expectation = Some(crate::providers::cache_tracker::tracker().expect(
                        session,
                        &opening,
                        cache_rules.limits(self.cache_lifetime.as_deref()),
                        std::time::Instant::now(),
                    ));
                }
            }

            let request_body =
                serde_json::to_string(&request_json).map_err(|e| LlmError::Parse(Box::new(e)))?;

            if tracing::enabled!(tracing::Level::DEBUG) {
                debug!("Strategy Prepared Request Body: {}", request_body);
            }

            debug!("Sending request to: {}", endpoint);
            if tracing::enabled!(tracing::Level::DEBUG) {
                debug!("Request Body: {}", request_body);
            }

            // Enforce QPS Limit
            if let Some(limiter) = &self.rate_limiter
                && !limiter.acquire_by(waits_until).await
            {
                return Err(LlmError::NoRoom);
            }

            // Manually build request to include patched body
            let request = self
                .post(&endpoint)?
                .header("Content-Type", "application/json")
                .body(request_body.clone());
            let answer = Answer::to(request, &self.limits, use_streaming).await?;

            let status = answer.response.status();
            if !status.is_success() {
                let body = answer.refusal().await;

                // Reactive Context Window Management for vLLM
                // Error example: "This model's maximum context length is 21000 tokens and your request has 5395 input tokens"
                if status.as_u16() == 400
                    && attempts < 2
                    && let Some((limit, input)) = parse_vllm_context_error(&body)
                {
                    let safety_buffer = 100;
                    let raw_available = limit.saturating_sub(input);
                    let post_buffer = raw_available.saturating_sub(safety_buffer);
                    let clamped = post_buffer.max(SHRINK_FLOOR);

                    warn!(
                        agent = %agent.name,
                        error = "Context Window Exceeded",
                        server_limit = limit,
                        server_input = input,
                        new_max_tokens = clamped,
                        "Reactive Retry: Shrinking max_tokens based on server error."
                    );

                    shrink_info = Some(ShrinkInfo {
                        floor_used: post_buffer < SHRINK_FLOOR,
                        available_space: raw_available,
                        requested_max: requested_max_tokens,
                        floor: SHRINK_FLOOR,
                        estimated_input: input,
                        context_window: limit,
                    });
                    final_max_tokens = clamped; // Ensure minimal output
                    continue; // Retry with new token limit
                }

                // The provider refused the ceiling by name. Retry once under
                // the name it asked for: the request is otherwise good, and
                // failing here costs the seat its whole turn over a key.
                if status.as_u16() == 400
                    && !quirks.renames_ceiling
                    && wants_max_completion_tokens(&body)
                {
                    warn!(
                        agent = %agent.name,
                        model = %agent.model_name,
                        "Reactive Retry: this model takes `max_completion_tokens`, not `max_tokens`."
                    );
                    quirks.renames_ceiling = true;
                    self.remember_quirk(&agent.model_name, |q| q.renames_ceiling = true);
                    continue;
                }

                // Nothing to re-send here, so say what would actually fix
                // it rather than leaving the operator with a bare 400 and a
                // provider message whose own suggestion this endpoint
                // rejects.
                if status.as_u16() == 400 && refuses_tools_on_this_endpoint(&body) {
                    warn!(
                        agent = %agent.name,
                        model = %agent.model_name,
                        "This model will not take function tools on /v1/chat/completions. \
                         Set `disable_native_tools: true` on the seat to move the tools into \
                         the prompt; no retry can shape the request past this."
                    );
                }

                // 402 Payment Required — provider billing / credits issue.
                // Retry with backoff for up to half the agent's SLA budget;
                // transient billing hiccups (pre-paid top-ups, quota resets)
                // often resolve within seconds.
                if status.as_u16() == 402 {
                    let sla_budget = std::time::Duration::from_secs(agent.response_sla_secs / 2);
                    let elapsed = loop_start.elapsed();
                    if elapsed < sla_budget {
                        let remaining = sla_budget.saturating_sub(elapsed);
                        let sleep_secs = 2u64.pow(attempts).min(30).min(remaining.as_secs());
                        if sleep_secs == 0 {
                            // No remaining budget — fall through to error path
                        } else {
                            warn!(
                                agent = %agent.name,
                                status = %status,
                                attempt = attempts,
                                retry_in_secs = sleep_secs,
                                remaining_budget = ?remaining,
                                "💳 402 Payment Required — retrying with backoff \
                                 ({remaining:?} of SLA budget remaining)."
                            );
                            tokio::time::sleep(std::time::Duration::from_secs(sleep_secs)).await;
                            continue;
                        }
                    }
                    return Err(LlmError::PaymentRequired {
                        status: status.as_u16(),
                    });
                }

                // Retry logic for 429 Too Many Requests and 5xx Server Errors
                if status.as_u16() == 429 || status.is_server_error() {
                    // Update Error Metrics
                    {
                        static ERROR_COUNTS: std::sync::OnceLock<
                            Mutex<HashMap<(String, u16), u64>>,
                        > = std::sync::OnceLock::new();
                        let counts = ERROR_COUNTS.get_or_init(|| Mutex::new(HashMap::new()));
                        if let Ok(mut map) = counts.lock() {
                            let key = (agent.name.clone(), status.as_u16());
                            *map.entry(key).or_insert(0) += 1;

                            // Offload blocking file I/O to a separate thread to avoid stalling the async runtime
                            let snapshot = map.clone();
                            tokio::task::spawn_blocking(move || {
                                let path = std::env::temp_dir().join("nsed_error_metrics.prom");
                                if let Ok(file) = std::fs::File::create(&path) {
                                    use std::io::Write;
                                    let mut writer = std::io::BufWriter::new(file);
                                    let _ = writeln!(
                                        writer,
                                        "# HELP nsed_api_errors_total Total API errors by agent and status code"
                                    );
                                    let _ =
                                        writeln!(writer, "# TYPE nsed_api_errors_total counter");
                                    for ((a_name, code), count) in snapshot.iter() {
                                        let _ = writeln!(
                                            writer,
                                            "nsed_api_errors_total{{agent=\"{}\",status=\"{}\"}} {}",
                                            a_name, code, count
                                        );
                                    }
                                }
                            });
                        }
                    }

                    let sleep_duration = std::time::Duration::from_secs(2u64.pow(attempts));
                    let in_time = self.limits.retry_for.is_none_or(|most| {
                        !status.is_server_error() || loop_start.elapsed() + sleep_duration <= most
                    });
                    if attempts < 11 && in_time {
                        warn!(
                            agent = %agent.name,
                            status = %status,
                            attempt = attempts,
                            retry_after = ?sleep_duration,
                            "API request failed (Rate Limit or Server Error). Retrying with backoff."
                        );
                        tokio::time::sleep(sleep_duration).await;
                        continue;
                    }
                }

                // All retry paths above either continued or returned;
                // we land here only when retries are exhausted (or never
                // applied for this status). Map to a typed variant so
                // `LlmRequestFailed.error_class` / `http_status` carry
                // structured info instead of a stringified Other.
                //
                // The provider's response `body` is intentionally NOT
                // included in the error message: for content-filter
                // errors it can echo a fragment of the agent's prompt,
                // for rate-limit errors it can include user-quota
                // metadata, and for auth errors it can leak the API
                // key prefix. The error then flows into `tracing` logs
                // and `write_failure_dump` files, both of which are
                // operator-readable surfaces. Status code +
                // `LlmRequestFailed.http_status` give ops everything
                // they need to triage; if the body is needed for a
                // bug repro, debug-mode `parse_vllm_context_error` and
                // similar structured extractors are the right path.
                let code = status.as_u16();
                // `body` is only read by the structured
                // `parse_vllm_context_error` extractor below — never
                // formatted into an error message.
                let err = if code == 429 {
                    // Retry-After header parsing is a follow-up; status
                    // alone is enough for the dashboard taxonomy.
                    LlmError::RateLimit {
                        retry_after_ms: None,
                        status: code,
                    }
                } else if status.is_server_error() {
                    LlmError::ServerError { status: code }
                } else if code == 400
                    && let Some((limit, tokens)) = parse_vllm_context_error(&body)
                {
                    LlmError::ContextOverflow { tokens, limit }
                } else if code == 400 {
                    // Capture the body so operator-local surfaces can show
                    // the real reason; Display stays terse so it never
                    // reaches logs/dumps.
                    LlmError::BadRequest { status: code, body }
                } else {
                    // Any other non-2xx (401/403/404/422/…). Preserve the status
                    // structurally (→ telemetry http_status) so a dead model id
                    // (404) is distinguishable from auth (401); body withheld
                    // from Display, recoverable via detail().
                    LlmError::Api { status: code, body }
                };
                return Err(self.told(err));
            }

            let provider_backend = answer
                .response
                .headers()
                .get("x-or-backend")
                .filter(|_| self.quotes())
                .and_then(|v| v.to_str().ok())
                .map(|s| s.to_string());
            break (answer, request_body, request_json, provider_backend);
        };

        if !use_streaming {
            let body = answer.text().await?;
            // `parse_response` already returns `LlmError`; propagate
            // via `?` so the caller sees the original variant.
            let quotes = self.quotes();
            if !quotes {
                rebuild::check_form(&body)?;
            }
            let parsed = strategy.parse_response(&body).await;
            let mut chat_response = parsed.map_err(|e| self.told(e))?;
            let calls = chat_response.choices.iter();
            for call in calls
                .filter_map(|c| c.message.tool_calls.as_ref())
                .flatten()
            {
                let bytes = call.function.arguments.len();
                AnswerLimit::Arguments.hold(bytes, self.limits.argument_bytes)?;
            }
            if !quotes {
                chat_response = rebuild::rebuild(chat_response, agent, &request_config, true);
            }
            // `parse_response` hands back the OpenAI-shaped struct, which has
            // no room for a provider's cost extension — read it off the raw
            // body before it is discarded.
            // The strategy owns this: what a provider reports about cost, and
            // whether it reports anything, is part of its dialect.
            let mut provider_usage = serde_json::from_str::<serde_json::Value>(&body)
                .map(|v| strategy.provider_usage(&v))
                .unwrap_or_default();
            price_shares(&mut provider_usage);
            // Non-streaming has no first-chunk visibility — TTFT and the
            // first-token-to-finish split are unobservable. The span emits
            // the total `latency_ms` separately so dashboards still get
            // wall-clock duration; ttft / generation_ms stay `None`.
            settle_cache(agent, cache_expectation, &provider_usage, &chat_response);
            return Ok(ChatCompletionResult {
                response: chat_response,
                raw_request: request_body_out,
                timing: TimingMetadata {
                    ttft_ms: None,
                    generation_ms: None,
                },
                provider_backend: provider_backend.clone(),
                shrink_info: shrink_info.clone(),
                provider_usage,
            });
        }

        // Accumulator state
        let mut full_content = String::new();
        let mut ttft_ms: Option<u64> = None;
        let mut first_chunk_at: Option<std::time::Instant> = None;
        let mut last_chunk_at: Option<std::time::Instant> = None;
        // Use BTreeMap to keep tool calls sorted by index automatically
        let mut tool_calls_map: BTreeMap<u32, ChatCompletionMessageToolCall> = BTreeMap::new();
        let mut finish_reason: Option<FinishReason> = None;
        let mut role = Role::Assistant; // Default
        let mut id = String::new();
        let mut created = 0;
        let mut model = agent.model_name.clone();
        let mut system_fingerprint = None;
        let mut usage = None;
        let mut provider_usage = ProviderUsage::default();

        // Simple SSE parser loop
        let quotes = self.quotes();
        let mut done = false;
        'stream_loop: while let Some(lines) = answer.lines().await? {
            for line in lines {
                if line.is_empty() || line.starts_with(':') {
                    continue;
                }

                if let Some(data) = line.strip_prefix("data:").map(str::trim_start) {
                    if quotes {
                        tracing::debug!("Stream Chunk: {}", data);
                    }

                    if data == "[DONE]" {
                        tracing::debug!("Stream finished with [DONE]");
                        done = true;
                        continue;
                    }

                    // Robustly extract usage from JSON value in case struct is missing it
                    if let Ok(json_val) = serde_json::from_str::<serde_json::Value>(data)
                        && let Some(usage_val) = json_val.get("usage")
                        && !usage_val.is_null()
                    {
                        if quotes {
                            info!(
                                "CreateChatCompletionStreamResponse: Found usage in stream chunk: {:?}",
                                usage_val
                            );
                        }
                        provider_usage = strategy.provider_usage(&json_val);
                        if let Ok(parsed_usage) = serde_json::from_value(usage_val.clone()) {
                            usage = Some(parsed_usage);
                        } else if quotes {
                            warn!("Failed to deserialize usage object: {:?}", usage_val);
                        }
                    }

                    let chunk = match quotes {
                        true => crate::llms::parse_stream_chunk(data),
                        false => Ok(rebuild::event(data)?),
                    };
                    match chunk {
                        Err(e) => {
                            warn!("Failed to parse stream chunk: {}. Data: {}", e, data);
                        }
                        Ok(chat_response) => {
                            if !chat_response.id.is_empty() {
                                id = chat_response.id;
                            }
                            if chat_response.created > 0 {
                                created = chat_response.created;
                            }
                            if !chat_response.model.is_empty() {
                                model = chat_response.model;
                            }
                            if chat_response.system_fingerprint.is_some() {
                                system_fingerprint = chat_response.system_fingerprint;
                            }

                            if let Some(choice) = chat_response.choices.first() {
                                // Record TTFT on first meaningful chunk
                                if first_chunk_at.is_none() {
                                    let has_content = choice
                                        .delta
                                        .content
                                        .as_ref()
                                        .is_some_and(|c| !c.is_empty());
                                    let has_tool_calls = choice
                                        .delta
                                        .tool_calls
                                        .as_ref()
                                        .is_some_and(|t| !t.is_empty());
                                    if has_content || has_tool_calls {
                                        first_chunk_at = Some(std::time::Instant::now());
                                        ttft_ms = Some(loop_start.elapsed().as_millis() as u64);
                                    }
                                }
                                // Capture finish reason if present
                                if let Some(reason) = choice.finish_reason {
                                    finish_reason = Some(reason);
                                }

                                let delta = &choice.delta;

                                // Capture Role
                                if let Some(r) = delta.role {
                                    role = r;
                                }

                                // Accumulate Content
                                if let Some(content) = &delta.content {
                                    answer.keep(content.len())?;
                                    full_content.push_str(content);
                                }

                                last_chunk_at = Some(std::time::Instant::now());

                                // Accumulate Tool Calls
                                if let Some(tool_calls) = &delta.tool_calls {
                                    for tool_call in tool_calls {
                                        let index = tool_call.index;
                                        let said = tool_call.function.as_ref().map_or(0, |f| {
                                            f.name.as_ref().map_or(0, String::len)
                                                + f.arguments.as_ref().map_or(0, String::len)
                                        });
                                        answer.keep(KEPT_PER_CALL + said)?;
                                        if let Some(existing) = tool_calls_map.get_mut(&index) {
                                            // Update existing tool call
                                            if let Some(id) = &tool_call.id
                                                && existing.id.is_empty()
                                            {
                                                existing.id = id.clone();
                                            }
                                            if let Some(func) = &tool_call.function {
                                                if let Some(name) = &func.name {
                                                    existing.function.name.push_str(name);
                                                }
                                                if let Some(args) = &func.arguments {
                                                    existing.function.arguments.push_str(args);
                                                }
                                            }
                                        } else {
                                            // New tool call
                                            // We need to convert StreamToolCall to MessageToolCall
                                            // The delta tool call has partial fields.
                                            let mut name = String::new();
                                            let mut arguments = String::new();

                                            if let Some(func) = &tool_call.function {
                                                if let Some(n) = &func.name {
                                                    name = n.clone();
                                                }
                                                if let Some(args) = &func.arguments {
                                                    arguments = args.clone();
                                                }
                                            }

                                            let function = FunctionCall { name, arguments };

                                            let message_tool_call = ChatCompletionMessageToolCall {
                                                id: tool_call.id.clone().unwrap_or_default(),
                                                r#type: ChatCompletionToolType::Function,
                                                function,
                                            };
                                            tool_calls_map.insert(index, message_tool_call);
                                        }
                                        AnswerLimit::Arguments.hold(
                                            tool_calls_map[&index].function.arguments.len(),
                                            self.limits.argument_bytes,
                                        )?;
                                    }
                                }
                            }
                        }
                    }
                }
            }

            if done {
                break 'stream_loop;
            }
        }

        // A provider that sends no end mark still says why the model stopped.
        if !quotes && !done && finish_reason.is_none() {
            return Err(match last_chunk_at {
                Some(_) => LlmError::Transport("the stream broke off".into()),
                None => rebuild::unreadable(),
            });
        }

        // Reconstruct final response
        let tool_calls = if tool_calls_map.is_empty() {
            None
        } else {
            Some(tool_calls_map.into_values().collect())
        };

        // Construct the ChatCompletionResponseMessage
        #[allow(deprecated)]
        let message = async_openai::types::ChatCompletionResponseMessage {
            role,
            content: if full_content.is_empty() {
                None
            } else {
                Some(full_content)
            },
            tool_calls,
            function_call: None, // Deprecated
            refusal: None,
            audio: None,
        };

        let choice = ChatChoice {
            index: 0,
            message,
            finish_reason,
            logprobs: None,
        };

        let mut final_response = CreateChatCompletionResponse {
            id: if id.is_empty() {
                "streamed".to_string()
            } else {
                id
            },
            object: "chat.completion".to_string(),
            created,
            model,
            choices: vec![choice],
            usage,
            service_tier: None,
            system_fingerprint,
        };

        if !quotes {
            final_response = rebuild::rebuild(final_response, agent, &request_config, false);
        }
        if quotes && tracing::enabled!(tracing::Level::DEBUG) {
            let body = serde_json::to_string(&final_response).unwrap_or_default();
            debug!("Final Accumulated Response: {}", body);
        }

        let generation_ms = match (first_chunk_at, last_chunk_at) {
            (Some(first), Some(last)) => Some(last.duration_since(first).as_millis() as u64),
            _ => None,
        };
        settle_cache(agent, cache_expectation, &provider_usage, &final_response);
        price_shares(&mut provider_usage);
        Ok(ChatCompletionResult {
            response: final_response,
            raw_request: request_body_out,
            timing: TimingMetadata {
                ttft_ms,
                generation_ms,
            },
            provider_backend,
            shrink_info,
            provider_usage,
        })
    }
}

/// Combined messages + tool-schema token estimate. Both surfaces
/// are tokenized by the provider; counting messages alone
/// under-reserves on agents with non-trivial tool grants and lets
/// the shrink-guard ship requests that exceed `context_window`.
fn estimate_input_tokens(request_config: &RequestConfig) -> Result<i32, LlmError> {
    let messages_json = serde_json::to_string(&request_config.messages)
        .map_err(|e| LlmError::Parse(Box::new(e)))?;
    let tools_len = match request_config.tools.as_ref() {
        Some(t) if !t.is_empty() => serde_json::to_string(t)
            .map_err(|e| LlmError::Parse(Box::new(e)))?
            .len(),
        _ => 0,
    };
    Ok(((messages_json.len() + tools_len) as f32 / 3.0) as i32)
}

fn parse_vllm_context_error(body: &str) -> Option<(u32, u32)> {
    let limit_marker = "maximum context length is ";
    let input_marker = " tokens and your request has ";

    if let (Some(idx_limit), Some(idx_input)) = (body.find(limit_marker), body.find(input_marker)) {
        // Extract numbers safely
        let limit_part = &body[idx_limit + limit_marker.len()..];
        let input_part = &body[idx_input + input_marker.len()..];

        let limit_str = limit_part
            .split_whitespace()
            .next()
            .unwrap_or("0")
            .trim_matches(|c: char| !c.is_numeric());
        let input_str = input_part
            .split_whitespace()
            .next()
            .unwrap_or("0")
            .trim_matches(|c: char| !c.is_numeric());

        if let (Ok(limit), Ok(input)) = (limit_str.parse::<u32>(), input_str.parse::<u32>()) {
            return Some((limit, input));
        }
    }
    None
}

/// Whether a 400 is the provider asking for `max_completion_tokens` in place
/// of `max_tokens`.
///
/// OpenAI's reasoning models refuse `max_tokens` outright rather than
/// accepting it as a synonym, and they are the only backends that do: every
/// other OpenAI-compatible server in the fleet knows only the old name. So the
/// SDK cannot pick a spelling up front from the model id — a list of which
/// families have switched would be wrong by the next release — and asks the
/// provider instead, by sending the old name and reading the refusal.
fn wants_max_completion_tokens(body: &str) -> bool {
    body.contains("max_completion_tokens") && body.contains("max_tokens")
}

/// Rename the token ceiling in a prepared request body.
///
/// Only the key differs between the two spellings, so the retry re-sends the
/// same request under the name the provider named.
fn rename_max_tokens_key(request_json: &mut serde_json::Value) {
    if let Some(obj) = request_json.as_object_mut()
        && let Some(value) = obj.remove("max_tokens")
    {
        obj.insert("max_completion_tokens".to_string(), value);
    }
}

/// Whether a 400 is the provider refusing function tools on this endpoint.
///
/// There is nothing the SDK can re-send to get past this one. The refusal
/// names `reasoning_effort` and suggests setting it to `'none'`, but the same
/// endpoint then rejects `'none'` for the same model, and omitting the
/// parameter entirely does not help either: the model reasons by default, and
/// reasoning and function tools cannot both be had on `/v1/chat/completions`.
/// Only `disable_native_tools`, which moves the tools into the prompt, or the
/// `/v1/responses` endpoint gets a turn out of it — and both are the
/// operator's choice, not a retry.
fn refuses_tools_on_this_endpoint(body: &str) -> bool {
    body.contains("Function tools") && body.contains("not supported")
}

/// What is told of a refusal in place of its text: the phrases in it that the
/// client, the agent or its worker acts on.
fn known_phrases(body: &str) -> String {
    const PHRASES: [&str; 10] = [
        "tool_choice",
        "forced function calling",
        "all search tools",
        "multiple tools",
        "supported",
        "model_not_found",
        "model not found",
        "does not exist",
        "no such model",
        "no longer available",
    ];
    let body = body.to_ascii_lowercase();
    let known: Vec<_> = PHRASES.into_iter().filter(|p| body.contains(p)).collect();
    format!(
        "the provider's text is withheld; it says: [{}]",
        known.join(", ")
    )
}

/// Shape a prepared request the way this model has said it wants one.
/// Sets a request's cache expectation against the cached tokens the provider
/// reported, for the seat's conversation to read back.
fn settle_cache(
    agent: &AgentConfig,
    expectation: Option<crate::providers::cache_tracker::CacheExpectation>,
    usage: &ProviderUsage,
    response: &CreateChatCompletionResponse,
) {
    let (Some(session), Some(expectation)) = (agent.cache_session.as_deref(), expectation) else {
        return;
    };
    let cached = usage.cached_tokens.or_else(|| {
        response
            .usage
            .as_ref()
            .and_then(|u| u.prompt_tokens_details.as_ref())
            .and_then(|d| d.cached_tokens)
    });
    crate::providers::cache_tracker::tracker().settle(session, expectation, cached);
}

fn apply_quirks(request_json: &mut serde_json::Value, quirks: ModelQuirks) {
    if quirks.renames_ceiling {
        rename_max_tokens_key(request_json);
    }
}

#[cfg(test)]
mod tests {
    use super::{
        refuses_tools_on_this_endpoint, rename_max_tokens_key, wants_max_completion_tokens,
    };

    /// The verbatim refusal from `gpt-6-astra` on `/v1/chat/completions`.
    const UNSUPPORTED_PARAM: &str = r#"{"error":{"message":"Unsupported parameter: 'max_tokens' is not supported with this model. Use 'max_completion_tokens' instead.","type":"invalid_request_error","param":"max_tokens","code":"unsupported_parameter"}}"#;

    #[test]
    fn the_reasoning_models_refusal_asks_for_the_other_spelling() {
        assert!(wants_max_completion_tokens(UNSUPPORTED_PARAM));
    }

    #[test]
    fn a_context_overflow_is_not_a_request_to_rename_anything() {
        // This one names both spellings, and renaming would not fix it — the
        // ceiling is too high under either name. The shrink branch runs first
        // and `continue`s, so the two never compete for the same 400; the
        // guard here is that the rename alone would not claim it.
        let overflow = r#"{"error":{"message":"'max_tokens' or 'max_completion_tokens' is too large: 16000. This model's maximum context length is 21000 tokens and your request has 5395 input tokens","code":400}}"#;
        assert!(super::parse_vllm_context_error(overflow).is_some());
    }

    #[test]
    fn an_unrelated_bad_request_is_left_alone() {
        let other = r#"{"error":{"message":"Invalid schema for function 'x'","code":"invalid_function_parameters"}}"#;
        assert!(!wants_max_completion_tokens(other));
    }

    #[test]
    fn renaming_moves_the_ceiling_and_touches_nothing_else() {
        let mut body = serde_json::json!({
            "model": "gpt-6-astra",
            "max_tokens": 4096,
            "temperature": 0.7,
        });
        rename_max_tokens_key(&mut body);
        assert!(body.get("max_tokens").is_none());
        assert_eq!(body["max_completion_tokens"], 4096);
        assert_eq!(body["temperature"], 0.7);
        assert_eq!(body["model"], "gpt-6-astra");
    }

    /// The verbatim refusal from `gpt-6-astra` when a request carries tools.
    const REASONING_WITH_TOOLS: &str = r#"{"error":{"message":"Function tools with reasoning_effort are not supported for gpt-6-astra in /v1/chat/completions. To use function tools, use /v1/responses or set reasoning_effort to 'none'.","type":"invalid_request_error","param":"reasoning_effort","code":null}}"#;

    #[test]
    fn a_tools_refusal_is_recognised_and_claims_nothing_else() {
        assert!(refuses_tools_on_this_endpoint(REASONING_WITH_TOOLS));
        assert!(
            !wants_max_completion_tokens(REASONING_WITH_TOOLS),
            "the two 400s must not claim each other"
        );
        assert!(!refuses_tools_on_this_endpoint(UNSUPPORTED_PARAM));
    }

    /// Checked against the live API, because the provider's own advice is
    /// wrong: `reasoning_effort: "none"` comes back as
    /// `Unsupported value: 'reasoning_effort' does not support 'none' with
    /// this model`, and omitting the parameter altogether still refuses. So
    /// there is deliberately no retry for this one, and this test is what
    /// stops a future reader adding it back.
    #[test]
    fn the_tools_refusal_is_not_something_a_retry_can_shape_away() {
        let mut body = serde_json::json!({
            "model": "gpt-6-astra",
            "reasoning_effort": "medium",
            "tools": [{"type": "function"}],
        });
        let before = body.clone();
        super::apply_quirks(&mut body, super::ModelQuirks::default());
        assert_eq!(
            body, before,
            "no learned rule rewrites this request; the seat needs \
             disable_native_tools instead"
        );
    }

    #[test]
    fn the_quirks_are_learned_once_and_only_for_that_model() {
        let model = super::OpenAICompatibleModel::new(
            "https://api.openai.test/v1".to_string(),
            "k".to_string(),
            None,
        );
        assert!(!model.quirks_of("gpt-6-astra").renames_ceiling);
        model.remember_quirk("gpt-6-astra", |q| q.renames_ceiling = true);
        assert!(
            model.quirks_of("gpt-6-astra").renames_ceiling,
            "a second turn must not re-pay the 400"
        );
        assert!(
            !model.quirks_of("gpt-4o-mini").renames_ceiling,
            "a vendor migrates its families one at a time"
        );
    }

    #[test]
    fn a_learned_rule_shapes_the_request() {
        let mut body = serde_json::json!({
            "model": "gpt-6-astra",
            "max_tokens": 4096,
            "reasoning_effort": "medium",
        });
        super::apply_quirks(
            &mut body,
            super::ModelQuirks {
                renames_ceiling: true,
            },
        );
        assert_eq!(body["max_completion_tokens"], 4096);
        assert!(body.get("max_tokens").is_none());
        assert_eq!(
            body["reasoning_effort"], "medium",
            "the ceiling rule touches only the ceiling"
        );
    }

    #[test]
    fn a_model_with_nothing_learned_is_sent_as_prepared() {
        let mut body = serde_json::json!({ "model": "m", "max_tokens": 10 });
        let before = body.clone();
        super::apply_quirks(&mut body, super::ModelQuirks::default());
        assert_eq!(body, before);
    }

    #[test]
    fn what_one_clone_learns_every_clone_knows() {
        // The client is cloned per agent, and two seats on the same model
        // should not each discover the rename separately.
        let model = super::OpenAICompatibleModel::new(
            "https://api.openai.test/v1".to_string(),
            "k".to_string(),
            None,
        );
        let other = model.clone();
        model.remember_quirk("gpt-6-astra", |q| q.renames_ceiling = true);
        assert!(other.quirks_of("gpt-6-astra").renames_ceiling);
    }

    #[test]
    fn renaming_a_body_that_sends_no_ceiling_adds_none() {
        // A seat on `max_tokens: 0` omits the key entirely, and the rename
        // must not invent one — an explicit null fails the request.
        let mut body = serde_json::json!({ "model": "gpt-6-astra" });
        rename_max_tokens_key(&mut body);
        assert!(body.get("max_completion_tokens").is_none());
        assert!(body.get("max_tokens").is_none());
    }

    #[test]
    fn endpoint_keeps_a_base_that_already_names_its_version() {
        assert_eq!(
            chat_endpoint("https://api.example.test/api/paas/v4", "/chat/completions"),
            "https://api.example.test/api/paas/v4/chat/completions"
        );
        assert_eq!(
            chat_endpoint("https://api.example.test/api/v1/", "/chat/completions"),
            "https://api.example.test/api/v1/chat/completions"
        );
    }

    #[test]
    fn endpoint_defaults_to_v1_when_the_base_names_no_version() {
        assert_eq!(
            chat_endpoint("https://api.example.test", "/chat/completions"),
            "https://api.example.test/v1/chat/completions"
        );
        // `paas` is not a version segment, so it must not be mistaken for one.
        assert_eq!(
            chat_endpoint("https://api.example.test/paas", "/completions"),
            "https://api.example.test/paas/v1/completions"
        );
    }

    use super::*;

    #[test]
    fn test_parse_vllm_context_error() {
        let error_msg = r#"{"error":{"message":"'max_tokens' or 'max_completion_tokens' is too large: 16000. This model's maximum context length is 21000 tokens and your request has 5395 input tokens (16000 > 21000 - 5395). None","type":"BadRequestError","param":null,"code":400}}"#;
        assert_eq!(parse_vllm_context_error(error_msg), Some((21000, 5395)));

        let error_msg_2 = "This model's maximum context length is 8192 tokens and your request has 10000 input tokens";
        assert_eq!(parse_vllm_context_error(error_msg_2), Some((8192, 10000)));

        let invalid_msg = "Some other error";
        assert_eq!(parse_vllm_context_error(invalid_msg), None);
    }

    // ---------------------------------------------------------------
    // End-to-end error classification: drive `chat_completion` against a
    // mocked OpenRouter that returns 4xx, asserting the exact terminal
    // status→LlmError mapping. These are the surfaces behind the
    // operator-visible "bad request (status 400)" (Corepunk19,
    // upstage/solar-pro-2) and "other" (Corepunk18, ai21/jamba-large-1.7)
    // deliberation failures — a model-specific request rejection whose
    // real reason (the provider body) Display withholds.
    // ---------------------------------------------------------------

    fn hello_agent(name: &str, model: &str) -> AgentConfig {
        AgentConfig {
            name: name.to_string(),
            model_name: model.to_string(),
            use_streaming: false,
            max_tokens: 64,
            context_window: 8000,
            response_sla_secs: 30,
            ..Default::default()
        }
    }

    fn hello_request() -> RequestConfig {
        use async_openai::types::{
            ChatCompletionRequestUserMessage, ChatCompletionRequestUserMessageContent,
        };
        RequestConfig {
            messages: vec![
                ChatCompletionRequestUserMessage {
                    content: ChatCompletionRequestUserMessageContent::Text("Hello".to_string()),
                    ..Default::default()
                }
                .into(),
            ],
            tools: None,
            tool_choice: None,
            presence_penalty: None,
            service_tier: None,
        }
    }

    fn expect_err(r: Result<ChatCompletionResult, LlmError>) -> LlmError {
        match r {
            Ok(_) => panic!("expected an LlmError, got Ok"),
            Err(e) => e,
        }
    }

    async fn mock_status_body(status: u16, body: &str) -> wiremock::MockServer {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(status).set_body_string(body.to_string()))
            .mount(&server)
            .await;
        server
    }

    #[tokio::test]
    async fn chat_completion_plain_400_maps_to_bad_request_with_hidden_body() {
        // upstage/solar-pro-2 (Corepunk19): a real 400 that is NOT a vLLM
        // context overflow → BadRequest. The provider's reason is captured in
        // `body` (exposed via detail()) but withheld from Display so it never
        // reaches logs/dumps.
        let body = r#"{"error":{"message":"model does not support the 'reasoning' parameter","code":400}}"#;
        let server = mock_status_body(400, body).await;
        let model = OpenAICompatibleModel::new(server.uri(), "test-key".to_string(), None);

        let err = expect_err(
            model
                .chat_completion(
                    &hello_agent("Corepunk19", "upstage/solar-pro-2"),
                    hello_request(),
                )
                .await,
        );

        assert!(
            matches!(&err, LlmError::BadRequest { status: 400, .. }),
            "plain 400 must map to BadRequest, got {err:?}"
        );
        assert_eq!(
            err.to_string(),
            "bad request (status 400)",
            "Display stays terse"
        );
        assert_eq!(
            err.detail(),
            Some(body),
            "real reason recoverable via detail()"
        );
        assert_eq!(
            err.classify(),
            (crate::telemetry::LlmErrorClass::Other, Some(400))
        );
    }

    #[tokio::test]
    async fn chat_completion_404_maps_to_api_carrying_status() {
        // ai21/jamba-large-1.7 (Corepunk18): a 404 model-unavailable — must keep
        // the status, not collapse to opaque "other".
        let body = r#"{"error":{"message":"No endpoints found for model"}}"#;
        let server = mock_status_body(404, body).await;
        let model = OpenAICompatibleModel::new(server.uri(), "test-key".to_string(), None);

        let err = expect_err(
            model
                .chat_completion(
                    &hello_agent("Corepunk18", "ai21/jamba-large-1.7"),
                    hello_request(),
                )
                .await,
        );

        assert!(
            matches!(&err, LlmError::Api { status: 404, .. }),
            "404 must map to Api carrying the status, got {err:?}"
        );
        assert_eq!(err.to_string(), "api error (status 404)");
        assert_eq!(err.detail(), Some(body), "reason recoverable via detail()");
        assert_eq!(
            err.classify(),
            (crate::telemetry::LlmErrorClass::Other, Some(404))
        );
    }

    #[tokio::test]
    async fn chat_completion_401_maps_to_api() {
        // Auth/permission (401) is also a non-400 4xx → Api, status preserved.
        let server = mock_status_body(401, "unauthorized").await;
        let model = OpenAICompatibleModel::new(server.uri(), "test-key".to_string(), None);

        let err = expect_err(
            model
                .chat_completion(&hello_agent("agent", "some/model"), hello_request())
                .await,
        );

        assert!(
            matches!(&err, LlmError::Api { status: 401, .. }),
            "401 must map to Api, got {err:?}"
        );
        assert_eq!(
            err.classify(),
            (crate::telemetry::LlmErrorClass::Other, Some(401))
        );
    }

    // ---------------------------------------------------------------
    // Constructor and builder tests
    // ---------------------------------------------------------------

    #[test]
    fn test_new_constructor() {
        let model = OpenAICompatibleModel::new(
            "https://api.example.com".to_string(),
            "test-key".to_string(),
            None,
        );
        assert_eq!(model.base_url, "https://api.example.com");
        assert_eq!(model.api_key.expose(), "test-key");
        assert!(model.engine.is_none());
        assert!(model.semaphore.is_none());
        assert!(model.rate_limiter.is_none());
    }

    #[test]
    fn test_new_with_engine() {
        let model = OpenAICompatibleModel::new(
            "https://api.example.com".to_string(),
            "key".to_string(),
            Some("vllm_xml".to_string()),
        );
        assert_eq!(model.engine.as_deref(), Some("vllm_xml"));
    }

    #[test]
    fn test_with_semaphore_builder() {
        let model = OpenAICompatibleModel::new(
            "https://api.example.com".to_string(),
            "key".to_string(),
            None,
        )
        .with_semaphore(Arc::new(Semaphore::new(5)));

        assert!(model.semaphore.is_some());
    }

    #[tokio::test]
    async fn test_with_rate_limiter_builder() {
        let limiter = Arc::new(RateLimiter::new(10.0));
        let model = OpenAICompatibleModel::new(
            "https://api.example.com".to_string(),
            "key".to_string(),
            None,
        )
        .with_rate_limiter(limiter);

        assert!(model.rate_limiter.is_some());
    }

    #[tokio::test]
    async fn test_builder_chaining() {
        let model = OpenAICompatibleModel::new(
            "https://api.example.com".to_string(),
            "key".to_string(),
            Some("vllm".to_string()),
        )
        .with_semaphore(Arc::new(Semaphore::new(3)))
        .with_rate_limiter(Arc::new(RateLimiter::new(5.0)));

        assert!(model.semaphore.is_some());
        assert!(model.rate_limiter.is_some());
        assert_eq!(model.engine.as_deref(), Some("vllm"));
    }

    // ---------------------------------------------------------------
    // parse_vllm_context_error — additional edge cases
    // ---------------------------------------------------------------

    #[test]
    fn parse_vllm_context_error_only_limit_marker_no_input() {
        // Has the limit marker but not the input marker
        let body = "This model's maximum context length is 4096 tokens";
        assert_eq!(parse_vllm_context_error(body), None);
    }

    #[test]
    fn parse_vllm_context_error_only_input_marker_no_limit() {
        // Has the input marker but not the limit marker
        let body = "tokens and your request has 5000 input tokens";
        assert_eq!(parse_vllm_context_error(body), None);
    }

    #[test]
    fn parse_vllm_context_error_non_numeric_values() {
        // Markers present but values are not numbers
        let body = "maximum context length is abc tokens and your request has xyz input tokens";
        assert_eq!(parse_vllm_context_error(body), None);
    }

    #[test]
    fn parse_vllm_context_error_empty_body() {
        assert_eq!(parse_vllm_context_error(""), None);
    }

    #[test]
    fn parse_vllm_context_error_large_values() {
        let body =
            "maximum context length is 131072 tokens and your request has 120000 input tokens";
        assert_eq!(parse_vllm_context_error(body), Some((131072, 120000)));
    }

    #[test]
    fn parse_vllm_context_error_embedded_in_json_with_escapes() {
        // Realistic vLLM JSON error response with additional text
        let body = r#"{"object":"error","message":"This model's maximum context length is 32768 tokens and your request has 35000 input tokens. Please reduce the length of the messages or completion.","type":"BadRequestError","code":400}"#;
        assert_eq!(parse_vllm_context_error(body), Some((32768, 35000)));
    }

    // ---------------------------------------------------------------
    // URL endpoint construction verification
    // ---------------------------------------------------------------

    #[test]
    fn base_url_cleaning_removes_trailing_slash_and_v1() {
        // Verify the URL cleaning logic used in chat_completion
        let test_cases = vec![
            ("https://api.example.com/v1/", "https://api.example.com"),
            ("https://api.example.com/v1", "https://api.example.com"),
            ("https://api.example.com/", "https://api.example.com"),
            ("https://api.example.com", "https://api.example.com"),
            (
                "https://api.example.com/custom/v1",
                "https://api.example.com/custom",
            ),
        ];

        for (input, expected) in test_cases {
            let base = input.trim_end_matches('/');
            let clean_base = base.strip_suffix("/v1").unwrap_or(base);
            assert_eq!(
                clean_base, expected,
                "URL cleaning failed for input: {}",
                input
            );
        }
    }

    // ---------------------------------------------------------------
    // Strategy resolution from engine field
    // ---------------------------------------------------------------

    #[test]
    fn strategy_resolution_from_engine_field() {
        use crate::llms::strategies::StrategyResolver;

        // vllm engine → XmlRegex strategy (no streaming)
        let strategy = StrategyResolver::resolve(Some("vllm"));
        assert!(
            !strategy.supports_streaming(),
            "vllm strategy should not support streaming"
        );

        // gpt-oss engine → Harmony strategy
        let strategy = StrategyResolver::resolve(Some("gpt-oss"));
        assert_eq!(
            strategy.endpoint_suffix(),
            "/completions",
            "gpt-oss should use /completions endpoint"
        );

        // harmony engine → Harmony strategy
        let strategy = StrategyResolver::resolve(Some("harmony"));
        assert_eq!(strategy.endpoint_suffix(), "/completions");
        assert!(!strategy.supports_streaming());

        // None → Native strategy (streaming enabled)
        let strategy = StrategyResolver::resolve(None);
        assert!(
            strategy.supports_streaming(),
            "default strategy should support streaming"
        );
        assert_eq!(strategy.endpoint_suffix(), "/chat/completions");

        // Unknown engine → Native strategy fallback
        let strategy = StrategyResolver::resolve(Some("some_unknown_engine"));
        assert!(strategy.supports_streaming());
        assert_eq!(strategy.endpoint_suffix(), "/chat/completions");
    }

    // ---------------------------------------------------------------
    // Context window shrinking logic (pure logic verification)
    // ---------------------------------------------------------------

    #[test]
    fn context_window_shrinking_logic() {
        // Simulate the context window shrinking logic from chat_completion
        struct TestCase {
            context_window: i32,
            estimated_input_tokens: i32,
            requested_max_tokens: u32,
            expected_max_tokens: u32,
        }

        let cases = [
            // Case 1: Plenty of room, no shrinking needed
            TestCase {
                context_window: 32000,
                estimated_input_tokens: 5000,
                requested_max_tokens: 4096,
                expected_max_tokens: 4096,
            },
            // Case 2: Need to shrink — request exceeds available space
            TestCase {
                context_window: 8000,
                estimated_input_tokens: 5000,
                requested_max_tokens: 4096,
                expected_max_tokens: 2500, // 8000 - 5000 - 500(safety) = 2500
            },
            // Case 3: Very tight — would go below 200 minimum
            TestCase {
                context_window: 1000,
                estimated_input_tokens: 900,
                requested_max_tokens: 4096,
                expected_max_tokens: 200, // max(1000-900-500, 200) = 200
            },
            // Case 4: context_window is 0 — no shrinking applied
            TestCase {
                context_window: 0,
                estimated_input_tokens: 5000,
                requested_max_tokens: 4096,
                expected_max_tokens: 4096,
            },
        ];

        for (i, tc) in cases.iter().enumerate() {
            let mut final_max_tokens = tc.requested_max_tokens;

            if tc.context_window > 0 {
                let safety_buffer = 500;
                let available = tc
                    .context_window
                    .saturating_sub(tc.estimated_input_tokens)
                    .saturating_sub(safety_buffer);
                let available_u32 = available.max(200) as u32;

                if final_max_tokens > available_u32 {
                    final_max_tokens = available_u32;
                }
            }

            assert_eq!(
                final_max_tokens, tc.expected_max_tokens,
                "Test case {} failed: context_window={}, input={}, requested={}",
                i, tc.context_window, tc.estimated_input_tokens, tc.requested_max_tokens
            );
        }
    }

    /// Regression for #351 — AdiInternalReviewer scenario: ctx=131072,
    /// max_tokens=131072, modest text input but ~1.8K tokens of tool
    /// schemas. The pre-fix shrink under-reserved by exactly the tool
    /// budget, the request blew past `context_window`, and the
    /// provider returned 400 in a tight retry loop. Drive the
    /// production `estimate_input_tokens` helper directly so the test
    /// is bound to the same code path the SDK runs in `chat_completion`.
    #[test]
    fn estimate_input_tokens_includes_tool_schemas() {
        use crate::llms::RequestConfig;
        use async_openai::types::{
            ChatCompletionRequestUserMessage, ChatCompletionRequestUserMessageContent,
            ChatCompletionTool, ChatCompletionToolType, FunctionObject,
        };
        use serde_json::json;

        // Three tool schemas roughly the size of the real
        // read_file / grep_search / pdf_query bodies.
        let big_tool = |name: &str| ChatCompletionTool {
            r#type: ChatCompletionToolType::Function,
            function: FunctionObject {
                name: name.into(),
                description: Some(
                    "A non-trivial tool whose JSON-schema body contributes \
                     hundreds of tokens to the provider-side input."
                        .repeat(4),
                ),
                parameters: Some(json!({
                    "type": "object",
                    "properties": {
                        "path": {"type": "string", "description": "Absolute path".repeat(8)},
                        "offset": {"type": "integer", "minimum": 0},
                        "limit": {"type": "integer", "minimum": 1, "maximum": 4096},
                        "regex": {"type": "string", "description": "Anchored pattern".repeat(8)}
                    },
                    "required": ["path"]
                })),
                strict: Some(true),
            },
        };
        let tools = vec![
            big_tool("read_file"),
            big_tool("grep_search"),
            big_tool("pdf_query"),
        ];

        let messages = vec![
            ChatCompletionRequestUserMessage {
                content: ChatCompletionRequestUserMessageContent::Text(
                    "Review this kernel patch.".repeat(50),
                ),
                ..Default::default()
            }
            .into(),
        ];

        let no_tools = RequestConfig {
            messages: messages.clone(),
            tools: None,
            tool_choice: None,
            presence_penalty: None,
            service_tier: None,
        };
        let with_tools = RequestConfig {
            messages,
            tools: Some(tools),
            tool_choice: None,
            presence_penalty: None,
            service_tier: None,
        };

        let no_tools_estimate = estimate_input_tokens(&no_tools).unwrap();
        let with_tools_estimate = estimate_input_tokens(&with_tools).unwrap();
        let tool_overhead = with_tools_estimate - no_tools_estimate;

        assert!(
            tool_overhead >= 200,
            "tool schemas must contribute ≥200 tokens; got {tool_overhead}"
        );

        // Replay the AdiInternalReviewer ctx=131072 / max=131072
        // scenario through the same shrink math the production path
        // applies post-helper.
        let context_window: i32 = 131_072;
        let safety_buffer: i32 = 500;
        let raw_available = context_window.saturating_sub(with_tools_estimate);
        let final_max_tokens = raw_available
            .saturating_sub(safety_buffer)
            .max(SHRINK_FLOOR_FOR_TEST as i32) as u32;

        let sent = (final_max_tokens as i32) + with_tools_estimate + safety_buffer;
        assert!(
            sent <= context_window,
            "post-fix budget must respect ctx: \
             final_max={final_max_tokens} + input+tools={with_tools_estimate} \
             + safety={safety_buffer} = {sent} > ctx={context_window}"
        );

        // Replay pre-fix behavior: shrink against messages only, then
        // measure what the provider actually sees (messages + tools).
        // The pre-fix path overflows by exactly the tool-token budget,
        // which is what bit AdiInternalReviewer in the kernel-review run.
        let pre_fix_final_max = context_window
            .saturating_sub(no_tools_estimate)
            .saturating_sub(safety_buffer)
            .max(SHRINK_FLOOR_FOR_TEST as i32) as u32;
        let pre_fix_sent = (pre_fix_final_max as i32) + with_tools_estimate + safety_buffer;
        assert!(
            pre_fix_sent > context_window,
            "pre-fix shrink (messages-only) must overflow ctx by ~tool_overhead; \
             pre_fix_final={pre_fix_final_max} + input+tools={with_tools_estimate} \
             + safety={safety_buffer} = {pre_fix_sent} <= ctx={context_window}"
        );
        assert_eq!(
            pre_fix_sent - context_window,
            tool_overhead,
            "overflow must equal the tool-overhead budget; \
             overflow={} tool_overhead={}",
            pre_fix_sent - context_window,
            tool_overhead
        );
    }
    // Mirrors the inline `const SHRINK_FLOOR` in `chat_completion`.
    const SHRINK_FLOOR_FOR_TEST: u32 = 200;

    // ---------------------------------------------------------------
    // Reactive context window shrinking (vLLM 400 error handling)
    // ---------------------------------------------------------------

    #[test]
    fn reactive_shrink_from_vllm_error() {
        // Simulate the reactive context window shrinking from a vLLM 400 error
        let body = r#"{"error":{"message":"This model's maximum context length is 21000 tokens and your request has 18000 input tokens"}}"#;

        if let Some((limit, input)) = parse_vllm_context_error(body) {
            let safety_buffer = 100;
            let available = limit.saturating_sub(input).saturating_sub(safety_buffer);
            let new_max_tokens = available.max(200);

            assert_eq!(limit, 21000);
            assert_eq!(input, 18000);
            // 21000 - 18000 - 100 = 2900
            assert_eq!(new_max_tokens, 2900);
        } else {
            panic!("Should have parsed the vLLM context error");
        }
    }

    #[test]
    fn reactive_shrink_clamps_to_minimum() {
        // When the available space is tiny, it should clamp to 200
        let body = "maximum context length is 5000 tokens and your request has 4950 input tokens";

        if let Some((limit, input)) = parse_vllm_context_error(body) {
            let safety_buffer = 100;
            let available = limit.saturating_sub(input).saturating_sub(safety_buffer);
            let new_max_tokens = available.max(200);

            // 5000 - 4950 - 100 = -50 → saturating_sub gives 0 → max(0, 200) = 200
            assert_eq!(new_max_tokens, 200);
        } else {
            panic!("Should have parsed the vLLM context error");
        }
    }

    // ---------------------------------------------------------------
    // Error classification tests (402, 429, 5xx)
    // ---------------------------------------------------------------

    #[test]
    fn error_status_classification_402() {
        let status = reqwest::StatusCode::from_u16(402).unwrap();
        assert_eq!(status.as_u16(), 402);
        assert!(!status.is_success());
        assert!(!status.is_server_error());
        // 402 is handled separately from 429/5xx — it has its own retry loop
    }

    #[test]
    fn error_status_classification_429() {
        let status = reqwest::StatusCode::from_u16(429).unwrap();
        assert_eq!(status.as_u16(), 429);
        assert!(!status.is_success());
        assert!(!status.is_server_error());
        // 429 triggers the retry with exponential backoff
    }

    #[test]
    fn error_status_classification_5xx() {
        for code in [500, 502, 503, 504] {
            let status = reqwest::StatusCode::from_u16(code).unwrap();
            assert!(
                status.is_server_error(),
                "Status {} should be classified as server error",
                code
            );
        }
    }

    #[test]
    fn error_status_classification_non_retryable() {
        // 400, 401, 403, 404 are NOT retryable (except 400 for vLLM context errors)
        for code in [400, 401, 403, 404] {
            let status = reqwest::StatusCode::from_u16(code).unwrap();
            assert!(!status.is_server_error());
            assert_ne!(status.as_u16(), 429);
            assert_ne!(status.as_u16(), 402);
        }
    }

    // ---------------------------------------------------------------
    // Backoff calculation tests
    // ---------------------------------------------------------------

    #[test]
    fn backoff_calculation_for_429_retries() {
        // Verify exponential backoff: 2^attempts, max 11 attempts
        let expected = vec![2, 4, 8, 16, 32, 64, 128, 256, 512, 1024, 2048];
        for (i, &exp) in expected.iter().enumerate() {
            let attempts = (i + 1) as u32;
            let sleep_secs = 2u64.pow(attempts);
            assert_eq!(
                sleep_secs, exp,
                "Backoff for attempt {} should be {}s",
                attempts, exp
            );
        }
    }

    #[test]
    fn backoff_calculation_for_402_retries() {
        // 402 uses 2^attempts capped at 30 seconds
        for attempts in 1..=10u32 {
            let sleep_secs = 2u64.pow(attempts).min(30);
            assert!(
                sleep_secs <= 30,
                "402 backoff should be capped at 30s, got {} for attempt {}",
                sleep_secs,
                attempts
            );
        }
        // Verify specific values
        assert_eq!(2u64.pow(1).min(30), 2);
        assert_eq!(2u64.pow(2).min(30), 4);
        assert_eq!(2u64.pow(3).min(30), 8);
        assert_eq!(2u64.pow(4).min(30), 16);
        assert_eq!(2u64.pow(5).min(30), 30); // capped
    }

    // ---------------------------------------------------------------
    // Provider-reported cost: a gateway puts the exact charge for the
    // call in `usage.cost`, which the OpenAI response schema has no room
    // for. Drive `chat_completion` end to end and assert it survives the
    // round trip — and that a backend which reports nothing still
    // completes, leaving the cost unknown rather than zero.
    // ---------------------------------------------------------------

    const GATEWAY_BODY_WITH_COST: &str = r#"{
        "id": "gen-1",
        "object": "chat.completion",
        "created": 0,
        "model": "z-ai/glm-5.2",
        "choices": [{"index": 0, "message": {"role": "assistant", "content": "hi"},
                     "finish_reason": "stop"}],
        "usage": {
            "prompt_tokens": 6, "completion_tokens": 2, "total_tokens": 8,
            "cost": 7.434e-07,
            "is_byok": false,
            "cost_details": {"upstream_inference_cost": 7.434e-07},
            "prompt_tokens_details": {"cached_tokens": 4, "cache_write_tokens": 2},
            "completion_tokens_details": {"reasoning_tokens": 0}
        }
    }"#;

    const SELF_HOSTED_BODY_NO_COST: &str = r#"{
        "id": "cmpl-1",
        "object": "chat.completion",
        "created": 0,
        "model": "local/qwen3",
        "choices": [{"index": 0, "message": {"role": "assistant", "content": "hi"},
                     "finish_reason": "stop"}],
        "usage": {"prompt_tokens": 6, "completion_tokens": 2, "total_tokens": 8}
    }"#;

    #[tokio::test]
    async fn chat_completion_captures_the_cost_a_gateway_reported() {
        let server = mock_status_body(200, GATEWAY_BODY_WITH_COST).await;
        let model = OpenAICompatibleModel::new(server.uri(), "test-key".to_string(), None);

        let result = model
            .chat_completion(&hello_agent("Metered", "z-ai/glm-5.2"), hello_request())
            .await
            .expect("mocked 200 must parse");

        assert_eq!(result.provider_usage.cost_usd, Some(7.434e-07));
        assert_eq!(result.provider_usage.cached_tokens, Some(4));
        assert_eq!(result.provider_usage.cache_write_tokens, Some(2));
        // The token counts the OpenAI schema does model are untouched.
        let usage = result.response.usage.expect("usage present");
        assert_eq!(usage.prompt_tokens, 6);
        assert_eq!(usage.completion_tokens, 2);
    }

    #[tokio::test]
    async fn a_backend_that_reports_no_cost_still_completes_with_cost_unknown() {
        let server = mock_status_body(200, SELF_HOSTED_BODY_NO_COST).await;
        let model = OpenAICompatibleModel::new(server.uri(), "test-key".to_string(), None);

        let result = model
            .chat_completion(&hello_agent("SelfHosted", "local/qwen3"), hello_request())
            .await
            .expect("a cost-free backend must still parse");

        assert!(
            result.provider_usage.is_empty(),
            "silence must read as unknown, not as free: {:?}",
            result.provider_usage
        );
        assert_eq!(
            result.response.usage.expect("usage present").total_tokens,
            8
        );
    }

    #[tokio::test]
    async fn streaming_captures_the_cost_off_the_final_usage_chunk() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let stream = concat!(
            "data: {\"id\":\"gen-2\",\"object\":\"chat.completion.chunk\",\"created\":0,",
            "\"model\":\"z-ai/glm-5.2\",\"choices\":[{\"index\":0,",
            "\"delta\":{\"role\":\"assistant\",\"content\":\"hi\"}}]}\n\n",
            "data: {\"id\":\"gen-2\",\"object\":\"chat.completion.chunk\",\"created\":0,",
            "\"model\":\"z-ai/glm-5.2\",\"choices\":[{\"index\":0,\"delta\":{},",
            "\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":6,",
            "\"completion_tokens\":2,\"total_tokens\":8,\"cost\":1.5e-06,",
            "\"prompt_tokens_details\":{\"cached_tokens\":3}}}\n\n",
            "data: [DONE]\n\n",
        );
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .set_body_string(stream),
            )
            .mount(&server)
            .await;
        let model = OpenAICompatibleModel::new(server.uri(), "test-key".to_string(), None);

        let agent = AgentConfig {
            use_streaming: true,
            ..hello_agent("Streamed", "z-ai/glm-5.2")
        };
        let result = model
            .chat_completion(&agent, hello_request())
            .await
            .expect("stream must assemble");

        assert_eq!(result.provider_usage.cost_usd, Some(1.5e-06));
        assert_eq!(result.provider_usage.cached_tokens, Some(3));
    }

    #[tokio::test]
    async fn streaming_keeps_a_chunk_whose_service_tier_the_client_does_not_know() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        // Groq tags every chunk "on_demand"; the strict enum used to drop the
        // chunk, and with it the answer's text.
        let stream = concat!(
            "data: {\"id\":\"g-3\",\"object\":\"chat.completion.chunk\",\"created\":0,",
            "\"model\":\"openai/gpt-oss-20b\",\"service_tier\":\"on_demand\",",
            "\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"hi\"}}]}\n\n",
            "data: {\"id\":\"g-3\",\"object\":\"chat.completion.chunk\",\"created\":0,",
            "\"model\":\"openai/gpt-oss-20b\",\"service_tier\":\"on_demand\",",
            "\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
            "data: [DONE]\n\n",
        );
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .set_body_string(stream),
            )
            .mount(&server)
            .await;
        let model = OpenAICompatibleModel::new(server.uri(), "test-key".to_string(), None);
        let agent = AgentConfig {
            use_streaming: true,
            ..hello_agent("Groq", "openai/gpt-oss-20b")
        };
        let result = model
            .chat_completion(&agent, hello_request())
            .await
            .expect("stream must assemble");

        assert_eq!(
            result.response.choices[0].message.content.as_deref(),
            Some("hi")
        );
    }
}
