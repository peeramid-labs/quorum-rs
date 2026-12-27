//! A job that requires a tool call: a seat hands in its proposal after one
//! of its reads is answered, or with a passing write.
#![cfg(feature = "agent-runtime")]

use async_trait::async_trait;
use quorum_rs::agents::write_contract::{
    ProposedWrite, Refusal, ToolEffect, ToolRequired, Violation, WriteCheck, WriteCheckKind,
    WriteCheckLimits, WriteContractConfig, WriteLedger, assemble_and_validate, validate, warning,
};
use quorum_rs::agents::{
    AgentContext, DeliberationPhase, UserToolDefinition, UserToolHandlerTrait,
};
use quorum_rs::tools::Tool;
use quorum_rs::tools::user_call::UserCallTool;
use serde_json::json;
use std::sync::Arc;

fn write_tool(name: &str, check: Option<WriteCheck>) -> UserToolDefinition {
    UserToolDefinition {
        name: name.to_string(),
        description: "writes".to_string(),
        effect: Some(ToolEffect::Write {
            required: false,
            check,
        }),
        ..Default::default()
    }
}

fn read_tool(name: &str) -> UserToolDefinition {
    UserToolDefinition {
        name: name.to_string(),
        description: "reads".to_string(),
        effect: Some(ToolEffect::Read),
        ..Default::default()
    }
}

fn feat_only() -> WriteCheck {
    WriteCheck {
        kind: WriteCheckKind::Regex,
        pattern: "^feat".to_string(),
        argument: Some("message".to_string()),
        case_insensitive: false,
        absent: false,
    }
}

fn write(tool: &str, arguments: serde_json::Value) -> ProposedWrite {
    ProposedWrite {
        tool: tool.to_string(),
        arguments,
    }
}

fn tools() -> Vec<UserToolDefinition> {
    vec![
        read_tool("lookup"),
        read_tool("get_order"),
        write_tool("send_email", None),
        write_tool("commit", Some(feat_only())),
    ]
}

fn judge(
    required: Option<ToolRequired>,
    answered_reads: &[&str],
    writes: &[ProposedWrite],
) -> Result<(), Vec<Violation>> {
    let reads: Vec<String> = answered_reads.iter().map(|r| r.to_string()).collect();
    validate(
        &tools(),
        writes,
        required.as_ref(),
        &reads,
        &WriteCheckLimits::default(),
    )
}

fn named(tool: &str) -> Option<ToolRequired> {
    Some(ToolRequired::Named(tool.to_string()))
}

#[test]
fn a_job_that_requires_no_tool_call_accepts_a_proposal_without_one() {
    assert_eq!(judge(None, &[], &[]), Ok(()));
}

#[test]
fn an_answered_read_meets_a_requirement_of_any_tool_without_a_write() {
    assert_eq!(judge(Some(ToolRequired::Any), &["lookup"], &[]), Ok(()));
}

#[test]
fn a_passing_write_meets_a_requirement_of_any_tool() {
    for writes in [
        vec![write("send_email", json!({"to":"a@b.c"}))],
        vec![write("commit", json!({"message":"feat: x"}))],
    ] {
        assert_eq!(judge(Some(ToolRequired::Any), &[], &writes), Ok(()));
    }
}

#[test]
fn no_tool_call_breaks_a_requirement_of_any_tool_and_says_what_to_do() {
    let err = judge(Some(ToolRequired::Any), &[], &[]).unwrap_err();
    assert_eq!(err, vec![Violation::ToolCallMissing { tool: None }]);
    assert_eq!(err[0].write(), None);
    let text = err[0].to_string();
    assert!(
        text.contains("call one of the job's tools before answering"),
        "{text}"
    );
}

#[test]
fn a_write_that_fails_its_check_does_not_meet_the_requirement() {
    let writes = vec![write("commit", json!({"message":"wip"}))];
    let err = judge(Some(ToolRequired::Any), &[], &writes).unwrap_err();
    assert_eq!(err.len(), 2);
    assert!(matches!(err[0], Violation::CheckFailed { write: 1, .. }));
    assert!(matches!(err[1], Violation::ToolCallMissing { tool: None }));
}

#[test]
fn a_named_read_is_met_by_its_own_answer_alone() {
    assert_eq!(judge(named("get_order"), &["get_order"], &[]), Ok(()));
    let err = judge(
        named("get_order"),
        &["lookup"],
        &[write("send_email", json!({"to":"a@b.c"}))],
    )
    .unwrap_err();
    assert_eq!(
        err,
        vec![Violation::ToolCallMissing {
            tool: Some("get_order".into())
        }]
    );
    let text = err[0].to_string();
    assert!(text.contains("call `get_order` before answering"), "{text}");
}

#[test]
fn a_named_write_is_met_by_that_write_and_not_by_another_call() {
    let commit = write("commit", json!({"message":"feat: x"}));
    assert_eq!(judge(named("commit"), &[], &[commit]), Ok(()));
    let err = judge(
        named("commit"),
        &["lookup"],
        &[write("send_email", json!({"to":"a@b.c"}))],
    )
    .unwrap_err();
    assert_eq!(
        err,
        vec![Violation::ToolCallMissing {
            tool: Some("commit".into())
        }]
    );
}

#[test]
fn an_answer_naming_a_write_tool_or_no_tool_is_not_a_read() {
    assert!(judge(Some(ToolRequired::Any), &["send_email"], &[]).is_err());
    assert!(judge(Some(ToolRequired::Any), &["nowhere"], &[]).is_err());
}

#[test]
fn the_requirement_reads_plainly_on_the_wire_and_is_absent_when_unset() {
    let unset = serde_json::to_value(AgentContext::default()).unwrap();
    assert!(unset.get("tool_required").is_none(), "{unset}");
    for (required, wire) in [
        (ToolRequired::Any, json!("any")),
        (
            ToolRequired::Named("get_order".into()),
            json!({"tool": "get_order"}),
        ),
    ] {
        let set = serde_json::to_value(AgentContext {
            tool_required: Some(required.clone()),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(set["tool_required"], wire);
        let parsed: AgentContext = serde_json::from_value(set).unwrap();
        assert_eq!(parsed.tool_required, Some(required));
    }
    let old_wire: AgentContext = serde_json::from_value(unset).unwrap();
    assert_eq!(old_wire.tool_required, None);
}

#[test]
fn a_task_of_a_job_with_only_reads_gets_a_ledger_when_a_tool_call_is_required() {
    let reads_only = AgentContext {
        user_tools: vec![read_tool("lookup")],
        ..Default::default()
    };
    assert!(WriteLedger::for_task(&reads_only, WriteContractConfig::default()).is_none());
    let required = AgentContext {
        tool_required: Some(ToolRequired::Any),
        ..reads_only
    };
    assert!(WriteLedger::for_task(&required, WriteContractConfig::default()).is_some());
}

/// Answers every call as the caller's relay does, or with a wait that ran out.
#[derive(Debug)]
struct Caller {
    answers: bool,
}

#[async_trait]
impl UserToolHandlerTrait for Caller {
    async fn handle_call(
        &self,
        tool_name: &str,
        _arguments_json: &str,
        _round: u32,
        _phase: DeliberationPhase,
    ) -> String {
        if self.answers {
            format!(
                "<user_tool_result tool=\"{tool_name}\" call_id=\"c1\">order 42 shipped</user_tool_result>"
            )
        } else {
            "[No response yet — you have 30s remaining to finalize your proposal.]".to_string()
        }
    }
}

fn read_call(ledger: &WriteLedger, answers: bool) -> UserCallTool {
    UserCallTool::new(
        read_tool("lookup"),
        Arc::new(Caller { answers }),
        1,
        DeliberationPhase::Proposing,
    )
    .with_ledger(Some(ledger.clone()))
}

#[tokio::test]
async fn a_seat_is_sent_back_until_its_read_is_answered() {
    let context = AgentContext {
        user_tools: vec![read_tool("lookup")],
        tool_required: Some(ToolRequired::Any),
        ..Default::default()
    };
    let ledger = WriteLedger::for_task(&context, WriteContractConfig::default())
        .expect("the job requires a tool call");

    let refused = assemble_and_validate(&context, "the answer", &ledger).await;
    assert!(
        matches!(&refused, Err(Refusal::Contract(v)) if v[..] == [Violation::ToolCallMissing { tool: None }]),
        "{refused:?}"
    );

    let Err(Refusal::Contract(violations)) = refused else {
        unreachable!()
    };
    let told = warning(&violations);
    assert!(
        told.contains("call one of the job's tools before answering")
            && told.ends_with("Make that call, then submit your proposal again."),
        "{told}"
    );

    read_call(&ledger, false)
        .call(json!({"id": 42}))
        .await
        .unwrap();
    assert!(ledger.answered_reads().is_empty());
    assert!(
        assemble_and_validate(&context, "the answer", &ledger)
            .await
            .is_err()
    );

    read_call(&ledger, true)
        .call(json!({"id": 42}))
        .await
        .unwrap();
    assert_eq!(ledger.answered_reads(), vec!["lookup".to_string()]);
    assert_eq!(
        assemble_and_validate(&context, "the answer", &ledger).await,
        Ok(())
    );
}

#[tokio::test]
async fn a_seat_is_sent_back_until_its_proposal_makes_a_write() {
    let context = AgentContext {
        user_tools: tools(),
        tool_required: Some(ToolRequired::Any),
        ..Default::default()
    };
    let ledger = WriteLedger::for_task(&context, WriteContractConfig::default())
        .expect("the job declares write tools");

    let refused = assemble_and_validate(&context, "the answer", &ledger).await;
    assert!(
        matches!(&refused, Err(Refusal::Contract(v)) if matches!(v[..], [Violation::ToolCallMissing { .. }])),
        "{refused:?}"
    );

    ledger.record("send_email", json!({"to":"a@b.c"}));
    assert_eq!(
        assemble_and_validate(&context, "the answer", &ledger).await,
        Ok(())
    );
}
