use super::tests::{ScriptedReply, proposer_with};

#[tokio::test]
async fn a_chat_reports_the_tokens_and_cost_of_its_call() {
    let agent = proposer_with(
        vec![ScriptedReply {
            proposal_args: None,
            text: "in short",
            prompt_tokens: 1200,
            completion_tokens: 40,
            cached_tokens: 0,
            reported_cost_usd: Some(0.0021),
        }],
        None,
        None,
    );
    let reply = crate::agents::ChatCapable::chat_reported(&agent, vec![])
        .await
        .expect("the call answers");
    assert_eq!(
        reply,
        crate::agents::ChatReply {
            content: "in short".to_string(),
            input_tokens: Some(1200),
            output_tokens: Some(40),
            cost_usd: Some(0.0021),
            estimated_cost_usd: None,
        }
    );
}

#[tokio::test]
async fn a_chat_its_provider_was_silent_on_is_priced_at_the_seats_rate() {
    let agent = proposer_with(
        vec![ScriptedReply {
            proposal_args: None,
            text: "in short",
            prompt_tokens: 1000,
            completion_tokens: 100,
            cached_tokens: 0,
            reported_cost_usd: None,
        }],
        Some(2.0),
        Some(10.0),
    );
    let reply = crate::agents::ChatCapable::chat_reported(&agent, vec![])
        .await
        .expect("the call answers");
    assert_eq!(reply.cost_usd, None);
    // 1,000 input × $2/M + 100 output × $10/M.
    let estimated = reply.estimated_cost_usd.expect("priced at the seat's rate");
    assert!((estimated - 0.003).abs() < 1e-12, "{estimated}");
}
