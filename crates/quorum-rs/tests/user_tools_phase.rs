//! A user tool call's phase and the paths its types are found at.

use quorum_rs::user_tools::{DeliberationPhase, PendingToolCall, ToolCallStatus};

#[test]
fn each_phase_has_its_short_tag() {
    assert_eq!(DeliberationPhase::Proposing.as_str(), "propose");
    assert_eq!(DeliberationPhase::Evaluating.as_str(), "evaluate");
    assert_eq!(
        DeliberationPhase::ConsensusCheck.as_str(),
        "consensus_check"
    );
}

#[cfg(feature = "agent-runtime")]
#[test]
fn the_runtime_names_the_same_types() {
    let phase: quorum_rs::agents::DeliberationPhase = DeliberationPhase::Evaluating;
    let status: quorum_rs::agents::ToolCallStatus = ToolCallStatus::Responded;
    let call: Option<quorum_rs::agents::PendingToolCall> = None::<PendingToolCall>;
    let reply: quorum_rs::workers::PassthroughResponse =
        quorum_rs::passthrough::PassthroughResponse::default();
    assert_eq!(
        (phase, status, call.is_none()),
        (
            DeliberationPhase::Evaluating,
            ToolCallStatus::Responded,
            true
        )
    );
    assert_eq!(reply.content, "");
}
