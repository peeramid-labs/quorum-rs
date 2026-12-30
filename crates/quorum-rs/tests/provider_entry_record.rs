//! A provider entry of a fleet that names the record it is reached by.

#[path = "support/stand_in.rs"]
mod stand_in;

use std::path::Path;

use quorum_rs::config::{AgentFleetConfig, load_agent_from_config_with_registry, load_config};
use quorum_rs::llms::LlmError;
use quorum_rs::providers::ProviderRegistry;
use serde_json::json;
use stand_in::*;

const RECORDS: &str = "
- name: example-gateway
  base_url: http://127.0.0.1:{port}/v1
  key: {header: x-example-key}
  headers: {example-version: \"7\"}
  engine: example-dialect
  limits: {concurrency: 4, qps: 2.5}
";

const FLEET: &str = "
provider_records: records/own.yml
providers:
  gateway: {record: example-gateway, api_key: {key}{entry}}
agents:
  - {name: A, provider_id: gateway, model_name: some/model}
";

/// Writes a fleet whose entry has `entry` besides its record, and its records.
fn write(dir: &Path, port: u16, entry: &str) {
    std::fs::create_dir_all(dir.join("records")).unwrap();
    let records = RECORDS.replace("{port}", &port.to_string());
    std::fs::write(dir.join("records/own.yml"), records).unwrap();
    let fleet = FLEET.replace("{key}", KEY).replace("{entry}", entry);
    std::fs::write(dir.join("default.yml"), fleet).unwrap();
}

/// The fleet read from its folder and, the same, from its file.
fn read(dir: &Path) -> [anyhow::Result<AgentFleetConfig>; 2] {
    [load_config(dir), load_config(&dir.join("default.yml"))]
}

/// Asks agent `A` of `fleet` once, on the model its provider builds.
async fn ask_a(fleet: &AgentFleetConfig) -> Result<(), LlmError> {
    let registry = ProviderRegistry::with_builtins();
    let (agent, entry) = load_agent_from_config_with_registry(fleet, "A", &registry).unwrap();
    let factory = registry.get(&entry.provider_type).unwrap();
    let model = factory.direct_model(&agent, &entry).unwrap();
    ask(&*model, false).await.map(|_| ())
}

async fn answering() -> StandIn {
    let answer = whole(json!({"role": "assistant", "content": "Hi"}));
    let head = head("200 OK", JSON) + &answer;
    stand_in(Script {
        head,
        ..Script::default()
    })
    .await
}

#[tokio::test]
async fn an_entry_is_reached_and_limited_as_its_record_says() {
    let stand_in = answering().await;
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), stand_in.port, "");
    for fleet in read(dir.path()) {
        let fleet = fleet.unwrap();
        let entry = &fleet.providers["gateway"];
        assert_eq!(
            entry.base_url,
            format!("http://127.0.0.1:{}/v1", stand_in.port)
        );
        assert_eq!(entry.engine.as_deref(), Some("example-dialect"));
        assert_eq!((entry.concurrency, entry.qps), (Some(4), Some(2.5)));
        ask_a(&fleet).await.unwrap();
        let registry = ProviderRegistry::with_builtins();
        let factory = registry.get("openai").unwrap();
        factory.models(entry).await.unwrap();
    }
    let sent = stand_in.requests.lock().unwrap().clone();
    assert_eq!(sent.len(), 4, "a call and a model list for each");
    for request in sent {
        assert!(request.contains(&format!("\r\nx-example-key: {KEY}\r\n")));
        assert!(request.contains("\r\nexample-version: 7\r\n"));
        assert!(!request.contains("authorization"), "{request}");
    }
}

#[tokio::test]
async fn what_the_entry_sets_wins_over_its_record() {
    let stand_in = answering().await;
    let dir = tempfile::tempdir().unwrap();
    let own = format!(
        ", base_url: 'http://127.0.0.1:{}/v2', engine: other, concurrency: 1, qps: 1, \
         key_header: {{header: x-own-key, scheme: Token}}",
        stand_in.port
    );
    write(dir.path(), 1, &own);
    let fleet = load_config(dir.path()).unwrap();
    let entry = &fleet.providers["gateway"];
    assert_eq!(entry.engine.as_deref(), Some("other"));
    assert_eq!((entry.concurrency, entry.qps), (Some(1), Some(1.0)));
    ask_a(&fleet).await.unwrap();
    let sent = stand_in.requests.lock().unwrap()[0].clone();
    assert!(sent.starts_with("POST /v2/chat/completions "), "{sent}");
    assert!(sent.contains(&format!("\r\nx-own-key: Token {KEY}\r\n")));
}

#[tokio::test]
async fn a_redirect_does_not_take_the_key_along() {
    let away = answering().await;
    let head = format!(
        "HTTP/1.1 307 Moved\r\nlocation: http://localhost:{}/\r\ncontent-length: 0\r\n\r\n",
        away.port
    );
    let stand_in = stand_in(Script {
        head,
        ..Script::default()
    })
    .await;
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), stand_in.port, "");
    let error = ask_a(&load_config(dir.path()).unwrap()).await.unwrap_err();
    assert!(matches!(error, LlmError::Api { status: 307, .. }));
    assert!(away.requests.lock().unwrap().is_empty());
}

#[test]
fn a_missing_record_or_file_stops_the_start_and_is_named() {
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), 1, "");
    let file = dir.path().join("records/own.yml");
    std::fs::write(&file, "[]").unwrap();
    for fleet in read(dir.path()) {
        let error = format!("{:#}", fleet.unwrap_err());
        assert!(error.contains("example-gateway"), "{error}");
        assert!(error.contains(&file.display().to_string()), "{error}");
    }
    std::fs::remove_file(&file).unwrap();
    for fleet in read(dir.path()) {
        let error = format!("{:#}", fleet.unwrap_err());
        assert!(error.contains(&file.display().to_string()), "{error}");
    }
}

#[test]
fn an_entry_whose_record_was_not_read_builds_no_agent() {
    let registry = ProviderRegistry::with_builtins();
    for entry in ["record: example-gateway", "key_header: {header: x-own-key}"] {
        let fleet = format!(
            "providers: {{gateway: {{{entry}, api_key: k}}}}\n\
             agents: [{{name: A, provider_id: gateway, model_name: m}}]"
        );
        let fleet: AgentFleetConfig = serde_yaml::from_str(&fleet).unwrap();
        let error = load_agent_from_config_with_registry(&fleet, "A", &registry).unwrap_err();
        assert!(error.to_string().contains("`gateway`"), "{error}");
    }
}

#[test]
fn an_overlay_may_name_the_record() {
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), 1, "");
    let fleet = "providers: {gateway: {api_key: k}}";
    std::fs::write(dir.path().join("default.yml"), fleet).unwrap();
    let env = std::env::var("NSED_ENV").unwrap_or_else(|_| "local".into());
    let overlay = "provider_records: records/own.yml\n\
                   providers: {gateway: {record: example-gateway}}";
    std::fs::write(dir.path().join(format!("{env}.yml")), overlay).unwrap();
    let fleet = load_config(dir.path()).unwrap();
    assert_eq!(fleet.providers["gateway"].base_url, "http://127.0.0.1:1/v1");
    assert_eq!(fleet.providers["gateway"].api_key, "k");
}
