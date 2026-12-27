//! The `own` plan: an administrator gives it, its holder keeps several agents
//! of their own private to them, and every Sphera job of theirs runs on those
//! agents alone (`PlanLimits::own_only`).

use quorum_rs::plans::{OperatorPlan, PlanConfig, PlanLimits, PlanRecord};

#[test]
fn the_own_plan_is_asked_for_and_stored_by_its_name() {
    assert_eq!(OperatorPlan::named(" Own "), Some(OperatorPlan::Own));
    assert_eq!(OperatorPlan::Own.as_str(), "own");
    assert_eq!(OperatorPlan::from_str_or_free("own"), OperatorPlan::Own);
    assert_eq!(
        serde_json::to_string(&OperatorPlan::Own).unwrap(),
        "\"own\""
    );
}

#[test]
fn the_own_plan_holds_its_jobs_to_several_private_agents() {
    let config = PlanConfig::default();
    let own = PlanLimits::for_plan(&config, OperatorPlan::Own);
    assert_eq!(own, config.own);
    assert!(own.own_only);
    assert!(!own.listed);
    assert_eq!(own.lists, 0);
    assert_eq!(own.agents, config.pro.agents);
    assert!(own.agents > config.free.agents);
}

#[test]
fn no_other_plan_holds_its_jobs_to_own_agents() {
    let config = PlanConfig::default();
    for plan in [OperatorPlan::Free, OperatorPlan::Basic, OperatorPlan::Pro] {
        assert!(!PlanLimits::for_plan(&config, plan).own_only, "{plan:?}");
    }
    assert!(!PlanLimits::default().own_only);
}

#[test]
fn the_three_sold_plans_keep_their_order_and_own_comes_after_them() {
    assert!(OperatorPlan::Free < OperatorPlan::Basic);
    assert!(OperatorPlan::Basic < OperatorPlan::Pro);
    assert!(OperatorPlan::Pro < OperatorPlan::Own);
    assert_eq!(OperatorPlan::default(), OperatorPlan::Free);
}

#[test]
fn limits_and_configs_written_before_own_only_read_without_it() {
    let limits: PlanLimits =
        serde_json::from_str(r#"{"agents": 3, "storage_bytes": 10, "listed": true, "lists": 1}"#)
            .unwrap();
    assert!(!limits.own_only);
    let config: PlanConfig =
        serde_json::from_str(r#"{"pro": {"agents": 3, "storage_bytes": 10, "listed": true}}"#)
            .unwrap();
    assert_eq!(config.own, PlanConfig::default().own);
}

#[test]
fn a_record_of_the_own_plan_carries_own_only() {
    let record = PlanRecord::new(&PlanConfig::default(), OperatorPlan::Own);
    let json = serde_json::to_value(record).unwrap();
    assert_eq!(json["plan"], "own");
    assert_eq!(json["limits"]["own_only"], true);
    assert_eq!(serde_json::from_value::<PlanRecord>(json).unwrap(), record);
}
