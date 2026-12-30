//! Which models answer a chat, read from a local stand-in's list. The entries
//! are cut from public lists as they stood on 30 December 2026.

use quorum_rs::providers::ModelOffer;
use quorum_rs::providers::chat_models::KnownModels;
use quorum_rs::providers::key_check::{Bounds, KeyCheck};
use quorum_rs::providers::records::ProviderRecord;
use serde_json::{Value, json};
use wiremock::{Mock, MockServer, ResponseTemplate, matchers::path};

async fn listed(entries: Vec<Value>) -> Vec<ModelOffer> {
    let provider = MockServer::start().await;
    let list = ResponseTemplate::new(200).set_body_json(json!({ "data": entries }));
    let asked = Mock::given(path("/models"));
    asked.respond_with(list).mount(&provider).await;
    let http = reqwest::Client::new();
    let check = KeyCheck {
        record: &ProviderRecord::custom(&provider.uri()),
        key: "sk-test",
        bounds: Bounds::default(),
        start: &|method, url| Some(http.request(method, url)),
    };
    check.check().await.unwrap()
}

fn chats(offers: &[ModelOffer]) -> Vec<&str> {
    let chats = offers.iter().filter(|offer| offer.answers_chat());
    chats.map(|offer| offer.id.as_str()).collect()
}

fn gives(id: &str, takes: &[&str], gives: &[&str]) -> Value {
    json!({"id": id, "architecture": {"input_modalities": takes, "output_modalities": gives}})
}

/// Ten models of one family: what they give out tells them apart, and their
/// names do not.
#[tokio::test]
async fn a_model_that_takes_text_and_gives_out_text_alone_answers_a_chat() {
    let offers = listed(vec![
        gives("nvidia/nemotron-3-nano-30b-a3b", &["text"], &["text"]),
        gives(
            "nvidia/nemotron-3-nano-omni-30b-a3b-reasoning",
            &["text", "audio", "image"],
            &["text"],
        ),
        gives(
            "nvidia/nemotron-3.5-asr-streaming-0.6b",
            &["audio"],
            &["transcription"],
        ),
        gives(
            "nvidia/llama-nemotron-embed-vl-1b-v2",
            &["text", "image"],
            &["embeddings"],
        ),
        gives(
            "nvidia/llama-nemotron-rerank-vl-1b-v2",
            &["text", "image"],
            &["rerank"],
        ),
        gives(
            "google/gemini-nano-banana-3",
            &["text", "image"],
            &["image", "text"],
        ),
        gives("google/lyria-4", &["text", "audio"], &["text", "audio"]),
        gives("acme/hears", &["audio"], &["text"]),
    ])
    .await;
    let expected = [
        "nvidia/nemotron-3-nano-30b-a3b",
        "nvidia/nemotron-3-nano-omni-30b-a3b-reasoning",
    ];
    assert_eq!(chats(&offers), expected);
    let drawing = offers
        .iter()
        .filter(|offer| offer.answers_chat_with(&["image"]));
    let drawing: Vec<&str> = drawing.map(|offer| offer.id.as_str()).collect();
    assert_eq!(
        drawing,
        [&["google/gemini-nano-banana-3"], &expected[..]].concat()
    );
}

#[tokio::test]
async fn a_model_that_takes_bundles_of_requests_alone_answers_none() {
    let called = |id: &str, calls: &[&str]| {
        let mut entry = gives(id, &["text"], &["text"]);
        entry["endpoints"] = json!(calls);
        entry
    };
    let offers = listed(vec![
        called(
            "z-ai/glm-5.3",
            &["/api/v1/chat/completions", "/api/v1/messages"],
        ),
        called("z-ai/glm-5.3:batch", &["/api/v1/batches"]),
        json!({"id": "acme/decides", "supported_endpoints": ["/v1/systemone"]}),
        json!({"id": "acme/states-no-call", "endpoints": []}),
    ])
    .await;
    assert_eq!(chats(&offers), ["acme/states-no-call", "z-ai/glm-5.3"]);
}

/// No word of a name decides anything.
#[tokio::test]
async fn a_model_of_which_nothing_is_known_answers_a_chat() {
    let ids = ["glm-5.3", "text-embedding-3-small"];
    let offers = listed(ids.map(|id| json!({ "id": id })).to_vec()).await;
    assert_eq!(chats(&offers), ids);
}

#[tokio::test]
async fn a_line_of_the_file_fills_in_and_beats_what_the_provider_states() {
    let known: KnownModels = "\
        glm-image: text->image\n\
        relace/deepseek-v4.1-flash-1017: text->edits\n\
        acme-draws: text+image->text\n"
        .parse()
        .unwrap();
    let text = |id: &str| gives(id, &["text"], &["text"]);
    let offers = listed(vec![
        json!({"id": "glm-image"}),
        json!({"id": "glm-5.3"}),
        // It only merges code edits here, and answers a chat elsewhere.
        text("relace/deepseek-v4.1-flash-1017"),
        text("deepseek/DeepSeek-V4.1-Flash-1017:free"),
        gives("acme/acme-draws@eu", &["text"], &["image"]),
    ])
    .await;
    let expected = [
        "acme/acme-draws@eu",
        "deepseek/DeepSeek-V4.1-Flash-1017:free",
        "glm-5.3",
    ];
    assert_eq!(chats(&known.correct(offers)), expected);
}

#[test]
fn the_shipped_example_is_added_to_and_replaced() {
    let line = |known: &KnownModels| known.get("example-model-1").map(|m| m.output.clone());
    let shipped = KnownModels::shipped().clone();
    assert_eq!(line(&shipped), Some(vec!["text".into()]));
    let own: KnownModels = "{example-model-1: text->video, mine: text->text}"
        .parse()
        .unwrap();
    let both = shipped.with(own);
    assert_eq!(line(&both), Some(vec!["video".into()]));
    assert!(both.get("acme/mine:free").is_some() && both.get("acme/other").is_none());
}

#[test]
fn a_line_that_can_not_be_meant_is_refused_by_its_name() {
    for (line, name) in [
        ("m: text", "m"),
        ("m: text->", "m"),
        ("m: text->a b", "m"),
        ("m: 7", "m"),
        ("Big: text->text", "Big"),
        ("'a/m:free': text->text", "a/m:free"),
        ("'': text->text", ""),
    ] {
        let refused = line.parse::<KnownModels>().unwrap_err().to_string();
        assert!(
            refused.contains(&format!("the model `{name}`")),
            "{line}: {refused}"
        );
    }
    let twice = "m: text->text\nm: text->image\n".parse::<KnownModels>();
    assert!(
        twice.unwrap_err().to_string().contains("duplicate"),
        "one line a model"
    );
}

#[tokio::test]
async fn an_offer_read_back_answers_as_before() {
    let mut batch = gives("a:batch", &["text"], &["text"]);
    batch["endpoints"] = json!(["/v1/batches"]);
    let offers = listed(vec![
        batch,
        gives("b", &["text"], &["text"]),
        gives("c", &["text"], &["image"]),
    ])
    .await;
    let kept: Vec<ModelOffer> =
        serde_json::from_str(&serde_json::to_string(&offers).unwrap()).unwrap();
    assert_eq!(kept, offers);
    assert_eq!(chats(&kept), ["b"]);
}
