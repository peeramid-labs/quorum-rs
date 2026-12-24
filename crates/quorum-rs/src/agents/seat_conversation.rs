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
    /// Index just past the first task turn, which a cut keeps.
    pub first_turn_end: usize,
    /// Index of the turn that opens each cycle after the first.
    pub cycle_starts: Vec<usize>,
    /// Whether a summary of removed cycles follows the first task turn.
    pub has_summary: bool,
    /// What the seat submitted in each cycle a cut removed.
    pub removed_submissions: Vec<String>,
    /// Whether the seat asked for room, so the next cycle boundary cuts.
    pub cut_requested: bool,
}

/// When a held conversation is cut, as shares of the seat's context window.
#[derive(Debug, Clone, Copy)]
pub struct CutLimits {
    /// The seat's context window in tokens; zero or less when unknown.
    pub context_window: i32,
    pub chars_per_token: f64,
    /// A conversation larger than this share of the window is cut.
    pub threshold: f64,
    /// A cut removes cycles until the conversation is no larger than this
    /// share.
    pub target: f64,
}

const SUMMARY_SUBMISSION_CHARS: usize = 600;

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
        if self.first_turn_end == 0 {
            self.first_turn_end = messages
                .iter()
                .position(|m| matches!(m, ChatCompletionRequestMessage::User(_)))
                .map_or(0, |i| i + 1);
        }
        self.messages = messages;
        self.tool_block = tool_block;
        self.shown_scratchpad = shown_scratchpad;
    }

    /// The conversation's size in tokens, estimated from its characters.
    fn tokens(&self, chars_per_token: f64) -> f64 {
        let chars = serde_json::to_string(&self.messages).map_or(0, |s| s.len());
        (chars + self.tool_block.len()) as f64 / chars_per_token.max(0.1)
    }

    /// At a cycle boundary, cuts the oldest whole cycles when the
    /// conversation is over `limits.threshold` of the window or the seat
    /// asked for room: they give way to one summary of what the seat
    /// submitted in them and its scratchpad. The tool block, the system
    /// message, the first task turn and the most recent cycle stay. Returns
    /// whether it cut.
    pub fn cut_at_cycle_boundary(&mut self, limits: &CutLimits, scratchpad: &str) -> bool {
        let requested = std::mem::take(&mut self.cut_requested);
        let window = f64::from(limits.context_window.max(0));
        let size = self.tokens(limits.chars_per_token);
        let over = window > 0.0 && size > window * limits.threshold;
        if !(over || requested) || self.cycle_starts.is_empty() || self.first_turn_end == 0 {
            return false;
        }
        let body_start = self.first_turn_end;
        let chars_per_token = limits.chars_per_token.max(0.1);
        let removed_tokens = |end: usize| {
            serde_json::to_string(&self.messages[body_start..end]).map_or(0, |s| s.len()) as f64
                / chars_per_token
        };
        let last = self.cycle_starts.len() - 1;
        let keep_from = (0..=last)
            .find(|&k| {
                window > 0.0
                    && size - removed_tokens(self.cycle_starts[k]) <= window * limits.target
            })
            .unwrap_or(last);
        let end = self.cycle_starts[keep_from];

        let removed: Vec<ChatCompletionRequestMessage> =
            self.messages.drain(body_start..end).collect();
        let removed = if self.has_summary {
            &removed[1..]
        } else {
            &removed[..]
        };
        self.removed_submissions
            .extend(removed.iter().filter_map(submitted_proposal));
        self.messages
            .insert(body_start, self.summary_turn(scratchpad));
        self.has_summary = true;
        self.cycle_starts = self.cycle_starts[keep_from + 1..]
            .iter()
            .map(|start| start - end + body_start + 1)
            .collect();
        self.resets += 1;
        true
    }

    /// The turn that stands for the removed cycles, in the seat's own voice
    /// so that user and assistant turns keep alternating.
    fn summary_turn(&self, scratchpad: &str) -> ChatCompletionRequestMessage {
        let submitted: String = self
            .removed_submissions
            .iter()
            .map(|s| format!("<submitted>{s}</submitted>\n"))
            .collect();
        ChatCompletionRequestMessage::Assistant(
            async_openai::types::ChatCompletionRequestAssistantMessage {
                content: Some(
                    format!(
                        "<earlier_cycles>\nThe earliest cycles of this conversation were \
                         removed to keep it inside my context window. What I submitted in \
                         them, oldest first, and my scratchpad:\n{submitted}<scratchpad>\n\
                         {scratchpad}\n</scratchpad>\n</earlier_cycles>"
                    )
                    .into(),
                ),
                ..Default::default()
            },
        )
    }
}

/// The solution a removed message submitted, shortened, when it is a
/// proposal submission.
fn submitted_proposal(message: &ChatCompletionRequestMessage) -> Option<String> {
    let ChatCompletionRequestMessage::Assistant(turn) = message else {
        return None;
    };
    let submitted =
        match turn
            .tool_calls
            .iter()
            .flatten()
            .find(|c| c.function.name == "submit_proposal")
        {
            Some(call) => serde_json::from_str::<serde_json::Value>(&call.function.arguments)
                .ok()
                .and_then(|args| args["solution_content"].as_str().map(str::to_string))
                .unwrap_or_else(|| call.function.arguments.clone()),
            None => match &turn.content {
                Some(async_openai::types::ChatCompletionRequestAssistantMessageContent::Text(
                    text,
                )) if text.contains("submit_proposal") => text.clone(),
                _ => return None,
            },
        };
    Some(submitted.chars().take(SUMMARY_SUBMISSION_CHARS).collect())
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
