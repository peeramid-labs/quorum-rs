//! A passthrough reply and the usage a chat agent reports for it.

use quorum_rs::workers::PassthroughResponse;

/// A reply from a worker that reports no cost reads as `None`, and a reply without a cost
/// leaves the field out.
#[test]
fn a_passthrough_reply_without_a_cost_reads_and_writes_none() {
    let old: PassthroughResponse =
        serde_json::from_str(r#"{"content":"x","input_tokens":null,"output_tokens":null}"#)
            .expect("an earlier reply");
    assert_eq!(old.cost_usd, None);
    let json = serde_json::to_string(&old).expect("serializes");
    assert!(!json.contains("cost_usd"), "{json}");
}

/// A chat agent that implements only `chat` answers `chat_reported` with no usage.
#[tokio::test]
async fn a_chat_agent_without_usage_reports_none() {
    struct Plain;
    #[async_trait::async_trait]
    impl quorum_rs::agents::ChatCapable for Plain {
        async fn chat(
            &self,
            _messages: Vec<async_openai::types::ChatCompletionRequestMessage>,
        ) -> anyhow::Result<String> {
            Ok("x".to_string())
        }
    }
    let reply = quorum_rs::agents::ChatCapable::chat_reported(&Plain, vec![])
        .await
        .expect("answers");
    assert_eq!(
        reply,
        quorum_rs::agents::ChatReply {
            content: "x".to_string(),
            ..Default::default()
        }
    );
}
