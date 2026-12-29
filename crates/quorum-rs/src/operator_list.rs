//! The list an operator announces its agents in, and the beat it sends for all
//! of them.
//!
//! An agent that runs alone sends an [`AgentHeartbeat`] every ten seconds. An
//! operator may run a thousand agents, so it sends all their heartbeats in one
//! [`OperatorList`] when they change, and in between a small [`OperatorBeat`].
//!
//! **How a reader catches up.** The broker keeps the last list of each operator
//! in a stream. [`watch_lists`] gives a reader the kept lists first and every
//! new one after them, so a reader that restarts has nothing to ask for. A list
//! is kept before a beat names its revision. A reader that hears a newer
//! revision than the one it holds therefore waits: the list is on its way.
//!
//! **What a revision is.** A number from [`next_revision`]: the time in
//! milliseconds, or one more than the last revision where that is higher. A
//! restarted operator needs nothing it stored to be newer than before. The
//! clocks of two hosts that run an operator in turn must agree to within the
//! time between the two runs. A reader takes a list when its revision is higher
//! than the one it holds.
//!
//! **Who may send.** The operator's id is the last token of both subjects, so
//! a credential can hold an operator to its own. The messages carry no
//! signature: as with a heartbeat, the broker's credential is what is trusted.

use crate::agents::AgentHeartbeat;
use crate::nats_utils::sanitize_subject_component;
use crate::operator_key::{KeyError, OperatorKey};
use crate::participant_id::{InvalidPart, valid_part};
use async_nats::jetstream::{self, consumer::DeliverPolicy, consumer::pull, stream};
use futures::{Stream, StreamExt};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;

/// Every agent an operator has. It replaces the operator's list before it, and
/// one without agents says that the operator has none.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OperatorList {
    /// The operator's id, the first part of its agents' ids.
    pub operator: String,
    /// See [`next_revision`].
    pub revision: u64,
    /// The signature scheme of every `agent_pubkey` in the list. A reader that
    /// has no verifier of that name takes the list and leaves the keys aside.
    pub key_scheme: String,
    /// Each agent as its own heartbeat would announce it when the list was
    /// made, but for `agent_id`, which holds the agent's part of the id alone.
    pub agents: Vec<AgentHeartbeat>,
}

/// Says that an operator is there, and which of its agents are down.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OperatorBeat {
    /// The operator's id.
    pub operator: String,
    /// The revision of the list the beat stands for. `down` speaks of that list
    /// alone: a reader that holds another one leaves it aside.
    pub revision: u64,
    /// The agents that are down now, each by its part of the id. The others are
    /// up, whatever the list or an earlier beat said.
    #[serde(default)]
    pub down: Vec<String>,
}

/// Why a list or a beat was not sent or not taken.
#[derive(Debug, thiserror::Error)]
pub enum ListError {
    #[error(transparent)]
    Name(#[from] InvalidPart),
    #[error(transparent)]
    Key(#[from] KeyError),
    #[error("the list of '{operator}' names the agent '{agent}' twice")]
    Duplicate { operator: String, agent: String },
    #[error(
        "the list of '{operator}' with {agents} agents is {size} bytes and the server takes {limit} in one message"
    )]
    TooLarge {
        operator: String,
        agents: usize,
        size: usize,
        limit: usize,
    },
    #[error("a message on '{subject}' names the operator '{operator}'")]
    OtherOperator { subject: String, operator: String },
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error("NATS: {0}")]
    Nats(#[source] async_nats::Error),
}

fn nats(error: impl Into<async_nats::Error>) -> ListError {
    ListError::Nats(error.into())
}

impl OperatorList {
    /// Gives each agent the key `operator` derives for it.
    ///
    /// Refused when two agents have one name, which a name someone picked and
    /// one made from a model can.
    pub fn new(
        operator: &OperatorKey,
        revision: u64,
        agents: Vec<AgentHeartbeat>,
    ) -> Result<Self, ListError> {
        let mut list = Self {
            operator: operator.id().to_string(),
            revision,
            key_scheme: operator.key().scheme().to_string(),
            agents,
        };
        list.check()?;
        for agent in &mut list.agents {
            agent.agent_pubkey = Some(operator.agent_key(&agent.agent_id)?.public_key_hex());
        }
        Ok(list)
    }

    /// The list in a message that came on `subject`.
    pub fn read(subject: &str, payload: &[u8]) -> Result<Self, ListError> {
        let list: Self = serde_json::from_slice(payload)?;
        named_by(subject, &list.operator)?;
        list.check()?;
        Ok(list)
    }

    fn check(&self) -> Result<(), ListError> {
        valid_part(&self.operator)?;
        let mut names = HashSet::new();
        for agent in &self.agents {
            if !names.insert(valid_part(&agent.agent_id)?) {
                return Err(ListError::Duplicate {
                    operator: self.operator.clone(),
                    agent: agent.agent_id.clone(),
                });
            }
        }
        Ok(())
    }
}

impl OperatorBeat {
    /// The beat in a message that came on `subject`.
    pub fn read(subject: &str, payload: &[u8]) -> Result<Self, ListError> {
        let beat: Self = serde_json::from_slice(payload)?;
        named_by(subject, &beat.operator)?;
        Ok(beat)
    }
}

/// A credential holds an operator to its subject, so the subject says who sent
/// a message.
fn named_by(subject: &str, operator: &str) -> Result<(), ListError> {
    if subject.rsplit('.').next() == Some(operator) {
        return Ok(());
    }
    Err(ListError::OtherOperator {
        subject: subject.to_string(),
        operator: operator.to_string(),
    })
}

/// The revision after `last`, which is 0 for a process that has sent no list.
pub fn next_revision(last: u64) -> u64 {
    let now = chrono::Utc::now().timestamp_millis() as u64;
    now.max(last + 1)
}

/// The subject of `operator`'s lists; `*` stands for every operator.
pub fn list_subject(api_prefix: &str, operator: &str) -> String {
    format!("{api_prefix}.operator.list.{operator}")
}

/// The subject of `operator`'s beats; `*` stands for every operator.
pub fn beat_subject(api_prefix: &str, operator: &str) -> String {
    format!("{api_prefix}.operator.beat.{operator}")
}

/// Sends `list` and returns once the broker keeps it.
///
/// It fails when no reader has made the stream yet. A broker that lost its
/// store has no list, so an operator sends its list again, under the same
/// revision, when it has connected anew.
pub async fn send_list(
    js: &jetstream::Context,
    api_prefix: &str,
    list: &OperatorList,
) -> Result<(), ListError> {
    list.check()?;
    let payload = serde_json::to_vec(list)?;
    // The server closes the connection of a client that sends more.
    let limit = js.client().server_info().max_payload;
    if payload.len() > limit {
        return Err(ListError::TooLarge {
            operator: list.operator.clone(),
            agents: list.agents.len(),
            size: payload.len(),
            limit,
        });
    }
    let subject = list_subject(api_prefix, &list.operator);
    let kept = js.publish(subject, payload.into()).await.map_err(nats)?;
    kept.await.map_err(nats)?;
    Ok(())
}

/// Sends `beat` to the readers that listen now; the broker does not keep it.
pub async fn send_beat(
    client: &async_nats::Client,
    api_prefix: &str,
    beat: &OperatorBeat,
) -> Result<(), ListError> {
    let subject = beat_subject(api_prefix, valid_part(&beat.operator)?.as_str());
    let payload = serde_json::to_vec(beat)?;
    client.publish(subject, payload.into()).await.map_err(nats)
}

/// Every operator's current list, then each new one as it is sent.
///
/// Makes the stream that keeps the lists when there is none. A message that is
/// no valid list is an error of its own, and the lists after it still come.
pub async fn watch_lists(
    js: &jetstream::Context,
    api_prefix: &str,
) -> Result<impl Stream<Item = Result<OperatorList, ListError>> + use<>, ListError> {
    let every_list = list_subject(api_prefix, "*");
    let kept = js
        .get_or_create_stream(stream::Config {
            name: format!("{}_operator_lists", sanitize_subject_component(api_prefix)),
            subjects: vec![every_list.clone()],
            max_messages_per_subject: 1,
            ..Default::default()
        })
        .await
        .map_err(nats)?;
    let reader = kept
        .create_consumer(pull::OrderedConfig {
            filter_subject: every_list,
            deliver_policy: DeliverPolicy::LastPerSubject,
            ..Default::default()
        })
        .await
        .map_err(nats)?;
    let messages = reader.messages().await.map_err(nats)?;
    Ok(messages.map(|message| {
        let message = message.map_err(nats)?;
        OperatorList::read(&message.subject, &message.payload)
    }))
}
