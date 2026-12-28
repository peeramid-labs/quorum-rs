//! What a seat is told about answering from its user tools' results.
//!
//! A job that offers user tools tells the seat, in the `<external_tools>`
//! block of its system message, to answer from what a tool returned and to
//! mark anything beyond it as its own guess. A job without user tools sends
//! the prompt set's system message unchanged. Whether a real model keeps to
//! the instruction is only seen in a run against a real provider.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_openai::types::{
    ChatCompletionMessageToolCall, ChatCompletionRequestMessage,
    ChatCompletionRequestSystemMessageContent, ChatCompletionToolType, FinishReason, FunctionCall,
};
use async_trait::async_trait;
use quorum_rs::agents::config::AgentConfig;
use quorum_rs::agents::{
    AgentContext, DeliberationPhase, NsedAgent, ProposerEvaluatorAgent, UserToolDefinition,
    UserToolHandlerTrait,
};
use quorum_rs::llms::simulated::SimulatedModel;
use quorum_rs::llms::{AiModel, ChatCompletionResult, LlmError, RequestConfig};
use quorum_rs::prompts::PromptSet;
use quorum_rs::prompts::defaults::DefaultPromptSet;
use serde_json::json;

const ANSWER_FROM_RESULTS: &str = "When a tool gave you a fact, answer from it. \
State what the tool results hold; if you add anything they do not hold, say plainly that it is your own guess; \
keep the answer as short as the question needs.";

const SEAT: &str = "Seat_Orders";
const TOOL_FACT: &str = "Shipped Monday.";
/// The order tool as the seat offers it: user tools carry the `user_` prefix.
const ORDER_TOOL_CALLED: &str = "user_order_status";

/// Where in a job a seat proposes: as one seat of a council, or alone in a
/// job of one round.
#[derive(Clone, Copy, Debug)]
enum Seat {
    Council,
    Lone,
}

impl Seat {
    fn round_of(self) -> (u32, u32) {
        match self {
            Seat::Council => (2, 3),
            Seat::Lone => (1, 1),
        }
    }

    /// The system message the prompt set builds for this seat.
    fn built_system_message(self) -> String {
        let prompts = DefaultPromptSet::new();
        let (round, rounds) = self.round_of();
        match self {
            Seat::Council => prompts.get_system_message(
                SEAT,
                round as usize,
                rounds as usize,
                DeliberationPhase::Proposing,
            ),
            Seat::Lone => prompts
                .get_lone_system_message(SEAT)
                .expect("the default prompt set has a lone seat's message"),
        }
    }
}

/// Ample for a seat whose model answers at once.
const PROPOSE_WITHIN: Duration = Duration::from_secs(20);

/// The simulated model, keeping every request it is sent. Scripted to call
/// the order tool on its first turn when the request offers it, and to
/// answer as the simulated model does after that.
#[derive(Clone, Debug)]
struct Recording {
    inner: SimulatedModel,
    sent: Arc<Mutex<Vec<RequestConfig>>>,
}

fn offers_order_tool(request: &RequestConfig) -> bool {
    request
        .tools
        .iter()
        .flatten()
        .any(|tool| tool.function.name == ORDER_TOOL_CALLED)
}

#[async_trait]
impl AiModel for Recording {
    async fn chat_completion(
        &self,
        agent: &AgentConfig,
        request_config: RequestConfig,
    ) -> Result<ChatCompletionResult, LlmError> {
        let first = {
            let mut sent = self.sent.lock().expect("lock");
            sent.push(request_config.clone());
            sent.len() == 1
        };
        let call_tool = first && offers_order_tool(&request_config);
        let mut result = self.inner.chat_completion(agent, request_config).await?;
        if call_tool {
            let choice = &mut result.response.choices[0];
            choice.message.content = None;
            choice.message.tool_calls = Some(vec![ChatCompletionMessageToolCall {
                id: "call-order-42".to_string(),
                r#type: ChatCompletionToolType::Function,
                function: FunctionCall {
                    name: ORDER_TOOL_CALLED.to_string(),
                    arguments: json!({ "order": "42" }).to_string(),
                },
            }]);
            choice.finish_reason = Some(FinishReason::ToolCalls);
        }
        Ok(result)
    }
}

/// Answers every call with the order's status, wrapped as the relay wraps it.
#[derive(Debug, Default)]
struct OrderStatus {
    calls: Mutex<Vec<String>>,
}

#[async_trait]
impl UserToolHandlerTrait for OrderStatus {
    async fn handle_call(
        &self,
        tool_name: &str,
        _arguments_json: &str,
        _round: u32,
        _phase: DeliberationPhase,
    ) -> String {
        self.calls.lock().expect("lock").push(tool_name.to_string());
        format!(
            "<user_tool_result tool=\"{tool_name}\" call_id=\"c1\">{TOOL_FACT}</user_tool_result>"
        )
    }
}

fn config() -> AgentConfig {
    AgentConfig {
        name: SEAT.to_string(),
        provider_id: "simulated".to_string(),
        model_name: "simulated".to_string(),
        use_streaming: false,
        max_retries: Some(3),
        ..Default::default()
    }
}

fn order_tool() -> UserToolDefinition {
    UserToolDefinition {
        name: "order_status".to_string(),
        description: "Looks up where an order is.".to_string(),
        ..Default::default()
    }
}

fn context(
    seat: Seat,
    user_tools: Vec<UserToolDefinition>,
    handler: Option<Arc<dyn UserToolHandlerTrait>>,
) -> AgentContext {
    AgentContext {
        task_description: "Where is order 42? Tell the customer.".to_string(),
        round_number: seat.round_of().0,
        total_rounds: seat.round_of().1,
        phase: DeliberationPhase::Proposing,
        session_id: Some("job-order-42".to_string()),
        user_tools,
        user_tool_handler: handler,
        ..Default::default()
    }
}

/// Proposes once and returns every request the seat sent.
async fn propose(context: &AgentContext) -> Vec<RequestConfig> {
    let sent = Arc::new(Mutex::new(Vec::new()));
    let seat = ProposerEvaluatorAgent::new(
        config(),
        Box::new(Recording {
            inner: SimulatedModel::new("simulated".to_string(), 0),
            sent: sent.clone(),
        }),
        Box::new(DefaultPromptSet::new()),
        vec![],
        vec![],
    );
    let proposal = tokio::time::timeout(PROPOSE_WITHIN, seat.propose(context))
        .await
        .expect("the seat finishes its proposal")
        .expect("propose");
    assert!(!proposal.content.is_empty(), "{proposal:?}");
    let sent = sent.lock().expect("lock").clone();
    assert!(!sent.is_empty(), "the seat sent no request");
    sent
}

fn system_text(request: &RequestConfig) -> String {
    let Some(ChatCompletionRequestMessage::System(system)) = request.messages.first() else {
        panic!(
            "a request opens with its system message: {:?}",
            request.messages
        );
    };
    match &system.content {
        ChatCompletionRequestSystemMessageContent::Text(text) => text.clone(),
        other => panic!("system message as parts: {other:?}"),
    }
}

async fn told_to_answer_from_results_and_finishes(seat: Seat) {
    let handler = Arc::new(OrderStatus::default());
    let sent = propose(&context(seat, vec![order_tool()], Some(handler.clone()))).await;

    for request in &sent {
        let system = system_text(request);
        let block = system
            .strip_prefix(&seat.built_system_message())
            .expect("the tools block follows the prompt set's system message");
        assert!(block.contains("<external_tools>"), "{block}");
        assert!(block.contains(ANSWER_FROM_RESULTS), "{block}");
    }

    assert_eq!(
        *handler.calls.lock().expect("lock"),
        vec![ORDER_TOOL_CALLED.to_string()]
    );
    let answered = sent.iter().skip(1).any(|request| {
        request
            .messages
            .iter()
            .any(|m| matches!(m, ChatCompletionRequestMessage::Tool(t) if format!("{:?}", t.content).contains(TOOL_FACT)))
    });
    assert!(
        answered,
        "the tool's result reaches the seat's next request"
    );
}

#[tokio::test]
async fn a_council_seat_with_user_tools_is_told_to_answer_from_their_results_and_finishes() {
    told_to_answer_from_results_and_finishes(Seat::Council).await;
}

#[tokio::test]
async fn a_lone_seat_with_user_tools_is_told_to_answer_from_their_results_and_finishes() {
    told_to_answer_from_results_and_finishes(Seat::Lone).await;
}

#[tokio::test]
async fn a_seat_without_user_tools_is_sent_the_prompt_set_s_system_message_unchanged() {
    for seat in [Seat::Council, Seat::Lone] {
        for request in propose(&context(seat, vec![], None)).await {
            assert_eq!(
                system_text(&request),
                seat.built_system_message(),
                "{seat:?}"
            );
        }
    }
}

#[tokio::test]
async fn user_tools_without_a_handler_leave_the_system_message_unchanged() {
    for seat in [Seat::Council, Seat::Lone] {
        for request in propose(&context(seat, vec![order_tool()], None)).await {
            assert_eq!(
                system_text(&request),
                seat.built_system_message(),
                "{seat:?}"
            );
        }
    }
}
