//! The id of a participant: `{operator}.{agent}`, or one name without a dot.

use quorum_rs::nats_utils::{sanitize_subject_component, validate_nats_name};
use quorum_rs::participant_id::{MAX_PART_LEN, ParticipantId, agent_part_for_model};
use std::collections::{HashMap, HashSet};

fn read(id: &str) -> ParticipantId {
    id.parse().unwrap_or_else(|e| panic!("{id}: {e}"))
}

/// Model names as providers write them, with the agent part each one gets.
const MODELS: &[(&str, &str)] = &[
    ("gpt-4o", "gpt-4o"),
    ("claude-3-5-sonnet-20241022", "claude-3-5-sonnet-20241022"),
    ("sference/glm-5.3-flash", "sference-glm-5-3-flash--6188bc33"),
    (
        "deepinfra/deepseek-ai/DeepSeek-V3.1",
        "deepinfra-deepseek-ai-deepseek-v3-1--b86c1605",
    ),
    (
        "vertex/claude-sonnet-5@eu",
        "vertex-claude-sonnet-5-eu--1614b592",
    ),
    (
        "openai/gpt-oss-120b:free",
        "openai-gpt-oss-120b-free--34f7d44c",
    ),
    ("openai/gpt-oss-120b", "openai-gpt-oss-120b--298e8d39"),
    ("mistral-large", "mistral-large"),
    ("Mistral-Large", "mistral-large--e6e5d51c"),
    ("a/b", "a-b--c14cddc0"),
    ("a-b", "a-b"),
    ("a--b", "a-b--90827a2e"),
    ("模型", "--c98e118e"),
];

/// Names that are easy to confuse: every string of up to four characters from
/// a small alphabet, then long names that differ only at the end.
fn confusable_names() -> Vec<String> {
    let mut names = vec![String::new()];
    let mut last = names.clone();
    for _ in 0..4 {
        last = last
            .iter()
            .flat_map(|n| ['a', 'A', '1', '-', '_', '.', '/'].map(|c| format!("{n}{c}")))
            .collect();
        names.extend(last.clone());
    }
    for len in MAX_PART_LEN - 12..MAX_PART_LEN + 12 {
        names.push(format!("{}y", "x".repeat(len)));
        names.push(format!("{}z", "x".repeat(len)));
        names.push(format!("{}-z", "x".repeat(len)));
    }
    names
}

#[test]
fn both_forms_are_written_and_read_back_equal() {
    let listed = ParticipantId::new("acme", "gpt-4o").unwrap();
    assert_eq!(listed.to_string(), "acme.gpt-4o");
    assert_eq!(listed.operator(), Some("acme"));
    assert_eq!(listed.agent(), "gpt-4o");
    assert_eq!(read("acme.gpt-4o"), listed);

    let alone = read("Coder_1");
    assert_eq!(alone.to_string(), "Coder_1");
    assert_eq!(alone.operator(), None);
    assert_eq!(alone.agent(), "Coder_1");
}

/// The expected names are those the worker gave before ids had parts.
#[test]
fn an_id_of_one_part_keeps_its_consumer_and_bucket_names() {
    for (id, processed, scratchpad, tasks, manifests) in [
        (
            "Jaya",
            "nsed_proc_Jaya",
            "nsed_local_mem_Jaya",
            "agent_Jaya",
            "manifest_watcher_Jaya",
        ),
        (
            "agent-1_v2",
            "nsed_proc_agent_1_v2",
            "nsed_local_mem_agent_1_v2",
            "agent_agent-1_v2",
            "manifest_watcher_agent-1_v2",
        ),
        (
            "_x--Y_",
            "nsed_proc__x__Y_",
            "nsed_local_mem__x__Y_",
            "agent__x--Y_",
            "manifest_watcher__x--Y_",
        ),
        (
            "openai/gpt 4o",
            "nsed_proc_openai_gpt_4o",
            "nsed_local_mem_openai_gpt_4o",
            "agent_openai/gpt 4o",
            "manifest_watcher_openai/gpt 4o",
        ),
        (
            "агент",
            "nsed_proc_агент",
            "nsed_local_mem_агент",
            "agent_агент",
            "manifest_watcher_агент",
        ),
        (
            "",
            "nsed_proc_",
            "nsed_local_mem_",
            "agent_",
            "manifest_watcher_",
        ),
    ] {
        let alone = read(id);
        assert_eq!(alone.to_string(), id);
        assert_eq!(alone.processed_bucket(), processed);
        assert_eq!(alone.scratchpad_bucket(), scratchpad);
        assert_eq!(alone.task_consumer(), tasks);
        assert_eq!(alone.manifest_consumer(), manifests);
    }
    let long = "N".repeat(MAX_PART_LEN * 2);
    assert_eq!(read(&long).to_string(), long);
}

#[test]
fn an_operators_agents_share_the_names_of_its_consumers_and_buckets() {
    for agent in ["gpt-4o", "glm"] {
        let id = ParticipantId::new("acme-eu", agent).unwrap();
        assert_eq!(id.processed_bucket(), "nsed_proc_acme-eu");
        assert_eq!(id.scratchpad_bucket(), "nsed_local_mem_acme-eu");
        assert_eq!(id.task_consumer(), "agent_acme-eu");
        assert_eq!(id.manifest_consumer(), "manifest_watcher_acme-eu");
    }
}

#[test]
fn a_part_the_broker_or_a_bucket_name_would_not_keep_is_refused() {
    let long = "a".repeat(MAX_PART_LEN + 1);
    for part in [
        "", "a_b", "_", "a.b", "a b", "a*", ">", "a/b", "A", "é", &long,
    ] {
        assert!(ParticipantId::new(part, "b").is_err(), "operator {part:?}");
        assert!(ParticipantId::new("a", part).is_err(), "agent {part:?}");
    }
    for id in ["a_b.c", "a.b_c", ".", "a.", ".b", "a.b.c"] {
        let refusal = id.parse::<ParticipantId>().unwrap_err().to_string();
        assert!(refusal.contains(&MAX_PART_LEN.to_string()), "{refusal}");
    }
    let longest = "a".repeat(MAX_PART_LEN);
    let id = ParticipantId::new(&longest, &longest).unwrap();
    assert_eq!(read(&id.to_string()), id);
}

#[test]
fn a_model_name_gives_the_agent_part_of_the_table() {
    let got: Vec<_> = MODELS
        .iter()
        .map(|(model, _)| (*model, agent_part_for_model(model)))
        .collect();
    let want: Vec<_> = MODELS
        .iter()
        .map(|(model, part)| (*model, part.to_string()))
        .collect();
    assert_eq!(got, want);
}

#[test]
fn every_model_name_gives_a_valid_part_of_its_own() {
    let names = confusable_names();
    let models = MODELS.iter().map(|(model, _)| model.to_string());
    let mut seen: HashMap<String, String> = HashMap::new();
    for model in names.into_iter().chain(models).collect::<HashSet<_>>() {
        let id = ParticipantId::for_model("acme", &model).unwrap();
        validate_nats_name(id.agent(), "agent part").unwrap();
        assert_eq!(read(&id.to_string()), id);
        if let Some(other) = seen.insert(id.agent().to_string(), model.clone()) {
            panic!("{model:?} and {other:?} both give {:?}", id.agent());
        }
    }
}

/// `sanitize_subject_component` writes the dot as `_`. No part holds `_`, so
/// the one `_` it leaves is always the dot.
#[test]
fn two_ids_of_two_parts_never_sanitize_to_one_name() {
    let parts: Vec<_> = confusable_names()
        .into_iter()
        .filter(|p| p.len() <= 3 && ParticipantId::new(p, "a").is_ok())
        .collect();
    assert!(parts.len() > 30);
    let mut seen = HashSet::new();
    for operator in &parts {
        for agent in &parts {
            let id = ParticipantId::new(operator, agent).unwrap().to_string();
            assert!(seen.insert(sanitize_subject_component(&id)), "{id}");
        }
    }
}

#[test]
fn an_id_is_serialized_as_a_plain_string() {
    for id in ["acme.gpt-4o", "Coder_1"] {
        let json = serde_json::to_string(&read(id)).unwrap();
        assert_eq!(json, format!("\"{id}\""));
        assert_eq!(
            serde_json::from_str::<ParticipantId>(&json).unwrap(),
            read(id)
        );
    }
    assert!(serde_json::from_str::<ParticipantId>("\"a_b.c\"").is_err());
}
