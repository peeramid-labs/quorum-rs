//! An operator's list of agents and its beat, over a broker of the test's own.

use async_nats::jetstream;
use futures::{Stream, StreamExt};
use quorum_rs::AgentHeartbeat;
use quorum_rs::agents::compute_agent_health;
use quorum_rs::operator_key::{KeyAlgorithms, OperatorKey};
use quorum_rs::operator_list::{
    ListError, OperatorBeat, OperatorList, beat_subject, list_subject, next_revision, send_beat,
    send_list, watch_lists,
};
use quorum_rs::participant_id::agent_part_for_model;
use serde_json::json;
use std::time::Duration;

const PREFIX: &str = "test_api";
/// What a broker takes in one message when its config names no limit.
const DEFAULT_LIMIT: usize = 1024 * 1024;
const SMALL_LIMIT: usize = 16 * 1024;

struct Broker {
    child: std::process::Child,
    url: String,
    _dir: tempfile::TempDir,
}

impl Drop for Broker {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Broker {
    async fn js(&self) -> jetstream::Context {
        jetstream::new(async_nats::connect(&self.url).await.unwrap())
    }
}

/// `None` without `nats-server`.
async fn broker(max_payload: usize) -> Option<Broker> {
    let dir = tempfile::tempdir().unwrap();
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .and_then(|listener| listener.local_addr())
        .unwrap()
        .port();
    let config = dir.path().join("nats.conf");
    let store = dir.path().join("js").display().to_string();
    std::fs::write(
        &config,
        format!(
            "listen: \"127.0.0.1:{port}\"\nmax_payload: {max_payload}\n\
             jetstream {{ store_dir: {store:?} }}\n"
        ),
    )
    .unwrap();
    let Ok(child) = std::process::Command::new("nats-server")
        .arg("-c")
        .arg(&config)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
    else {
        eprintln!("nats-server not available -- skipping test");
        return None;
    };
    let broker = Broker {
        child,
        url: format!("nats://127.0.0.1:{port}"),
        _dir: dir,
    };
    for _ in 0..100 {
        if async_nats::connect(&broker.url).await.is_ok() {
            return Some(broker);
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("nats-server did not start");
}

fn operator(byte: u8) -> OperatorKey {
    OperatorKey::from_secret(&[byte; 32], &KeyAlgorithms::default()).unwrap()
}

/// What an idle agent on `model` announces, with the fields a config fills.
fn agent(model: &str) -> AgentHeartbeat {
    AgentHeartbeat {
        agent_id: agent_part_for_model(model),
        model_name: model.to_string(),
        provider_id: "some_gateway".to_string(),
        uptime_secs: 86_400,
        timestamp: "2026-12-29T10:15:30.123456789+00:00".to_string(),
        input_price_per_mtok: Some(0.15),
        output_price_per_mtok: Some(0.6),
        chars_per_token: Some(3.8),
        response_sla_secs: Some(300),
        temperature: Some(0.7),
        max_tokens: Some(16_384),
        context_window: Some(128_000),
        capability_tags: vec!["general".to_string()],
        ..Default::default()
    }
}

fn agents(count: usize) -> Vec<AgentHeartbeat> {
    (0..count)
        .map(|n| agent(&format!("some-lab/some-model-{n}-instruct")))
        .collect()
}

fn list(operator: &OperatorKey, revision: u64, count: usize) -> OperatorList {
    OperatorList::new(operator, revision, agents(count)).unwrap()
}

async fn next(
    lists: &mut (impl Stream<Item = Result<OperatorList, ListError>> + Unpin),
) -> OperatorList {
    tokio::time::timeout(Duration::from_secs(10), lists.next())
        .await
        .expect("a list in time")
        .expect("an open stream")
        .unwrap()
}

#[tokio::test]
async fn a_thousand_agents_are_sent_in_one_message_and_read_back_equal() {
    let Some(broker) = broker(DEFAULT_LIMIT).await else {
        return;
    };
    let js = broker.js().await;
    let mut lists = Box::pin(watch_lists(&js, PREFIX).await.unwrap());
    let operator = operator(7);
    let sent = list(&operator, next_revision(0), 1000);
    send_list(&js, PREFIX, &sent).await.unwrap();

    let read = next(&mut lists).await;
    assert_eq!(read, sent);
    let first = &read.agents[0];
    let model = "some-lab/some-model-0-instruct";
    assert_eq!(first.agent_id, agent_part_for_model(model));
    assert_eq!(first.model_name, model);
    let key = operator.agent_key(&first.agent_id).unwrap();
    assert_eq!(first.agent_pubkey, Some(key.public_key_hex()));
    assert_eq!(read.key_scheme, key.scheme());

    for count in [1000, 1300] {
        let bytes = serde_json::to_vec(&list(&operator, 1, count))
            .unwrap()
            .len();
        println!("{count} agents: {bytes} bytes");
        assert!(bytes < DEFAULT_LIMIT, "{count} agents: {bytes} bytes");
    }
}

#[tokio::test]
async fn a_list_over_the_server_s_limit_is_refused_with_both_sizes_and_not_sent() {
    let Some(broker) = broker(SMALL_LIMIT).await else {
        return;
    };
    let js = broker.js().await;
    let mut lists = Box::pin(watch_lists(&js, PREFIX).await.unwrap());
    let operator = operator(7);
    let large = list(&operator, 1, 100);
    let refused = send_list(&js, PREFIX, &large).await.unwrap_err();

    let bytes = serde_json::to_vec(&large).unwrap().len();
    assert!(matches!(refused, ListError::TooLarge { size, limit, .. }
        if size == bytes && limit == SMALL_LIMIT));
    let text = refused.to_string();
    for size in [bytes, SMALL_LIMIT] {
        assert!(text.contains(&size.to_string()), "{text}");
    }

    let small = list(&operator, 2, 1);
    send_list(&js, PREFIX, &small).await.unwrap();
    assert_eq!(next(&mut lists).await, small);
}

#[tokio::test]
async fn a_beat_names_the_revision_it_stands_for_and_the_agents_that_are_down() {
    let Some(broker) = broker(DEFAULT_LIMIT).await else {
        return;
    };
    let client = async_nats::connect(&broker.url).await.unwrap();
    let mut beats = client.subscribe(beat_subject(PREFIX, "*")).await.unwrap();
    let sent = OperatorBeat {
        operator: operator(7).id().to_string(),
        revision: 42,
        down: vec!["gpt-4o".to_string()],
    };
    send_beat(&client, PREFIX, &sent).await.unwrap();

    let message = tokio::time::timeout(Duration::from_secs(10), beats.next())
        .await
        .expect("a beat in time")
        .unwrap();
    assert_eq!(
        message.subject.as_str(),
        beat_subject(PREFIX, &sent.operator)
    );
    let read = OperatorBeat::read(&message.subject, &message.payload).unwrap();
    assert_eq!(read, sent);
}

#[tokio::test]
async fn a_reader_that_starts_late_gets_each_operator_s_current_list_and_then_new_ones() {
    let Some(broker) = broker(DEFAULT_LIMIT).await else {
        return;
    };
    let js = broker.js().await;
    drop(watch_lists(&js, PREFIX).await.unwrap());
    let (one, other) = (operator(1), operator(2));
    for sent in [list(&one, 1, 3), list(&other, 5, 1), list(&one, 2, 2)] {
        send_list(&js, PREFIX, &sent).await.unwrap();
    }

    let late = broker.js().await;
    let mut lists = Box::pin(watch_lists(&late, PREFIX).await.unwrap());
    assert_eq!(next(&mut lists).await, list(&other, 5, 1));
    assert_eq!(next(&mut lists).await, list(&one, 2, 2));

    let none_left = list(&one, 3, 0);
    send_list(&js, PREFIX, &none_left).await.unwrap();
    assert_eq!(next(&mut lists).await, none_left);
}

#[tokio::test]
async fn sending_a_list_fails_while_no_stream_would_keep_it() {
    let Some(broker) = broker(DEFAULT_LIMIT).await else {
        return;
    };
    let sent = send_list(&broker.js().await, PREFIX, &list(&operator(7), 1, 1)).await;
    assert!(matches!(sent, Err(ListError::Nats(_))), "{sent:?}");
}

#[test]
fn a_restarted_operator_s_revision_is_newer() {
    let first = next_revision(0);
    let second = next_revision(first);
    assert!(second > first);
    std::thread::sleep(Duration::from_millis(5));
    assert!(next_revision(0) > second, "a new process starts from 0");

    let ahead = second + 1_000_000;
    assert_eq!(next_revision(ahead), ahead + 1);
}

#[test]
fn a_name_that_stands_twice_is_refused_when_made_and_when_read() {
    let picked_the_same_name = AgentHeartbeat {
        temperature: Some(0.1),
        ..agent("gpt-4o")
    };
    let twice = vec![agent("gpt-4o"), picked_the_same_name];
    let operator = operator(7);
    let made = OperatorList::new(&operator, 1, twice.clone()).unwrap_err();
    assert!(made.to_string().contains("'gpt-4o' twice"), "{made}");

    let payload = json!({
        "operator": operator.id(), "revision": 1, "key_scheme": "ed25519", "agents": twice
    })
    .to_string();
    let subject = list_subject(PREFIX, operator.id());
    let read = OperatorList::read(&subject, payload.as_bytes()).unwrap_err();
    assert!(matches!(read, ListError::Duplicate { .. }), "{read}");
}

#[test]
fn a_list_is_read_with_fields_unknown_and_missing() {
    let payload = json!({
        "operator": "acme", "revision": 1, "key_scheme": "ed25519", "novel": true,
        "agents": [{
            "agent_id": "gpt-4o", "status": "idle", "model_name": "openai/gpt-4o",
            "provider_id": "p", "uptime_secs": 1, "timestamp": "t", "novel": { "a": 1 }
        }]
    })
    .to_string();
    let read = OperatorList::read("test_api.operator.list.acme", payload.as_bytes()).unwrap();
    assert_eq!(read.agents[0].model_name, "openai/gpt-4o");
    assert_eq!(read.agents[0].agent_pubkey, None);

    let beat = br#"{ "operator": "acme", "revision": 1, "novel": true }"#;
    let read = OperatorBeat::read("test_api.operator.beat.acme", beat).unwrap();
    assert!(read.down.is_empty());
}

#[test]
fn a_list_names_the_scheme_of_its_keys() {
    let secp256k1 = KeyAlgorithms {
        scheme: "secp256k1".to_string(),
        ..Default::default()
    };
    let operator = OperatorKey::from_secret(&[7; 32], &secp256k1).unwrap();
    let list = list(&operator, 1, 1);
    assert_eq!(list.key_scheme, "secp256k1");
    let key = operator.agent_key(&list.agents[0].agent_id).unwrap();
    assert_eq!(list.agents[0].agent_pubkey, Some(key.public_key_hex()));
}

/// The key is as long as a post-quantum scheme's.
#[test]
fn a_list_whose_scheme_the_reader_does_not_know_is_read() {
    let mut sent = list(&operator(7), 1, 2);
    sent.key_scheme = "some-later-scheme".to_string();
    for agent in &mut sent.agents {
        agent.agent_pubkey = Some("ab".repeat(1952));
    }
    let verifiers = quorum_crypto_core::VerifierRegistry::with_defaults();
    assert!(!verifiers.algorithms().contains(&sent.key_scheme.as_str()));

    let payload = serde_json::to_vec(&sent).unwrap();
    let subject = list_subject(PREFIX, &sent.operator);
    assert_eq!(OperatorList::read(&subject, &payload).unwrap(), sent);
}

#[test]
fn a_message_that_names_another_operator_than_its_subject_is_refused() {
    let list = br#"{ "operator": "acme", "revision": 1, "key_scheme": "ed25519", "agents": [] }"#;
    let beat = br#"{ "operator": "acme", "revision": 1, "down": [] }"#;
    let refused = [
        OperatorList::read("test_api.operator.list.other", list).unwrap_err(),
        OperatorBeat::read("test_api.operator.beat.other", beat).unwrap_err(),
    ];
    for error in refused {
        assert!(matches!(error, ListError::OtherOperator { .. }), "{error}");
    }
}

#[test]
fn an_agent_is_named_by_its_part_alone() {
    let whole_id = AgentHeartbeat {
        agent_id: "acme.gpt-4o".to_string(),
        health: compute_agent_health(false, false),
        ..agent("gpt-4o")
    };
    let refused = OperatorList::new(&operator(7), 1, vec![whole_id]).unwrap_err();
    assert!(matches!(refused, ListError::Name(_)), "{refused}");
}
