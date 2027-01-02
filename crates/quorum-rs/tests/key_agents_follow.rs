//! The agents of a key follow the models its provider lists.

#[path = "support/broker.rs"]
mod broker;
#[path = "support/stand_in.rs"]
mod stand_in;

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use broker::{API, Broker, broker};
use futures::{Stream, StreamExt};
use quorum_rs::address_guard::Guard;
use quorum_rs::agents::{AgentConfig, ProposerEvaluatorAgent};
use quorum_rs::llms::AiModel;
use quorum_rs::operator_key::{KeyAlgorithms, OperatorKey};
use quorum_rs::operator_list::{ListError, OperatorList, watch_lists};
use quorum_rs::own_keys::{AddedAgent, Limits, Secret};
use quorum_rs::prompts::defaults::DefaultPromptSet;
use quorum_rs::providers::ModelOffer;
use quorum_rs::providers::key_agents::{
    KeyAgents, KeyOf, KeyedProvider, MAX_ADDED, MAX_MODELS, Unfit,
};
use quorum_rs::workers::OperatorWorker;
use serde_json::{Value, json};
use stand_in::{Always, KEY, Log, typed};
use tokio_util::sync::CancellationToken;
use wiremock::matchers::any;
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

const EVERY: Duration = Duration::from_millis(200);
const WAIT: Duration = Duration::from_secs(20);

/// A provider whose list a test changes; it notes when each request came and
/// what for.
#[derive(Clone)]
struct Provider {
    list: Arc<Mutex<(u16, Value)>>,
    asked: Arc<Mutex<Vec<(Instant, String)>>>,
}

impl Respond for Provider {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let what = format!("{} {}", request.method, request.url.path());
        self.asked.lock().unwrap().push((Instant::now(), what));
        let (status, list) = self.list.lock().unwrap().clone();
        ResponseTemplate::new(status).set_body_json(list)
    }
}

fn listed(id: &str) -> Value {
    match id.contains("embedding") {
        true => json!({"id": id, "architecture": {"modality": "text->embeddings"}}),
        false => json!({"id": id}),
    }
}

impl Provider {
    async fn start(models: &[&str]) -> (Self, MockServer) {
        let provider = Self {
            list: Arc::new(Mutex::new((200, Value::Null))),
            asked: Arc::default(),
        };
        provider.lists(models);
        let server = MockServer::start().await;
        let answers = Mock::given(any()).respond_with(provider.clone());
        answers.mount(&server).await;
        (provider, server)
    }

    fn lists(&self, models: &[&str]) {
        let models: Vec<_> = models.iter().map(|id| listed(id)).collect();
        *self.list.lock().unwrap() = (200, json!({"data": models}));
    }

    fn answers(&self, status: u16, body: Value) {
        *self.list.lock().unwrap() = (status, body);
    }

    fn readings(&self) -> usize {
        self.asked.lock().unwrap().len()
    }

    async fn reaches(&self, readings: usize) {
        let start = Instant::now();
        while self.readings() < readings {
            assert!(start.elapsed() < WAIT, "the list is not read");
            tokio::time::sleep(EVERY / 20).await;
        }
    }

    /// Waits until the list was read `times` more, and one more has begun, so
    /// what the last of them said was taken.
    async fn is_read(&self, times: usize) {
        let until = self.readings() + times + 1;
        self.reaches(until).await;
    }
}

fn operator(secret: u8) -> OperatorKey {
    OperatorKey::from_secret(&[secret; 32], &KeyAlgorithms::default()).unwrap()
}

fn keyed(operator: &OperatorKey, server: &MockServer) -> KeyAgents {
    let provider = KeyedProvider {
        record: typed(server.address().port()),
        key: Secret::new(KEY),
        key_of: KeyOf::Customer,
        limits: Limits::default(),
        guard: Guard {
            allow_http: true,
            allow_loopback: true,
            ..Guard::default()
        },
        resolver: Arc::new(Always("127.0.0.1")),
    };
    KeyAgents::new(operator, provider, AgentConfig::default())
        .unwrap()
        .with_list_interval(EVERY)
}

fn make(config: AgentConfig, model: Box<dyn AiModel>) -> anyhow::Result<ProposerEvaluatorAgent> {
    let prompts = Box::new(DefaultPromptSet::new());
    Ok(ProposerEvaluatorAgent::new(
        config,
        model,
        prompts,
        vec![],
        vec![],
    ))
}

fn added(name: &str, model: &str) -> AddedAgent {
    AddedAgent {
        name: name.into(),
        model: model.into(),
        reasoning_effort: None,
        temperature: Some(0.1),
        max_tokens: None,
        context_window: None,
    }
}

type Lists = std::pin::Pin<Box<dyn Stream<Item = Result<OperatorList, ListError>>>>;

/// Runs the operator of a key and follows the provider's list.
async fn run(broker: &Broker, server: &MockServer, added: Vec<AddedAgent>) -> Lists {
    let js = async_nats::jetstream::new(broker.client().await);
    let lists = Box::pin(watch_lists(&js, API).await.unwrap());
    let operator = operator(7);
    let keyed = keyed(&operator, server);
    let worker = OperatorWorker::connect(operator, broker.worker_config(), None)
        .await
        .unwrap();
    let offers = keyed.offers().await.unwrap();
    let agents = keyed.list(&offers, &added).agents;
    assert!(worker.set_each(agents, make, |worker| worker).is_empty());
    tokio::spawn(async move {
        tokio::select! {
            ended = worker.run(CancellationToken::new()) => ended.unwrap(),
            never = keyed.follow(offers, &added, |agents| {
                assert!(worker.set_each(agents, make, |worker| worker).is_empty());
            }) => match never {},
        }
    });
    lists
}

async fn next(lists: &mut Lists) -> Vec<String> {
    let list = tokio::time::timeout(WAIT, lists.next()).await;
    let list = list.expect("a list in time").unwrap().unwrap();
    list.agents
        .into_iter()
        .map(|agent| agent.agent_id)
        .collect()
}

async fn none(lists: &mut Lists) {
    let list = tokio::time::timeout(Duration::from_millis(50), lists.next()).await;
    assert!(list.is_err(), "no list went out");
}

#[tokio::test]
async fn a_model_that_appears_is_an_agent_and_one_that_is_gone_twice_is_not() {
    let Some(broker) = broker().await else {
        return;
    };
    let log = Log::default();
    let _capture = log.capture();
    let (provider, server) = Provider::start(&["a", "b"]).await;
    let mut lists = run(&broker, &server, vec![added("careful", "a")]).await;
    assert_eq!(next(&mut lists).await, ["a", "b", "careful"]);

    provider.lists(&["a", "b", "c", "text-embedding-3"]);
    assert_eq!(next(&mut lists).await, ["a", "b", "c", "careful"]);

    provider.lists(&["b", "c"]);
    assert_eq!(
        next(&mut lists).await,
        ["b", "c"],
        "nor the one added on it"
    );

    provider.lists(&["b", "a", "c"]);
    assert_eq!(next(&mut lists).await, ["a", "b", "c", "careful"]);

    let asked = provider.asked.lock().unwrap().clone();
    assert!(
        asked.iter().all(|(_, what)| what == "GET /models"),
        "{asked:?}"
    );
    assert!(!log.text().contains(KEY));
}

#[tokio::test]
async fn a_model_missing_from_one_list_stays() {
    let Some(broker) = broker().await else {
        return;
    };
    let (provider, server) = Provider::start(&["a", "b"]).await;
    let mut lists = run(&broker, &server, vec![]).await;
    next(&mut lists).await;
    for _ in 0..3 {
        provider.is_read(1).await;
        let before = provider.readings();
        provider.lists(&["a"]);
        provider.reaches(before + 1).await;
        provider.lists(&["a", "b"]);
    }
    provider.is_read(1).await;
    none(&mut lists).await;
}

#[tokio::test]
async fn a_list_that_is_empty_or_cannot_be_read_takes_no_agent_away() {
    let Some(broker) = broker().await else {
        return;
    };
    let (provider, server) = Provider::start(&["a", "b"]).await;
    let mut lists = run(&broker, &server, vec![]).await;
    next(&mut lists).await;
    for (status, body) in [
        (200, json!({"data": []})),
        (200, json!({"data": [listed("text-embedding-3")]})),
        (200, json!({"error": "maintenance"})),
        (500, Value::Null),
        (401, Value::Null),
    ] {
        provider.answers(status, body);
        provider.is_read(3).await;
        none(&mut lists).await;
    }
    provider.lists(&["a", "b", "c"]);
    assert_eq!(
        next(&mut lists).await,
        ["a", "b", "c"],
        "it goes on reading"
    );
}

#[tokio::test]
async fn a_list_that_grows_without_measure_is_cut_and_displaces_no_agent() {
    let Some(broker) = broker().await else {
        return;
    };
    let (provider, server) = Provider::start(&["zz-mine"]).await;
    let mut lists = run(&broker, &server, vec![]).await;
    next(&mut lists).await;
    let many: Vec<_> = (0..MAX_MODELS * 10).map(|n| format!("m{n}")).collect();
    let mut many: Vec<_> = many.iter().map(String::as_str).collect();
    many.push("zz-mine");
    provider.lists(&many);
    let names = next(&mut lists).await;
    assert_eq!(names.len(), MAX_MODELS);
    assert!(names.contains(&"zz-mine".to_string()));

    let offers: Vec<_> = many
        .iter()
        .map(|id| ModelOffer {
            id: id.to_string(),
            ..Default::default()
        })
        .collect();
    let listed = keyed(&operator(7), &server).list(&offers, &[]);
    assert_eq!(listed.agents.len(), MAX_MODELS, "nor at the start");
    assert_eq!(listed.unfit_offers[0], (MAX_MODELS, Unfit::TooMany));
}

#[tokio::test]
async fn an_added_agent_runs_on_a_model_beyond_the_bound() {
    let Some(broker) = broker().await else {
        return;
    };
    let ids: Vec<_> = (0..MAX_MODELS + 10).map(|n| format!("m{n:04}")).collect();
    let ids: Vec<_> = ids.iter().map(String::as_str).collect();
    let (last, before) = (ids[ids.len() - 1], ids[ids.len() - 2]);
    let (provider, server) = Provider::start(&ids[..ids.len() - 1]).await;
    let picked = vec![added("first", before), added("second", last)];

    let mut lists = run(&broker, &server, picked.clone()).await;
    let names = next(&mut lists).await;
    assert_eq!(names.len(), MAX_MODELS + 1);
    assert!(names.contains(&"first".into()));
    assert!(
        !names.contains(&before.to_string()),
        "it has no agent by itself"
    );
    provider.lists(&ids);
    let names = next(&mut lists).await;
    assert_eq!(names.len(), MAX_MODELS + 2);
    assert!(names.contains(&"first".into()) && names.contains(&"second".into()));

    let many: Vec<_> = (0..=MAX_ADDED)
        .map(|n| added(&format!("a{n}"), "m"))
        .collect();
    let offer = ModelOffer {
        id: "m".into(),
        ..Default::default()
    };
    let listed = keyed(&operator(7), &server).list(&[offer], &many);
    assert_eq!(listed.agents.len(), 1 + MAX_ADDED);
    assert_eq!(listed.unfit_added, [(MAX_ADDED, Unfit::TooMany)]);
}

#[tokio::test]
async fn operators_that_start_together_read_their_lists_apart() {
    const OPERATORS: u8 = 8;
    let every = Duration::from_secs(2);
    let (provider, server) = Provider::start(&["a"]).await;
    let mut following = tokio::task::JoinSet::new();
    let start = Instant::now();
    for secret in 0..OPERATORS {
        let keyed = keyed(&operator(secret), &server).with_list_interval(every);
        following.spawn(async move { keyed.follow(vec![], &[], |_| {}).await });
    }
    tokio::time::sleep(every).await;
    let asked = provider.asked.lock().unwrap().clone();
    let mut first: Vec<_> = asked.iter().map(|(at, _)| *at - start).collect();
    first.truncate(OPERATORS.into());
    assert_eq!(
        first.len(),
        usize::from(OPERATORS),
        "each within one interval"
    );
    let spread = first[first.len() - 1] - first[0];
    assert!(spread > every / 3, "{first:?}");
}

#[tokio::test]
async fn a_list_is_set_right_each_time_it_is_read() {
    let (_, server) = Provider::start(&["a", "silent-embedder"]).await;
    let known = "silent-embedder: text->embeddings".parse().unwrap();
    let keyed = keyed(&operator(7), &server).with_known_models(known);
    for _ in 0..2 {
        let offers = keyed.offers().await.unwrap();
        let chat: Vec<_> = offers.iter().filter(|offer| offer.answers_chat()).collect();
        assert_eq!(chat.len(), 1);
        assert_eq!(chat[0].id, "a");
    }
}

#[tokio::test]
async fn the_day_a_model_retires_is_read_in_each_form() {
    let (provider, server) = Provider::start(&[]).await;
    let forms = [
        ("a", "retires", json!(1_798_761_600)),
        ("b", "retires_at", json!("2027-01-01T00:00:00Z")),
        ("c", "retires_at", json!(1_798_761_600)),
        ("d", "expiration_date", json!("2027-01-01")),
        ("e", "shutdown_date", json!("2027-01-01")),
        ("f", "retires", json!(0)),
        ("g", "retires", json!(i64::MAX)),
        ("h", "retires", json!("soon")),
    ];
    let models = forms.iter().map(|(id, field, date)| {
        let mut model = json!({"id": id});
        model[field] = date.clone();
        model
    });
    provider.answers(200, json!({"data": models.collect::<Vec<_>>()}));
    let offers = keyed(&operator(7), &server).offers().await.unwrap();
    let stated: Vec<_> = offers
        .iter()
        .filter_map(|offer| Some((offer.id.as_str(), offer.retires_on?.to_string())))
        .collect();
    let day = "2027-01-01".to_string();
    assert_eq!(
        stated,
        ["a", "b", "c", "d", "e"].map(|id| (id, day.clone()))
    );
}
