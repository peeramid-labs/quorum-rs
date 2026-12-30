mod agent_emission_full;
mod agent_events_store;
mod audit_trail;
mod common;
mod g15_g17_g19_extensions;
mod llm_stalled_heartbeat;
mod multi_endpoint_emit;
mod nats_connection;
mod object_store;
mod own_inbox;
#[path = "../support/refusing_claude.rs"]
mod refusing_claude;
mod registration;
mod relay_seats;
mod scratchpad_store;
mod seat_refusal;
mod seat_stop;
mod telemetry_emit;
#[path = "../support/test_program.rs"]
mod test_program;
mod two_part_ids;
mod user_tool_wiring;
mod worker_coverage;
mod worker_lifecycle;
mod worker_messaging;
mod worker_operator_buckets;
mod worker_operator_key;
mod worker_participant_id;
