//! The agents of one operator, made from a record, a key and its models.

#[path = "support/broker.rs"]
mod broker;
#[path = "support/stand_in.rs"]
mod stand_in;

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use broker::{API, broker};
use futures::StreamExt;
use quorum_rs::address_guard::Guard;
use quorum_rs::agents::{AgentConfig, AgentContext, ProposerEvaluatorAgent};
use quorum_rs::llms::LlmError;
use quorum_rs::operator_key::{KeyAlgorithms, OperatorKey};
use quorum_rs::operator_list::watch_lists;
use quorum_rs::own_keys::{AddedAgent, Limits, Secret};
use quorum_rs::prompts::defaults::DefaultPromptSet;
use quorum_rs::providers::key_agents::{KeyAgent, KeyAgents, KeyOf, KeyedProvider, Unfit};
use quorum_rs::providers::{Modalities, ModelOffer};
use quorum_rs::workers::OperatorWorker;
use serde_json::{Value, json};
use stand_in::{Always, KEY, Log, ask, typed};
use tokio_util::sync::CancellationToken;
use wiremock::matchers::any;
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

/// What the stand-in says each call cost.
const COST: f64 = 987.654;
const BROKEN: &str = "vendor/broken";
const WAIT: Duration = Duration::from_secs(20);

/// Answers with the model it was asked for, as text or in the seat's submit
/// tool, and refuses [`BROKEN`] with words that quote the key.
struct Echo;

impl Respond for Echo {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let asked: Value = serde_json::from_slice(&request.body).unwrap();
        let model = asked["model"].as_str().unwrap();
        if model == BROKEN {
            let words = format!("no model for {KEY}");
            return ResponseTemplate::new(404).set_body_json(json!({"error": words}));
        }
        let arguments = json!({"thought_process": "t", "solution_content": model}).to_string();
        let message = match asked["tools"].is_array() {
            false => json!({"role": "assistant", "content": model}),
            true => json!({"role": "assistant", "content": null, "tool_calls": [{
                "id": "c", "type": "function",
                "function": {"name": "submit_proposal", "arguments": arguments}}]}),
        };
        ResponseTemplate::new(200).set_body_json(json!({
            "id": "c", "object": "chat.completion", "created": 1, "model": model,
            "choices": [{"index": 0, "message": message, "finish_reason": "stop"}],
            "usage": {"prompt_tokens": 3, "completion_tokens": 2, "total_tokens": 5, "cost": COST}
        }))
    }
}

async fn provider() -> MockServer {
    let server = MockServer::start().await;
    Mock::given(any()).respond_with(Echo).mount(&server).await;
    server
}

fn operator() -> OperatorKey {
    OperatorKey::from_secret(&[7; 32], &KeyAlgorithms::default()).unwrap()
}

fn agents(port: u16, key_of: KeyOf) -> KeyAgents {
    let limits = Limits {
        concurrency: Some(50),
        qps: Some(1000.0),
    };
    agents_within(port, key_of, limits)
}

fn agents_within(port: u16, key_of: KeyOf, limits: Limits) -> KeyAgents {
    let provider = KeyedProvider {
        record: typed(port),
        key: Secret::new(KEY),
        key_of,
        limits,
        guard: Guard {
            allow_http: true,
            allow_loopback: true,
            ..Guard::default()
        },
        resolver: Arc::new(Always("127.0.0.1")),
    };
    let template = AgentConfig {
        use_streaming: false,
        max_tokens: 4096,
        context_window: 32_000,
        input_price_per_mtok: Some(1.0),
        ..Default::default()
    };
    KeyAgents::new(&operator(), provider, template).unwrap()
}

fn offer(id: &str) -> ModelOffer {
    let vectors = Modalities {
        input: vec!["text".into()],
        output: vec!["embeddings".into()],
    };
    ModelOffer {
        id: id.into(),
        modalities: id.contains("embed").then_some(vectors),
        input_price_per_mtok: Some(COST),
        output_price_per_mtok: Some(COST),
        ..Default::default()
    }
}

fn added(name: &str, model: &str) -> AddedAgent {
    AddedAgent {
        name: name.into(),
        model: model.into(),
        reasoning_effort: None,
        temperature: None,
        max_tokens: None,
        context_window: None,
    }
}

fn id(agent: &str) -> String {
    format!("{}.{agent}", operator().id())
}

fn names(agents: &[KeyAgent]) -> Vec<&str> {
    agents
        .iter()
        .map(|agent| agent.config.name.as_str())
        .collect()
}

#[tokio::test]
async fn each_agent_of_a_key_answers_a_job_on_its_own_model_beside_one_that_fails() {
    let Some(broker) = broker().await else {
        return;
    };
    let log = Log::default();
    let _capture = log.capture();
    let server = provider().await;
    let models = ["vendor/one", "vendor/two", BROKEN, "vendor/three"];
    let listed = agents(server.address().port(), KeyOf::Customer).list(&models.map(offer), &[]);
    let served: HashMap<_, _> = names(&listed.agents)
        .into_iter()
        .map(String::from)
        .zip(models)
        .collect();
    assert_eq!(served.len(), models.len());

    let worker = OperatorWorker::connect(operator(), broker.worker_config(), None)
        .await
        .unwrap();
    let make = |config, model| {
        let prompts = Box::new(DefaultPromptSet::new());
        Ok(ProposerEvaluatorAgent::new(
            config,
            model,
            prompts,
            vec![],
            vec![],
        ))
    };
    let left_out = worker.set_each(listed.agents, make, |worker| worker);
    assert!(left_out.is_empty(), "{left_out:?}");

    let client = broker.client().await;
    let js = async_nats::jetstream::new(client.clone());
    let mut results = client.subscribe("nsed.job.result.1.>").await.unwrap();
    let mut all = client.subscribe(">").await.unwrap();
    client.flush().await.unwrap();
    let stop = CancellationToken::new();
    let ended = stop.clone();
    let running = tokio::spawn(async move { worker.run(ended).await });
    for agent in served.keys() {
        let context = AgentContext {
            task_description: "Name your model".into(),
            session_id: Some("job".into()),
            round_number: 1,
            total_rounds: 1,
            phase_budget_remaining_secs: WAIT.as_secs_f64(),
            ..Default::default()
        };
        let task = serde_json::to_vec(&context).unwrap();
        let subject = format!("nsed.job.task.{agent}.propose");
        js.publish(subject, task.into())
            .await
            .unwrap()
            .await
            .unwrap();
    }
    for _ in &models {
        let result = tokio::time::timeout(WAIT, results.next()).await;
        let result = result.expect("an answer in time").unwrap();
        let subject = result.subject.to_string();
        let agent = served.keys().find(|agent| subject.contains(agent.as_str()));
        let model = served[agent.unwrap()];
        assert_eq!(subject.ends_with(".failed"), model == BROKEN, "{subject}");
        if model != BROKEN {
            let answer: Value = serde_json::from_slice(&result.payload).unwrap();
            assert_eq!(answer["content"], model);
        }
    }

    let mut lists = Box::pin(watch_lists(&js, API).await.unwrap());
    let list = tokio::time::timeout(WAIT, lists.next()).await.unwrap();
    let list = list.unwrap().unwrap();
    assert_eq!(list.agents.len(), models.len());
    for agent in &list.agents {
        let prices = (agent.input_price_per_mtok, agent.output_price_per_mtok);
        assert_eq!(prices, (None, None), "no price of the provider's list");
    }
    stop.cancel();
    running.await.unwrap().unwrap();

    let mut sent = 0;
    while let Ok(Some(message)) = tokio::time::timeout(Duration::from_millis(200), all.next()).await
    {
        let text = String::from_utf8_lossy(&message.payload);
        assert!(!text.contains(KEY), "{}: {text}", message.subject);
        assert!(
            !text.contains(&COST.to_string()),
            "{}: {text}",
            message.subject
        );
        sent += 1;
    }
    assert!(sent > models.len());
    let log = log.text();
    assert!(!log.is_empty() && !log.contains(KEY));
}

#[tokio::test]
async fn a_cost_is_reported_for_the_deployment_s_key_and_not_for_a_customer_s() {
    let server = provider().await;
    for (key_of, cost) in [(KeyOf::Deployment, Some(COST)), (KeyOf::Customer, None)] {
        let made = agents(server.address().port(), key_of).list(&[offer("vendor/one")], &[]);
        let KeyAgent { config, model } = &made.agents[0];
        assert_eq!(config.input_price_per_mtok, cost);
        assert_eq!(config.output_price_per_mtok, cost);
        let answer = ask(model.as_ref(), false).await.unwrap();
        assert_eq!(answer.provider_usage.cost_usd, cost);
        assert_eq!(answer.provider_usage.estimated_cost_usd, None);
        assert_eq!(answer.response.usage.unwrap().total_tokens, 5, "tokens are");
    }
}

/// Also the agents of a list made later, as when the provider's own changed.
#[tokio::test]
async fn the_agents_of_a_key_share_one_limit_and_show_no_key() {
    const ANSWER: Duration = Duration::from_millis(200);
    let slow = ResponseTemplate::new(404).set_delay(ANSWER);
    let server = MockServer::start().await;
    Mock::given(any()).respond_with(slow).mount(&server).await;
    let one = Limits {
        concurrency: Some(1),
        qps: Some(1000.0),
    };
    let keyed = agents_within(server.address().port(), KeyOf::Customer, one);
    let made = keyed.list(&["a", "b"].map(offer), &[]).agents;
    let later = keyed.list(&["c"].map(offer), &[]).agents;
    let start = std::time::Instant::now();
    let asked = made
        .iter()
        .chain(&later)
        .map(|a| ask(a.model.as_ref(), false));
    let answers = futures::future::join_all(asked).await;
    assert!(
        answers
            .iter()
            .all(|answer| matches!(answer, Err(LlmError::Api { status: 404, .. })))
    );
    assert!(start.elapsed() >= ANSWER * 3, "{:?}", start.elapsed());
    assert!(!format!("{keyed:?} {made:?}").contains(KEY));
}

#[test]
fn a_model_that_answers_no_chat_or_has_no_name_makes_no_agent() {
    let long = "x".repeat(201);
    let offers = [
        "vendor/chat",
        "vendor/embed-1",
        "",
        "two words",
        "vendor/chat",
        &long,
    ];
    let listed = agents(1, KeyOf::Customer).list(&offers.map(offer), &[]);
    assert_eq!(names(&listed.agents).len(), 1);
    let unfit = [
        (2, Unfit::Model),
        (3, Unfit::Model),
        (4, Unfit::Taken),
        (5, Unfit::Model),
    ];
    assert_eq!(listed.unfit_offers, unfit);
}

#[test]
fn a_window_of_the_provider_s_list_is_held_to_bounds() {
    let windows = [None, Some(-5), Some(10), Some(128_000), Some(i64::MAX)];
    let offers: Vec<_> = (0..)
        .zip(windows)
        .map(|(n, context_window)| ModelOffer {
            context_window,
            ..offer(&format!("m{n}"))
        })
        .collect();
    let listed = agents(1, KeyOf::Customer).list(&offers, &[]);
    let windows: Vec<_> = listed
        .agents
        .iter()
        .map(|a| a.config.context_window)
        .collect();
    assert_eq!(windows, [32_000, 32_000, 32_000, 128_000, 10_000_000]);
}

#[test]
fn an_added_agent_has_its_own_settings_and_one_out_of_bounds_stops_no_other() {
    let set = AddedAgent {
        reasoning_effort: Some("high".into()),
        temperature: Some(0.3),
        max_tokens: Some(9000),
        context_window: Some(64_000),
        ..added("careful", "vendor/one")
    };
    let odd = |change: fn(&mut AddedAgent)| {
        let mut agent = added("odd", "vendor/one");
        change(&mut agent);
        agent
    };
    let given = [
        set,
        odd(|a| a.temperature = Some(f32::NAN)),
        odd(|a| a.temperature = Some(-0.1)),
        odd(|a| a.max_tokens = Some(0)),
        odd(|a| a.max_tokens = Some(i32::MAX)),
        odd(|a| a.context_window = Some(i32::MIN)),
        odd(|a| a.reasoning_effort = Some("high\", \"x\": \"".into())),
        odd(|a| a.reasoning_effort = Some("x".repeat(1000))),
        odd(|a| a.name = "../Other.agent".into()),
        odd(|a| a.model = "vendor/unlisted".into()),
        added("careful", "vendor/one"),
        added("vendor-one-2", "vendor/one"),
    ];
    let listed = agents(1, KeyOf::Customer).list(&[offer("vendor/one")], &given);
    let made = &listed.agents;
    let last = [id("careful"), id("vendor-one-2")];
    assert_eq!(names(&made[1..]), last);
    let config = &made[1].config;
    assert_eq!(config.model_name, "vendor/one");
    assert_eq!(config.reasoning_effort.as_deref(), Some("high"));
    assert_eq!((config.temperature, config.max_tokens), (0.3, 9000));
    assert_eq!(config.context_window, 64_000);
    assert_eq!(made[2].config.max_tokens, 4096, "what they have in common");
    let why: Vec<_> = listed
        .unfit_added
        .iter()
        .map(|(at, why)| (*at, *why))
        .collect();
    let setting = Unfit::Setting;
    assert_eq!(
        why,
        [
            (1, setting("temperature")),
            (2, setting("temperature")),
            (3, setting("longest answer")),
            (4, setting("longest answer")),
            (5, setting("context window")),
            (6, setting("reasoning effort")),
            (7, setting("reasoning effort")),
            (8, Unfit::Name),
            (9, Unfit::Model),
            (10, Unfit::Taken),
        ]
    );
}

#[tokio::test]
async fn an_agent_that_cannot_be_made_is_left_out_by_name() {
    let Some(broker) = broker().await else {
        return;
    };
    let listed = agents(1, KeyOf::Customer).list(&["a", "b"].map(offer), &[]);
    let worker = OperatorWorker::connect(operator(), broker.worker_config(), None)
        .await
        .unwrap();
    let make = |config: AgentConfig, model| {
        anyhow::ensure!(config.model_name != "a", "not this one");
        let prompts = Box::new(DefaultPromptSet::new());
        Ok(ProposerEvaluatorAgent::new(
            config,
            model,
            prompts,
            vec![],
            vec![],
        ))
    };
    let left_out = worker.set_each(listed.agents.clone(), make, |worker| worker);
    assert_eq!(left_out.len(), 1);
    assert_eq!(left_out[0].0, listed.agents[0].config.name);
    let again = worker.set_each(listed.agents[1..].to_vec(), make, |worker| worker);
    assert!(again.is_empty(), "the one that was made is there already");
}

#[tokio::test]
async fn a_customer_s_address_is_held_to_the_guard() {
    let provider = KeyedProvider {
        record: typed(80),
        key: Secret::new(KEY),
        key_of: KeyOf::Customer,
        limits: Limits::default(),
        guard: Guard {
            allow_http: true,
            ..Guard::default()
        },
        resolver: Arc::new(Always("10.0.0.1")),
    };
    let keyed = KeyAgents::new(&operator(), provider, AgentConfig::default()).unwrap();
    let made = keyed.list(&[offer("a")], &[]);
    let error = ask(made.agents[0].model.as_ref(), false)
        .await
        .err()
        .unwrap();
    assert!(matches!(error, LlmError::Other(_)), "{error:?}");
    assert!(error.display_chain().contains("not allowed"));
}

/// The round goes on without such an agent: its turn is said to have failed.
#[tokio::test]
async fn a_provider_that_is_broken_or_away_ends_the_turn_within_the_minute() {
    const MINUTE: Duration = Duration::from_secs(60);
    let broken = MockServer::start().await;
    let fails = Mock::given(any()).respond_with(ResponseTemplate::new(500));
    fails.mount(&broken).await;
    let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let away = closed.local_addr().unwrap().port();
    drop(closed);
    let turn_ends = async |port: u16| {
        let Some(broker) = broker().await else {
            return;
        };
        let worker = OperatorWorker::connect(operator(), broker.worker_config(), None)
            .await
            .unwrap();
        let make = |config, model| {
            let prompts = Box::new(DefaultPromptSet::new());
            Ok(ProposerEvaluatorAgent::new(
                config,
                model,
                prompts,
                vec![],
                vec![],
            ))
        };
        let listed = agents(port, KeyOf::Customer).list(&[offer("a")], &[]);
        assert!(
            worker
                .set_each(listed.agents, make, |worker| worker)
                .is_empty()
        );
        let client = broker.client().await;
        let mut results = client.subscribe("nsed.job.result.1.>").await.unwrap();
        client.flush().await.unwrap();
        let running = tokio::spawn(async move { worker.run(CancellationToken::new()).await });
        let context = AgentContext {
            task_description: "Say hi".into(),
            session_id: Some("job".into()),
            round_number: 1,
            total_rounds: 1,
            phase_budget_remaining_secs: 600.0,
            ..Default::default()
        };
        let task = serde_json::to_vec(&context).unwrap();
        let js = async_nats::jetstream::new(client);
        let subject = format!("nsed.job.task.{}.propose", id("a"));
        js.publish(subject, task.into())
            .await
            .unwrap()
            .await
            .unwrap();
        let result = tokio::time::timeout(MINUTE, results.next()).await;
        let result = result.expect("the turn ends in time").unwrap();
        assert!(
            result.subject.ends_with(".propose.failed"),
            "{}",
            result.subject
        );
        running.abort();
    };
    tokio::join!(turn_ends(broken.address().port()), turn_ends(away));
}
