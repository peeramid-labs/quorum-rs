//! # quorum-rs
//!
//! Trait definitions, data types, and runtime for building deliberation agents.
//!
//! This crate provides the agent SDK plus a reference runtime: traits to code
//! against, batteries-included implementations to compose with, and the NATS
//! JetStream worker that ties them together.
//!
//! - **Agent traits**: [`NsedAgent`], [`PersistenceStore`], [`TokenEstimator`]
//! - **LLM traits**: [`AiModel`], [`ChatStrategy`]
//! - **Tool trait**: [`Tool`]
//! - **Prompt trait**: [`PromptSet`]
//! - **Data types**: [`AgentContext`], [`Proposal`], [`Evaluation`], [`AgentConfig`], etc.
//! - **NATS utilities**: [`nats_utils::sanitize_subject_component`], [`nats_utils::ensure_kv_bucket`]
//! - **Agent implementations**: [`ExecAgent`], [`McpAgent`], [`ClaudeAgent`], and the
//!   reference `ProposerEvaluatorAgent` (native LLM via `OpenAICompatibleModel`).
//!
//! The agent runtime is the `agent-runtime` feature, on by default. With
//! `default-features = false` the crate holds the wire and the caller's
//! vocabulary: [`caller`], [`plans`], [`pipeline`], [`scheduling`], [`kms`],
//! [`nats_utils`], [`status`], [`passthrough`], [`user_tools`] and
//! [`address_guard`]. The `provider-records` feature adds to it what a
//! service that runs no agent needs of a provider: its record, the check of a
//! key and the rule for chat models, in [`providers`].
//!
//! Dual-licensed Apache-2.0 OR MIT.

pub mod address_guard;
#[cfg(feature = "agent-runtime")]
pub mod agent_manager;
#[cfg(feature = "agent-runtime")]
pub mod agents;
#[cfg(feature = "agent-runtime")]
pub mod api_error_middleware;
/// Brand strings — banner ASCII, copy snippets used by `quorum
/// init` and `quorum validate`. Kept in one module so a future
/// rebrand changes one file, not 12 string-literal sites.
#[cfg(feature = "cli")]
pub mod brand;
pub mod caller;
#[cfg(feature = "cli")]
pub mod cli;
#[cfg(feature = "agent-runtime")]
pub mod config;
#[cfg(feature = "agent-runtime")]
pub mod content;
#[cfg(feature = "agent-runtime")]
pub mod content_address;
#[cfg(feature = "agent-runtime")]
pub mod control_plane;
pub mod conversation;
#[cfg(feature = "audit")]
pub mod crypto;
pub mod dump_prompts;
#[cfg(feature = "agent-runtime")]
pub mod events;
/// Uploaded files, from the `noolog-files` crate; kept at this path so callers
/// of `quorum_rs::files` are unchanged.
pub use noolog_files as files;
/// Workspace + agent-fleet config primitives that `quorum init`
/// composes: provider catalog, persona presets, yaml renderer,
/// env-file merger, generic wizard helpers. No CLI surface —
/// the binary-facing wizard lives at `cli::commands::init_wizard`.
#[cfg(feature = "cli")]
pub mod init;
pub mod kms;
#[cfg(feature = "agent-runtime")]
pub mod llms;
#[cfg(feature = "agent-runtime")]
pub mod middleware;
#[cfg(feature = "agent-runtime")]
pub mod multi_agent;
pub mod nats_utils;
#[cfg(feature = "agent-runtime")]
pub mod operator_grants;
#[cfg(feature = "operator-keys")]
pub mod operator_key;
#[cfg(feature = "agent-runtime")]
pub mod operator_lease;
#[cfg(feature = "agent-runtime")]
pub mod operator_list;
#[cfg(feature = "agent-runtime")]
pub mod orchestrator_registry;
// The names of one deployment, left out of the published reference.
#[doc(hidden)]
pub mod own_keys;
pub mod participant_id;
pub mod passthrough;
pub mod pipeline;
pub mod plans;
pub mod project_registry;
#[cfg(feature = "agent-runtime")]
pub mod prompts;
#[cfg(feature = "provider-records")]
pub mod providers;
#[cfg(feature = "agent-runtime")]
pub mod request;
pub mod scheduling;
#[cfg(feature = "agent-runtime")]
pub mod serve;
pub mod status;
#[cfg(feature = "agent-runtime")]
pub mod telemetry;
// Goes when the unit tests that use it move out of src/ (tracker 1084).
#[cfg(test)]
#[path = "../tests/support/test_program.rs"]
mod test_program;
#[cfg(feature = "agent-runtime")]
pub mod tools;
pub mod user_tools;
#[cfg(feature = "cli")]
pub mod version_check;
#[cfg(feature = "agent-runtime")]
pub mod workers;

// Re-export commonly used items at crate root for convenience
#[cfg(feature = "agent-runtime")]
pub use agents::ProposalRecord;
#[cfg(feature = "agent-runtime")]
pub use agents::config::{AgentConfig, TaskPrecision};
#[cfg(feature = "agent-runtime")]
pub use agents::exec_agent::ExecAgent;
#[cfg(feature = "agent-runtime")]
pub use agents::mcp_agent::{ClaudeAgent, McpAgent};
#[cfg(feature = "agent-runtime")]
pub use agents::{
    AgentContext, AgentHeartbeat, AgentLiveStatus, AgentPricingInfo, AnnotationType,
    CandidateProposal, ChatCapable, Evaluation, EvaluationRecord, HeuristicTokenEstimator,
    InjectionPriority, NsedAgent, OperatorAnnotation, OrchestratorPing, PersistenceStore, Proposal,
    TokenEstimator, TokenUsage, ToolChanges, UserInjection, UserToolDefinition,
};
#[cfg(feature = "agent-runtime")]
pub use control_plane::{AgentControlPlane, ConfigPatch};
#[cfg(feature = "audit")]
pub use crypto::{AgentKeyPair, SigningHook};
#[cfg(feature = "agent-runtime")]
pub use events::{
    CategoryScoreBreakdown, JobCompleteEvent, ProposalControversyEntry, ProposalScoreEntry,
    RoundSummaryEvent,
};
#[cfg(feature = "agent-runtime")]
pub use llms::{
    AiModel, ChatCompletionResult, LlmRequestSpan, RequestConfig, SimpleOpenAIModel, TimingMetadata,
};
pub use nats_utils::{
    NatsAuth, OrchestratorEntry, connect_nats, connect_nats_as, inbox_prefix, sha256_hex,
};
#[cfg(feature = "agent-runtime")]
pub use prompts::PromptSet;
pub use scheduling::PolicySla;
pub use status::{AgentStatusSnapshot, EventLogEntry, ScoreEntry, SharedAgentStatus, TaskLogEntry};
#[cfg(feature = "agent-runtime")]
pub use telemetry::{
    AgentEventCommon, FinishReason, LlmError, LlmErrorClass, NatsConnectionState,
    PromptExposureDetected, RetryReason, TaskFailureClass, TelemetryConfig, TelemetryContext,
    TelemetryEmitter, TelemetryEvent, TelemetrySource, derive_trace_id, trace_id_for,
};
#[cfg(feature = "agent-runtime")]
pub use tools::Tool;
pub use user_tools::{DeliberationPhase, PendingToolCall, ToolCallStatus};
#[cfg(feature = "agent-runtime")]
pub use workers::buffer::{AckHandle, BufferEntryDetail, BufferEntrySummary, ResponseBuffer};
#[cfg(feature = "agent-runtime")]
pub use workers::{
    JobManifest, NatsNsedWorker, NatsScratchpadStore, UserToolHandlerFactory, WorkerConfig,
    WorkerHook,
};
// Re-export crypto-core for downstream consumers
#[cfg(feature = "audit")]
pub use quorum_crypto_core;
