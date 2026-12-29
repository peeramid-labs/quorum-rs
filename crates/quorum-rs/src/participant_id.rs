//! The id that names a participant of a deliberation.
//!
//! An operator is whoever runs agents under one key. It may run many, so each
//! of its agents is named by two parts, `{operator}.{agent}`. The dot makes
//! them two tokens of a NATS subject, so one filter, `acme.*`, covers every
//! agent of the operator `acme`. An agent that runs alone has a name of one
//! part, such as `Coder_1`.
//!
//! ```
//! use quorum_rs::participant_id::ParticipantId;
//!
//! let id = ParticipantId::for_model("acme", "gpt-4o")?;
//! assert_eq!(id.to_string(), "acme.gpt-4o");
//!
//! let read: ParticipantId = "acme.gpt-4o".parse()?;
//! assert_eq!(read.operator(), Some("acme"));
//! assert_eq!(read.agent(), "gpt-4o");
//! # Ok::<(), quorum_rs::participant_id::InvalidPart>(())
//! ```

use crate::nats_utils::sha256_hex;
use serde::{Deserialize, Serialize};
use std::fmt;
use std::str::FromStr;

/// The most characters a part may have. The broker takes 255 in the name of a
/// stream or a consumer, and an operator's part has a prefix of up to 18 there
/// (`KV_nsed_local_mem_`). 64 also keeps a job's subject, which holds both
/// parts, under the 256 characters NATS advises.
pub const MAX_PART_LEN: usize = 64;

/// Stands before the suffix of an agent part made from a model's name. Such a
/// part holds two hyphens in a row nowhere else, so one with a suffix never
/// equals one without.
const SUFFIX_MARK: &str = "--";

/// Hex digits in the suffix: 32 bits, so two names that shorten to one form
/// share a suffix once in four billion.
const SUFFIX_HEX_LEN: usize = 8;

pub(crate) const OPERATOR_ID_PREFIX: &str = "op-";

/// Hex digits of the fingerprint in an operator's id: 160 bits.
///
/// Whoever finds a second key with an operator's fingerprint can pass for that
/// operator and take its subjects. That takes about 2^160 tries against one
/// operator, and 2^140 against any one of a million.
pub(crate) const OPERATOR_ID_HEX_LEN: usize = 40;

/// Whether `name` has the form of an operator's id: `op-` and 40 lowercase hex
/// digits. The `operator-keys` feature makes such ids.
///
/// An agent that runs alone must not have such a name, because consumers,
/// buckets and subjects are named after the operator and it would share them.
/// A name someone picks does not have this form by chance.
pub fn is_operator_id(name: &str) -> bool {
    name.strip_prefix(OPERATOR_ID_PREFIX).is_some_and(|digits| {
        digits.len() == OPERATOR_ID_HEX_LEN
            && digits
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    })
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error(
    "'{0}' is no part of a participant's id: a part is 1 to {max} lowercase letters a-z, digits or '-'",
    max = MAX_PART_LEN
)]
/// A part of a two-part id that the broker or a bucket's name would not keep
/// as it is written.
pub struct InvalidPart(pub String);

/// The id of a participant: `{operator}.{agent}`, or the one name of an agent
/// that runs alone.
///
/// It is read with [`str::parse`] and written with [`ToString::to_string`],
/// and serialized as that string. A name without a dot is taken as it is.
///
/// Each part of a two-part id holds lowercase letters, digits and `-`.
/// [`sanitize_subject_component`](crate::nats_utils::sanitize_subject_component)
/// turns the dot into `_`, so with `_` in a part `a.b_c` and `a_b.c` would
/// become one name. Lowercase alone, because a broker's store may sit on a disk
/// that takes `A` and `a` for one folder.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct ParticipantId {
    operator: Option<String>,
    agent: String,
}

impl ParticipantId {
    /// The id of the agent an operator calls `agent`.
    pub fn new(operator: &str, agent: &str) -> Result<Self, InvalidPart> {
        Ok(Self {
            operator: Some(valid_part(operator)?),
            agent: valid_part(agent)?,
        })
    }

    /// The id of the agent an operator has for `model` by default, named by
    /// [`agent_part_for_model`].
    pub fn for_model(operator: &str, model: &str) -> Result<Self, InvalidPart> {
        Self::new(operator, &agent_part_for_model(model))
    }

    /// The operator's part; `None` for an agent that runs alone.
    pub fn operator(&self) -> Option<&str> {
        self.operator.as_deref()
    }

    /// The part after the dot; the whole id when it has one part.
    pub fn agent(&self) -> &str {
        &self.agent
    }

    /// The bucket that remembers which tasks were handled. The agents of one
    /// operator share it, as they share every name below.
    pub fn processed_bucket(&self) -> String {
        format!("nsed_proc_{}", self.bucket_part())
    }

    /// The bucket of the notes agents keep between the rounds of a job.
    pub fn scratchpad_bucket(&self) -> String {
        format!("nsed_local_mem_{}", self.bucket_part())
    }

    /// The durable consumer that tasks are read from.
    pub fn task_consumer(&self) -> String {
        format!("agent_{}", self.consumer_part())
    }

    /// The durable consumer that the notices of new jobs are read from.
    pub fn manifest_consumer(&self) -> String {
        format!("manifest_watcher_{}", self.consumer_part())
    }

    fn consumer_part(&self) -> &str {
        self.operator.as_deref().unwrap_or(&self.agent)
    }

    fn bucket_part(&self) -> String {
        match &self.operator {
            Some(operator) => operator.clone(),
            None => self.agent.replace(|c: char| !c.is_alphanumeric(), "_"),
        }
    }
}

impl fmt::Display for ParticipantId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(operator) = &self.operator {
            write!(f, "{operator}.")?;
        }
        f.write_str(&self.agent)
    }
}

impl FromStr for ParticipantId {
    type Err = InvalidPart;

    fn from_str(id: &str) -> Result<Self, InvalidPart> {
        match id.split_once('.') {
            Some((operator, agent)) => Self::new(operator, agent),
            None => Ok(Self {
                operator: None,
                agent: id.to_string(),
            }),
        }
    }
}

impl TryFrom<String> for ParticipantId {
    type Error = InvalidPart;

    fn try_from(id: String) -> Result<Self, InvalidPart> {
        id.parse()
    }
}

impl From<ParticipantId> for String {
    fn from(id: ParticipantId) -> Self {
        id.to_string()
    }
}

/// Whether `id` is that of an operator's agent.
pub(crate) fn has_two_parts(id: &str) -> bool {
    id.parse::<ParticipantId>()
        .is_ok_and(|id| id.operator().is_some())
}

pub(crate) fn valid_part(part: &str) -> Result<String, InvalidPart> {
    let allowed = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-';
    if (1..=MAX_PART_LEN).contains(&part.len()) && part.bytes().all(allowed) {
        Ok(part.to_string())
    } else {
        Err(InvalidPart(part.to_string()))
    }
}

/// The agent part for a model's name, the same on every start and host.
///
/// Letters become lowercase and anything but a letter or a digit becomes one
/// `-`. A name that this changes, or that is too long, ends in `--` and the
/// start of its hash, so `a/b` and `a-b` get different parts.
///
/// ```
/// use quorum_rs::participant_id::agent_part_for_model;
///
/// assert_eq!(agent_part_for_model("gpt-4o"), "gpt-4o");
/// assert_eq!(agent_part_for_model("openai/gpt-4o"), "openai-gpt-4o--abb375db");
/// ```
pub fn agent_part_for_model(model: &str) -> String {
    let mut form = String::new();
    for c in model.chars() {
        if c.is_ascii_alphanumeric() {
            form.push(c.to_ascii_lowercase());
        } else if !form.is_empty() && !form.ends_with('-') {
            form.push('-');
        }
    }
    let form = form.trim_end_matches('-');
    if form == model && valid_part(form).is_ok() {
        return form.to_string();
    }
    let room = MAX_PART_LEN - SUFFIX_MARK.len() - SUFFIX_HEX_LEN;
    let stem = form[..form.len().min(room)].trim_end_matches('-');
    let hash = sha256_hex(model);
    format!("{stem}{SUFFIX_MARK}{}", &hash[..SUFFIX_HEX_LEN])
}
