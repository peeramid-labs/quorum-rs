//! The agents of one operator share one limit on the requests they send, and
//! no other operator's.

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_openai::types::{
    ChatCompletionRequestUserMessage, ChatCompletionRequestUserMessageContent,
};
use quorum_rs::address_guard::{Guard, Resolve};
use quorum_rs::agents::{AgentConfig, AgentContext, NsedAgent, ProposerEvaluatorAgent};
use quorum_rs::config::{AgentFleetConfig, ProviderEntry};
use quorum_rs::llms::{AiModel, LlmError, OpenAICompatibleModel, RequestConfig};
use quorum_rs::own_keys::{Limits, Secret};
use quorum_rs::prompts::defaults::DefaultPromptSet;
use quorum_rs::providers::builtins::OpenAiCompatibleFactory;
use quorum_rs::providers::records::{ProviderRecord, RequestLimits};
use quorum_rs::telemetry::LlmErrorClass;
use serde_json::json;
use wiremock::matchers::any;
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

/// How long the stand-in takes for each answer.
const ANSWER: Duration = Duration::from_millis(300);
/// What a clock may be early by.
const SLACK: Duration = Duration::from_millis(30);

/// Notes when each request comes and answers it after [`ANSWER`].
#[derive(Clone, Default)]
struct Slow(Arc<Mutex<Vec<Instant>>>);

impl Respond for Slow {
    fn respond(&self, _: &Request) -> ResponseTemplate {
        self.0.lock().unwrap().push(Instant::now());
        ResponseTemplate::new(200)
            .set_delay(ANSWER)
            .set_body_json(json!({
                "id": "c", "object": "chat.completion", "created": 1, "model": "m",
                "choices": [{"index": 0, "finish_reason": "stop",
                    "message": {"role": "assistant", "content": "Hi"}}]
            }))
    }
}

impl Slow {
    fn came(&self) -> Vec<Instant> {
        self.0.lock().unwrap().clone()
    }
}

async fn provider() -> (MockServer, Slow) {
    let slow = Slow::default();
    let server = MockServer::start().await;
    Mock::given(any())
        .respond_with(slow.clone())
        .mount(&server)
        .await;
    (server, slow)
}

struct Loopback;

#[async_trait::async_trait]
impl Resolve for Loopback {
    async fn resolve(&self, _: &str, port: u16) -> std::io::Result<Vec<SocketAddr>> {
        Ok(vec![SocketAddr::from(([127, 0, 0, 1], port))])
    }
}

/// An operator with limits of its `own` on the address all of them share.
fn operator(server: &MockServer, own: Limits) -> OpenAICompatibleModel {
    let guard = Guard {
        allow_http: true,
        allow_loopback: true,
        ..Guard::default()
    };
    let client = guard.client(Duration::from_secs(30), Arc::new(Loopback));
    let address = format!("http://api.example.com:{}", server.address().port());
    let record = ProviderRecord::custom(&address);
    OpenAICompatibleModel::for_record(&record, Secret::new("a-key"), &own, client.unwrap())
}

fn own(concurrency: usize, qps: f64) -> Limits {
    Limits {
        concurrency: Some(concurrency),
        qps: Some(qps),
    }
}

/// As many requests a second as a test needs to be held by the other limit.
const ANY_RATE: f64 = 1000.0;

async fn ask(model: OpenAICompatibleModel, round: Option<Duration>) -> Result<(), LlmError> {
    let agent = AgentConfig {
        model_name: "some/model".into(),
        use_streaming: false,
        round_ends: round.map(|round| Instant::now() + round),
        ..Default::default()
    };
    let message = ChatCompletionRequestUserMessage {
        content: ChatCompletionRequestUserMessageContent::Text("Hello".into()),
        ..Default::default()
    };
    let request = RequestConfig {
        messages: vec![message.into()],
        tools: None,
        tool_choice: None,
        presence_penalty: None,
        service_tier: None,
    };
    model.chat_completion(&agent, request).await.map(|_| ())
}

/// Asks once by each of `agents` agents of `operator` at the same time.
async fn all_ask(operator: &OpenAICompatibleModel, agents: usize) -> Vec<Result<(), LlmError>> {
    futures::future::join_all((0..agents).map(|_| ask(operator.clone(), None))).await
}

#[tokio::test]
async fn an_operator_has_no_more_requests_in_flight_than_its_limit() {
    const AT_ONCE: usize = 2;
    let (server, slow) = provider().await;
    let answers = all_ask(&operator(&server, own(AT_ONCE, ANY_RATE)), 6).await;
    assert!(answers.iter().all(Result::is_ok), "each waits its turn");
    let came = slow.came();
    assert_eq!(came.len(), 6);
    for held in came.windows(AT_ONCE + 1) {
        assert!(held[AT_ONCE] - held[0] >= ANSWER - SLACK, "{held:?}");
    }
}

#[tokio::test]
async fn an_operator_sends_no_more_requests_a_second_than_its_limit() {
    const RATE: f64 = 5.0;
    let (server, slow) = provider().await;
    all_ask(&operator(&server, own(100, RATE)), 4).await;
    for apart in slow.came().windows(2) {
        let gap = Duration::from_secs_f64(1.0 / RATE);
        assert!(apart[1] - apart[0] >= gap - SLACK, "{apart:?}");
    }
}

#[tokio::test]
async fn an_operator_does_not_slow_another_on_the_same_address() {
    let (server, _) = provider().await;
    let (busy, other) = (own(1, 1.0), own(1, 1.0));
    let (busy, other) = (operator(&server, busy), operator(&server, other));
    let crowd = tokio::spawn(async move { all_ask(&busy, 3).await });
    tokio::time::sleep(SLACK).await;
    let start = Instant::now();
    ask(other, None).await.unwrap();
    assert!(start.elapsed() < ANSWER * 2, "{:?}", start.elapsed());
    crowd.abort();
}

#[tokio::test]
async fn a_request_with_no_room_before_its_round_ends_fails_and_is_not_sent() {
    let round = Some(ANSWER / 3);
    for limits in [own(1, ANY_RATE), own(100, 1.0)] {
        let (server, slow) = provider().await;
        let operator = operator(&server, limits);
        let first = tokio::spawn(ask(operator.clone(), None));
        tokio::time::sleep(SLACK).await;
        let start = Instant::now();
        let error = ask(operator.clone(), round).await.unwrap_err();
        assert!(matches!(error, LlmError::NoRoom), "{error:?}");
        assert_eq!(error.classify(), (LlmErrorClass::RateLimit, None));
        assert!(start.elapsed() < ANSWER, "{:?}", start.elapsed());
        first.await.unwrap().unwrap();
        assert_eq!(slow.came().len(), 1, "the provider was not asked");
    }
}

#[tokio::test]
async fn a_request_that_gave_up_leaves_its_turn_to_the_next() {
    const RATE: f64 = 2.0;
    let (server, slow) = provider().await;
    let operator = operator(&server, own(100, RATE));
    ask(operator.clone(), None).await.unwrap();
    for _ in 0..5 {
        let round = Some(Duration::from_millis(1));
        ask(operator.clone(), round).await.unwrap_err();
    }
    ask(operator, None).await.unwrap();
    let came = slow.came();
    let gap = Duration::from_secs_f64(1.0 / RATE);
    assert!(came[1] - came[0] < gap * 2, "{came:?}");
}

/// The time a task leaves its phase is the time its requests may wait.
#[tokio::test]
async fn a_seat_waits_for_room_no_longer_than_its_round_has() {
    let (server, slow) = provider().await;
    let operator = operator(&server, own(1, ANY_RATE));
    let first = tokio::spawn(ask(operator.clone(), None));
    tokio::time::sleep(SLACK).await;
    let config = AgentConfig {
        name: "seat".into(),
        model_name: "some/model".into(),
        use_streaming: false,
        ..Default::default()
    };
    let seat = ProposerEvaluatorAgent::new(
        config,
        Box::new(operator),
        Box::new(DefaultPromptSet::new()),
        vec![],
        vec![],
    );
    let context = AgentContext {
        task_description: "Say hi".into(),
        round_number: 1,
        total_rounds: 1,
        phase_budget_remaining_secs: (ANSWER / 3).as_secs_f64(),
        session_id: Some("job".into()),
        ..Default::default()
    };
    let error = seat.propose(&context).await.unwrap_err();
    let cause = error.chain().find_map(|e| e.downcast_ref::<LlmError>());
    assert!(matches!(cause, Some(LlmError::NoRoom)), "{error:#}");
    first.await.unwrap().unwrap();
    assert_eq!(slow.came().len(), 1);
}

/// What a fleet's own provider does: its limit is set on the client, and a
/// request waits for it beyond its round.
#[tokio::test]
async fn a_configured_provider_waits_as_it_always_did() {
    let (server, slow) = provider().await;
    let one = Arc::new(tokio::sync::Semaphore::new(1));
    let model = OpenAICompatibleModel::new(server.uri(), "a-key".into(), None).with_semaphore(one);
    let round = Some(Duration::from_millis(1));
    let (first, second) = tokio::join!(ask(model.clone(), round), ask(model, round));
    first.unwrap();
    second.unwrap();
    assert_eq!(slow.came().len(), 2);
}

/// The clients a program makes for a fleet's entry, one for each seat.
#[tokio::test]
async fn the_clients_of_a_fleet_s_entry_share_its_limit_and_send_the_key_as_its_record_says() {
    let (server, slow) = provider().await;
    let dir = tempfile::tempdir().unwrap();
    let record = "[{name: example, base_url: '{uri}', key: {header: x-example-key}}]";
    std::fs::write(
        dir.path().join("own.yml"),
        record.replace("{uri}", &server.uri()),
    )
    .unwrap();
    let fleet = "{provider_records: own.yml, \
                 providers: {p: {record: example, api_key: a-key, concurrency: 1}}}";
    let mut fleet: AgentFleetConfig = serde_yaml::from_str(fleet).unwrap();
    fleet.fill_from_records(dir.path()).unwrap();
    let factory = OpenAiCompatibleFactory::new("openai", true);
    let seat = || ask(factory.client(&fleet.providers["p"]).unwrap(), None);

    let (first, second) = tokio::join!(seat(), seat());
    first.unwrap();
    second.unwrap();
    let came = slow.came();
    assert!(came[1] - came[0] >= ANSWER - SLACK, "{came:?}");
    for request in server.received_requests().await.unwrap() {
        assert_eq!(request.headers["x-example-key"], "a-key");
        assert!(!request.headers.contains_key("authorization"));
    }
    let unread = ProviderEntry {
        record: Some("example".into()),
        ..Default::default()
    };
    assert!(factory.client(&unread).is_none(), "no other address");
    let nowhere = OpenAiCompatibleFactory::new("ollama", false);
    assert!(nowhere.client(&ProviderEntry::default()).is_none());
}

#[test]
fn an_operator_s_own_limit_wins_over_the_record_s_and_that_over_the_careful_one() {
    let record = |concurrency, qps| ProviderRecord {
        limits: RequestLimits { concurrency, qps },
        ..Default::default()
    };
    let limits = |record: &ProviderRecord, concurrency, qps| {
        let RequestLimits { concurrency, qps } = record.limits_with(&Limits { concurrency, qps });
        (concurrency, qps)
    };
    let RequestLimits { concurrency, qps } = RequestLimits::CAREFUL;
    let careful = (concurrency, qps);
    assert!(concurrency.is_some() && qps.is_some());

    let silent = record(None, None);
    assert_eq!(limits(&silent, None, None), careful);
    assert_eq!(limits(&silent, Some(3), None), (Some(3), qps));
    let stated = record(Some(20), None);
    assert_eq!(limits(&stated, None, None), (Some(20), None));
    assert_eq!(limits(&stated, None, Some(9.0)), (Some(20), Some(9.0)));
    let both = record(Some(20), Some(4.0));
    assert_eq!(limits(&both, Some(30), Some(9.0)), (Some(30), Some(9.0)));
    for none in [0.0, -1.0, f64::NAN, f64::INFINITY] {
        assert_eq!(limits(&both, Some(0), Some(none)), (Some(20), Some(4.0)));
        assert_eq!(limits(&record(Some(0), Some(none)), None, None), careful);
    }
}

#[tokio::test]
async fn limits_out_of_all_measure_stop_no_operator() {
    let (server, _) = provider().await;
    let operator = operator(&server, own(usize::MAX, f64::MIN_POSITIVE));
    ask(operator.clone(), None).await.unwrap();
    for _ in 0..3 {
        let error = ask(operator.clone(), Some(ANSWER)).await.unwrap_err();
        assert!(matches!(error, LlmError::NoRoom), "{error:?}");
    }
}
