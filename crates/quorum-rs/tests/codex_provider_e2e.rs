//! End-to-end for the built-in `codex` provider.
//!
//! - Through the registry: fleet YAML → `load_agent_from_config_with_registry`
//!   → the `codex` factory → `propose`, with a stand-in `codex` program.
//! - Over NATS: `build_worker` dispatches `codex` to a live worker.
//! - Against the real Codex CLI (ignored): `codex exec` talks to a fake
//!   model server on localhost and submits through our MCP server. Run with
//!   `CODEX_BIN=/path/to/codex cargo test -p quorum-rs --test codex_provider_e2e -- --ignored`.
//!
//! Run (needs a NATS broker for the worker test):
//! `NATS_URL=nats://localhost:4222 cargo test -p quorum-rs --test codex_provider_e2e`

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use quorum_rs::agents::{AgentContext, CandidateProposal, Proposal};
use quorum_rs::config::{AgentFleetConfig, load_agent_from_config_with_registry};
use quorum_rs::providers::ProviderRegistry;
use quorum_rs::serve::build_worker;

/// A stand-in `codex` that reports a supported version and, for `exec`,
/// prints the events of a run whose `nsed_propose` call never reached the
/// MCP server, so the agent recovers the arguments from the events.
const FAKE_CODEX: &str = r#"#!/bin/sh
case "$1" in
  --version) echo "codex-cli 0.178.0"; exit 0 ;;
  login) echo "Logged in"; exit 0 ;;
esac
cat > /dev/null
echo '{"type":"thread.started","thread_id":"T-e2e"}'
echo '{"type":"item.completed","item":{"type":"mcp_tool_call","server":"nsed","tool":"nsed_propose","arguments":{"thought_process":"t","content":"hello from codex"},"status":"completed"}}'
echo '{"type":"turn.completed","usage":{}}'
"#;

fn fake_codex(dir: &Path) -> PathBuf {
    let bin = dir.join("codex");
    std::fs::write(&bin, FAKE_CODEX).unwrap();
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    bin
}

fn fleet(bin: &Path, work: &Path) -> AgentFleetConfig {
    serde_yaml::from_str(&format!(
        r#"
providers:
  codex_cli:
    type: codex
agents:
  - name: CODEX_A
    provider_id: codex_cli
    model_name: custom
    provider_config:
      binary: "{}"
      working_dir: "{}"
"#,
        bin.display(),
        work.display()
    ))
    .expect("fleet yaml must parse")
}

fn context(session: &str) -> AgentContext {
    AgentContext {
        task_description: "say hello".into(),
        session_id: Some(session.into()),
        total_rounds: 1,
        phase_budget_remaining_secs: 60.0,
        ..Default::default()
    }
}

/// Keyless config load → registry → codex agent → propose.
#[tokio::test]
async fn codex_proposes_through_the_registry() {
    let dir = tempfile::tempdir().unwrap();
    let fleet = fleet(&fake_codex(dir.path()), dir.path());
    let registry = ProviderRegistry::with_builtins();
    let (cfg, provider) = load_agent_from_config_with_registry(&fleet, "CODEX_A", &registry)
        .expect("a codex provider needs no api_key");

    let agent = registry
        .build_agent("codex", &cfg, &provider)
        .unwrap()
        .expect("the codex factory builds an agent");
    let proposal = agent
        .propose(&context(&format!("e2e-{}", uuid::Uuid::new_v4())))
        .await
        .unwrap();
    assert_eq!(proposal.content, "hello from codex");
}

/// NATS: `build_worker` dispatches `codex` to a live worker.
#[tokio::test]
async fn codex_builds_worker_over_nats() {
    let nats_url =
        std::env::var("NATS_URL").unwrap_or_else(|_| "nats://127.0.0.1:4222".to_string());
    let dir = tempfile::tempdir().unwrap();
    let fleet = fleet(&fake_codex(dir.path()), dir.path());
    let registry = ProviderRegistry::with_builtins();

    let built = build_worker(
        &fleet,
        "CODEX_A",
        &nats_url,
        None,
        "sphera_jobs",
        "sphera",
        &registry,
    )
    .await
    .expect("build_worker must not error for the codex provider");
    assert!(
        built.is_some(),
        "registry must dispatch `codex` to a worker"
    );
}

/// A fake OpenAI Responses endpoint. The first request of a turn is
/// answered with a call to `tool` in the `mcp__nsed` namespace, the request
/// that carries the tool's output with a closing message. Every request
/// body is kept for the assertions.
#[derive(Clone)]
struct FakeModel {
    tool: &'static str,
    arguments: String,
    requests: std::sync::Arc<std::sync::Mutex<Vec<serde_json::Value>>>,
}

impl wiremock::Respond for FakeModel {
    fn respond(&self, request: &wiremock::Request) -> wiremock::ResponseTemplate {
        let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap_or_default();
        let answered = body["input"]
            .as_array()
            .and_then(|items| items.last())
            .is_some_and(|i| i["type"] == "function_call_output");
        self.requests.lock().unwrap().push(body);
        let request_number = self.requests.lock().unwrap().len();
        let output_item = if answered {
            serde_json::json!({"type": "message", "role": "assistant", "id": format!("msg_{request_number}"),
                "content": [{"type": "output_text", "text": "submitted"}]})
        } else {
            serde_json::json!({"type": "function_call", "id": format!("fc_{request_number}"),
                "call_id": format!("call_{request_number}"), "namespace": "mcp__nsed", "name": self.tool,
                "arguments": self.arguments})
        };
        let events = [
            serde_json::json!({"type": "response.created", "response": {"id": format!("resp_{request_number}")}}),
            serde_json::json!({"type": "response.output_item.done", "item": output_item}),
            serde_json::json!({"type": "response.completed", "response": {"id": format!("resp_{request_number}"),
                "usage": {"input_tokens": 1, "input_tokens_details": {"cached_tokens": 0},
                "output_tokens": 1, "output_tokens_details": {"reasoning_tokens": 0},
                "total_tokens": 2}}}),
        ];
        let sse: String = events
            .iter()
            .map(|e| format!("event: {}\ndata: {e}\n\n", e["type"].as_str().unwrap()))
            .collect();
        wiremock::ResponseTemplate::new(200).set_body_raw(sse, "text/event-stream")
    }
}

impl FakeModel {
    async fn start(
        tool: &'static str,
        arguments: serde_json::Value,
    ) -> (wiremock::MockServer, Self) {
        let server = wiremock::MockServer::start().await;
        let model = Self {
            tool,
            arguments: arguments.to_string(),
            requests: Default::default(),
        };
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/v1/responses"))
            .respond_with(model.clone())
            .mount(&server)
            .await;
        (server, model)
    }

    fn requests(&self) -> Vec<serde_json::Value> {
        self.requests.lock().unwrap().clone()
    }
}

/// The real Codex CLI with its own model-provider configuration pointed at
/// the fake model: no account, no paid model.
fn real_fleet(codex: &str, home: &Path, work: &Path, model_url: &str) -> AgentFleetConfig {
    let provider = format!(
        "model_providers.fake={{name=\"fake\",base_url=\"{model_url}/v1\",env_key=\"FAKE_MODEL_KEY\",\
         wire_api=\"responses\",request_max_retries=0,stream_max_retries=0}}"
    );
    serde_yaml::from_str(&format!(
        r#"
providers:
  codex_cli:
    type: codex
agents:
  - name: CODEX_REAL
    provider_id: codex_cli
    model_name: fake-model
    provider_config:
      binary: "{codex}"
      working_dir: "{work}"
      timeout_secs: 120
      env:
        CODEX_HOME: "{home}"
        FAKE_MODEL_KEY: "not-a-real-key"
      extra_args: ["-c", "model_provider=\"fake\"", "-c", {provider}]
"#,
        work = work.display(),
        home = home.display(),
        provider = serde_json::to_string(&provider).unwrap(),
    ))
    .expect("fleet yaml must parse")
}

/// The function-call output Codex sent back for our MCP tool.
fn tool_output(requests: &[serde_json::Value]) -> String {
    requests
        .iter()
        .flat_map(|r| r["input"].as_array().cloned().unwrap_or_default())
        .find(|i| i["type"] == "function_call_output")
        .map(|i| i["output"].to_string())
        .unwrap_or_default()
}

#[tokio::test]
#[ignore = "needs the Codex CLI: set CODEX_BIN"]
async fn real_codex_proposes_resumes_and_evaluates_over_mcp() {
    let codex = std::env::var("CODEX_BIN").expect("CODEX_BIN must point at the codex program");
    let home = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    // SAFETY: set before any agent runs; this test owns the process.
    unsafe { std::env::set_var("NSED_SESSION_DIR", home.path()) };
    let registry = ProviderRegistry::with_builtins();
    let session = format!("real-{}", uuid::Uuid::new_v4());

    // Round 0: a new Codex session proposes through our MCP server.
    let (server, model) = FakeModel::start(
        "nsed_propose",
        serde_json::json!({"thought_process": "t", "content": "real codex answer"}),
    )
    .await;
    let fleet = real_fleet(&codex, home.path(), work.path(), &server.uri());
    let (cfg, provider) =
        load_agent_from_config_with_registry(&fleet, "CODEX_REAL", &registry).unwrap();
    let agent = registry
        .build_agent("codex", &cfg, &provider)
        .unwrap()
        .expect("codex agent");
    let proposal = agent.propose(&context(&session)).await.unwrap();
    assert_eq!(proposal.content, "real codex answer");
    let requests = model.requests();
    let first = serde_json::to_string(&requests[0]).unwrap();
    assert!(
        first.contains("tool_instructions"),
        "instructions reach the model"
    );
    assert!(first.contains("\"mcp__nsed\""), "our MCP tools are offered");
    let tool_reply = tool_output(&requests);
    assert!(
        !tool_reply.is_empty() && !tool_reply.contains("approval"),
        "the MCP call reached our server: {tool_reply}"
    );

    let mut next = context(&session);
    next.round_number = 1;
    next.new_turn = Some("second turn".into());
    agent.propose(&next).await.unwrap();
    let resumed = serde_json::to_string(model.requests().last().unwrap()).unwrap();
    assert!(
        resumed.contains("say hello"),
        "the resumed session holds round 0"
    );
    assert!(resumed.contains("second turn"));

    // Evaluate: Codex scores a candidate through `nsed_evaluate`.
    let (server, model) = FakeModel::start(
        "nsed_evaluate",
        serde_json::json!({"evaluations": [{"target_id": "Candidate_A", "score": 7.5,
            "justification": "clear and correct"}]}),
    )
    .await;
    let fleet = real_fleet(&codex, home.path(), work.path(), &server.uri());
    let (cfg, provider) =
        load_agent_from_config_with_registry(&fleet, "CODEX_REAL", &registry).unwrap();
    let agent = registry
        .build_agent("codex", &cfg, &provider)
        .unwrap()
        .expect("codex agent");
    let mut ctx = context(&format!("real-eval-{}", uuid::Uuid::new_v4()));
    ctx.phase = quorum_rs::DeliberationPhase::Evaluating;
    ctx.candidates = vec![CandidateProposal {
        id: "Candidate_A".into(),
        proposal: Proposal {
            content: "an answer".into(),
            ..Default::default()
        },
    }];
    let evals = agent.evaluate(&ctx).await.unwrap();
    assert_eq!(evals.len(), 1);
    assert_eq!(evals[0].0, "Candidate_A");
    assert_eq!(evals[0].1.score, 7.5);
    assert!(!tool_output(&model.requests()).contains("approval"));
}
