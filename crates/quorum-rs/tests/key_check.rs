//! A key is checked and its models are listed as its provider's record says.
//! Every provider is a local stand-in.

use std::sync::Arc;
use std::time::Duration;

use quorum_rs::address_guard::{Guard, SystemResolver};
use quorum_rs::providers::key_check::{Bounds, KeyCheck, KeyFault};
use quorum_rs::providers::records::{KeyHeader, Pages, ProviderRecord};
use quorum_rs::providers::{Availability, ModelAvailability, ModelOffer};
use reqwest::{Client, Method, RequestBuilder};
use serde_json::{Value, json};
use wiremock::matchers::{header, method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

const KEY: &str = "sk-a-persons-key";

fn client() -> Client {
    let builder = Client::builder().redirect(reqwest::redirect::Policy::none());
    builder.build().unwrap()
}

/// The plain record of the stand-in.
fn plain(provider: &MockServer) -> ProviderRecord {
    ProviderRecord::custom(&provider.uri())
}

/// A made-up provider with a key header and a fixed header of its own, whose
/// list comes in pages.
fn paged(provider: &MockServer) -> ProviderRecord {
    let mut record = plain(provider);
    record.key = KeyHeader {
        header: "x-example-key".into(),
        scheme: None,
    };
    let fixed = ("example-version".into(), "1".into());
    record.headers = [fixed].into();
    record.models.pages = Pages::AfterId;
    record
}

async fn check_within(
    record: &ProviderRecord,
    key: &str,
    bounds: Bounds,
) -> Result<Vec<ModelOffer>, KeyFault> {
    let http = client();
    let start = |method: Method, url: &str| Some(http.request(method, url));
    let check = KeyCheck {
        record,
        key,
        bounds,
        start: &start,
    };
    check.check().await
}

async fn check(record: &ProviderRecord) -> Result<Vec<ModelOffer>, KeyFault> {
    check_within(record, KEY, Bounds::default()).await
}

fn ids(models: &[ModelOffer]) -> Vec<&str> {
    models.iter().map(|m| m.id.as_str()).collect()
}

async fn answers(provider: &MockServer, at: &str, answer: ResponseTemplate) {
    let asked = Mock::given(method("GET")).and(path(at));
    asked.respond_with(answer).mount(provider).await;
}

fn list(entries: Value) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(json!({ "data": entries }))
}

#[tokio::test]
async fn a_working_key_lists_its_models_by_id_with_their_facts() {
    let provider = MockServer::start().await;
    let entries = json!([
        {"id": "b/flat", "context_window": 32000, "input_price": 0.000001, "output_price": 0.000002},
        {"id": "a/nested", "context_length": 128000,
         "pricing": {"prompt": "0.000003", "completion": "0.000015"}},
        {"id": "c/served", "top_provider": {"context_length": 8000}, "pricing": {"prompt": "-1"}},
    ]);
    Mock::given(path("/models"))
        .and(header("authorization", format!("Bearer {KEY}")))
        .respond_with(list(entries))
        .mount(&provider)
        .await;
    let models = check(&plain(&provider)).await.unwrap();
    assert_eq!(ids(&models), ["a/nested", "b/flat", "c/served"]);
    assert_eq!(models[0].context_window, Some(128_000));
    assert_eq!(models[0].input_price_per_mtok, Some(3.0));
    assert_eq!(models[0].output_price_per_mtok, Some(15.0));
    assert_eq!(models[1].context_window, Some(32_000));
    assert_eq!(models[1].input_price_per_mtok, Some(1.0));
    assert_eq!(models[2].context_window, Some(8_000));
    assert_eq!(models[2].input_price_per_mtok, None);
    let there = |m: &ModelOffer| m.availability == Availability::Available;
    assert!(models.iter().all(there));
}

#[tokio::test]
async fn a_key_goes_in_the_header_its_record_names_through_every_page() {
    let provider = MockServer::start().await;
    let page = |id: &str, more: bool| {
        ResponseTemplate::new(200).set_body_json(json!({
            "data": [{"type": "model", "id": id, "max_input_tokens": 200_000}],
            "has_more": more, "first_id": id, "last_id": id}))
    };
    let asked = || {
        Mock::given(path("/models"))
            .and(header("x-example-key", KEY))
            .and(header("example-version", "1"))
            .and(query_param("limit", "1000"))
    };
    let second = asked().and(query_param("after_id", "model-b"));
    let second = second.respond_with(page("model-a", false));
    second.with_priority(1).mount(&provider).await;
    let first = asked().respond_with(page("model-b", true));
    first.with_priority(2).mount(&provider).await;

    let models = check(&paged(&provider)).await.unwrap();
    assert_eq!(ids(&models), ["model-a", "model-b"]);
    assert_eq!(models[0].context_window, Some(200_000));
    let asked = provider.received_requests().await.unwrap();
    assert_eq!(asked.len(), 2, "two pages");
    let bearer = |r: &wiremock::Request| r.headers.contains_key("authorization");
    assert!(!asked.iter().any(bearer), "one key header");
}

#[tokio::test]
async fn each_refusal_is_told_apart_and_none_quotes_the_provider() {
    for (status, fault) in [
        (401, KeyFault::Refused),
        (403, KeyFault::Refused),
        (402, KeyFault::OutOfCredit),
        (429, KeyFault::Limited),
        (500, KeyFault::Unreachable),
        (404, KeyFault::Unreachable),
    ] {
        let provider = MockServer::start().await;
        let quoting = ResponseTemplate::new(status).set_body_string(format!("bad key {KEY}"));
        answers(&provider, "/models", quoting).await;
        let told = check(&plain(&provider)).await.unwrap_err();
        assert_eq!(told, fault, "{status}");
        assert!(!format!("{told} {told:?}").contains(KEY), "{status}");
    }
}

#[tokio::test]
async fn a_key_no_request_can_carry_is_refused_unasked() {
    let provider = MockServer::start().await;
    answers(&provider, "/models", list(json!([{"id": "m"}]))).await;
    for key in ["", "  ", "two\nlines", "nul\0"] {
        let told = check_within(&plain(&provider), key, Bounds::default()).await;
        assert_eq!(told.unwrap_err(), KeyFault::Refused, "{key:?}");
    }
    assert!(provider.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn an_answer_that_is_no_list_says_nothing_of_the_key() {
    for body in ["not json", r#"{"models": []}"#, r#"{"data": {}}"#] {
        let provider = MockServer::start().await;
        let answer = ResponseTemplate::new(200).set_body_string(body);
        answers(&provider, "/models", answer).await;
        let told = check(&plain(&provider)).await;
        assert_eq!(told.unwrap_err(), KeyFault::Unreachable, "{body}");
    }
    // Port 1 refuses at once.
    let nobody = ProviderRecord::custom("http://127.0.0.1:1");
    assert_eq!(check(&nobody).await.unwrap_err(), KeyFault::Unreachable);
}

#[tokio::test]
async fn model_ids_that_are_no_ids_are_left_out() {
    let provider = MockServer::start().await;
    let entries = json!([{"id": "line\nbreak"}, {"id": "nul\u{0}id"}, {"id": "a b"}, {"id": ""},
        {"id": "m".repeat(201)}, {"id": 42}, {"no": "id"}, {"id": "good", "context_length": "8"}]);
    answers(&provider, "/models", list(entries)).await;
    let models = check(&plain(&provider)).await.unwrap();
    assert_eq!(ids(&models), ["good"]);
    assert_eq!(models[0].context_window, None);
}

/// A made-up gateway that lists its models to anyone and checks a key at
/// `/key`.
#[tokio::test]
async fn an_open_list_does_not_pass_a_key_its_checking_call_refuses() {
    let provider = MockServer::start().await;
    answers(&provider, "/models", list(json!([{"id": "m"}]))).await;
    let good = Mock::given(path("/key")).and(header("authorization", format!("Bearer {KEY}")));
    let good = good.respond_with(ResponseTemplate::new(200));
    good.with_priority(1).mount(&provider).await;
    answers(&provider, "/key", ResponseTemplate::new(401)).await;
    let mut gateway = plain(&provider);
    gateway.key_check = Some("/key".into());
    assert_eq!(ids(&check(&gateway).await.unwrap()), ["m"]);
    let told = check_within(&gateway, "sk-bad", Bounds::default()).await;
    assert_eq!(told.unwrap_err(), KeyFault::Refused);
}

#[tokio::test]
async fn a_redirect_is_not_followed() {
    let provider = MockServer::start().await;
    let away = format!("{}/away", provider.uri());
    let redirect = ResponseTemplate::new(302).insert_header("location", away.as_str());
    answers(&provider, "/models", redirect).await;
    let told = check(&plain(&provider)).await;
    assert_eq!(told.unwrap_err(), KeyFault::Unreachable);
    assert_eq!(provider.received_requests().await.unwrap().len(), 1);
}

/// The caller's client may refuse a URL, as one that vets addresses does.
#[tokio::test]
async fn a_url_the_callers_client_refuses_is_asked_nothing() {
    let provider = MockServer::start().await;
    let refuse = |_: Method, _: &str| -> Option<RequestBuilder> { None };
    let check = KeyCheck {
        record: &plain(&provider),
        key: KEY,
        bounds: Bounds::default(),
        start: &refuse,
    };
    assert_eq!(check.check().await.unwrap_err(), KeyFault::Unreachable);
    assert!(provider.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn a_provider_that_sends_without_end_is_given_up() {
    let within = |bounds: Bounds| async move {
        let provider = MockServer::start().await;
        let page = json!({"data": [{"id": "m"}], "has_more": true, "last_id": "m"});
        let answer = ResponseTemplate::new(200).set_body_json(page);
        let slow = answer.set_delay(Duration::from_millis(20));
        answers(&provider, "/models", slow).await;
        let told = check_within(&paged(&provider), KEY, bounds)
            .await
            .unwrap_err();
        assert_eq!(told, KeyFault::Unreachable);
        provider.received_requests().await.unwrap().len()
    };
    let free = Bounds {
        bytes: usize::MAX,
        pages: usize::MAX,
        time: Duration::from_secs(60),
    };
    let pages = 3;
    let by_pages = Bounds {
        pages,
        ..free.clone()
    };
    assert_eq!(within(by_pages).await, pages);
    let by_bytes = Bounds {
        bytes: 100,
        ..free.clone()
    };
    assert_eq!(
        within(by_bytes).await,
        2,
        "the second page passes 100 bytes"
    );
    let time = Duration::from_millis(300);
    assert!(within(Bounds { time, ..free }).await > 0);
}

#[tokio::test]
async fn a_typed_address_is_asked_through_the_guard() {
    let provider = MockServer::start().await;
    answers(&provider, "/models", list(json!([{"id": "m"}]))).await;
    let local = Guard {
        allow_http: true,
        allow_loopback: true,
        ..Default::default()
    };
    let strict = Guard {
        allow_loopback: false,
        ..local.clone()
    };
    for (guard, told, asked) in [
        (strict, Err(KeyFault::Unreachable), 0),
        (local, Ok(vec!["m".to_string()]), 1),
    ] {
        let client = guard.client(Duration::from_secs(5), Arc::new(SystemResolver));
        let client = client.unwrap();
        let check = KeyCheck {
            record: &plain(&provider),
            key: KEY,
            bounds: Bounds::default(),
            start: &|method, url| client.request(method, url).ok(),
        };
        let models = check.check().await;
        let ids = models.map(|all| all.into_iter().map(|m| m.id).collect::<Vec<_>>());
        assert_eq!(ids, told);
        assert_eq!(provider.received_requests().await.unwrap().len(), asked);
    }
}

#[test]
fn a_probe_that_holds_a_key_does_not_print_it() {
    let url = "https://models.example.test/v1/models".to_string();
    let probe = ModelAvailability::new(url, "prov".into(), Some(KEY.into()));
    let shown = format!("{probe:?}");
    assert!(shown.contains("prov") && !shown.contains(KEY), "{shown}");
}
