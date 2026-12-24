//! What a job's event stream and the policy catalog deliver, as the remote
//! client reads them.

/// SSE event types consumed by the live deliberation view.
#[derive(Debug, Clone, PartialEq)]
pub enum SseEvent {
    Connected,
    RoundStart {
        round: u32,
        total_rounds: u32,
    },
    AgentWorking {
        agent_id: String,
        action: String,
    },
    ProposalSubmitted {
        round: u32,
        agent_id: String,
        content: String,
        thought_process: String,
    },
    EvaluationSubmitted {
        round: u32,
        evaluator_id: String,
        evaluations: Vec<EvaluationEntry>,
    },
    BudgetPhaseComplete {
        round: Option<u32>,
        phase: String,
        budgeted_secs: f64,
        actual_secs: f64,
        under_budget: bool,
    },
    RoundSummary {
        round: u32,
        convergence_score: f32,
        proposal_scores: Vec<ProposalScore>,
    },
    RoundComplete {
        round: u32,
        total_rounds: u32,
    },
    JobComplete {
        status: String,
        job_id: String,
        rounds_completed: u32,
        best_proposal_content: String,
        best_proposal_score: f32,
        best_proposal_author: String,
    },
    Timeout(String),
    /// An agent is asking the operator a question and is blocked on the answer
    /// (`ask_user`). `arguments` is the raw tool payload — for `ask_user`,
    /// `{ question, options? }`.
    ToolCallPending {
        job_id: String,
        call_id: String,
        agent_id: String,
        arguments: serde_json::Value,
        round: u32,
    },
    /// A pending tool call was answered or expired — clear its question UI.
    ToolCallResolved {
        call_id: String,
    },
    Unknown {
        event_type: String,
    },
}

/// Evaluation entry within an `EvaluationSubmitted` event.
#[derive(Debug, Clone, PartialEq)]
pub struct EvaluationEntry {
    pub target_id: String,
    pub score: f32,
    pub justification: String,
}

/// Proposal score from a `RoundSummary` event.
#[derive(Debug, Clone, PartialEq)]
pub struct ProposalScore {
    pub agent_id: String,
    pub aggregated_score: f32,
}

/// Policy info returned from the policies API.
#[derive(Debug, Clone, PartialEq, serde::Deserialize)]
pub struct PolicyInfo {
    pub policy_id: String,
    pub name: String,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default = "default_rounds", alias = "rounds")]
    pub max_rounds: u32,
    #[serde(alias = "convergence_threshold", default = "default_effort")]
    pub effort: f32,
    #[serde(default)]
    pub is_role_based: bool,
}

fn default_rounds() -> u32 {
    3
}

fn default_effort() -> f32 {
    0.85
}
