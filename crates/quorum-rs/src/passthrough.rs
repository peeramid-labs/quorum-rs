//! The passthrough protocol: the orchestrator's request to an agent for a
//! direct reply, and the agent's answer.

use serde::{Deserialize, Serialize};

/// NATS subject pattern for passthrough requests:
/// `{subject_prefix}.agent.{agent_id}.passthrough`
///
/// The orchestrator sends a core NATS request to this subject when a policy
/// has `mode: passthrough`.  The agent replies synchronously (no JetStream).
pub const PASSTHROUGH_SUBJECT_SUFFIX: &str = "passthrough";

/// Request payload for passthrough mode.
///
/// The orchestrator serializes this as JSON and publishes it via NATS
/// request-reply.  The agent deserializes, calls `ChatCapable::chat()`,
/// and replies with [`PassthroughResponse`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PassthroughRequest {
    /// Session / room identifier for history tracking.
    pub session_id: String,
    /// OpenAI-compatible conversation messages.
    pub messages: Vec<PassthroughMessage>,
    /// Principal who submitted the request (for cost attribution).
    pub operator_principal: String,
}

/// A single message in a passthrough conversation — role + content.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PassthroughMessage {
    /// `"user"`, `"assistant"`, or `"system"`.
    pub role: String,
    pub content: String,
}

/// Response payload returned by the agent for a passthrough request.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PassthroughResponse {
    /// The agent's text reply.
    pub content: String,
    /// Input token count reported by the LLM (if available).
    pub input_tokens: Option<u32>,
    /// Output token count reported by the LLM (if available).
    pub output_tokens: Option<u32>,
    /// What the provider charged for the call, in USD (if it reported it).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_usd: Option<f64>,
    /// What the call cost at the agent's own rates, in USD, when its provider
    /// reported no cost.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub estimated_cost_usd: Option<f64>,
}

/// Error envelope returned when the agent cannot handle a passthrough request.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PassthroughError {
    pub error: String,
}
