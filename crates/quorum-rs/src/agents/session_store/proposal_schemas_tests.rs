use super::ProposalSchemas;

fn schema() -> serde_json::Value {
    serde_json::json!({ "type": "object", "required": ["reply"] })
}

#[test]
fn the_job_that_declared_a_schema_recalls_it_on_its_session() {
    let schemas = ProposalSchemas::default();
    schemas.remember("session", Some("job"), Some(&schema()));
    assert_eq!(schemas.recall("session", Some("job")), Some(schema()));
}

#[test]
fn another_job_or_session_recalls_nothing() {
    let schemas = ProposalSchemas::default();
    schemas.remember("session", Some("job"), Some(&schema()));
    assert_eq!(schemas.recall("session", Some("next-job")), None);
    assert_eq!(schemas.recall("other-session", Some("job")), None);
}

#[test]
fn remembering_no_schema_drops_the_one_held() {
    let schemas = ProposalSchemas::default();
    schemas.remember("session", Some("job"), Some(&schema()));
    schemas.remember("session", Some("job"), None);
    assert_eq!(schemas.recall("session", Some("job")), None);
}
