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

use std::borrow::Cow;
use std::fmt;

use regex::{Regex, RegexBuilder};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use utoipa::ToSchema;

use super::UserToolDefinition;

/// Default [`WriteCheckLimits::max_pattern_len`], in bytes.
pub const DEFAULT_MAX_PATTERN_LEN: usize = 1024;

/// Default [`WriteCheckLimits::regex_size_limit`], in bytes of compiled program.
pub const DEFAULT_REGEX_SIZE_LIMIT: usize = 1 << 20;

/// Default [`WriteCheckLimits::dfa_size_limit`], in bytes of lazy-DFA cache.
pub const DEFAULT_DFA_SIZE_LIMIT: usize = 1 << 20;

/// Default [`WriteCheckLimits::max_subject_bytes`]: 1 MiB.
pub const DEFAULT_MAX_SUBJECT_BYTES: usize = 1 << 20;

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
}

impl Violation {
    /// Position of the offending write, counted from 1, when the violation is
    /// about one write.
    pub fn write(&self) -> Option<usize> {
        match self {
            Self::NotAWrite { write, .. } | Self::CheckFailed { write, .. } => Some(*write),
            Self::RequiredMissing { .. } => None,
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
/// that passes. Returns every violation, writes first in proposal order, then
/// missing required writes in declaration order.
pub fn validate(
    tools: &[UserToolDefinition],
    writes: &[ProposedWrite],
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
        assert_eq!(validate(&tools, &writes, &limits()), Ok(()));
    }

    #[test]
    fn missing_required_write_is_a_violation() {
        let c = check(WriteCheckKind::Regex, "^feat", Some("message"));
        let tools = vec![write_tool("commit", true, Some(c.clone()))];
        let err = validate(&tools, &[], &limits()).unwrap_err();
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
        let err = validate(&tools, &writes, &limits()).unwrap_err();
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
        let err = validate(&tools, &writes, &limits()).unwrap_err();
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
        let err = validate(&[read, legacy], &writes, &limits()).unwrap_err();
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
        assert_eq!(validate(&[], &[], &limits()), Ok(()));
    }
}
