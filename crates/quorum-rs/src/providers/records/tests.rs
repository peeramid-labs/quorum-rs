use super::*;

/// A made-up provider that sets every field.
const GATEWAY: &str = r#"
- name: example-gateway
  base_url: https://gateway.example.com/v1
  key: {header: x-example-key}
  headers: {example-version: "1"}
  key_check: /key
  models: {path: /catalog, pages: after_id, context: [/limits/context], calls: [/paths], output_flags: {text: /writes}}
  limits: {concurrency: 7, qps: 2.5}
  engine: example-dialect
"#;

fn read(yaml: &str) -> Result<ProviderRecords, String> {
    yaml.parse().map_err(|e: serde_yaml::Error| e.to_string())
}

#[test]
fn the_shipped_example_is_openai_as_the_plain_record_with_no_limit() {
    let shipped = ProviderRecords::shipped();
    assert_eq!(shipped.0.len(), 1);
    let expected = ProviderRecord {
        name: "openai".into(),
        ..ProviderRecord::custom("https://api.openai.com/v1")
    };
    assert_eq!(shipped.get("openai"), Some(&expected));
}

#[test]
fn every_field_of_a_record_is_read_back() {
    let records = read(GATEWAY).unwrap();
    let gateway = records.get("example-gateway").unwrap();
    assert_eq!(gateway.base_url, "https://gateway.example.com/v1");
    assert_eq!(gateway.key.header, "x-example-key");
    assert_eq!(gateway.key.scheme, None, "the key alone");
    let headers = BTreeMap::from([("example-version".into(), "1".into())]);
    assert_eq!(gateway.headers, headers);
    assert_eq!(gateway.key_check.as_deref(), Some("/key"));
    let models = ModelList {
        path: "/catalog".into(),
        pages: Pages::AfterId,
        context: vec!["/limits/context".into()],
        calls: vec!["/paths".into()],
        output_flags: [("text".into(), "/writes".into())].into(),
        ..Default::default()
    };
    assert_eq!(gateway.models, models);
    let limits = RequestLimits {
        concurrency: Some(7),
        qps: Some(2.5),
    };
    assert_eq!(gateway.limits, limits);
    assert_eq!(gateway.engine.as_deref(), Some("example-dialect"));
}

#[test]
fn an_unknown_field_is_refused_at_every_level() {
    for extra in [
        "colour: red",
        "key: {header: x-example-key, colour: red}",
        "models: {colour: red}",
        "limits: {rpm: 200}",
    ] {
        let yaml = format!("- name: a\n  base_url: https://a.test\n  {extra}\n");
        let refused = read(&yaml).expect_err(extra);
        assert!(refused.contains("unknown field"), "{extra}: {refused}");
    }
}

#[test]
fn two_records_with_one_name_are_refused() {
    let twice = "[{name: a, base_url: 'https://a.test'}, {name: a, base_url: 'https://b.test'}]";
    let refused = read(twice).expect_err("one name, two records");
    assert!(
        refused.contains("two provider records are named `a`"),
        "{refused}"
    );
}

#[test]
fn a_record_without_a_usable_address_is_refused() {
    for record in [
        "{name: '', base_url: 'https://a.test'}",
        "{name: a, base_url: ''}",
        "{name: a, base_url: 'https://a.test/'}",
        "{name: a}",
    ] {
        assert!(read(&format!("[{record}]")).is_err(), "{record}");
    }
}

#[test]
fn a_typed_address_gets_the_plain_record() {
    let plain = ProviderRecord::custom("https://models.example.test/v1/");
    assert_eq!(plain.base_url, "https://models.example.test/v1");
    assert_eq!(plain.key.header, "Authorization");
    assert_eq!(plain.key.scheme.as_deref(), Some("Bearer"));
    assert_eq!(plain.models.path, "/models");
    assert_eq!(plain.models.pages, Pages::One);
    assert_eq!(plain.limits, RequestLimits::default());
    let rest = (plain.headers.len(), plain.key_check, plain.engine);
    assert_eq!(rest, (0, None, None));
}

#[test]
fn a_users_own_records_add_and_replace() {
    let own = "[{name: mine, base_url: 'https://mine.test'}, \
                {name: openai, base_url: 'https://proxy.test'}]";
    let shipped = ProviderRecords::shipped().clone();
    let records = shipped
        .with(read(GATEWAY).unwrap())
        .with(read(own).unwrap());
    let address = |name: &str| records.get(name).map(|r| r.base_url.as_str());
    let names: Vec<&str> = records.iter().map(|r| r.name.as_str()).collect();
    assert_eq!(names, ["example-gateway", "mine", "openai"]);
    assert_eq!(address("mine"), Some("https://mine.test"));
    assert_eq!(address("openai"), Some("https://proxy.test"));
    assert_eq!(
        address("example-gateway"),
        Some("https://gateway.example.com/v1")
    );
}

/// One entry of each shape in which lists state a model's context, prices
/// and outputs.
#[test]
fn the_plain_list_reads_every_known_shape() {
    let list = ModelList::default();
    let number = |v: &Value| v.as_f64().or_else(|| v.as_str()?.parse().ok());
    for (entry, context, input, outputs) in [
        (
            serde_json::json!({"id": "nested", "context_length": 1000,
                "architecture": {"output_modalities": ["text"]},
                "pricing": {"prompt": "0.5", "completion": "1"}}),
            Some(1000.0),
            Some(0.5),
            Some(serde_json::json!(["text"])),
        ),
        (
            serde_json::json!({"id": "flat", "context_window": 2000,
                "input_price": 0.25, "pricing": [{"input_price": 0.25}]}),
            Some(2000.0),
            Some(0.25),
            None,
        ),
        (
            serde_json::json!({"id": "typed", "max_input_tokens": 3000, "type": "model"}),
            Some(3000.0),
            None,
            None,
        ),
        (
            serde_json::json!({"id": "top", "output_modalities": ["embeddings"]}),
            None,
            None,
            Some(serde_json::json!(["embeddings"])),
        ),
    ] {
        assert_eq!(stated(&entry, &list.context, number), context, "{entry}");
        assert_eq!(stated(&entry, &list.input_price, number), input, "{entry}");
        let answered = stated(&entry, &list.outputs, |v| Some(v.clone()));
        assert_eq!(answered, outputs, "{entry}");
    }
}
