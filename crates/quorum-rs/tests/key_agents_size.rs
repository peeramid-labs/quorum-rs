//! How long a key with a thousand models takes to start, and what it holds in
//! memory.

#[path = "support/broker.rs"]
mod broker;
#[path = "support/stand_in.rs"]
mod stand_in;

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use broker::{API, broker};
use futures::StreamExt;
use quorum_rs::address_guard::Guard;
use quorum_rs::agents::{AgentConfig, ProposerEvaluatorAgent};
use quorum_rs::operator_key::{KeyAlgorithms, OperatorKey};
use quorum_rs::operator_list::watch_lists;
use quorum_rs::own_keys::{Limits, Secret};
use quorum_rs::prompts::defaults::DefaultPromptSet;
use quorum_rs::providers::key_agents::{KeyAgents, KeyOf, KeyedProvider};
use quorum_rs::providers::key_check::{Bounds, KeyCheck};
use quorum_rs::workers::OperatorWorker;
use serde_json::json;
use stand_in::{Always, KEY, typed};
use tokio_util::sync::CancellationToken;
use wiremock::matchers::any;
use wiremock::{Mock, MockServer, ResponseTemplate};

const MODELS: usize = 1000;
/// What a seat of a council is told of itself, in bytes.
const PERSONA: usize = 4096;
/// Half as much again as was measured: 27 KB, most of it three copies of the
/// persona and the rest of its configuration.
const BYTES_PER_AGENT: usize = 40 * 1024;
const START: Duration = Duration::from_secs(10);

struct Counting;

static HELD: AtomicUsize = AtomicUsize::new(0);

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        HELD.fetch_add(layout.size(), Ordering::Relaxed);
        unsafe { System.alloc(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        HELD.fetch_sub(layout.size(), Ordering::Relaxed);
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

#[tokio::test]
async fn a_key_with_a_thousand_models_starts_in_seconds_and_holds_little() {
    let Some(broker) = broker().await else {
        return;
    };
    let models: Vec<_> = (0..MODELS)
        .map(|n| {
            json!({"id": format!("vendor-{}/some-model-{n}-instruct", n % 40),
                "context_length": 131_072, "description": "x".repeat(400),
                "pricing": {"prompt": "0.000001", "completion": "0.000002"}})
        })
        .collect();
    let server = MockServer::start().await;
    let list = ResponseTemplate::new(200).set_body_json(json!({"data": models}));
    Mock::given(any()).respond_with(list).mount(&server).await;
    let operator = || OperatorKey::from_secret(&[7; 32], &KeyAlgorithms::default()).unwrap();
    let js = async_nats::jetstream::new(broker.client().await);
    let mut lists = Box::pin(watch_lists(&js, API).await.unwrap());
    drop(models);

    let start = Instant::now();
    let record = typed(server.address().port());
    let guard = Guard {
        allow_http: true,
        allow_loopback: true,
        ..Guard::default()
    };
    let resolver = Arc::new(Always("127.0.0.1"));
    let http = guard.client(START, resolver.clone()).unwrap();
    let check = KeyCheck {
        record: &record,
        key: KEY,
        bounds: Bounds::default(),
        start: &|method, url| http.request(method, url).ok(),
    };
    let offers = check.check().await.unwrap();
    let mut worker = OperatorWorker::connect(operator(), broker.worker_config(), None)
        .await
        .unwrap();
    let before = HELD.load(Ordering::Relaxed);
    let provider = KeyedProvider {
        record: record.clone(),
        key: Secret::new(KEY),
        key_of: KeyOf::Customer,
        limits: Limits::default(),
        guard,
        resolver,
    };
    let template = AgentConfig {
        persona: Some("p".repeat(PERSONA)),
        ..Default::default()
    };
    let keyed = KeyAgents::new(&operator(), provider, template).unwrap();
    let agents = keyed.list(&offers, &[]).agents;
    let left_out = worker.add_each(
        agents,
        |config, model| {
            let prompts = DefaultPromptSet::new();
            let prompts = prompts.with_persona(config.persona.clone().unwrap_or_default());
            let prompts = Box::new(prompts);
            Ok(ProposerEvaluatorAgent::new(
                config,
                model,
                prompts,
                vec![],
                vec![],
            ))
        },
        |worker| worker,
    );
    assert!(left_out.is_empty());
    let held = HELD.load(Ordering::Relaxed) - before;
    let stop = CancellationToken::new();
    let ended = stop.clone();
    let running = tokio::spawn(async move { worker.run(ended).await });
    let list = tokio::time::timeout(START, lists.next()).await.unwrap();
    let list = list.unwrap().unwrap();
    let took = start.elapsed();
    assert_eq!(list.agents.len(), MODELS);
    let size = serde_json::to_vec(&list).unwrap().len();
    println!(
        "{MODELS} agents: {took:?} to the list on the broker, {} bytes held for each, \
         a list of {size} bytes",
        held / MODELS
    );
    assert!(took < START, "{took:?}");
    assert!(held / MODELS < BYTES_PER_AGENT, "{held}");
    stop.cancel();
    running.await.unwrap().unwrap();
}
