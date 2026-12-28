use super::{ChatStrategy, RequestOverrides};
use crate::agents::config::AgentConfig;
use crate::llms::RequestConfig;
use crate::telemetry::LlmError;
use async_openai::types::{CreateChatCompletionRequest, CreateChatCompletionResponse};
use async_trait::async_trait;
use tracing::{debug, warn};

/// Rewrite the sampling values at the JSON boundary: f32s serialise as their
/// binary approximation, and a non-finite one serialises as `null`.
fn normalise_sampling_values(v: &mut serde_json::Value) {
    for key in ["temperature", "presence_penalty", "frequency_penalty"] {
        let rounded = match v.get(key) {
            None => continue,
            // A non-finite f32 is already `null` by the time the typed request
            // reaches JSON, so only the key remains. Sending it asks the
            // backend to parse a parameter nobody set.
            Some(serde_json::Value::Null) => None,
            Some(other) => other
                .as_f64()
                .and_then(|n| super::round_sampling_value(n as f32)),
        };
        match rounded {
            Some(n) => v[key] = serde_json::json!(n),
            None => {
                if let Some(o) = v.as_object_mut() {
                    o.remove(key);
                }
            }
        }
    }
}

/// What the broker said went wrong upstream, read from wherever it put it.
///
/// A choice flagged `finish_reason: "error"` carries the reason in one of
/// three places depending on the broker, and a caller reading the log wants
/// the sentence, not the shape it arrived in. Falls back to naming the
/// provider's own terminal reason when there is no message at all, which is
/// still more than "unknown variant".
fn upstream_error_message(
    choice: &serde_json::Value,
    top_level: Option<&serde_json::Value>,
) -> String {
    let from_choice = choice.get("error");
    let source = from_choice.or(top_level);
    if let Some(error) = source {
        if let Some(message) = error.get("message").and_then(|m| m.as_str()) {
            return message.to_string();
        }
        if let Some(message) = error.as_str() {
            return message.to_string();
        }
        return error.to_string();
    }
    match choice.get("native_finish_reason").and_then(|n| n.as_str()) {
        Some(native) => format!("the provider ended the turn as `{native}` and said no more"),
        None => "the provider reported an error and gave no reason".to_string(),
    }
}

#[derive(Debug, Default)]
pub struct NativeStrategy {
    engine: Option<String>,
}

impl NativeStrategy {
    pub fn new(engine: &str) -> Self {
        Self {
            engine: Some(engine.to_string()),
        }
    }

    fn extract_from_result_field(&self, value: &serde_json::Value) -> Option<String> {
        if let Some(result) = value.get("result") {
            if let Some(response_str) = result.get("response").and_then(|v| v.as_str()) {
                Some(response_str.to_string())
            } else {
                result.as_str().map(|s| s.to_string())
            }
        } else {
            None
        }
    }

    fn extract_from_output_array(&self, value: &serde_json::Value) -> Option<String> {
        if let Some(outputs) = value.get("output").and_then(|v| v.as_array()) {
            let mut full_text = String::new();
            let mut reasoning_text = String::new();

            for item in outputs {
                let item_type = item.get("type").and_then(|v| v.as_str()).unwrap_or("");
                if item_type == "message" {
                    if let Some(content_arr) = item.get("content").and_then(|v| v.as_array()) {
                        for part in content_arr {
                            if let Some(text) = part.get("text").and_then(|v| v.as_str()) {
                                full_text.push_str(text);
                            }
                        }
                    }
                } else if item_type == "reasoning"
                    && let Some(content_arr) = item.get("content").and_then(|v| v.as_array())
                {
                    for part in content_arr {
                        if let Some(text) = part.get("text").and_then(|v| v.as_str()) {
                            reasoning_text.push_str(text);
                        }
                    }
                }
            }

            if !full_text.is_empty() || !reasoning_text.is_empty() {
                if !reasoning_text.is_empty() {
                    return Some(if !full_text.is_empty() {
                        format!("<think>{}</think>\n{}", reasoning_text, full_text)
                    } else {
                        format!("<think>{}</think>", reasoning_text)
                    });
                } else {
                    return Some(full_text);
                }
            }
        }
        None
    }
}

#[async_trait]
impl ChatStrategy for NativeStrategy {
    async fn prepare_request(
        &self,
        agent: &AgentConfig,
        request_config: &RequestConfig,
        overrides: &RequestOverrides,
    ) -> Result<serde_json::Value, LlmError> {
        let max_tokens = overrides.max_tokens.unwrap_or(agent.max_tokens as u32);
        let presence_penalty = (!agent.omit_sampling_params)
            .then(|| request_config.presence_penalty.or(agent.presence_penalty))
            .flatten();

        // Last-line-of-defense history hygiene: ensure every assistant
        // `tool_calls` id has a matching `role: "tool"` follow-up.
        // Strict providers (Cerebras) reject with HTTP 422 otherwise.
        // Runs on every send — idempotent and a no-op when history is
        // already clean, so cost is negligible.
        let mut messages = request_config.messages.clone();
        llm_repair::pair_orphan_tool_calls(&mut messages);

        #[allow(deprecated)]
        let request = CreateChatCompletionRequest {
            model: agent.model_name.clone(),
            temperature: (!agent.omit_sampling_params).then_some(agent.temperature),
            // 0 is not "unlimited" to every backend — some reject it outright.
            max_tokens: (max_tokens > 0).then_some(max_tokens),
            frequency_penalty: (!agent.omit_sampling_params)
                .then_some(agent.frequency_penalty)
                .flatten(),
            presence_penalty,
            messages,
            tools: request_config.tools.clone(),
            tool_choice: request_config.tool_choice.clone(),
            stream: Some(agent.use_streaming),
            ..Default::default()
        };

        let mut v = serde_json::to_value(&request).map_err(|e| LlmError::Parse(e.into()))?;

        // Provider-executed tools ride alongside our own in `tools`, with a
        // type that tells the backend it runs them itself.
        if !agent.provider_executed_tools.is_empty() {
            let declared: Vec<serde_json::Value> = agent
                .provider_executed_tools
                .iter()
                .map(|name| match name.strip_prefix('$') {
                    // A `$`-prefixed name is a backend that wraps its own tools
                    // in a function envelope; a bare name is one that takes the
                    // tool as a type on its own.
                    Some(_) => serde_json::json!({
                        "type": "builtin_function",
                        "function": { "name": name },
                    }),
                    None => serde_json::json!({ "type": name }),
                })
                .collect();
            match v.get_mut("tools").and_then(|t| t.as_array_mut()) {
                Some(existing) => existing.extend(declared),
                None => v["tools"] = serde_json::Value::Array(declared),
            }

            // The inverse of the response normalisation: parsing rewrote the
            // call's type to `function`, so history replayed as-is no longer
            // marks the call as the backend's own. The backend then serves no
            // results — the model reads back only the echoed metadata.
            // Measured live: same history, `function` → "only metadata",
            // `builtin_function` → the answer.
            if let Some(messages) = v.get_mut("messages").and_then(|m| m.as_array_mut()) {
                for message in messages {
                    let Some(calls) = message.get_mut("tool_calls").and_then(|t| t.as_array_mut())
                    else {
                        continue;
                    };
                    for call in calls {
                        let wrapped = call
                            .get("function")
                            .and_then(|f| f.get("name"))
                            .and_then(|n| n.as_str())
                            .is_some_and(|n| {
                                n.starts_with('$')
                                    && agent.provider_executed_tools.iter().any(|t| t == n)
                            });
                        if wrapped && let Some(obj) = call.as_object_mut() {
                            obj.insert("type".to_string(), serde_json::json!("builtin_function"));
                        }
                    }
                }
            }
        }

        normalise_sampling_values(&mut v);

        // Inject `response_format: {type: "json_object"}` when the agent has
        // `json_mode: true` AND the request carries no tools, constraining the
        // model's `content` to valid JSON.
        //
        // Never alongside tools. It was believed to be a content-only
        // constraint that tool-call arguments were immune to, since those are
        // bound to the tool's own schema. That is not how providers implement
        // it: JSON mode is a grammar applied from the first token, and a
        // model whose tool-call syntax is not JSON — GLM emits `<tool_call>`
        // XML — simply cannot reach it. Measured across a 16-model roster, one
        // variable changed: deepseek-v4-flash, glm-5.2, llama-4-scout and
        // kimi-k3 stopped calling tools entirely and answered with a JSON blob
        // in `content`, while command-r, kimi-k2, gpt-5.6-terra-pro and
        // solar-pro4 had the provider reject the request outright (422/400).
        // Only models that scope the two grammars separately (grok, which
        // documents the combination) were unaffected.
        //
        // Nothing is lost by skipping it: with tools the answer arrives as
        // tool-call arguments, which are already schema-bound — OpenAI
        // documents JSON mode as always on when function calling is used, and
        // frames `response_format` and function calling as alternatives. The
        // constraint would apply to a channel we are not reading.
        //
        // The check is here rather than in config validation because tool sets
        // are dynamic: the same agent sends tools on one turn and none on the
        // next, and this is the one place that sees what actually goes out.
        let has_tools = v
            .get("tools")
            .and_then(|t| t.as_array())
            .is_some_and(|t| !t.is_empty());
        if agent.json_mode {
            if has_tools {
                tracing::warn!(
                    agent = %agent.name,
                    model = %agent.model_name,
                    "json_mode requested with native tools — not sending response_format, \
                     which would stop this model reaching its tools. Pair json_mode with \
                     disable_native_tools, or drop it."
                );
            } else {
                v["response_format"] = serde_json::json!({"type": "json_object"});
            }
        }

        // Provider service tier, passed through verbatim. `flex` buys a cheaper
        // best-effort queue at the cost of latency and the risk of being turned
        // away under load, so it is opt-in per job rather than a default.
        if let Some(tier) = request_config.service_tier.as_deref() {
            v["service_tier"] = serde_json::json!(tier);
        }

        // Ensure all tool definitions have a `parameters` field.
        // OpenAI allows omitting it, but providers like Together AI reject
        // requests where `parameters` is missing from a function definition.
        if let Some(tools) = v.get_mut("tools").and_then(|t| t.as_array_mut()) {
            for tool in tools {
                if let Some(func) = tool.get_mut("function")
                    && func.get("parameters").is_none()
                {
                    func["parameters"] = serde_json::json!({"type": "object", "properties": {}});
                }
            }
        }

        // Apply engine-specific quirks
        if self.engine.as_deref() == Some("vllm_responses") {
            // vLLM Native Responses API: Remap 'messages' -> 'input'
            if let Some(msgs) = v.get("messages") {
                let mut sanitized_msgs = msgs.clone();

                // Sanitize history to prevent "Unknown recipient" errors on Cloudflare/vLLM
                // when using manual tools (gpt-oss hallucinates native tool syntax which backend rejects)
                if let Some(arr) = sanitized_msgs.as_array_mut() {
                    for msg in arr {
                        if let Some(role) = msg.get("role").and_then(|r| r.as_str())
                            && role == "assistant"
                            && let Some(content_val) = msg.get_mut("content")
                            && let Some(content_str) = content_val.as_str()
                            && content_str.contains("[tool=")
                        {
                            warn!(
                                "Sanitizing hallucinated tool call syntax in history: replacing '[tool=' with '[call=' to prevent backend rejection."
                            );
                            // Break the pattern so backend treats it as plain text
                            *content_val =
                                serde_json::Value::String(content_str.replace("[tool=", "[call="));
                        }
                    }
                }

                v["input"] = sanitized_msgs;
                if let Some(obj) = v.as_object_mut() {
                    obj.remove("messages");
                }
            }
            // Responses API often prefers non-streaming for reasoning models
            if v.get("stream").is_some()
                && let Some(obj) = v.as_object_mut()
            {
                obj.remove("stream");
            }

            // Cloudflare @cf/ models are strict about input schema
            if agent.model_name.starts_with("@cf/") {
                if let Some(obj) = v.as_object_mut() {
                    // Cloudflare Responses API schema does not support these OpenAI standard fields
                    obj.remove("temperature");
                    obj.remove("max_tokens");
                    obj.remove("frequency_penalty");
                    obj.remove("presence_penalty");
                    obj.remove("tools");
                    obj.remove("tool_choice");
                    obj.remove("top_p");
                    obj.remove("n");
                    obj.remove("stop");
                    obj.remove("logit_bias");
                    obj.remove("user");
                    obj.remove("seed");
                }

                // Map reasoning effort to Cloudflare structure
                if let Some(effort) = &agent.reasoning_effort {
                    v["reasoning"] = serde_json::json!({ "effort": effort });
                }
            } else if let Some(effort) = &agent.reasoning_effort {
                v["reasoning_effort"] = serde_json::json!(effort);
            }
        } else {
            // Inject stream_options
            if agent.use_streaming {
                v["stream_options"] = serde_json::json!({"include_usage": true});
            }

            // Inject reasoning_effort if specified (TogetherAI / Cloudflare).
            //
            // When the agent's OpenRouter block requests
            // `exclude_reasoning: true`, switch to the unified
            // `reasoning: { effort, exclude: true }` object so OpenRouter
            // keeps internal chain-of-thought at the requested effort
            // level but strips it from the visible `content` stream.
            // Required for models (e.g. gpt-oss-120b) that otherwise
            // dump reasoning into `content` and leave zero budget for
            // the actual structured-output tool call.
            //
            // Gate OR-specific semantics on `engine == "openrouter"`.
            // The `openrouter` config block may be populated for an
            // agent whose engine is later flipped to TogetherAI /
            // Cloudflare; we must not emit OpenRouter-flavoured
            // `reasoning.exclude` or a `provider` block on a non-OR
            // endpoint that would reject or silently misinterpret it.
            let is_openrouter_engine = self.engine.as_deref() == Some("openrouter");
            let exclude_reasoning = is_openrouter_engine
                && agent
                    .openrouter
                    .as_ref()
                    .and_then(|or| or.exclude_reasoning)
                    .unwrap_or(false);
            if let Some(effort) = &agent.reasoning_effort {
                if exclude_reasoning {
                    v["reasoning"] = serde_json::json!({ "effort": effort, "exclude": true });
                } else if self.engine.as_deref() == Some("cloudflare") {
                    // Cloudflare: "reasoning": { "effort": "medium" }
                    v["reasoning"] = serde_json::json!({ "effort": effort });
                } else {
                    // TogetherAI (Default): "reasoning_effort": "medium"
                    v["reasoning_effort"] = serde_json::json!(effort);
                }
            } else if exclude_reasoning {
                // No effort set but still want reasoning excluded from
                // content (e.g. model reasons by default on OR).
                v["reasoning"] = serde_json::json!({ "exclude": true });
            }

            // Inject OpenRouter provider routing block when configured
            // AND the engine is openrouter. Non-OR providers generally
            // ignore an unknown `provider` key but some reject it; keep
            // the emission scope tight to avoid surprise rejections.
            // Docs: https://openrouter.ai/docs/guides/routing/provider-selection
            if is_openrouter_engine && let Some(or) = &agent.openrouter {
                let mut provider_obj = serde_json::Map::new();
                if let Some(sort) = &or.provider_sort {
                    provider_obj.insert("sort".to_string(), serde_json::json!(sort));
                }
                if let Some(zdr) = or.zdr {
                    provider_obj.insert("zdr".to_string(), serde_json::json!(zdr));
                }
                if let Some(af) = or.allow_fallbacks {
                    provider_obj.insert("allow_fallbacks".to_string(), serde_json::json!(af));
                }
                if !or.ignore.is_empty() {
                    provider_obj.insert("ignore".to_string(), serde_json::json!(or.ignore));
                }
                if !or.only.is_empty() {
                    provider_obj.insert("only".to_string(), serde_json::json!(or.only));
                }
                if !provider_obj.is_empty() {
                    v["provider"] = serde_json::Value::Object(provider_obj);
                }

                // Web-search plugin is opt-in per agent. When configured, emit
                // `plugins: [{ "id": "web", ... }]`; otherwise pin `plugins: []`
                // so the request is explicit about the no-plugin stance — no
                // provider default or model-inherent tool access can silently
                // enable outbound network calls on an agent that didn't ask.
                if let Some(ws) = &or.web_search {
                    let mut web = serde_json::Map::new();
                    web.insert("id".to_string(), serde_json::json!("web"));
                    if let Some(engine) = &ws.engine {
                        web.insert("engine".to_string(), serde_json::json!(engine));
                    }
                    if let Some(n) = ws.max_results {
                        web.insert("max_results".to_string(), serde_json::json!(n));
                    }
                    if let Some(p) = &ws.search_prompt {
                        web.insert("search_prompt".to_string(), serde_json::json!(p));
                    }
                    v["plugins"] = serde_json::json!([serde_json::Value::Object(web)]);
                } else {
                    v["plugins"] = serde_json::json!([]);
                }
            }
        }

        if tracing::enabled!(tracing::Level::DEBUG) {
            debug!("NativeStrategy Prepared Body: {}", v);
        }

        // Opt-in request dump (NSED_DUMP_PROMPTS_DIR) — the final Chat Completions
        // request JSON as sent, for token-efficiency analysis. Best-effort.
        crate::dump_prompts::dump(
            &crate::dump_prompts::Meta {
                agent: &agent.name,
                round: None,
                phase: None,
            },
            self.engine.as_deref().unwrap_or("openai"),
            "json",
            &serde_json::to_string_pretty(&v).unwrap_or_default(),
        );

        Ok(v)
    }

    async fn parse_response(
        &self,
        response_body: &str,
    ) -> Result<CreateChatCompletionResponse, LlmError> {
        // Parse into generic Value first to handle provider quirks
        let mut value: serde_json::Value =
            serde_json::from_str(response_body).map_err(|e| LlmError::Parse(e.into()))?;

        crate::llms::drop_unknown_service_tier(&mut value);

        // A provider-executed tool is declared as `builtin_function` — that is what
        // tells the backend it owns execution. Some backends echo that type back on
        // the tool call, and the response enum only knows `function`, so an
        // otherwise good completion fails to parse and the seat produces nothing.
        // Only the tag differs; the call is still a tool call, and the ReAct loop
        // already routes it by name.
        if let Some(choices) = value.get_mut("choices").and_then(|c| c.as_array_mut()) {
            for choice in choices {
                let Some(calls) = choice
                    .get_mut("message")
                    .and_then(|m| m.get_mut("tool_calls"))
                    .and_then(|t| t.as_array_mut())
                else {
                    continue;
                };
                for call in calls {
                    if call.get("type").and_then(|t| t.as_str()) == Some("builtin_function")
                        && let Some(obj) = call.as_object_mut()
                    {
                        obj.insert("type".to_string(), serde_json::json!("function"));
                    }
                }
            }
        }

        // A broker reports an upstream model's failure as `finish_reason:
        // "error"`, which the response enum does not know — so the whole
        // completion fails to deserialize and the seat reports
        // `unknown variant `error`` instead of what actually went wrong.
        //
        // Two shapes hide behind it. When the choice still carries content,
        // the broker is flagging a partial result and the completion is
        // usable, so the tag is dropped and the turn stands. When it does
        // not, the turn is genuinely lost, and the useful thing to surface
        // is the broker's own message rather than a parse error naming a
        // serde variant.
        let top_level_error = value.get("error").cloned();
        if let Some(choices) = value.get_mut("choices").and_then(|c| c.as_array_mut()) {
            for choice in choices {
                if choice.get("finish_reason").and_then(|f| f.as_str()) != Some("error") {
                    continue;
                }
                let has_content = choice
                    .get("message")
                    .and_then(|m| m.get("content"))
                    .and_then(|c| c.as_str())
                    .is_some_and(|c| !c.trim().is_empty());
                if !has_content {
                    return Err(LlmError::Api {
                        status: 502,
                        body: upstream_error_message(choice, top_level_error.as_ref()),
                    });
                }
                if let Some(obj) = choice.as_object_mut() {
                    obj.insert("finish_reason".to_string(), serde_json::json!("stop"));
                }
            }
        }

        // Patch missing usage fields (Cloudflare sometimes returns incomplete usage objects)
        if let Some(usage) = value.get_mut("usage").and_then(|u| u.as_object_mut()) {
            if !usage.contains_key("prompt_tokens") {
                // Map Cloudflare's "input_tokens" if available
                if let Some(input) = usage.get("input_tokens").cloned() {
                    usage.insert("prompt_tokens".to_string(), input);
                } else {
                    usage.insert("prompt_tokens".to_string(), serde_json::json!(0));
                }
            }
            if !usage.contains_key("completion_tokens") {
                // Map Cloudflare's "output_tokens" if available
                if let Some(output) = usage.get("output_tokens").cloned() {
                    usage.insert("completion_tokens".to_string(), output);
                } else {
                    usage.insert("completion_tokens".to_string(), serde_json::json!(0));
                }
            }
            if !usage.contains_key("total_tokens") {
                let prompt = usage
                    .get("prompt_tokens")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0);
                let completion = usage
                    .get("completion_tokens")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0);
                usage.insert(
                    "total_tokens".to_string(),
                    serde_json::json!(prompt + completion),
                );
            }
        }

        // Handle Cloudflare's non-standard response format where 'choices' is missing or null
        if value.get("choices").is_none() || value.get("choices").is_some_and(|v| v.is_null()) {
            let mut extracted_content = self.extract_from_result_field(&value);

            if extracted_content.is_none() {
                extracted_content = self.extract_from_output_array(&value);
            }

            if let Some(text) = extracted_content {
                let choice = serde_json::json!({
                    "index": 0,
                    "message": {
                        "role": "assistant",
                        "content": text
                    },
                    "finish_reason": "stop"
                });

                if let Some(obj) = value.as_object_mut() {
                    obj.insert("choices".to_string(), serde_json::json!([choice]));
                    // Ensure minimal required fields
                    if !obj.contains_key("id") {
                        obj.insert("id".to_string(), serde_json::json!("cf-response"));
                    }
                    if !obj.contains_key("object") {
                        obj.insert("object".to_string(), serde_json::json!("chat.completion"));
                    }
                    if !obj.contains_key("created") {
                        obj.insert("created".to_string(), serde_json::json!(0));
                    }
                    if !obj.contains_key("model") {
                        obj.insert("model".to_string(), serde_json::json!("unknown"));
                    }
                }
            }
        }

        // Fallback: If choices is still missing or null, synthesize a minimal response.
        // In debug builds, include truncated raw JSON for diagnostics.
        // In release builds, use a generic message to avoid leaking provider internals.
        if value.get("choices").is_none() || value.get("choices").is_some_and(|v| v.is_null()) {
            let content = if cfg!(debug_assertions) {
                let dump = serde_json::to_string_pretty(&value).unwrap_or_default();
                let truncated_dump = if dump.len() > 500 {
                    format!("{}... (truncated)", &dump[..500])
                } else {
                    dump
                };
                format!(
                    "DEBUG: Failed to parse response structure. Raw body:\n{}",
                    truncated_dump
                )
            } else {
                "Unable to parse response from provider.".to_string()
            };
            let choice = serde_json::json!({
                "index": 0,
                "message": {
                    "role": "assistant",
                    "content": content
                },
                "finish_reason": "stop"
            });

            if let Some(obj) = value.as_object_mut() {
                obj.insert("choices".to_string(), serde_json::json!([choice]));
                // Ensure minimal required fields
                if !obj.contains_key("id") {
                    obj.insert("id".to_string(), serde_json::json!("fallback-response"));
                }
                if !obj.contains_key("object") {
                    obj.insert("object".to_string(), serde_json::json!("chat.completion"));
                }
                if !obj.contains_key("created") {
                    obj.insert("created".to_string(), serde_json::json!(0));
                }
                if !obj.contains_key("model") {
                    obj.insert("model".to_string(), serde_json::json!("unknown"));
                }
            }
        }

        let response: CreateChatCompletionResponse =
            serde_json::from_value(value).map_err(|e| LlmError::Parse(e.into()))?;
        Ok(response)
    }

    fn endpoint_suffix(&self) -> &str {
        if self.engine.as_deref() == Some("vllm_responses") {
            "/responses"
        } else {
            "/chat/completions"
        }
    }

    fn supports_streaming(&self) -> bool {
        self.engine.as_deref() != Some("vllm_responses")
    }

    /// Gateways fronting the OpenAI-compatible API report the true cost beside
    /// `usage`; first-party OpenAI and self-hosted backends report none, and
    /// this yields all-`None` for them without special-casing either.
    fn provider_usage(&self, response: &serde_json::Value) -> crate::llms::ProviderUsage {
        response
            .get("usage")
            .map(crate::llms::ProviderUsage::from_usage_value)
            .unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {

    /// Two backends spell a provider-run tool differently: one wraps it in a
    /// function envelope, the other takes the tool as a type on its own.
    /// Sending the wrong shape is rejected by the router before the model sees
    /// it, so the name decides the shape.
    #[test]
    fn a_dollar_prefixed_tool_is_wrapped_and_a_bare_one_is_not() {
        use crate::agents::config::AgentConfig;
        let agent = AgentConfig {
            provider_executed_tools: vec!["$web_search".into(), "web_search".into()],
            ..Default::default()
        };
        let declared: Vec<serde_json::Value> = agent
            .provider_executed_tools
            .iter()
            .map(|name| match name.strip_prefix('$') {
                Some(_) => serde_json::json!({
                    "type": "builtin_function",
                    "function": { "name": name },
                }),
                None => serde_json::json!({ "type": name }),
            })
            .collect();

        assert_eq!(declared[0]["type"], "builtin_function");
        assert_eq!(declared[0]["function"]["name"], "$web_search");
        assert_eq!(declared[1]["type"], "web_search");
        assert!(
            declared[1].get("function").is_none(),
            "a bare tool takes no function envelope: {}",
            declared[1]
        );
    }

    #[test]
    fn sampling_values_are_rounded_at_the_json_boundary() {
        let mut v = serde_json::json!({
            "temperature": 0.699_999_988_079_071_f64,
            "presence_penalty": 1.5,
            "model": "m",
        });
        super::normalise_sampling_values(&mut v);
        assert_eq!(v["temperature"].to_string(), "0.7");
        assert_eq!(v["presence_penalty"].to_string(), "1.5");
        assert_eq!(v["model"], "m", "non-sampling keys are untouched");
    }

    #[test]
    fn a_non_finite_sampling_value_is_dropped_not_sent_as_null() {
        let mut v = serde_json::json!({ "model": "m" });
        v["temperature"] = serde_json::json!(f64::NAN);
        super::normalise_sampling_values(&mut v);
        assert!(
            v.get("temperature").is_none(),
            "a knob nobody set must not be sent: {v}"
        );
    }

    #[test]
    fn an_absent_sampling_key_is_not_invented() {
        let mut v = serde_json::json!({ "model": "m" });
        super::normalise_sampling_values(&mut v);
        assert!(v.get("frequency_penalty").is_none());
    }
    use super::*;
    use async_openai::types::{
        ChatCompletionRequestMessage, ChatCompletionRequestUserMessage,
        ChatCompletionRequestUserMessageContent,
    };

    #[tokio::test]
    async fn test_prepare_request_vllm_quirks() {
        let strategy = NativeStrategy::new("vllm_responses");
        let agent = AgentConfig {
            name: "test".to_string(),
            provider_id: "test".to_string(),
            model_name: "model".to_string(),
            temperature: 0.0,
            max_tokens: 100,
            system_prompt_override: None,
            persona: None,
            max_react_iterations: None,
            max_scratchpad_size: None,
            tool_format: None,
            max_retries: None,
            supports_native_thinking: false,
            frequency_penalty: None,
            presence_penalty: None,
            textual_feedback: false,
            use_streaming: true, // Should be disabled by quirk logic
            merge_system_prompt: false,
            unwrap_hallucinated_tool_calls: false,
            repair_invalid_escapes: false,
            scratchpad_limit: 0,
            json_mode: false,
            disable_native_tools: false,
            context_window: 0,
            reasoning_effort: None,
            input_price_per_mtok: None,
            output_price_per_mtok: None,
            chars_per_token: None,
            task_precision: None,
            orchestrators: vec![],
            failure_dumps: None,
            response_sla_secs: 300,
            propagate_payment_error: true,
            ..Default::default()
        };
        let request_config = RequestConfig {
            messages: vec![ChatCompletionRequestMessage::User(
                ChatCompletionRequestUserMessage {
                    content: ChatCompletionRequestUserMessageContent::Text("Hello".to_string()),
                    name: None,
                },
            )],
            tools: None,
            tool_choice: None,
            presence_penalty: None,
            service_tier: None,
        };
        let overrides = RequestOverrides::default();

        let body = strategy
            .prepare_request(&agent, &request_config, &overrides)
            .await
            .unwrap();

        // Verify "messages" -> "input" mapping
        assert!(body.get("messages").is_none());
        assert!(body.get("input").is_some());

        // Verify "stream" is removed
        assert!(body.get("stream").is_none());
    }

    #[tokio::test]
    async fn test_parse_response_cloudflare_result_string() {
        let strategy = NativeStrategy::new("test");
        // Simulate Cloudflare returning {"result": "The answer is 42"}
        let body = r#"{
            "result": "The answer is 42",
            "success": true,
            "errors": [],
            "messages": []
        }"#;

        let response = strategy.parse_response(body).await.expect("Should parse");
        let content = response.choices[0].message.content.as_ref().unwrap();
        assert_eq!(content, "The answer is 42");
    }

    #[tokio::test]
    async fn test_parse_response_vllm_output_array() {
        let strategy = NativeStrategy::new("test");
        // vLLM / GPT-OSS format with reasoning
        let body = r#"{
            "output": [
                { "type": "reasoning", "content": [{"text": "Thinking..."}] },
                { "type": "message", "content": [{"text": "42"}] }
            ],
            "id": "test",
            "created": 123,
            "model": "gpt-oss",
            "object": "chat.completion"
        }"#;

        let response = strategy.parse_response(body).await.expect("Should parse");
        let content = response.choices[0].message.content.as_ref().unwrap();
        assert_eq!(content, "<think>Thinking...</think>\n42");
    }

    #[tokio::test]
    async fn test_parse_response_debug_fallback() {
        let strategy = NativeStrategy::new("test");
        // Malformed structure
        let body = r#"{ "foo": "bar" }"#;

        let response = strategy
            .parse_response(body)
            .await
            .expect("Should parse via fallback");
        let content = response.choices[0].message.content.as_ref().unwrap();
        assert!(content.contains("DEBUG: Failed to parse response structure"));
        assert!(content.contains("foo"));
        assert_eq!(response.id, "fallback-response");
    }

    #[tokio::test]
    async fn test_parse_response_usage_patching() {
        let strategy = NativeStrategy::new("test");
        // Cloudflare input_tokens -> prompt_tokens mapping
        let body = r#"{
            "id": "test-id",
            "created": 123,
            "model": "test-model",
            "object": "chat.completion",
            "choices": [{"index": 0, "message": {"role": "assistant", "content": "Hi"}, "finish_reason": "stop"}],
            "usage": {
                "input_tokens": 10,
                "output_tokens": 20
            }
        }"#;

        let response = strategy.parse_response(body).await.expect("Should parse");
        let usage = response.usage.unwrap();
        assert_eq!(usage.prompt_tokens, 10);
        assert_eq!(usage.completion_tokens, 20);
        // total_tokens is computed from prompt + completion when missing
        assert_eq!(usage.total_tokens, 30);
    }

    #[test]
    fn the_openai_compatible_dialect_reads_a_gateway_reported_cost() {
        let body = serde_json::json!({
            "usage": { "prompt_tokens": 6, "completion_tokens": 2, "cost": 7.434e-07,
                       "prompt_tokens_details": { "cached_tokens": 4, "cache_write_tokens": 2 } }
        });

        let usage = NativeStrategy::default().provider_usage(&body);

        assert_eq!(usage.cost_usd, Some(7.434e-07));
        assert_eq!(usage.cached_tokens, Some(4));
        assert_eq!(usage.cache_write_tokens, Some(2));
    }

    #[test]
    fn a_provider_that_reports_no_cost_yields_nothing() {
        // First-party OpenAI and self-hosted backends: tokens, no cost. The
        // caller falls back to its price list rather than inventing a figure.
        let body = serde_json::json!({
            "usage": { "prompt_tokens": 6, "completion_tokens": 2 }
        });

        let usage = NativeStrategy::default().provider_usage(&body);

        assert_eq!(usage.cost_usd, None);
    }

    #[test]
    fn a_response_with_no_usage_at_all_yields_nothing() {
        let usage = NativeStrategy::default().provider_usage(&serde_json::json!({"id": "x"}));

        assert_eq!(usage.cost_usd, None);
        assert_eq!(usage.cached_tokens, None);
    }

    /// A minimal agent for the `response_format` cases. `json_mode` is off by
    /// default so each test states the one thing it is exercising.
    fn json_mode_test_agent() -> AgentConfig {
        AgentConfig {
            name: "test".to_string(),
            provider_id: "test".to_string(),
            model_name: "model".to_string(),
            temperature: 0.0,
            max_tokens: 100,
            json_mode: false,
            ..Default::default()
        }
    }

    /// Build a minimal one-tool request config.
    fn one_tool_config() -> RequestConfig {
        use async_openai::types::{ChatCompletionTool, ChatCompletionToolType, FunctionObject};
        RequestConfig {
            messages: vec![ChatCompletionRequestMessage::User(
                ChatCompletionRequestUserMessage {
                    content: ChatCompletionRequestUserMessageContent::Text("Hello".to_string()),
                    name: None,
                },
            )],
            tools: Some(vec![ChatCompletionTool {
                r#type: ChatCompletionToolType::Function,
                function: FunctionObject {
                    name: "submit_proposal".to_string(),
                    description: Some("Submit a proposal".to_string()),
                    parameters: Some(serde_json::json!({"type": "object"})),
                    strict: None,
                },
            }]),
            tool_choice: None,
            presence_penalty: None,
            service_tier: None,
        }
    }

    fn no_tool_config() -> RequestConfig {
        RequestConfig {
            tools: None,
            ..one_tool_config()
        }
    }

    /// A backend that echoes a provider-executed tool call back with the type we
    /// declared it under.
    ///
    /// We send provider tools as `builtin_function` — that is what tells the
    /// backend it owns execution. Some echo that type into the response, and the
    /// strict response enum only knows `function`, so the whole completion fails to
    /// parse and the seat produces nothing. The call is still a tool call; only the
    /// tag differs, and dropping the response over a tag loses a turn that worked.
    #[tokio::test]
    async fn a_provider_tool_call_echoed_as_builtin_function_still_parses() {
        let strategy = NativeStrategy::new("test-provider");
        let body = serde_json::json!({
            "id": "resp_builtin",
            "object": "chat.completion",
            "created": 1234567890,
            "model": "some-model",
            "choices": [{
                "index": 0,
                "message": {
                    "role": "assistant",
                    "content": serde_json::Value::Null,
                    "tool_calls": [{
                        "id": "call_1",
                        "type": "builtin_function",
                        "function": {"name": "$web_search", "arguments": "{\"query\":\"x\"}"}
                    }]
                },
                "finish_reason": "tool_calls"
            }],
            "usage": {"prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15}
        })
        .to_string();

        let parsed = strategy
            .parse_response(&body)
            .await
            .expect("a provider-executed tool call must not fail the whole completion");
        let calls = parsed.choices[0]
            .message
            .tool_calls
            .as_ref()
            .expect("the tool call survives");
        assert_eq!(calls[0].function.name, "$web_search");
    }

    #[tokio::test]
    async fn a_service_tier_is_passed_through() {
        // Opt-in per job: `flex` buys a cheaper best-effort queue at the cost
        // of latency, which trades against the phase budget.
        let strategy = NativeStrategy::default();
        let request = one_tool_config().with_service_tier_flag(Some("flex"));

        let body = strategy
            .prepare_request(
                &json_mode_test_agent(),
                &request,
                &RequestOverrides::default(),
            )
            .await
            .expect("request prepared");

        assert_eq!(body.get("service_tier"), Some(&serde_json::json!("flex")));
    }

    #[tokio::test]
    async fn the_tier_belongs_to_the_request_not_the_agent() {
        // Two calls, one agent, different tiers — the property that makes the
        // per-call channel worth having. It does not exercise the react loop,
        // so it is not a regression test for the older design's mutation of
        // the agent config; it pins the shape that made that mutation possible.
        let strategy = NativeStrategy::default();
        let agent = json_mode_test_agent();

        let first = strategy
            .prepare_request(
                &agent,
                &one_tool_config().with_service_tier_flag(Some("flex")),
                &RequestOverrides::default(),
            )
            .await
            .expect("request prepared");
        assert_eq!(first.get("service_tier"), Some(&serde_json::json!("flex")));

        let second = strategy
            .prepare_request(&agent, &one_tool_config(), &RequestOverrides::default())
            .await
            .expect("request prepared");

        assert!(
            second.get("service_tier").is_none(),
            "the previous call's tier followed the agent into this one: {second}"
        );
    }

    #[tokio::test]
    async fn no_service_tier_leaves_the_provider_default() {
        // Absent rather than an explicit "default": the provider's own default
        // is not ours to name, and naming it wrongly is a 400.
        let strategy = NativeStrategy::default();

        let body = strategy
            .prepare_request(
                &json_mode_test_agent(),
                &one_tool_config(),
                &RequestOverrides::default(),
            )
            .await
            .expect("request prepared");

        assert!(body.get("service_tier").is_none(), "{body}");
    }

    #[tokio::test]
    async fn a_blank_service_tier_is_not_sent() {
        // An empty string falls out of YAML and JSON easily, and the provider
        // would reject it.
        let strategy = NativeStrategy::default();
        let request = one_tool_config().with_service_tier_flag(Some("   "));

        let body = strategy
            .prepare_request(
                &json_mode_test_agent(),
                &request,
                &RequestOverrides::default(),
            )
            .await
            .expect("request prepared");

        assert!(body.get("service_tier").is_none(), "{body}");
    }

    #[tokio::test]
    async fn json_mode_is_not_sent_alongside_tools() {
        // `response_format` and a tool definition in the same request is what
        // stopped four of the roster's models from calling tools at all: they
        // answered with a JSON blob in `content` and `finish_reason: stop`,
        // while four more had the provider reject the request outright.
        let strategy = NativeStrategy::default();
        let agent = AgentConfig {
            json_mode: true,
            ..json_mode_test_agent()
        };

        let body = strategy
            .prepare_request(&agent, &one_tool_config(), &RequestOverrides::default())
            .await
            .expect("request prepared");

        assert!(
            body.get("response_format").is_none(),
            "response_format was sent with tools: {body}"
        );
        assert!(
            body.get("tools")
                .is_some_and(|t| !t.as_array().unwrap().is_empty()),
            "the tools themselves must survive: {body}"
        );
    }

    #[tokio::test]
    async fn json_mode_is_sent_when_there_are_no_tools() {
        // The case it exists for: with `disable_native_tools` the answer has to
        // arrive in `content`, so constraining that channel is the right lever
        // and there is no tool call for it to displace.
        let strategy = NativeStrategy::default();
        let agent = AgentConfig {
            json_mode: true,
            ..json_mode_test_agent()
        };

        let body = strategy
            .prepare_request(&agent, &no_tool_config(), &RequestOverrides::default())
            .await
            .expect("request prepared");

        assert_eq!(
            body.get("response_format"),
            Some(&serde_json::json!({"type": "json_object"})),
            "{body}"
        );
    }

    #[tokio::test]
    async fn no_json_mode_means_no_response_format() {
        let strategy = NativeStrategy::default();
        let body = strategy
            .prepare_request(
                &json_mode_test_agent(),
                &no_tool_config(),
                &RequestOverrides::default(),
            )
            .await
            .expect("request prepared");

        assert!(body.get("response_format").is_none(), "{body}");
    }

    #[tokio::test]
    async fn test_prepare_request_injects_missing_parameters() {
        // Together AI (and other providers) require `parameters` on all function tools.
        // Tools without parameters (like user_dm_user) should get an empty object schema.
        use async_openai::types::{ChatCompletionTool, ChatCompletionToolType, FunctionObject};

        let strategy = NativeStrategy::default();
        let agent = AgentConfig {
            name: "test".to_string(),
            provider_id: "test".to_string(),
            model_name: "model".to_string(),
            temperature: 0.0,
            max_tokens: 100,
            system_prompt_override: None,
            persona: None,
            max_react_iterations: None,
            max_scratchpad_size: None,
            tool_format: None,
            max_retries: None,
            supports_native_thinking: false,
            frequency_penalty: None,
            presence_penalty: None,
            textual_feedback: false,
            use_streaming: false,
            merge_system_prompt: false,
            unwrap_hallucinated_tool_calls: false,
            repair_invalid_escapes: false,
            scratchpad_limit: 0,
            json_mode: false,
            disable_native_tools: false,
            context_window: 0,
            reasoning_effort: None,
            input_price_per_mtok: None,
            output_price_per_mtok: None,
            chars_per_token: None,
            task_precision: None,
            orchestrators: vec![],
            failure_dumps: None,
            response_sla_secs: 300,
            propagate_payment_error: true,
            ..Default::default()
        };

        // One tool WITH parameters, one WITHOUT
        let tools = vec![
            ChatCompletionTool {
                r#type: ChatCompletionToolType::Function,
                function: FunctionObject {
                    name: "submit_proposal".to_string(),
                    description: Some("Submit a proposal".to_string()),
                    parameters: Some(serde_json::json!({
                        "type": "object",
                        "properties": { "content": { "type": "string" } },
                        "required": ["content"]
                    })),
                    strict: Some(true),
                },
            },
            ChatCompletionTool {
                r#type: ChatCompletionToolType::Function,
                function: FunctionObject {
                    name: "user_dm_user".to_string(),
                    description: Some("Send a DM to the user".to_string()),
                    parameters: None, // <-- This is the problematic case
                    strict: None,
                },
            },
        ];

        let request_config = RequestConfig {
            messages: vec![ChatCompletionRequestMessage::User(
                ChatCompletionRequestUserMessage {
                    content: ChatCompletionRequestUserMessageContent::Text("Hello".to_string()),
                    name: None,
                },
            )],
            tools: Some(tools),
            tool_choice: None,
            presence_penalty: None,
            service_tier: None,
        };
        let overrides = RequestOverrides::default();

        let body = strategy
            .prepare_request(&agent, &request_config, &overrides)
            .await
            .unwrap();

        let tools_json = body.get("tools").unwrap().as_array().unwrap();

        // Tool 0 (submit_proposal) should keep its original parameters
        let params_0 = tools_json[0]["function"]["parameters"].as_object().unwrap();
        assert!(params_0.contains_key("properties"));
        assert!(params_0.contains_key("required"));

        // Tool 1 (user_dm_user) should now have a default empty parameters object
        let params_1 = &tools_json[1]["function"]["parameters"];
        assert!(!params_1.is_null(), "parameters must not be null");
        assert!(params_1.is_object(), "parameters must be an object");
        assert_eq!(params_1["type"], "object");
        assert!(params_1["properties"].is_object());
    }

    #[tokio::test]
    async fn test_prepare_request_injects_openrouter_provider_block() {
        use crate::agents::config::OpenRouterConfig;

        // Provider-block emission is gated on engine=="openrouter";
        // the default NativeStrategy has engine=None so it wouldn't
        // emit the block even with an OR config present.
        let strategy = NativeStrategy::new("openrouter");
        let agent = AgentConfig {
            name: "cortex_a".to_string(),
            provider_id: "openrouter".to_string(),
            model_name: "google/gemma-4-26b-a4b-it".to_string(),
            temperature: 0.7,
            max_tokens: 16384,
            use_streaming: false,
            openrouter: Some(OpenRouterConfig {
                provider_sort: Some("throughput".to_string()),
                zdr: Some(true),
                allow_fallbacks: Some(false),
                ignore: vec!["nextbit".to_string()],
                only: vec!["akashml/fp8".to_string(), "parasail/fp8".to_string()],
                ..Default::default()
            }),
            ..Default::default()
        };
        let request_config = RequestConfig {
            messages: vec![ChatCompletionRequestMessage::User(
                ChatCompletionRequestUserMessage {
                    content: ChatCompletionRequestUserMessageContent::Text("Hi".to_string()),
                    name: None,
                },
            )],
            tools: None,
            tool_choice: None,
            presence_penalty: None,
            service_tier: None,
        };
        let body = strategy
            .prepare_request(&agent, &request_config, &RequestOverrides::default())
            .await
            .unwrap();

        let provider = body.get("provider").expect("provider block must exist");
        assert_eq!(provider["sort"], "throughput");
        assert_eq!(provider["zdr"], true);
        assert_eq!(provider["allow_fallbacks"], false);
        let ignore = provider["ignore"].as_array().expect("ignore is array");
        assert_eq!(ignore.len(), 1);
        assert_eq!(ignore[0], "nextbit");
        let only = provider["only"].as_array().expect("only is array");
        assert_eq!(only.len(), 2);
        assert_eq!(only[0], "akashml/fp8");
        assert_eq!(only[1], "parasail/fp8");

        // Belt-and-suspenders: an explicit empty plugins array must
        // accompany every OR request so no amount of future default
        // plugin activation can silently enable web search or other
        // outbound-network tools.
        let plugins = body.get("plugins").expect("plugins array must exist");
        assert!(plugins.is_array(), "plugins must be a JSON array");
        assert_eq!(
            plugins.as_array().unwrap().len(),
            0,
            "plugins array must be empty"
        );
    }

    /// The response normalisation rewrote a backend-run call's type to
    /// `function`; replayed history must carry `builtin_function` again or the
    /// backend serves no results and the model reads only echoed metadata.
    #[tokio::test]
    async fn a_replayed_backend_run_call_is_marked_as_the_backends_own_again() {
        use async_openai::types::{
            ChatCompletionMessageToolCall, ChatCompletionRequestAssistantMessage,
            ChatCompletionToolType, FunctionCall,
        };

        let strategy = NativeStrategy::new("openai");
        let agent = AgentConfig {
            provider_executed_tools: vec!["$web_search".to_string()],
            temperature: 0.7,
            max_tokens: 512,
            ..Default::default()
        };
        let request_config = RequestConfig {
            messages: vec![ChatCompletionRequestMessage::Assistant(
                ChatCompletionRequestAssistantMessage {
                    tool_calls: Some(vec![ChatCompletionMessageToolCall {
                        id: "t-web_search-1".to_string(),
                        r#type: ChatCompletionToolType::Function,
                        function: FunctionCall {
                            name: "$web_search".to_string(),
                            arguments: "{}".to_string(),
                        },
                    }]),
                    ..Default::default()
                },
            )],
            tools: None,
            tool_choice: None,
            presence_penalty: None,
            service_tier: None,
        };
        let body = strategy
            .prepare_request(&agent, &request_config, &RequestOverrides::default())
            .await
            .unwrap();

        assert_eq!(
            body["messages"][0]["tool_calls"][0]["type"], "builtin_function",
            "a replayed provider-run call must be re-marked for the backend"
        );
    }

    #[tokio::test]
    async fn test_prepare_request_injects_web_search_plugin() {
        use crate::agents::config::{OpenRouterConfig, WebSearchConfig};

        let strategy = NativeStrategy::new("openrouter");
        let agent = AgentConfig {
            name: "searcher".to_string(),
            provider_id: "openrouter".to_string(),
            model_name: "openai/gpt-5.6-luna".to_string(),
            temperature: 0.7,
            max_tokens: 4096,
            use_streaming: false,
            openrouter: Some(OpenRouterConfig {
                zdr: Some(true),
                allow_fallbacks: Some(true),
                web_search: Some(WebSearchConfig {
                    engine: Some("exa".to_string()),
                    max_results: Some(3),
                    search_prompt: Some("Prefer peer-reviewed sources.".to_string()),
                }),
                ..Default::default()
            }),
            ..Default::default()
        };
        let request_config = RequestConfig {
            messages: vec![ChatCompletionRequestMessage::User(
                ChatCompletionRequestUserMessage {
                    content: ChatCompletionRequestUserMessageContent::Text("Hi".to_string()),
                    name: None,
                },
            )],
            tools: None,
            tool_choice: None,
            presence_penalty: None,
            service_tier: None,
        };
        let body = strategy
            .prepare_request(&agent, &request_config, &RequestOverrides::default())
            .await
            .unwrap();

        let plugins = body.get("plugins").expect("plugins array must exist");
        let arr = plugins.as_array().expect("plugins is array");
        assert_eq!(arr.len(), 1, "web-search plugin must be present");
        assert_eq!(arr[0]["id"], "web");
        assert_eq!(arr[0]["engine"], "exa");
        assert_eq!(arr[0]["max_results"], 3);
        assert_eq!(arr[0]["search_prompt"], "Prefer peer-reviewed sources.");
        // ZDR + fallback still emitted alongside the plugin.
        assert_eq!(body["provider"]["zdr"], true);
        assert_eq!(body["provider"]["allow_fallbacks"], true);
    }

    #[tokio::test]
    async fn test_prepare_request_no_plugins_field_without_openrouter_block() {
        // Agents without an `openrouter` config block (Together, Cloudflare,
        // Ollama, etc.) must NOT get a `plugins` field — it's an OR-only
        // extension and unrelated providers would either error or misroute.
        let strategy = NativeStrategy::default();
        let agent = AgentConfig {
            name: "together_agent".to_string(),
            provider_id: "together_ai".to_string(),
            model_name: "some/model".to_string(),
            temperature: 0.5,
            max_tokens: 512,
            use_streaming: false,
            openrouter: None,
            ..Default::default()
        };
        let request_config = RequestConfig {
            messages: vec![ChatCompletionRequestMessage::User(
                ChatCompletionRequestUserMessage {
                    content: ChatCompletionRequestUserMessageContent::Text("Hi".to_string()),
                    name: None,
                },
            )],
            tools: None,
            tool_choice: None,
            presence_penalty: None,
            service_tier: None,
        };
        let body = strategy
            .prepare_request(&agent, &request_config, &RequestOverrides::default())
            .await
            .unwrap();

        assert!(
            body.get("plugins").is_none(),
            "plugins must not leak into non-OpenRouter requests"
        );
    }

    #[tokio::test]
    async fn test_prepare_request_exclude_reasoning_switches_to_unified_field() {
        // With `exclude_reasoning: true`, reasoning stays at configured
        // effort level (quality preserved) but is stripped from visible
        // content. Required for gpt-oss-120b on OpenRouter — otherwise the
        // model spends its entire output budget on reasoning tokens and
        // never emits the submit_proposal tool call.
        use crate::agents::config::OpenRouterConfig;

        // reasoning.exclude unified field is OR-specific; needs engine.
        let strategy = NativeStrategy::new("openrouter");
        let agent = AgentConfig {
            name: "gptoss".to_string(),
            provider_id: "openrouter".to_string(),
            model_name: "openai/gpt-oss-120b".to_string(),
            temperature: 0.5,
            max_tokens: 4096,
            use_streaming: false,
            reasoning_effort: Some("medium".to_string()),
            openrouter: Some(OpenRouterConfig {
                exclude_reasoning: Some(true),
                ..Default::default()
            }),
            ..Default::default()
        };
        let request_config = RequestConfig {
            messages: vec![ChatCompletionRequestMessage::User(
                ChatCompletionRequestUserMessage {
                    content: ChatCompletionRequestUserMessageContent::Text("Hi".to_string()),
                    name: None,
                },
            )],
            tools: None,
            tool_choice: None,
            presence_penalty: None,
            service_tier: None,
        };
        let body = strategy
            .prepare_request(&agent, &request_config, &RequestOverrides::default())
            .await
            .unwrap();

        // Legacy field must NOT be emitted.
        assert!(body.get("reasoning_effort").is_none());
        // Unified reasoning.effort + reasoning.exclude must both be set.
        let reasoning = body.get("reasoning").expect("reasoning must exist");
        assert_eq!(reasoning["effort"], "medium");
        assert_eq!(reasoning["exclude"], true);
    }

    #[tokio::test]
    async fn test_prepare_request_exclude_reasoning_without_effort() {
        // Without any reasoning_effort but exclude_reasoning=true — emit
        // just `reasoning: {exclude: true}` so models that reason by
        // default (OpenRouter-hosted gpt-oss with no explicit effort)
        // strip their reasoning from the response.
        use crate::agents::config::OpenRouterConfig;

        // reasoning.exclude unified field is OR-specific; needs engine.
        let strategy = NativeStrategy::new("openrouter");
        let agent = AgentConfig {
            name: "gptoss".to_string(),
            provider_id: "openrouter".to_string(),
            model_name: "openai/gpt-oss-120b".to_string(),
            temperature: 0.5,
            max_tokens: 4096,
            use_streaming: false,
            reasoning_effort: None,
            openrouter: Some(OpenRouterConfig {
                exclude_reasoning: Some(true),
                ..Default::default()
            }),
            ..Default::default()
        };
        let request_config = RequestConfig {
            messages: vec![ChatCompletionRequestMessage::User(
                ChatCompletionRequestUserMessage {
                    content: ChatCompletionRequestUserMessageContent::Text("Hi".to_string()),
                    name: None,
                },
            )],
            tools: None,
            tool_choice: None,
            presence_penalty: None,
            service_tier: None,
        };
        let body = strategy
            .prepare_request(&agent, &request_config, &RequestOverrides::default())
            .await
            .unwrap();

        assert!(body.get("reasoning_effort").is_none());
        let reasoning = body.get("reasoning").expect("reasoning must exist");
        assert_eq!(reasoning["exclude"], true);
        assert!(reasoning.get("effort").is_none());
    }

    #[tokio::test]
    async fn test_prepare_request_reasoning_medium_still_uses_legacy_field() {
        // Regression guard: non-sentinel values must keep emitting the legacy
        // reasoning_effort field so existing OpenRouter/TogetherAI routing is
        // unchanged.
        let strategy = NativeStrategy::default();
        let agent = AgentConfig {
            name: "gptoss".to_string(),
            provider_id: "openrouter".to_string(),
            model_name: "openai/gpt-oss-120b".to_string(),
            temperature: 0.5,
            max_tokens: 4096,
            use_streaming: false,
            reasoning_effort: Some("medium".to_string()),
            ..Default::default()
        };
        let request_config = RequestConfig {
            messages: vec![ChatCompletionRequestMessage::User(
                ChatCompletionRequestUserMessage {
                    content: ChatCompletionRequestUserMessageContent::Text("Hi".to_string()),
                    name: None,
                },
            )],
            tools: None,
            tool_choice: None,
            presence_penalty: None,
            service_tier: None,
        };
        let body = strategy
            .prepare_request(&agent, &request_config, &RequestOverrides::default())
            .await
            .unwrap();

        assert_eq!(body["reasoning_effort"], "medium");
        assert!(body.get("reasoning").is_none());
    }

    #[tokio::test]
    async fn test_prepare_request_omits_provider_block_when_unset() {
        let strategy = NativeStrategy::default();
        let agent = AgentConfig {
            name: "no_or".to_string(),
            provider_id: "openrouter".to_string(),
            model_name: "x".to_string(),
            temperature: 0.5,
            max_tokens: 100,
            use_streaming: false,
            openrouter: None,
            ..Default::default()
        };
        let request_config = RequestConfig {
            messages: vec![ChatCompletionRequestMessage::User(
                ChatCompletionRequestUserMessage {
                    content: ChatCompletionRequestUserMessageContent::Text("Hi".to_string()),
                    name: None,
                },
            )],
            tools: None,
            tool_choice: None,
            presence_penalty: None,
            service_tier: None,
        };
        let body = strategy
            .prepare_request(&agent, &request_config, &RequestOverrides::default())
            .await
            .unwrap();

        assert!(body.get("provider").is_none());
    }

    /// No account id, no stable pseudonym a provider could accumulate across
    /// sessions, no app-attribution header, on the request as sent: after
    /// the route's cache rules are applied to a seat's deliberation request.
    /// OpenRouter's `session_id`, an opaque id of one job and seat, is the one
    /// such field a rule adds, and only there. Adding one is a one-line change.
    #[tokio::test]
    async fn outbound_request_carries_no_operator_identifier() {
        use crate::llms::{AiModel, OpenAICompatibleModel};
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        const ROUTES: [(&str, &str); 13] = [
            ("https://api.openai.com/v1", "gpt-5.5"),
            ("https://api.openai.com/v1", "gpt-5.6"),
            ("https://api.anthropic.com/v1/", "claude-sonnet-5-5"),
            (
                "https://router.requesty.ai/v1",
                "vertex/claude-haiku-5-5@eu",
            ),
            ("https://router.eu.requesty.ai/v1", "openai/gpt-oss-120b"),
            ("https://inference.phala.com/v1", "openai/gpt-oss-120b"),
            (
                "https://dashscope-intl.aliyuncs.com/compatible-mode/v1",
                "qwen3.7-plus",
            ),
            ("https://api.deepseek.com", "deepseek-v4-pro"),
            ("https://api.z.ai/api/paas/v4", "glm-5.4"),
            ("https://api.moonshot.ai/v1", "kimi-k3.1-pro"),
            (
                "https://openrouter.ai/api/v1",
                "anthropic/claude-sonnet-5.5",
            ),
            ("https://openrouter.ai/api/v1", "qwen/qwen3.6-plus"),
            ("https://openrouter.ai/api/v1", "openai/gpt-5.5"),
        ];
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "r", "object": "chat.completion", "created": 0, "model": "m",
                "choices": [{"index": 0, "message": {"role": "assistant", "content": "ok"},
                             "finish_reason": "stop"}],
                "usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2}
            })))
            .mount(&server)
            .await;
        for (route, model) in ROUTES {
            let agent = AgentConfig {
                name: "Corepunk99".to_string(),
                model_name: model.to_string(),
                max_tokens: 128,
                use_streaming: false,
                cache_session: Some("job-seat".to_string()),
                ..Default::default()
            };
            let request_config = RequestConfig {
                messages: vec![ChatCompletionRequestMessage::User(
                    ChatCompletionRequestUserMessage {
                        content: ChatCompletionRequestUserMessageContent::Text("Hi".to_string()),
                        name: None,
                    },
                )],
                tools: None,
                tool_choice: None,
                presence_penalty: None,
                service_tier: None,
            };
            OpenAICompatibleModel::new(server.uri(), "key".to_string(), None)
                .with_cache_rules_of(route)
                .chat_completion(&agent, request_config)
                .await
                .expect("the provider answers");
            let requests = server.received_requests().await.expect("recorded");
            let body: serde_json::Value =
                serde_json::from_slice(&requests.last().expect("one request").body)
                    .expect("a JSON body");
            for key in [
                "user",
                "user_id",
                "safety_identifier",
                "prompt_cache_key",
                "metadata",
                "session_id",
                "end_user",
                "safety_id",
            ] {
                if key == "session_id" && route.contains("openrouter.ai") {
                    continue;
                }
                assert!(
                    body.get(key).is_none(),
                    "`{key}` identifies the operator to {route} {model}: {body}"
                );
            }
        }
    }

    /// A provider-executed tool is declared with a type that tells the backend
    /// it runs the tool itself, and sits alongside our own tools rather than
    /// replacing them.
    #[tokio::test]
    async fn provider_executed_tools_are_declared_for_the_backend_to_run() {
        let strategy = NativeStrategy::default();
        let agent = AgentConfig {
            model_name: "some/model".to_string(),
            max_tokens: 128,
            provider_executed_tools: vec!["$some_provider_tool".to_string()],
            ..Default::default()
        };
        let request_config = RequestConfig {
            messages: vec![ChatCompletionRequestMessage::User(
                ChatCompletionRequestUserMessage {
                    content: ChatCompletionRequestUserMessageContent::Text("Hi".to_string()),
                    name: None,
                },
            )],
            tools: None,
            tool_choice: None,
            presence_penalty: None,
            service_tier: None,
        };
        let body = strategy
            .prepare_request(&agent, &request_config, &RequestOverrides::default())
            .await
            .unwrap();

        let tools = body["tools"].as_array().expect("tools array");
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0]["type"], "builtin_function");
        assert_eq!(tools[0]["function"]["name"], "$some_provider_tool");
    }

    #[tokio::test]
    async fn an_agent_with_no_provider_tools_declares_none() {
        let strategy = NativeStrategy::default();
        let agent = AgentConfig {
            model_name: "some/model".to_string(),
            max_tokens: 128,
            ..Default::default()
        };
        let request_config = RequestConfig {
            messages: vec![ChatCompletionRequestMessage::User(
                ChatCompletionRequestUserMessage {
                    content: ChatCompletionRequestUserMessageContent::Text("Hi".to_string()),
                    name: None,
                },
            )],
            tools: None,
            tool_choice: None,
            presence_penalty: None,
            service_tier: None,
        };
        let body = strategy
            .prepare_request(&agent, &request_config, &RequestOverrides::default())
            .await
            .unwrap();
        assert!(body.get("tools").is_none(), "nothing to declare: {body}");
    }

    #[tokio::test]
    async fn test_parse_response_service_tier_removal() {
        let strategy = NativeStrategy::new("test");
        // "service_tier": "auto" cleanup
        let body = r#"{
            "id": "test-id",
            "created": 123,
            "model": "test-model",
            "object": "chat.completion",
            "choices": [{"index": 0, "message": {"role": "assistant", "content": "Hi"}, "finish_reason": "stop"}],
            "service_tier": "auto"
        }"#;

        let response = strategy.parse_response(body).await.expect("Should parse");
        assert!(response.service_tier.is_none());
    }

    #[tokio::test]
    async fn a_service_tier_the_client_does_not_know_does_not_sink_the_response() {
        // Groq answers "on_demand"; async-openai only knows scale/default/flex/
        // priority, and the strict enum used to fail the whole completion.
        let strategy = NativeStrategy::new("test");
        let body = r#"{
            "id": "test-id",
            "created": 123,
            "model": "openai/gpt-oss-20b",
            "object": "chat.completion",
            "choices": [{"index": 0, "message": {"role": "assistant", "content": "Hi"}, "finish_reason": "stop"}],
            "service_tier": "on_demand"
        }"#;

        let response = strategy.parse_response(body).await.expect("Should parse");
        assert!(response.service_tier.is_none());
        assert_eq!(response.choices[0].message.content.as_deref(), Some("Hi"));
    }

    #[tokio::test]
    async fn a_service_tier_the_client_knows_is_kept() {
        let strategy = NativeStrategy::new("test");
        let body = r#"{
            "id": "test-id",
            "created": 123,
            "model": "m",
            "object": "chat.completion",
            "choices": [{"index": 0, "message": {"role": "assistant", "content": "Hi"}, "finish_reason": "stop"}],
            "service_tier": "flex"
        }"#;

        let response = strategy.parse_response(body).await.expect("Should parse");
        assert!(
            response.service_tier.is_some(),
            "flex is a tier the client models"
        );
    }

    // --- finish_reason: "error" (broker reporting an upstream failure) ---

    /// The shape OpenRouter returns when the model behind it fails: a choice
    /// tagged `error`, no content, and the reason in a sibling object.
    fn upstream_failure(content: serde_json::Value) -> String {
        serde_json::json!({
            "id": "gen-1",
            "created": 123,
            "model": "openai/gpt-oss-safeguard-20b",
            "object": "chat.completion",
            "choices": [{
                "index": 0,
                "message": {"role": "assistant", "content": content},
                "finish_reason": "error",
                "native_finish_reason": "error",
                "error": {"message": "upstream provider returned 503", "code": 503}
            }]
        })
        .to_string()
    }

    #[tokio::test]
    async fn an_upstream_failure_reports_what_the_broker_said() {
        let strategy = NativeStrategy::default();
        let err = strategy
            .parse_response(&upstream_failure(serde_json::Value::Null))
            .await
            .expect_err("a turn that produced nothing is not a completion");
        match err {
            LlmError::Api { status, body } => {
                assert_eq!(status, 502);
                assert_eq!(body, "upstream provider returned 503");
            }
            other => panic!("expected the broker's own message, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn an_upstream_failure_is_never_an_unknown_variant() {
        // The regression: `async-openai`'s FinishReason has no `error`, so
        // this body used to fail deserialization and the seat reported
        // `unknown variant `error`` — a serde detail, not the failure.
        let strategy = NativeStrategy::default();
        let err = strategy
            .parse_response(&upstream_failure(serde_json::Value::Null))
            .await
            .expect_err("still an error");
        assert!(
            !err.display_chain().contains("unknown variant"),
            "the parse detail must not stand in for the provider's reason: {}",
            err.display_chain()
        );
    }

    #[tokio::test]
    async fn a_flagged_choice_that_still_answered_keeps_its_answer() {
        let strategy = NativeStrategy::default();
        let response = strategy
            .parse_response(&upstream_failure(serde_json::json!("partial answer")))
            .await
            .expect("content means the turn is usable");
        assert_eq!(
            response.choices[0].message.content.as_deref(),
            Some("partial answer")
        );
        assert_eq!(
            response.choices[0].finish_reason,
            Some(async_openai::types::FinishReason::Stop),
            "a tag the enum cannot hold is dropped, not carried"
        );
    }

    #[tokio::test]
    async fn a_failure_with_no_message_still_says_something_useful() {
        let strategy = NativeStrategy::default();
        let body = serde_json::json!({
            "id": "gen-2",
            "created": 123,
            "model": "m",
            "object": "chat.completion",
            "choices": [{
                "index": 0,
                "message": {"role": "assistant", "content": null},
                "finish_reason": "error",
                "native_finish_reason": "content_filter"
            }]
        })
        .to_string();
        let err = strategy.parse_response(&body).await.expect_err("an error");
        match err {
            LlmError::Api { body, .. } => assert!(
                body.contains("content_filter"),
                "the provider's own terminal reason is the fallback: {body}"
            ),
            other => panic!("expected Api, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn an_ordinary_completion_is_untouched() {
        let strategy = NativeStrategy::default();
        let body = r#"{
            "id": "x", "created": 1, "model": "m", "object": "chat.completion",
            "choices": [{"index": 0, "message": {"role": "assistant", "content": "fine"}, "finish_reason": "stop"}]
        }"#;
        let response = strategy.parse_response(body).await.expect("parses");
        assert_eq!(
            response.choices[0].finish_reason,
            Some(async_openai::types::FinishReason::Stop)
        );
    }

    // --- extract_from_result_field tests ---

    #[test]
    fn test_extract_from_result_field_string() {
        let strategy = NativeStrategy::new("test");
        let value: serde_json::Value = serde_json::json!({"result": "hello"});
        let result = strategy.extract_from_result_field(&value);
        assert_eq!(result, Some("hello".to_string()));
    }

    #[test]
    fn test_extract_from_result_field_nested() {
        let strategy = NativeStrategy::new("test");
        let value: serde_json::Value = serde_json::json!({"result": {"response": "nested text"}});
        let result = strategy.extract_from_result_field(&value);
        assert_eq!(result, Some("nested text".to_string()));
    }

    #[test]
    fn test_extract_from_result_field_missing() {
        let strategy = NativeStrategy::new("test");
        let value: serde_json::Value = serde_json::json!({"foo": "bar"});
        let result = strategy.extract_from_result_field(&value);
        assert_eq!(result, None);
    }

    #[test]
    fn test_extract_from_result_field_null() {
        let strategy = NativeStrategy::new("test");
        let value: serde_json::Value = serde_json::json!({"result": null});
        let result = strategy.extract_from_result_field(&value);
        assert_eq!(result, None);
    }

    // --- extract_from_output_array tests ---

    #[test]
    fn test_extract_from_output_array_message_only() {
        let strategy = NativeStrategy::new("test");
        let value: serde_json::Value = serde_json::json!({
            "output": [
                {
                    "type": "message",
                    "content": [{"type": "output_text", "text": "hello"}]
                }
            ]
        });
        let result = strategy.extract_from_output_array(&value);
        assert_eq!(result, Some("hello".to_string()));
    }

    #[test]
    fn test_extract_from_output_array_with_reasoning() {
        let strategy = NativeStrategy::new("test");
        let value: serde_json::Value = serde_json::json!({
            "output": [
                {
                    "type": "reasoning",
                    "content": [{"text": "Let me think about this..."}]
                },
                {
                    "type": "message",
                    "content": [{"type": "output_text", "text": "The answer is 42"}]
                }
            ]
        });
        let result = strategy.extract_from_output_array(&value);
        let text = result.expect("Should return Some");
        assert!(
            text.contains("The answer is 42"),
            "Should contain the message text"
        );
        assert!(
            text.contains("<think>Let me think about this...</think>"),
            "Should contain reasoning wrapped in think tags"
        );
    }

    #[test]
    fn test_extract_from_output_array_empty() {
        let strategy = NativeStrategy::new("test");
        let value: serde_json::Value = serde_json::json!({"output": []});
        let result = strategy.extract_from_output_array(&value);
        assert_eq!(result, None);
    }

    #[test]
    fn test_extract_from_output_array_missing() {
        let strategy = NativeStrategy::new("test");
        let value: serde_json::Value = serde_json::json!({"foo": "bar"});
        let result = strategy.extract_from_output_array(&value);
        assert_eq!(result, None);
    }

    // --- endpoint_suffix tests ---

    #[test]
    fn test_endpoint_suffix_default() {
        let strategy = NativeStrategy::new("");
        assert_eq!(strategy.endpoint_suffix(), "/chat/completions");
    }

    #[test]
    fn test_endpoint_suffix_vllm() {
        let strategy = NativeStrategy::new("vllm_responses");
        assert_eq!(strategy.endpoint_suffix(), "/responses");
    }

    // --- supports_streaming tests ---

    #[test]
    fn test_supports_streaming_default() {
        let strategy = NativeStrategy::new("");
        assert!(strategy.supports_streaming());
    }

    #[test]
    fn test_supports_streaming_vllm() {
        let strategy = NativeStrategy::new("vllm_responses");
        assert!(!strategy.supports_streaming());
    }
}
