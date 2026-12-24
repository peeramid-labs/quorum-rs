//! The conversation a hosted seat keeps for one job.
//!
//! Every request of the seat in the job is the previous request plus new
//! messages at its end: the first phase starts the conversation, and each
//! later phase answers the seat's last submission and adds one user turn.
//! A provider's prefix cache then serves everything a request repeats.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use async_openai::types::{
    ChatCompletionRequestMessage, ChatCompletionRequestToolMessage,
    ChatCompletionRequestToolMessageContent,
};

/// What answers a seat's submission when the next phase continues the
/// conversation.
pub const SUBMITTED: &str = "Submitted.";

/// The conversation of one seat in one job.
#[derive(Debug, Clone, Default)]
pub struct SeatConversation {
    /// Every message sent so far, in order.
    pub messages: Vec<ChatCompletionRequestMessage>,
    pub tool_block: String,
    /// The scratchpad as the conversation last showed it.
    pub shown_scratchpad: String,
    /// Whether an evaluation turn, with its rubric, is in the conversation.
    pub has_evaluated: bool,
    /// Times the prefix was broken: a changed tool block or a cut.
    pub resets: u32,
}

impl SeatConversation {
    /// The messages of the next request: the conversation, its last
    /// submission answered, and `turn` as a new user message.
    ///
    /// A submission made as a native tool call is answered with a tool
    /// result; one made as text is answered at the head of the turn.
    pub fn next_request(&self, turn: &str) -> Vec<ChatCompletionRequestMessage> {
        let mut messages = self.messages.clone();
        let answered = answer_submission(&mut messages);
        let turn = match messages.last() {
            Some(ChatCompletionRequestMessage::Assistant(_)) if !answered => {
                format!("{SUBMITTED}\n\n{turn}")
            }
            _ => turn.to_string(),
        };
        messages.push(ChatCompletionRequestMessage::User(
            async_openai::types::ChatCompletionRequestUserMessage {
                content: turn.into(),
                ..Default::default()
            },
        ));
        messages
    }

    /// Takes the messages a phase ended with. A tool block that differs from
    /// the one before breaks the prefix and counts as a reset.
    pub fn record(
        &mut self,
        messages: Vec<ChatCompletionRequestMessage>,
        tool_block: String,
        shown_scratchpad: String,
    ) {
        if !self.tool_block.is_empty() && self.tool_block != tool_block {
            self.resets += 1;
        }
        self.messages = messages;
        self.tool_block = tool_block;
        self.shown_scratchpad = shown_scratchpad;
    }
}

/// Answers the submission call that ends `messages`, when the last message
/// is an assistant turn calling a submission tool. Returns whether it did.
fn answer_submission(messages: &mut Vec<ChatCompletionRequestMessage>) -> bool {
    let call_id = match messages.last() {
        Some(ChatCompletionRequestMessage::Assistant(turn)) => turn
            .tool_calls
            .iter()
            .flatten()
            .find(|call| super::nsed_agent::is_submission_tool(&call.function.name))
            .map(|call| call.id.clone()),
        _ => None,
    };
    let Some(tool_call_id) = call_id else {
        return false;
    };
    messages.push(
        ChatCompletionRequestToolMessage {
            tool_call_id,
            content: ChatCompletionRequestToolMessageContent::Text(SUBMITTED.to_string()),
        }
        .into(),
    );
    llm_repair::pair_orphan_tool_calls(messages);
    true
}

/// The conversations of the jobs a seat serves, keyed by job and seat, and
/// shared by every clone of the seat. The least recently used is dropped when
/// more than `capacity` are held; a seat whose conversation is gone starts a
/// new one from the full prompt.
#[derive(Debug, Clone, Default)]
pub struct SeatConversations {
    held: Arc<Mutex<Held>>,
}

#[derive(Debug, Default)]
struct Held {
    by_key: HashMap<(String, String), (u64, SeatConversation)>,
    clock: u64,
}

impl SeatConversations {
    /// The conversation of `seat` in `job`, when one is held.
    pub fn get(&self, job: &str, seat: &str) -> Option<SeatConversation> {
        let mut held = self.held.lock().ok()?;
        held.clock += 1;
        let now = held.clock;
        let entry = held.by_key.get_mut(&(job.to_string(), seat.to_string()))?;
        entry.0 = now;
        Some(entry.1.clone())
    }

    /// Keeps the conversation of `seat` in `job`.
    pub fn keep(&self, job: &str, seat: &str, conversation: SeatConversation, capacity: usize) {
        let Ok(mut held) = self.held.lock() else {
            return;
        };
        held.clock += 1;
        let now = held.clock;
        held.by_key
            .insert((job.to_string(), seat.to_string()), (now, conversation));
        while held.by_key.len() > capacity.max(1) {
            let Some(oldest) = held
                .by_key
                .iter()
                .min_by_key(|(_, (used, _))| *used)
                .map(|(key, _)| key.clone())
            else {
                break;
            };
            held.by_key.remove(&oldest);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_openai::types::{
        ChatCompletionMessageToolCall, ChatCompletionRequestAssistantMessage,
        ChatCompletionToolType, FunctionCall,
    };

    fn submission(id: &str, name: &str) -> ChatCompletionRequestMessage {
        ChatCompletionRequestMessage::Assistant(ChatCompletionRequestAssistantMessage {
            tool_calls: Some(vec![ChatCompletionMessageToolCall {
                id: id.to_string(),
                r#type: ChatCompletionToolType::Function,
                function: FunctionCall {
                    name: name.to_string(),
                    arguments: "{}".to_string(),
                },
            }]),
            ..Default::default()
        })
    }

    #[test]
    fn a_native_submission_is_answered_before_the_next_turn() {
        let conversation = SeatConversation {
            messages: vec![submission("call_9", "submit_proposal")],
            ..Default::default()
        };
        let request =
            serde_json::to_value(conversation.next_request("evaluate now")).expect("serialises");
        assert_eq!(request[1]["role"], "tool");
        assert_eq!(request[1]["tool_call_id"], "call_9");
        assert_eq!(request[1]["content"], SUBMITTED);
        assert_eq!(request[2]["role"], "user");
        assert_eq!(request[2]["content"], "evaluate now");
        assert_eq!(
            request[0],
            serde_json::to_value(&conversation.messages[0]).unwrap()
        );
    }

    #[test]
    fn a_text_submission_is_answered_at_the_head_of_the_turn() {
        let conversation = SeatConversation {
            messages: vec![ChatCompletionRequestMessage::Assistant(
                ChatCompletionRequestAssistantMessage {
                    content: Some("<tool_call>{}</tool_call>".to_string().into()),
                    ..Default::default()
                },
            )],
            ..Default::default()
        };
        let request =
            serde_json::to_value(conversation.next_request("evaluate now")).expect("serialises");
        assert_eq!(
            request[1]["content"],
            format!("{SUBMITTED}\n\nevaluate now")
        );
    }

    #[test]
    fn a_changed_tool_block_counts_as_a_reset() {
        let mut conversation = SeatConversation::default();
        conversation.record(vec![], "a".into(), String::new());
        conversation.record(vec![], "a".into(), String::new());
        assert_eq!(conversation.resets, 0);
        conversation.record(vec![], "b".into(), String::new());
        assert_eq!(conversation.resets, 1);
    }

    #[test]
    fn the_least_recently_used_conversation_is_dropped_past_capacity() {
        let held = SeatConversations::default();
        held.keep("job-1", "seat", SeatConversation::default(), 2);
        held.keep("job-2", "seat", SeatConversation::default(), 2);
        assert!(held.get("job-1", "seat").is_some());
        held.keep("job-3", "seat", SeatConversation::default(), 2);
        assert!(
            held.get("job-2", "seat").is_none(),
            "job-2 was used least recently"
        );
        assert!(held.get("job-1", "seat").is_some());
        assert!(held.get("job-3", "seat").is_some());
    }
}
