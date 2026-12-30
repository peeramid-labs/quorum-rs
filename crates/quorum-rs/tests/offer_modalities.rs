//! An offered model states what it takes in and what it gives out, read from
//! a local stand-in's list.

use quorum_rs::providers::Modalities;
use quorum_rs::providers::key_check::{Bounds, KeyCheck};
use quorum_rs::providers::records::ProviderRecord;
use serde_json::{Value, json};
use wiremock::{Mock, MockServer, ResponseTemplate, matchers::path};

type Side = &'static [&'static str];

#[tokio::test]
async fn an_offer_states_what_the_model_takes_in_and_gives_out() {
    let flags = |text: bool, draws: bool, decides: bool| {
        json!({"supports_vision": true, "supports_audio": false, "supports_output_text": text,
            "supports_image_generation": draws, "supports_output_questions": decides})
    };
    let shapes: [(Value, Option<(Side, Side)>); 10] = [
        (
            json!({"architecture": {"modality": "text+image->text",
                "input_modalities": ["text", "image"], "output_modalities": ["text"]}}),
            Some((&["text", "image"], &["text"])),
        ),
        (
            json!({"architecture": {"modality": "text+file->audio"}}),
            Some((&["text", "file"], &["audio"])),
        ),
        (
            json!({"input_modalities": ["text"], "output_modalities": ["embeddings"]}),
            Some((&["text"], &["embeddings"])),
        ),
        (
            json!({"modalities": {"input": ["text", "video"], "output": ["text"]}}),
            Some((&["text", "video"], &["text"])),
        ),
        (
            flags(true, false, false),
            Some((&["text", "image"], &["text"])),
        ),
        (
            flags(true, true, false),
            Some((&["text", "image"], &["image", "text"])),
        ),
        (
            flags(false, false, true),
            Some((&["text", "image"], &["decisions"])),
        ),
        (
            flags(false, false, false),
            Some((&["text", "image"], &["other"])),
        ),
        (json!({"object": "model"}), None),
        (json!({"output_modalities": 7}), None),
    ];
    let mut entries = Vec::new();
    for (n, (entry, _)) in shapes.iter().enumerate() {
        let mut entry = entry.clone();
        entry["id"] = json!(format!("m{n}"));
        entries.push(entry);
    }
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
    let models = check.check().await.unwrap();
    assert_eq!(models.len(), shapes.len());
    let owned = |side: Side| side.iter().map(|w| w.to_string()).collect();
    for (model, (entry, expected)) in models.iter().zip(&shapes) {
        let expected = expected.map(|(input, output)| Modalities {
            input: owned(input),
            output: owned(output),
        });
        assert_eq!(model.modalities, expected, "{entry}");
    }
}
