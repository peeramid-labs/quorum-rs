//! The read or write effect a declared tool states, and the bounded check a write
//! must pass.
//!
//! A declared tool states whether it reads or writes with a [`ToolEffect`].
//! A write may be required, and may carry a [`WriteCheck`]: a regular
//! expression or a grep-style pattern matched against one string argument of
//! the call, or against the whole arguments. [`validate`] judges the writes a
//! proposal makes against the declared tools; [`validate_definition`] judges a
//! declaration's own effect. Both are pure, so a seat and the party that
//! receives its proposal reach the same verdict on the same input.
//!
//! Matching uses the [`regex`] crate, which runs in time linear in the subject.
//! Every cap is a field of [`WriteCheckLimits`].
//!
//! While a seat proposes, a call to a write tool reaches no handler: a
//! [`WriteLedger`] records it as part of the proposal. Before the proposal is
//! handed in, [`assemble_and_validate`] puts the whole proposal together and
//! judges its writes; a refusal is a warning inside the seat's own tool loop,
//! bounded by [`WriteContractConfig::retries`].

use std::borrow::Cow;
use std::fmt;
use std::sync::{Arc, Mutex, PoisonError};

use regex::{Regex, RegexBuilder};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use utoipa::ToSchema;

use super::{AgentContext, Proposal, UserToolDefinition};

/// Default [`WriteCheckLimits::max_pattern_len`], in bytes.
pub const DEFAULT_MAX_PATTERN_LEN: usize = 1024;

/// Default [`WriteCheckLimits::regex_size_limit`], in bytes of compiled program.
pub const DEFAULT_REGEX_SIZE_LIMIT: usize = 1 << 20;

/// Default [`WriteCheckLimits::dfa_size_limit`], in bytes of lazy-DFA cache.
pub const DEFAULT_DFA_SIZE_LIMIT: usize = 1 << 20;

/// Default [`WriteCheckLimits::max_subject_bytes`]: 1 MiB.
pub const DEFAULT_MAX_SUBJECT_BYTES: usize = 1 << 20;

/// Default [`WriteContractConfig::retries`].
pub const DEFAULT_WRITE_CONTRACT_RETRIES: u32 = 2;

/// Characters of one string argument shown when a proposal's writes are
/// rendered for evaluators; the rest is clipped.
pub const DEFAULT_WRITE_RENDER_CLIP_CHARS: usize = 4000;

/// The answer a proposing seat gets for a call to a write tool.
pub fn recorded_reply(write: usize) -> String {
    format!(
        "Recorded as write #{write} of your proposal; it takes effect only if this proposal is \
         the settled answer."
    )
}

/// Answers a write call made while evaluating, which nothing records.
pub const WITHHELD_REPLY: &str =
    "This tool writes. A write is part of a proposal, and no proposal is being made here.";

/// Whether a declared tool reads or writes.
///
/// Serialized tagged by `type`, as the crate's other tagged enums are:
/// `{"type":"read"}`, or
/// `{"type":"write","required":true,"check":{…}}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema, ToSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ToolEffect {
    /// The tool reads. A call is answered while the deliberation runs.
    Read,
    /// The tool writes. A call is part of a proposal and takes effect once,
    /// from the settled answer.
    Write {
        /// A proposal must carry at least one call to this tool that passes
        /// its check.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        required: bool,
        /// The check every call to this tool must pass.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        check: Option<WriteCheck>,
    },
}

impl ToolEffect {
    /// Whether the effect is a write.
    pub fn is_write(&self) -> bool {
        matches!(self, Self::Write { .. })
    }
}

/// The tool call a job's caller requires before a proposal is handed in.
///
/// Serialized as `"any"`, or `{"tool": "<name>"}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ToolRequired {
    /// A call to any of the job's tools: an answered read, or a write that
    /// passes its check.
    Any,
    /// A call to the tool of this name: an answered read of it, or a write
    /// to it that passes its check.
    #[serde(rename = "tool")]
    Named(String),
}

impl ToolRequired {
    /// The tool the requirement names; `None` for any tool.
    pub fn tool(&self) -> Option<&str> {
        match self {
            Self::Any => None,
            Self::Named(tool) => Some(tool),
        }
    }

    /// Whether a call to `tool` meets the requirement.
    pub fn met_by(&self, tool: &str) -> bool {
        self.tool().is_none_or(|named| named == tool)
    }
}

/// How a [`WriteCheck`] matches its pattern against the subject.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum WriteCheckKind {
    /// One unanchored search over the whole subject.
    Regex,
    /// The pattern is tested on each line of the subject; it matches when at
    /// least one line matches.
    Grep,
}

/// A pattern a write must pass to count as correct.
///
/// The subject is the top-level string argument named by `argument`, or, when
/// `argument` is omitted, the compact JSON of the whole arguments object with
/// its keys sorted. A named argument that is missing or not a string fails the
/// check. A subject longer than [`WriteCheckLimits::max_subject_bytes`] fails
/// the check.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema, ToSchema)]
pub struct WriteCheck {
    /// How the pattern is matched.
    pub kind: WriteCheckKind,
    /// The pattern, in the syntax of the [`regex`] crate.
    pub pattern: String,
    /// The top-level string argument the pattern is matched against. `None`
    /// matches against the whole arguments.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub argument: Option<String>,
    /// Letters match regardless of case.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub case_insensitive: bool,
    /// The check passes when the pattern does not match.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub absent: bool,
}

impl fmt::Display for WriteCheckKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Regex => "regex",
            Self::Grep => "grep",
        })
    }
}

impl fmt::Display for WriteCheck {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let case = if self.case_insensitive {
            " (case-insensitive)"
        } else {
            ""
        };
        let absent = if self.absent {
            ", which must not match"
        } else {
            ""
        };
        let (kind, pattern) = (self.kind, &self.pattern);
        match &self.argument {
            Some(name) => write!(f, "{kind} `{pattern}`{case} on argument `{name}`{absent}"),
            None => write!(f, "{kind} `{pattern}`{case} on the whole arguments{absent}"),
        }
    }
}

/// One call to a write tool, as a proposal records it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema, ToSchema)]
pub struct ProposedWrite {
    /// The declared tool name, as in [`UserToolDefinition::name`].
    pub tool: String,
    pub arguments: Value,
}

/// The caps on a [`WriteCheck`] pattern and its subject.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema, ToSchema)]
#[serde(default)]
pub struct WriteCheckLimits {
    /// Longest pattern accepted, in bytes. Evaluated by the count of
    /// declarations refused for pattern length.
    pub max_pattern_len: usize,
    /// Largest compiled program a pattern may build, in bytes. Evaluated by
    /// the count of declarations refused for compiled size.
    pub regex_size_limit: usize,
    /// Largest lazy-DFA cache a match may use, in bytes. Evaluated by the
    /// time spent matching per write check.
    pub dfa_size_limit: usize,
    /// Longest subject checked, in bytes; a longer one fails the check.
    /// Evaluated by the count of writes failed for subject size.
    pub max_subject_bytes: usize,
}

impl Default for WriteCheckLimits {
    fn default() -> Self {
        Self {
            max_pattern_len: DEFAULT_MAX_PATTERN_LEN,
            regex_size_limit: DEFAULT_REGEX_SIZE_LIMIT,
            dfa_size_limit: DEFAULT_DFA_SIZE_LIMIT,
            max_subject_bytes: DEFAULT_MAX_SUBJECT_BYTES,
        }
    }
}

/// Why a declaration's effect is refused.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum EffectError {
    /// The pattern is longer than [`WriteCheckLimits::max_pattern_len`].
    #[error("pattern is {len} bytes, over the limit of {max}")]
    PatternTooLong {
        /// The pattern's length in bytes.
        len: usize,
        /// The limit.
        max: usize,
    },
    /// The pattern does not compile, or compiles past
    /// [`WriteCheckLimits::regex_size_limit`].
    #[error("pattern refused: {0}")]
    PatternRefused(String),
    /// The checked argument is not a property of the tool's parameter schema.
    #[error("argument `{0}` is not a declared parameter")]
    ArgumentNotDeclared(String),
    /// The checked argument's declared `type` does not include `string`.
    #[error("argument `{0}` is not declared as a string")]
    ArgumentNotString(String),
}

/// Why one write fails its tool's check.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum CheckFailure {
    /// The named argument is missing or not a string.
    ArgumentNotString(String),
    /// The subject is longer than [`WriteCheckLimits::max_subject_bytes`].
    SubjectTooLarge {
        /// The subject's length in bytes.
        len: usize,
        /// The limit.
        max: usize,
    },
    /// The pattern does not match.
    NoMatch,
    /// The pattern matches where the check requires that it does not.
    Matched,
    /// The pattern is refused.
    Pattern(EffectError),
}

impl fmt::Display for CheckFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ArgumentNotString(name) => {
                write!(f, "argument `{name}` is missing or not a string")
            }
            Self::SubjectTooLarge { len, max } => {
                write!(
                    f,
                    "the checked text is {len} bytes, over the limit of {max}"
                )
            }
            Self::NoMatch => f.write_str("nothing matches"),
            Self::Matched => f.write_str("it matches"),
            Self::Pattern(e) => e.fmt(f),
        }
    }
}

/// Why the writes of a proposal are refused.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Violation {
    /// Write number `write` (counted from 1) names a tool that is not declared
    /// as a write.
    NotAWrite {
        /// Position of the write in the proposal, counted from 1.
        write: usize,
        /// The tool the write names.
        tool: String,
    },
    /// Write number `write` (counted from 1) fails its tool's check.
    CheckFailed {
        /// Position of the write in the proposal, counted from 1.
        write: usize,
        /// The tool the write names.
        tool: String,
        /// The check it fails.
        check: WriteCheck,
        /// What failed.
        reason: CheckFailure,
    },
    /// A required write tool has no call that passes its check.
    RequiredMissing {
        /// The required tool.
        tool: String,
        /// Its check, when it has one.
        check: Option<WriteCheck>,
    },
    /// The job requires a tool call and the seat has neither an answered
    /// read nor a passing write that meets it.
    ToolCallMissing {
        /// The tool the job requires a call to; `None` for any tool.
        tool: Option<String>,
    },
}

impl Violation {
    /// Position of the offending write, counted from 1, when the violation is
    /// about one write.
    pub fn write(&self) -> Option<usize> {
        match self {
            Self::NotAWrite { write, .. } | Self::CheckFailed { write, .. } => Some(*write),
            Self::RequiredMissing { .. } | Self::ToolCallMissing { .. } => None,
        }
    }
}

impl fmt::Display for Violation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotAWrite { write, tool } => {
                write!(
                    f,
                    "write #{write} calls `{tool}`, which is not a write tool"
                )
            }
            Self::CheckFailed {
                write,
                tool,
                check,
                reason,
            } => write!(
                f,
                "write #{write} to `{tool}` fails its check, {check}: {reason}"
            ),
            Self::RequiredMissing { tool, check: None } => {
                write!(f, "the required write to `{tool}` is missing")
            }
            Self::RequiredMissing {
                tool,
                check: Some(check),
            } => write!(
                f,
                "the required write to `{tool}` is missing; it must pass {check}"
            ),
            Self::ToolCallMissing { tool: None } => write!(
                f,
                "the task requires a tool call and none is made; call one of the job's tools before answering"
            ),
            Self::ToolCallMissing { tool: Some(tool) } => write!(
                f,
                "the task requires a call to `{tool}` and none is made; call `{tool}` before answering"
            ),
        }
    }
}

/// Compile a check's pattern within the limits.
fn compile(check: &WriteCheck, limits: &WriteCheckLimits) -> Result<Regex, EffectError> {
    if check.pattern.len() > limits.max_pattern_len {
        return Err(EffectError::PatternTooLong {
            len: check.pattern.len(),
            max: limits.max_pattern_len,
        });
    }
    RegexBuilder::new(&check.pattern)
        .case_insensitive(check.case_insensitive)
        .size_limit(limits.regex_size_limit)
        .dfa_size_limit(limits.dfa_size_limit)
        .build()
        .map_err(|e| EffectError::PatternRefused(e.to_string()))
}

/// A copy of `value` with every object's keys in sorted order.
fn sort_keys(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            Value::Object(
                keys.into_iter()
                    .map(|k| (k.clone(), sort_keys(&map[k])))
                    .collect(),
            )
        }
        Value::Array(items) => Value::Array(items.iter().map(sort_keys).collect()),
        other => other.clone(),
    }
}

/// The text a check matches: the named string argument, or the whole
/// arguments as compact JSON with sorted keys.
fn subject<'a>(check: &WriteCheck, arguments: &'a Value) -> Result<Cow<'a, str>, CheckFailure> {
    match &check.argument {
        Some(name) => arguments
            .get(name)
            .and_then(Value::as_str)
            .map(Cow::Borrowed)
            .ok_or_else(|| CheckFailure::ArgumentNotString(name.clone())),
        None => Ok(Cow::Owned(sort_keys(arguments).to_string())),
    }
}

/// Whether `arguments` pass `check`; `Err` says why they do not.
pub fn check_write(
    check: &WriteCheck,
    arguments: &Value,
    limits: &WriteCheckLimits,
) -> Result<(), CheckFailure> {
    let subject = subject(check, arguments)?;
    if subject.len() > limits.max_subject_bytes {
        return Err(CheckFailure::SubjectTooLarge {
            len: subject.len(),
            max: limits.max_subject_bytes,
        });
    }
    let re = compile(check, limits).map_err(CheckFailure::Pattern)?;
    let matched = match check.kind {
        WriteCheckKind::Regex => re.is_match(&subject),
        WriteCheckKind::Grep => subject.lines().any(|line| re.is_match(line)),
    };
    match (matched, check.absent) {
        (true, false) | (false, true) => Ok(()),
        (false, false) => Err(CheckFailure::NoMatch),
        (true, true) => Err(CheckFailure::Matched),
    }
}

/// Judge the writes of a proposal against the declared tools.
///
/// Each write must name a tool declared a write and pass that tool's
/// check; each tool declared a required write must have at least one call
/// that passes; when the job requires a tool call, a read of `answered_reads`
/// (the declared reads whose call was answered) or a passing write must meet
/// it. Returns every violation, writes first in proposal order, then missing
/// required writes in declaration order, then the missing tool call.
pub fn validate(
    tools: &[UserToolDefinition],
    writes: &[ProposedWrite],
    tool_required: Option<&ToolRequired>,
    answered_reads: &[String],
    limits: &WriteCheckLimits,
) -> Result<(), Vec<Violation>> {
    let mut violations = Vec::new();
    let mut passed: Vec<&str> = Vec::new();
    for (i, write) in writes.iter().enumerate() {
        let effect = tools
            .iter()
            .find(|t| t.name == write.tool)
            .and_then(|t| t.effect.as_ref());
        match effect {
            Some(ToolEffect::Write { check: None, .. }) => passed.push(&write.tool),
            Some(ToolEffect::Write {
                check: Some(check), ..
            }) => match check_write(check, &write.arguments, limits) {
                Ok(()) => passed.push(&write.tool),
                Err(reason) => violations.push(Violation::CheckFailed {
                    write: i + 1,
                    tool: write.tool.clone(),
                    check: check.clone(),
                    reason,
                }),
            },
            _ => violations.push(Violation::NotAWrite {
                write: i + 1,
                tool: write.tool.clone(),
            }),
        }
    }
    for tool in tools {
        if let Some(ToolEffect::Write {
            required: true,
            check,
        }) = &tool.effect
            && !passed.contains(&tool.name.as_str())
        {
            violations.push(Violation::RequiredMissing {
                tool: tool.name.clone(),
                check: check.clone(),
            });
        }
    }
    if let Some(required) = tool_required {
        let read = answered_reads.iter().any(|name| {
            tools
                .iter()
                .any(|t| &t.name == name && !t.is_write() && required.met_by(name))
        });
        if !read && !passed.iter().any(|name| required.met_by(name)) {
            violations.push(Violation::ToolCallMissing {
                tool: required.tool().map(str::to_string),
            });
        }
    }
    if violations.is_empty() {
        Ok(())
    } else {
        Err(violations)
    }
}

/// Judge a declaration's own effect.
///
/// A check's pattern must compile within `limits`. When the declaration
/// carries a parameter schema, a check's `argument` must be one of its
/// properties, declared as a string.
pub fn validate_definition(
    definition: &UserToolDefinition,
    limits: &WriteCheckLimits,
) -> Result<(), EffectError> {
    let Some(ToolEffect::Write {
        check: Some(check), ..
    }) = &definition.effect
    else {
        return Ok(());
    };
    compile(check, limits)?;
    if let (Some(name), Some(schema)) = (&check.argument, &definition.parameters) {
        let property = schema
            .get("properties")
            .and_then(|p| p.get(name))
            .ok_or_else(|| EffectError::ArgumentNotDeclared(name.clone()))?;
        let is_string = match property.get("type") {
            Some(Value::String(t)) => t == "string",
            Some(Value::Array(types)) => types.iter().any(|t| t == "string"),
            _ => false,
        };
        if !is_string {
            return Err(EffectError::ArgumentNotString(name.clone()));
        }
    }
    Ok(())
}

impl UserToolDefinition {
    /// Whether the tool is declared as a write.
    pub fn is_write(&self) -> bool {
        self.effect.as_ref().is_some_and(ToolEffect::is_write)
    }
}

/// How a seat holds its proposal's writes to the declared tools.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(default)]
pub struct WriteContractConfig {
    /// Corrections a proposing seat is asked for when its writes fail, counted
    /// within the agent's `max_retries`. After them the propose task fails and
    /// the seat sits out that cycle. Evaluated by the write-contract pass rate,
    /// on the first attempt and on the final one, and by the corrections spent
    /// per propose task.
    pub retries: u32,
    /// The caps on checks.
    pub limits: WriteCheckLimits,
}

impl WriteContractConfig {
    /// Whether every field holds its default, so a config that sets none is
    /// written without it.
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

impl Default for WriteContractConfig {
    fn default() -> Self {
        Self {
            retries: DEFAULT_WRITE_CONTRACT_RETRIES,
            limits: WriteCheckLimits::default(),
        }
    }
}

/// A propose task failed because its writes still broke the contract after
/// [`WriteContractConfig::retries`] corrections. The proposal is not handed in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WriteContractExhausted {
    /// Corrections the seat was asked for.
    pub corrections: u32,
    /// What the last attempt broke.
    pub violations: Vec<Violation>,
}

impl fmt::Display for WriteContractExhausted {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "write contract still broken after {} corrections",
            self.corrections
        )?;
        for violation in &self.violations {
            write!(f, "; {violation}")?;
        }
        Ok(())
    }
}

impl std::error::Error for WriteContractExhausted {}

#[derive(Debug, Default)]
struct LedgerState {
    writes: Vec<ProposedWrite>,
    answered_reads: Vec<String>,
    refusals: u32,
    accepted: bool,
    exhausted: Option<WriteContractExhausted>,
}

/// The writes one propose task records, in call order, and the reads its
/// seat had answered. Clones share one record.
#[derive(Debug, Clone, Default)]
pub struct WriteLedger {
    config: WriteContractConfig,
    state: Arc<Mutex<LedgerState>>,
}

impl WriteLedger {
    /// A ledger for a propose task whose declared `tools` include a write;
    /// `None` when none does.
    pub fn for_tools(tools: &[UserToolDefinition], config: WriteContractConfig) -> Option<Self> {
        tools
            .iter()
            .any(UserToolDefinition::is_write)
            .then(|| Self {
                config,
                state: Arc::default(),
            })
    }

    /// A ledger for a propose task of `context`: one whose declared tools
    /// include a write, or whose job requires a tool call; `None` otherwise.
    pub fn for_task(context: &AgentContext, config: WriteContractConfig) -> Option<Self> {
        Self::for_tools(&context.user_tools, config).or_else(|| {
            context.tool_required.is_some().then(|| Self {
                config,
                state: Arc::default(),
            })
        })
    }

    fn state(&self) -> std::sync::MutexGuard<'_, LedgerState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The configuration the ledger judges by.
    pub fn config(&self) -> &WriteContractConfig {
        &self.config
    }

    /// Record one call; returns its position, counted from 1.
    pub fn record(&self, tool: &str, arguments: Value) -> usize {
        let mut state = self.state();
        state.writes.push(ProposedWrite {
            tool: tool.to_string(),
            arguments,
        });
        state.accepted = false;
        state.writes.len()
    }

    /// The recorded writes, in call order.
    pub fn writes(&self) -> Vec<ProposedWrite> {
        self.state().writes.clone()
    }

    /// Note that the seat's call to the read tool `tool` was answered.
    pub fn record_answered_read(&self, tool: &str) {
        let mut state = self.state();
        if !state.answered_reads.iter().any(|t| t == tool) {
            state.answered_reads.push(tool.to_string());
            state.accepted = false;
        }
    }

    /// The read tools whose call was answered, in first-answer order.
    pub fn answered_reads(&self) -> Vec<String> {
        self.state().answered_reads.clone()
    }

    /// Note that the writes as recorded passed.
    pub fn accept(&self) {
        self.state().accepted = true;
    }

    /// Note a refusal: the writes the violations name are removed, so a
    /// corrected call replaces them. `Err` once the refusals exceed
    /// `corrections`; the ledger then stays exhausted.
    pub fn refuse(
        &self,
        violations: Vec<Violation>,
        corrections: u32,
    ) -> Result<(), WriteContractExhausted> {
        let mut state = self.state();
        let mut position = 0;
        state.writes.retain(|_| {
            position += 1;
            !violations.iter().any(|v| v.write() == Some(position))
        });
        state.accepted = false;
        state.refusals += 1;
        if state.refusals > corrections {
            let exhausted = WriteContractExhausted {
                corrections,
                violations,
            };
            state.exhausted = Some(exhausted.clone());
            return Err(exhausted);
        }
        Ok(())
    }
}

/// Why a submission is sent back to the proposing seat.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    /// The submission validator rejected the proposal, with its reason.
    Reviewer(String),
    /// The writes of the assembled proposal break the contract.
    Contract(Vec<Violation>),
}

/// Put the proposal together and judge its writes.
///
/// The proposal is `content` with the ledger's writes, assembled through the
/// context's submission validator when one is set (a patch applied, addressed
/// parts resolved); without one it is judged as it is. Its writes are then
/// judged against the context's declared tools.
pub async fn assemble_and_validate(
    context: &AgentContext,
    content: &str,
    ledger: &WriteLedger,
) -> Result<(), Refusal> {
    let proposal = Proposal {
        content: content.to_string(),
        writes: ledger.writes(),
        ..Default::default()
    };
    let whole = match context.submission_validator.as_deref() {
        Some(validator) => validator
            .assemble(proposal)
            .await
            .map_err(Refusal::Reviewer)?,
        None => proposal,
    };
    validate(
        &context.user_tools,
        &whole.writes,
        context.tool_required.as_ref(),
        &ledger.answered_reads(),
        &ledger.config.limits,
    )
    .map_err(Refusal::Contract)?;
    ledger.accept();
    Ok(())
}

/// The writes a finished propose task hands in.
///
/// Fails when the ledger is exhausted. When the submission was never judged
/// (a terminal call recovered from a transcript), it is judged here once, and a
/// refusal fails the task.
pub async fn settle(
    context: &AgentContext,
    content: &str,
    ledger: &WriteLedger,
) -> anyhow::Result<Vec<ProposedWrite>> {
    let (accepted, exhausted) = {
        let state = ledger.state();
        (state.accepted, state.exhausted.clone())
    };
    if let Some(exhausted) = exhausted {
        return Err(exhausted.into());
    }
    if !accepted {
        match assemble_and_validate(context, content, ledger).await {
            Ok(()) => {}
            Err(Refusal::Reviewer(reason)) => {
                anyhow::bail!("proposal rejected by reviewer: {reason}")
            }
            Err(Refusal::Contract(violations)) => {
                return Err(WriteContractExhausted {
                    corrections: 0,
                    violations,
                }
                .into());
            }
        }
    }
    Ok(ledger.writes())
}

/// Judge the writes of a proposal handed in whole by a seat that has no
/// session to correct them in.
///
/// The proposal is assembled and judged once, as [`settle`] does; a refusal
/// fails the task with [`WriteContractExhausted`] and no corrections. A
/// proposal with no writes, where no tool is declared as a write, passes.
pub async fn judge_handed_in(
    context: &AgentContext,
    proposal: &Proposal,
    config: WriteContractConfig,
) -> anyhow::Result<()> {
    if proposal.writes.is_empty() && !context.user_tools.iter().any(UserToolDefinition::is_write) {
        return Ok(());
    }
    let ledger = WriteLedger {
        config,
        state: Arc::default(),
    };
    for write in &proposal.writes {
        ledger.record(&write.tool, write.arguments.clone());
    }
    settle(context, &proposal.content, &ledger).await.map(drop)
}

/// The warning a proposing seat gets when its writes break the contract.
pub fn warning(violations: &[Violation]) -> String {
    let mut text = String::from(
        "Your proposal was not handed in: its tool calls do not meet what the task declares.\n",
    );
    for violation in violations {
        text.push_str("- ");
        text.push_str(&violation.to_string());
        if violation.write().is_some() {
            text.push_str(" (this write was removed from your proposal)");
        }
        text.push('\n');
    }
    let only_a_call_missing = violations
        .iter()
        .all(|v| matches!(v, Violation::ToolCallMissing { .. }));
    text.push_str(if only_a_call_missing {
        "Make that call, then submit your proposal again."
    } else {
        "Call the write tools again with corrected arguments, then submit your proposal again."
    });
    text
}

impl AgentContext {
    /// The context with `ledger` attached, borrowed unchanged when there is none.
    pub fn with_write_ledger(&self, ledger: &Option<WriteLedger>) -> Cow<'_, AgentContext> {
        match ledger {
            Some(ledger) => Cow::Owned(AgentContext {
                write_ledger: Some(ledger.clone()),
                ..self.clone()
            }),
            None => Cow::Borrowed(self),
        }
    }
}

/// The first `max` characters of `text`, and whether more followed.
fn clip(text: &str, max: usize) -> (&str, bool) {
    match text.char_indices().nth(max) {
        Some((at, _)) => (&text[..at], true),
        None => (text, false),
    }
}

/// The "Writes this proposal makes" section shown to evaluators after a
/// proposal's text; empty when it makes none.
///
/// Each write names its tool and its arguments. A string argument that spans
/// lines is shown line-numbered; every string argument is clipped at
/// [`DEFAULT_WRITE_RENDER_CLIP_CHARS`].
pub fn render_writes(writes: &[ProposedWrite]) -> String {
    if writes.is_empty() {
        return String::new();
    }
    let mut out = String::from("\n\nWrites this proposal makes:\n");
    for (i, write) in writes.iter().enumerate() {
        out.push_str(&format!("{}. `{}`\n", i + 1, write.tool));
        let Some(arguments) = write.arguments.as_object() else {
            out.push_str(&format!("   {}\n", write.arguments));
            continue;
        };
        for (name, value) in arguments {
            let Some(text) = value.as_str() else {
                out.push_str(&format!("   {name}: {value}\n"));
                continue;
            };
            let (shown, clipped) = clip(text, DEFAULT_WRITE_RENDER_CLIP_CHARS);
            if shown.contains('\n') {
                out.push_str(&format!("   {name}:\n"));
                for (n, line) in shown.lines().enumerate() {
                    out.push_str(&format!("   {:>4}| {line}\n", n + 1));
                }
            } else {
                out.push_str(&format!(
                    "   {name}: {}\n",
                    Value::String(shown.to_string())
                ));
            }
            if clipped {
                out.push_str(&format!(
                    "   ({name} clipped: {} of {} characters shown)\n",
                    DEFAULT_WRITE_RENDER_CLIP_CHARS,
                    text.chars().count()
                ));
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn check(kind: WriteCheckKind, pattern: &str, argument: Option<&str>) -> WriteCheck {
        WriteCheck {
            kind,
            pattern: pattern.to_string(),
            argument: argument.map(str::to_string),
            case_insensitive: false,
            absent: false,
        }
    }

    fn write_tool(name: &str, required: bool, check: Option<WriteCheck>) -> UserToolDefinition {
        UserToolDefinition {
            name: name.to_string(),
            description: "writes".to_string(),
            effect: Some(ToolEffect::Write { required, check }),
            ..Default::default()
        }
    }

    fn write(tool: &str, arguments: Value) -> ProposedWrite {
        ProposedWrite {
            tool: tool.to_string(),
            arguments,
        }
    }

    fn limits() -> WriteCheckLimits {
        WriteCheckLimits::default()
    }

    // ── wire form ──────────────────────────────────────────────────────

    #[test]
    fn a_read_effect_serializes_as_type_read() {
        let json = serde_json::to_string(&ToolEffect::Read).unwrap();
        assert_eq!(json, r#"{"type":"read"}"#);
        let back: ToolEffect = serde_json::from_str(&json).unwrap();
        assert_eq!(back, ToolEffect::Read);
    }

    #[test]
    fn a_write_effect_round_trips_with_its_check() {
        let mut c = check(WriteCheckKind::Grep, "^Signed-off-by: ", Some("message"));
        c.case_insensitive = true;
        c.absent = true;
        let effect = ToolEffect::Write {
            required: true,
            check: Some(c),
        };
        let json = serde_json::to_string(&effect).unwrap();
        assert_eq!(
            json,
            r#"{"type":"write","required":true,"check":{"kind":"grep","pattern":"^Signed-off-by: ","argument":"message","case_insensitive":true,"absent":true}}"#
        );
        let back: ToolEffect = serde_json::from_str(&json).unwrap();
        assert_eq!(back, effect);
    }

    #[test]
    fn a_bare_write_effect_omits_its_defaults() {
        let effect = ToolEffect::Write {
            required: false,
            check: None,
        };
        let json = serde_json::to_string(&effect).unwrap();
        assert_eq!(json, r#"{"type":"write"}"#);
        let back: ToolEffect = serde_json::from_str(&json).unwrap();
        assert_eq!(back, effect);
    }

    #[test]
    fn unknown_effect_is_refused() {
        assert!(serde_json::from_str::<ToolEffect>(r#"{"type":"delete"}"#).is_err());
    }

    #[test]
    fn a_definition_without_an_effect_keeps_its_bytes() {
        let old =
            r#"{"name":"ping","description":"Ping","parameters":{"type":"object"},"strict":true}"#;
        let parsed: UserToolDefinition = serde_json::from_str(old).unwrap();
        assert!(parsed.effect.is_none());
        assert_eq!(serde_json::to_string(&parsed).unwrap(), old);
    }

    #[test]
    fn a_definition_states_its_effect_without_repeating_the_word() {
        let mut read = write_tool("status", false, None);
        read.effect = Some(ToolEffect::Read);
        let checked = write_tool(
            "commit",
            true,
            Some(check(WriteCheckKind::Regex, "^fix", Some("message"))),
        );
        let wire = |def: &UserToolDefinition| serde_json::to_value(def).unwrap()["effect"].clone();
        assert_eq!(wire(&read), json!({"type": "read"}));
        assert_eq!(
            wire(&write_tool("note", false, None)),
            json!({"type": "write"})
        );
        assert_eq!(
            wire(&checked),
            json!({"type": "write", "required": true,
                   "check": {"kind": "regex", "pattern": "^fix", "argument": "message"}})
        );
    }

    #[test]
    fn a_definition_with_an_effect_round_trips() {
        let def = write_tool(
            "commit",
            true,
            Some(check(WriteCheckKind::Regex, "fix", Some("message"))),
        );
        let json = serde_json::to_string(&def).unwrap();
        let back: UserToolDefinition = serde_json::from_str(&json).unwrap();
        assert_eq!(back.effect, def.effect);
    }

    #[test]
    fn limits_default_from_constants_and_fill_missing_keys() {
        let parsed: WriteCheckLimits = serde_json::from_str(r#"{"max_pattern_len":7}"#).unwrap();
        assert_eq!(parsed.max_pattern_len, 7);
        assert_eq!(parsed.regex_size_limit, DEFAULT_REGEX_SIZE_LIMIT);
        assert_eq!(parsed.dfa_size_limit, DEFAULT_DFA_SIZE_LIMIT);
        assert_eq!(parsed.max_subject_bytes, DEFAULT_MAX_SUBJECT_BYTES);
        assert_eq!(
            WriteCheckLimits::default().max_pattern_len,
            DEFAULT_MAX_PATTERN_LEN
        );
    }

    // ── refused patterns ───────────────────────────────────────────────

    #[test]
    fn pattern_over_the_length_cap_is_refused() {
        let long = "a".repeat(DEFAULT_MAX_PATTERN_LEN + 1);
        let def = write_tool("w", false, Some(check(WriteCheckKind::Regex, &long, None)));
        assert_eq!(
            validate_definition(&def, &limits()),
            Err(EffectError::PatternTooLong {
                len: DEFAULT_MAX_PATTERN_LEN + 1,
                max: DEFAULT_MAX_PATTERN_LEN,
            })
        );
    }

    #[test]
    fn pattern_at_the_length_cap_is_accepted() {
        let exact = "a".repeat(DEFAULT_MAX_PATTERN_LEN);
        let def = write_tool("w", false, Some(check(WriteCheckKind::Regex, &exact, None)));
        assert_eq!(validate_definition(&def, &limits()), Ok(()));
    }

    #[test]
    fn pattern_that_does_not_compile_is_refused() {
        let def = write_tool("w", false, Some(check(WriteCheckKind::Regex, "(", None)));
        assert!(matches!(
            validate_definition(&def, &limits()),
            Err(EffectError::PatternRefused(_))
        ));
    }

    #[test]
    fn pattern_compiling_past_the_size_limit_is_refused() {
        let def = write_tool(
            "w",
            false,
            Some(check(WriteCheckKind::Regex, "(?:a{1000}){1000}", None)),
        );
        assert!(matches!(
            validate_definition(&def, &limits()),
            Err(EffectError::PatternRefused(_))
        ));
    }

    #[test]
    fn backreferences_and_lookaround_are_refused() {
        for pattern in [r"(a)\1", "a(?=b)"] {
            let def = write_tool(
                "w",
                false,
                Some(check(WriteCheckKind::Regex, pattern, None)),
            );
            assert!(
                matches!(
                    validate_definition(&def, &limits()),
                    Err(EffectError::PatternRefused(_))
                ),
                "{pattern} must be refused"
            );
        }
    }

    #[test]
    fn argument_must_be_a_declared_string_property() {
        let mut def = write_tool(
            "w",
            false,
            Some(check(WriteCheckKind::Regex, "x", Some("body"))),
        );
        def.parameters = Some(json!({"type":"object","properties":{"path":{"type":"string"}}}));
        assert_eq!(
            validate_definition(&def, &limits()),
            Err(EffectError::ArgumentNotDeclared("body".into()))
        );
        def.parameters = Some(json!({"type":"object","properties":{"body":{"type":"integer"}}}));
        assert_eq!(
            validate_definition(&def, &limits()),
            Err(EffectError::ArgumentNotString("body".into()))
        );
        def.parameters =
            Some(json!({"type":"object","properties":{"body":{"type":["string","null"]}}}));
        assert_eq!(validate_definition(&def, &limits()), Ok(()));
    }

    #[test]
    fn argument_is_not_checked_without_a_schema() {
        let def = write_tool(
            "w",
            false,
            Some(check(WriteCheckKind::Regex, "x", Some("body"))),
        );
        assert_eq!(validate_definition(&def, &limits()), Ok(()));
    }

    #[test]
    fn read_definitions_and_ones_without_an_effect_are_accepted() {
        let mut def = write_tool("r", false, None);
        def.effect = Some(ToolEffect::Read);
        assert_eq!(validate_definition(&def, &limits()), Ok(()));
        def.effect = None;
        assert_eq!(validate_definition(&def, &limits()), Ok(()));
    }

    // ── check kinds ────────────────────────────────────────────────────

    #[test]
    fn regex_searches_the_whole_subject_unanchored() {
        let c = check(WriteCheckKind::Regex, "b.c", Some("text"));
        assert_eq!(
            check_write(&c, &json!({"text":"a\nbxc\nd"}), &limits()),
            Ok(())
        );
        assert_eq!(
            check_write(&c, &json!({"text":"xbc"}), &limits()),
            Err(CheckFailure::NoMatch)
        );
    }

    #[test]
    fn regex_anchors_bind_to_the_whole_subject() {
        let c = check(WriteCheckKind::Regex, "^second$", Some("text"));
        assert_eq!(
            check_write(&c, &json!({"text":"first\nsecond"}), &limits()),
            Err(CheckFailure::NoMatch)
        );
    }

    #[test]
    fn grep_passes_when_one_line_matches() {
        let c = check(WriteCheckKind::Grep, "^second$", Some("text"));
        assert_eq!(
            check_write(&c, &json!({"text":"first\nsecond\nthird"}), &limits()),
            Ok(())
        );
        assert_eq!(
            check_write(&c, &json!({"text":"first\nsecond line"}), &limits()),
            Err(CheckFailure::NoMatch)
        );
    }

    #[test]
    fn grep_absent_passes_when_no_line_matches() {
        let mut c = check(WriteCheckKind::Grep, "TODO", Some("text"));
        c.absent = true;
        assert_eq!(
            check_write(&c, &json!({"text":"done\nclean"}), &limits()),
            Ok(())
        );
        assert_eq!(
            check_write(&c, &json!({"text":"done\nTODO later"}), &limits()),
            Err(CheckFailure::Matched)
        );
    }

    #[test]
    fn regex_absent_passes_when_nothing_matches() {
        let mut c = check(WriteCheckKind::Regex, "secret", None);
        c.absent = true;
        assert_eq!(check_write(&c, &json!({"a":"public"}), &limits()), Ok(()));
        assert_eq!(
            check_write(&c, &json!({"a":"a secret"}), &limits()),
            Err(CheckFailure::Matched)
        );
    }

    #[test]
    fn case_insensitive_ignores_case() {
        let mut c = check(WriteCheckKind::Regex, "fixes", Some("m"));
        assert_eq!(
            check_write(&c, &json!({"m":"FIXES it"}), &limits()),
            Err(CheckFailure::NoMatch)
        );
        c.case_insensitive = true;
        assert_eq!(check_write(&c, &json!({"m":"FIXES it"}), &limits()), Ok(()));
    }

    #[test]
    fn missing_or_non_string_argument_fails() {
        let c = check(WriteCheckKind::Regex, ".*", Some("m"));
        let expected = Err(CheckFailure::ArgumentNotString("m".into()));
        assert_eq!(check_write(&c, &json!({}), &limits()), expected);
        assert_eq!(check_write(&c, &json!({"m": 3}), &limits()), expected);
        assert_eq!(check_write(&c, &json!({"m": null}), &limits()), expected);
    }

    #[test]
    fn whole_arguments_are_compact_json_with_sorted_keys() {
        let c = check(
            WriteCheckKind::Regex,
            r#"^\{"a":1,"b":\{"c":2,"d":3\}\}$"#,
            None,
        );
        let args: Value = serde_json::from_str(r#"{"b":{"d":3,"c":2},"a":1}"#).unwrap();
        assert_eq!(check_write(&c, &args, &limits()), Ok(()));
    }

    #[test]
    fn subject_over_the_byte_cap_fails_and_is_not_truncated() {
        let c = check(WriteCheckKind::Regex, "a", Some("m"));
        let big = "a".repeat(DEFAULT_MAX_SUBJECT_BYTES + 1);
        assert_eq!(
            check_write(&c, &json!({ "m": big }), &limits()),
            Err(CheckFailure::SubjectTooLarge {
                len: DEFAULT_MAX_SUBJECT_BYTES + 1,
                max: DEFAULT_MAX_SUBJECT_BYTES,
            })
        );
        let exact = "a".repeat(DEFAULT_MAX_SUBJECT_BYTES);
        assert_eq!(check_write(&c, &json!({ "m": exact }), &limits()), Ok(()));
    }

    // ── validate ───────────────────────────────────────────────────────

    #[test]
    fn writes_that_pass_and_cover_required_tools_are_valid() {
        let tools = vec![
            write_tool(
                "commit",
                true,
                Some(check(WriteCheckKind::Regex, "^feat", Some("message"))),
            ),
            write_tool("note", false, None),
        ];
        let writes = vec![
            write("note", json!({"text":"anything"})),
            write("commit", json!({"message":"feat: x"})),
        ];
        assert_eq!(validate(&tools, &writes, None, &[], &limits()), Ok(()));
    }

    #[test]
    fn missing_required_write_is_a_violation() {
        let c = check(WriteCheckKind::Regex, "^feat", Some("message"));
        let tools = vec![write_tool("commit", true, Some(c.clone()))];
        let err = validate(&tools, &[], None, &[], &limits()).unwrap_err();
        assert_eq!(
            err,
            vec![Violation::RequiredMissing {
                tool: "commit".into(),
                check: Some(c),
            }]
        );
        let text = err[0].to_string();
        assert!(text.contains("commit") && text.contains("^feat"), "{text}");
    }

    #[test]
    fn a_failing_call_does_not_satisfy_a_required_tool() {
        let tools = vec![write_tool(
            "commit",
            true,
            Some(check(WriteCheckKind::Regex, "^feat", Some("message"))),
        )];
        let writes = vec![write("commit", json!({"message":"wip"}))];
        let err = validate(&tools, &writes, None, &[], &limits()).unwrap_err();
        assert_eq!(err.len(), 2);
        assert_eq!(err[0].write(), Some(1));
        assert!(matches!(err[0], Violation::CheckFailed { .. }));
        assert!(matches!(err[1], Violation::RequiredMissing { .. }));
        let text = err[0].to_string();
        assert!(
            text.contains("#1") && text.contains("commit") && text.contains("^feat"),
            "{text}"
        );
    }

    #[test]
    fn every_failing_write_is_reported_in_order() {
        let tools = vec![write_tool(
            "commit",
            false,
            Some(check(WriteCheckKind::Regex, "^feat", Some("message"))),
        )];
        let writes = vec![
            write("commit", json!({"message":"wip"})),
            write("commit", json!({"message":"feat: ok"})),
            write("commit", json!({})),
        ];
        let err = validate(&tools, &writes, None, &[], &limits()).unwrap_err();
        let positions: Vec<_> = err.iter().filter_map(Violation::write).collect();
        assert_eq!(positions, vec![1, 3]);
    }

    #[test]
    fn a_write_to_a_read_or_undeclared_tool_is_a_violation() {
        let mut read = write_tool("lookup", false, None);
        read.effect = Some(ToolEffect::Read);
        let mut legacy = write_tool("legacy", false, None);
        legacy.effect = None;
        let writes = vec![
            write("lookup", json!({})),
            write("legacy", json!({})),
            write("nowhere", json!({})),
        ];
        let err = validate(&[read, legacy], &writes, None, &[], &limits()).unwrap_err();
        assert_eq!(
            err,
            vec![
                Violation::NotAWrite {
                    write: 1,
                    tool: "lookup".into()
                },
                Violation::NotAWrite {
                    write: 2,
                    tool: "legacy".into()
                },
                Violation::NotAWrite {
                    write: 3,
                    tool: "nowhere".into()
                },
            ]
        );
    }

    #[test]
    fn no_tools_and_no_writes_is_valid() {
        assert_eq!(validate(&[], &[], None, &[], &limits()), Ok(()));
    }

    // ── proposals, ledgers and rendering ──────────────────────────────

    #[test]
    fn a_proposal_without_writes_keeps_its_bytes() {
        let proposal = Proposal {
            thought_process: "t".into(),
            content: "c".into(),
            ..Default::default()
        };
        assert_eq!(
            serde_json::to_string(&proposal).unwrap(),
            r#"{"thought_process":"t","content":"c","published_at_ms":0}"#
        );
    }

    #[test]
    fn a_proposal_with_writes_round_trips_them_in_order() {
        let proposal = Proposal {
            content: "c".into(),
            writes: vec![write("a", json!({"x": 1})), write("b", json!({}))],
            ..Default::default()
        };
        let json = serde_json::to_string(&proposal).unwrap();
        assert!(
            json.contains(
                r#""writes":[{"tool":"a","arguments":{"x":1}},{"tool":"b","arguments":{}}]"#
            ),
            "{json}"
        );
        let back: Proposal = serde_json::from_str(&json).unwrap();
        assert_eq!(back.writes, proposal.writes);
    }

    #[test]
    fn a_ledger_exists_only_where_a_write_is_declared() {
        let mut read = write_tool("r", false, None);
        read.effect = Some(ToolEffect::Read);
        assert!(WriteLedger::for_tools(&[read.clone()], Default::default()).is_none());
        assert!(
            WriteLedger::for_tools(&[read, write_tool("w", false, None)], Default::default())
                .is_some()
        );
    }

    #[test]
    fn a_refusal_drops_the_failed_writes_and_counts_toward_exhaustion() {
        let ledger = WriteLedger::default();
        ledger.record("w", json!({"n": 1}));
        ledger.record("w", json!({"n": 2}));
        ledger.record("w", json!({"n": 3}));
        let failed = vec![Violation::NotAWrite {
            write: 2,
            tool: "w".into(),
        }];
        assert_eq!(
            ledger.refuse(failed.clone(), DEFAULT_WRITE_CONTRACT_RETRIES),
            Ok(())
        );
        let left: Vec<_> = ledger
            .writes()
            .iter()
            .map(|w| w.arguments["n"].clone())
            .collect();
        assert_eq!(left, vec![json!(1), json!(3)]);

        for _ in 1..DEFAULT_WRITE_CONTRACT_RETRIES {
            assert_eq!(
                ledger.refuse(vec![], DEFAULT_WRITE_CONTRACT_RETRIES),
                Ok(())
            );
        }
        let exhausted = ledger
            .refuse(failed, DEFAULT_WRITE_CONTRACT_RETRIES)
            .unwrap_err();
        assert_eq!(exhausted.corrections, DEFAULT_WRITE_CONTRACT_RETRIES);
    }

    #[tokio::test]
    async fn settle_judges_an_unjudged_submission_once() {
        let tools = vec![write_tool(
            "commit",
            true,
            Some(check(WriteCheckKind::Regex, "^feat", Some("message"))),
        )];
        let ledger = WriteLedger::for_tools(&tools, Default::default()).unwrap();
        let ctx = AgentContext {
            user_tools: tools,
            write_ledger: Some(ledger.clone()),
            ..Default::default()
        };
        let err = settle(&ctx, "answer", &ledger).await.unwrap_err();
        assert!(err.downcast_ref::<WriteContractExhausted>().is_some());

        ledger.record("commit", json!({"message": "feat: x"}));
        assert_eq!(settle(&ctx, "answer", &ledger).await.unwrap().len(), 1);
    }

    #[test]
    fn the_warning_names_the_tool_the_pattern_and_what_is_missing() {
        let c = check(WriteCheckKind::Grep, "^Signed-off-by:", Some("message"));
        let text = warning(&[
            Violation::CheckFailed {
                write: 1,
                tool: "commit".into(),
                check: c.clone(),
                reason: CheckFailure::NoMatch,
            },
            Violation::RequiredMissing {
                tool: "publish".into(),
                check: None,
            },
        ]);
        assert!(text.contains("write #1 to `commit`"), "{text}");
        assert!(
            text.contains("grep `^Signed-off-by:` on argument `message`"),
            "{text}"
        );
        assert!(text.contains("nothing matches"), "{text}");
        assert!(text.contains("removed from your proposal"), "{text}");
        assert!(
            text.contains("the required write to `publish` is missing"),
            "{text}"
        );
    }

    #[test]
    fn no_writes_render_as_nothing() {
        assert_eq!(render_writes(&[]), "");
    }

    #[test]
    fn writes_render_with_numbered_lines_after_the_text() {
        let text = render_writes(&[write(
            "commit",
            json!({"path": "a.md", "body": "one\ntwo", "mode": 4}),
        )]);
        assert_eq!(
            text,
            "\n\nWrites this proposal makes:\n1. `commit`\n   path: \"a.md\"\n   body:\n      1| one\n      2| two\n   mode: 4\n"
        );
    }

    #[test]
    fn a_long_string_argument_is_clipped_at_the_cap() {
        let long = "x".repeat(DEFAULT_WRITE_RENDER_CLIP_CHARS + 1);
        let text = render_writes(&[write("commit", json!({ "body": long }))]);
        assert!(text.contains(&"x".repeat(DEFAULT_WRITE_RENDER_CLIP_CHARS)));
        assert!(!text.contains(&"x".repeat(DEFAULT_WRITE_RENDER_CLIP_CHARS + 1)));
        assert!(
            text.contains(&format!(
                "body clipped: {} of {} characters shown",
                DEFAULT_WRITE_RENDER_CLIP_CHARS,
                DEFAULT_WRITE_RENDER_CLIP_CHARS + 1
            )),
            "{text}"
        );
    }
}
