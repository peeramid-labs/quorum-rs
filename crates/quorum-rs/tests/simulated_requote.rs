//! A simulated seat sent back for a verbatim re-quote answers with an
//! evaluation, so its evaluate phase ends instead of looping.

use std::time::Duration;

use quorum_rs::agents::config::AgentConfig;
use quorum_rs::agents::{
    AgentContext, CandidateProposal, DeliberationPhase, NsedAgent, Proposal, ProposerEvaluatorAgent,
};
use quorum_rs::llms::simulated::SimulatedModel;
use quorum_rs::prompts::defaults::DefaultPromptSet;

/// Ample for a seat whose model answers at once; a seat looping on the
/// wrong submission tool never finishes.
const EVALUATE_WITHIN: Duration = Duration::from_secs(20);

fn context() -> AgentContext {
    AgentContext {
        task_description: "Choose a sorting algorithm for a list of a million integers."
            .to_string(),
        round_number: 1,
        total_rounds: 3,
        phase: DeliberationPhase::Evaluating,
        session_id: Some("job-simulated-requote".to_string()),
        candidates: ["Candidate_A", "Candidate_B"]
            .iter()
            .map(|id| CandidateProposal {
                id: (*id).to_string(),
                proposal: Proposal {
                    thought_process: format!("{id} measured it."),
                    // No simulated claim quotes this text, so every cite is
                    // sent back for a verbatim re-quote.
                    content: format!("Peer {id}: zebra quartz."),
                    ..Default::default()
                },
            })
            .collect(),
        ..Default::default()
    }
}

#[tokio::test]
async fn a_simulated_seat_sent_back_for_a_re_quote_resubmits_its_evaluation() {
    let seat = ProposerEvaluatorAgent::new(
        AgentConfig {
            name: "Seat_Simulated".to_string(),
            provider_id: "simulated".to_string(),
            model_name: "simulated".to_string(),
            use_streaming: false,
            max_retries: Some(3),
            ..Default::default()
        },
        Box::new(SimulatedModel::new("simulated".to_string(), 0)),
        Box::new(DefaultPromptSet::new()),
        vec![],
        vec![],
    );

    let evaluations = tokio::time::timeout(EVALUATE_WITHIN, seat.evaluate(&context()))
        .await
        .expect("the seat loops instead of resubmitting its evaluation")
        .expect("evaluate");

    assert_eq!(evaluations.len(), 2, "{evaluations:?}");
}
