use serde::{Deserialize, Serialize};

use crate::scheduling::PolicyConfig;

/// Generate a random u64 from OS entropy (no extra deps).
fn rand_u64() -> u64 {
    use std::hash::{BuildHasher, Hasher};
    std::collections::hash_map::RandomState::new()
        .build_hasher()
        .finish()
}

/// A fresh, unique room id for one run: `{prefix}_{nonce:016x}`.
///
/// The prefix is the stable thread key (or "adhoc"); the nonce makes each
/// turn's room id distinct so a follow-up turn on the same thread gets a new
/// job/tenancy identity instead of colliding with the previous turn's
/// write-once tenancy record. The stable `conversation_id` is what resumes
/// the session across turns.
pub fn room_id_with_nonce(prefix: &str) -> String {
    format!("{prefix}_{:016x}", rand_u64())
}

/// What a job's agents and spending must meet, as `requirements` on
/// `POST /deliberation`. An empty field restricts nothing.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Requirements {
    /// Policies, by id or name, the job may take its agents from.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub policies: Vec<String>,
    /// Capability patterns every seat must match (`lang:rust`, `tool:*`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub capabilities: Vec<String>,
    /// Regions the job may be processed in (`eu`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub regions: Vec<String>,
    /// Predicted cost in USD above which the job waits for approval.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_ceiling: Option<f64>,
    /// Seats the job around the caller's own agents first.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub own_first: bool,
    /// Models a seat may run, any one of them, by model name or by the value
    /// of an agent's `model:` tag.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub models: Vec<String>,
    /// Agents, by id, every council for the job holds; the server fills the
    /// other seats.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub agents: Vec<String>,
}

impl Requirements {
    /// Whether nothing is required.
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

/// How much a caller weighs cost, accuracy and speed when the server picks
/// the agents, as `priorities` on `POST /deliberation`.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Priorities {
    /// The weight on a low cost.
    pub cost: f32,
    /// The weight on an accurate answer.
    pub accuracy: f32,
    /// The weight on a fast answer.
    pub speed: f32,
}

/// One turn of a conversation, as `messages` on `POST /deliberation` carries it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ConversationTurn {
    /// `user`, `assistant` or `tool`.
    pub role: String,
    /// The turn's text.
    pub content: String,
}

/// Deliberation request matching the orchestrator's POST /deliberation JSON contract.
#[derive(Debug, Default, Serialize)]
pub struct DeliberationRequest {
    pub room_id: String,
    /// Stable conversation key (the thread id) shared across a thread's turns —
    /// the `room_id` above carries a per-run nonce, so this is what lets the
    /// agents resume the same claude session turn to turn. `None` for ad-hoc runs.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub conversation_id: Option<String>,
    pub user_query: String,
    pub deliberation_rounds: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent_names: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub policy_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub effort: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timeout_seconds: Option<u64>,
    /// Human-in-the-loop tools offered to the agents. The TUI ships `ask_user`
    /// so an agent can ask the operator a clarifying question mid-deliberation
    /// (and the TUI surfaces it + posts the answer back).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user_tools: Option<Vec<crate::agents::UserToolDefinition>>,
    /// The new turn only (this send's message). Sent so a resumed thread session's
    /// delta prompt carries just this instead of the whole flattened `user_query`
    /// (which the session already holds). `None` for the first turn / non-thread.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub new_turn: Option<String>,
    /// The job id of the turn this one replies to, so the server can build the
    /// thread lineage (the edge inside a conversation). `None` for a fresh root
    /// turn. `conversation_id` groups the thread; this links the edge.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_job_id: Option<String>,
    /// Generic per-job variables, forwarded verbatim to the job manifest and
    /// on to every seat's context. Interpreted by the deployment's own agent
    /// code, never by this client.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub variables: std::collections::BTreeMap<String, String>,
    /// How the server picks the agents: `sphera` lets it pick them for a
    /// request that names no policy or agents.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub router_mode: Option<String>,
    /// What the job's agents and spending must meet.
    #[serde(skip_serializing_if = "Requirements::is_empty")]
    pub requirements: Requirements,
    /// How the server weighs cost, accuracy and speed when it picks the agents.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub priorities: Option<Priorities>,
    /// The conversation as structured turns, the newest user turn last.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub messages: Option<Vec<ConversationTurn>>,
}

/// The `ask_user` HITL tool: an agent asks the operator a clarifying question,
/// optionally offering a short list of `options` for a quick choice (they may
/// also answer freely). Request-response — the agent blocks on the answer (up to
/// its finalization reserve).
pub fn ask_user_tool() -> crate::agents::UserToolDefinition {
    crate::agents::UserToolDefinition {
        name: "ask_user".to_string(),
        description: "Ask the human operator a question and WAIT for their answer. \
             This tool is the ONLY channel to the operator — a question written \
             anywhere else (your proposal `reply`, a commit message, prose) is never \
             delivered and never answered, so you must call THIS tool to actually ask. \
             Use it when you genuinely need their input to proceed: ambiguous \
             requirements, a decision only they can make, or missing context. \
             Optionally pass a short `options` list for a quick choice; they may also \
             answer freely. Use sparingly — only when their answer materially changes \
             your output."
            .to_string(),
        parameters: Some(serde_json::json!({
            "type": "object",
            "properties": {
                "question": {
                    "type": "string",
                    "description": "The question to ask the operator."
                },
                "options": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "Optional short list of choices to offer."
                }
            },
            "required": ["question"]
        })),
        strict: Some(false),
        ..Default::default()
    }
}

/// Build a `DeliberationRequest` from a raw policy_id hash (ad-hoc run).
///
/// Used when the user passes a 64-char hex policy_id directly via `--policy`,
/// bypassing local policy lookup. Uses defaults for rounds/effort since
/// the orchestrator owns the policy config.
pub fn build_request_raw_policy_id(policy_id: &str, task: &str) -> DeliberationRequest {
    let room_id = room_id_with_nonce("adhoc");

    DeliberationRequest {
        variables: Default::default(),
        room_id,
        conversation_id: None,
        user_query: task.to_string(),
        deliberation_rounds: 3,
        agent_names: None,
        policy_id: Some(policy_id.to_string()),
        effort: None,
        scope: None,
        timeout_seconds: None,
        user_tools: Some(vec![ask_user_tool()]),
        new_turn: None,
        parent_job_id: None,
        ..Default::default()
    }
}

/// Build a `DeliberationRequest` that names no policy or agents: the server
/// picks them as `router_mode` says.
pub fn build_request_routed(router_mode: &str, task: &str) -> DeliberationRequest {
    DeliberationRequest {
        room_id: room_id_with_nonce("adhoc"),
        user_query: task.to_string(),
        deliberation_rounds: 3,
        user_tools: Some(vec![ask_user_tool()]),
        router_mode: Some(router_mode.to_string()),
        ..Default::default()
    }
}

/// Build a `DeliberationRequest` from workspace policy config.
///
/// - Static policies (`agents` field) → sends `agent_names` directly.
/// - Role-based policies (`roles` field) → computes `policy_id` (content hash)
///   and sends it to the orchestrator for server-side agent resolution.
pub fn build_request(
    room_name: &str,
    policy: &PolicyConfig,
    task: &str,
) -> Result<DeliberationRequest, String> {
    let (agent_names, policy_id) = if let Some(agents) = &policy.council.agents {
        if agents.len() < 2 {
            return Err("policy must specify at least two agents for deliberation".to_string());
        }
        (Some(agents.clone()), None)
    } else if policy.council.roles.is_some() {
        let id = policy.policy_id();
        (None, Some(id))
    } else {
        return Err("policy must specify either agents or roles".to_string());
    };

    // Forward the policy SLA's whole-job budget verbatim as the client-side
    // wall-clock deadline. `job_timeout_secs` is the JIT contract — "when
    // will this query be guaranteed to answer" — so adding an overhead
    // buffer here would silently extend that contract; any overhead budget
    // (e.g. HITL release time) must be carved out of the whole-job envelope
    // itself, not bolted on top. `PolicySla::job_timeout()` also maps the
    // `0` sentinel to `None` so we never forward a fake deadline.
    let timeout_seconds = policy
        .defaults
        .sla
        .as_ref()
        .and_then(|sla| sla.job_timeout())
        .map(|d| d.as_secs());

    // Generate a unique room_id per run to avoid 409 conflicts.
    // Format: {room_name}_{nonce} — human-readable prefix + random suffix.
    let room_id = room_id_with_nonce(room_name);

    Ok(DeliberationRequest {
        room_id,
        // The pre-nonce room name is the stable thread key — carry it so every
        // turn of the thread resumes the same claude session.
        conversation_id: Some(room_name.to_string()),
        user_query: task.to_string(),
        deliberation_rounds: policy.defaults.max_rounds,
        agent_names,
        policy_id,
        effort: Some(policy.defaults.effort),
        scope: None,
        timeout_seconds,
        user_tools: Some(vec![ask_user_tool()]),
        new_turn: None,
        parent_job_id: None,
        variables: policy.defaults.variables.clone().unwrap_or_default(),
        ..Default::default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scheduling::PolicyConfig;
    use crate::scheduling::PolicySla;

    fn static_policy() -> PolicyConfig {
        PolicyConfig {
            council: crate::scheduling::PolicyCouncil {
                agents: Some(vec!["agent-a".into(), "agent-b".into()]),
                ..Default::default()
            },
            defaults: crate::scheduling::JobDefaults {
                max_rounds: 3,
                effort: 0.85,
                ..Default::default()
            },
            ..Default::default()
        }
    }

    fn roles_policy() -> PolicyConfig {
        PolicyConfig {
            council: crate::scheduling::PolicyCouncil {
                roles: Some(vec![crate::scheduling::RoleConfig {
                    role: "reviewer".into(),
                    count: 2,
                    capabilities: vec!["lang:rust".into()],
                    ..Default::default()
                }]),
                ..Default::default()
            },
            defaults: crate::scheduling::JobDefaults {
                max_rounds: 3,
                effort: 0.85,
                ..Default::default()
            },
            ..Default::default()
        }
    }

    #[test]
    fn requests_offer_the_ask_user_tool() {
        let req = build_request("r", &static_policy(), "q").unwrap();
        let tools = req.user_tools.expect("ships ask_user");
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].name, "ask_user");
        // question required, options optional — expressed in the JSON schema.
        let params = tools[0].parameters.as_ref().unwrap();
        assert_eq!(params["required"][0], "question");
        assert!(params["properties"]["options"].is_object());
        // Ad-hoc requests carry it too.
        assert!(
            build_request_raw_policy_id("p", "q")
                .user_tools
                .is_some_and(|t| t[0].name == "ask_user")
        );
    }

    #[test]
    fn build_request_static_agents() {
        let req = build_request("my-room", &static_policy(), "audit this code").unwrap();
        assert!(
            req.room_id.starts_with("my-room_"),
            "room_id should be prefixed with room name, got: {}",
            req.room_id
        );
        assert_eq!(req.user_query, "audit this code");
        assert_eq!(req.deliberation_rounds, 3);
        assert_eq!(
            req.agent_names.as_deref(),
            Some(&["agent-a".to_string(), "agent-b".to_string()][..])
        );
        assert!(req.policy_id.is_none(), "static should not send policy_id");
        assert_eq!(req.effort, Some(0.85));
        assert!(req.scope.is_none());
        assert!(req.timeout_seconds.is_none());
    }

    #[test]
    fn room_id_with_nonce_is_unique_per_run() {
        let a = room_id_with_nonce("thread");
        let b = room_id_with_nonce("thread");
        assert!(a.starts_with("thread_"), "{a}");
        assert!(b.starts_with("thread_"), "{b}");
        assert_ne!(a, b, "each run must get a fresh room id");
    }

    #[test]
    fn build_request_single_agent_rejected() {
        let mut policy = static_policy();
        policy.council.agents = Some(vec!["only-one".into()]);
        let err = build_request("room", &policy, "task").unwrap_err();
        assert!(
            err.contains("at least two"),
            "expected min-agents error, got: {err}"
        );
    }

    #[test]
    fn build_request_roles_sends_policy_id() {
        let policy = roles_policy();
        let req = build_request("room", &policy, "task").unwrap();
        assert!(
            req.agent_names.is_none(),
            "role-based should not send agent_names"
        );
        assert!(req.policy_id.is_some(), "role-based should send policy_id");
        assert_eq!(req.policy_id.unwrap(), policy.policy_id());
    }

    #[test]
    fn build_request_effort_passthrough() {
        let mut policy = static_policy();
        policy.defaults.effort = 0.42;
        let req = build_request("room", &policy, "task").unwrap();
        assert_eq!(req.effort, Some(0.42));
    }

    #[test]
    fn build_request_sla_maps_to_timeout() {
        let mut policy = static_policy();
        policy.defaults.sla = Some(PolicySla {
            job_timeout_secs: 600,
            response_sla_secs: None,
            max_tokens: None,
        });
        let req = build_request("room", &policy, "task").unwrap();
        // `job_timeout_secs` is the JIT contract and is forwarded verbatim —
        // no buffer, no scaling.
        assert_eq!(req.timeout_seconds, Some(600));
    }

    #[test]
    fn build_request_timeout_does_not_scale_with_max_rounds() {
        // Regression guard: `job_timeout_secs` is the whole-job wall-clock
        // envelope, NOT a per-phase budget. Changing `max_rounds` must not
        // change the client-side timeout.
        let sla = PolicySla {
            job_timeout_secs: 300,
            response_sla_secs: None,
            max_tokens: None,
        };

        let mut policy_1 = static_policy();
        policy_1.defaults.max_rounds = 1;
        policy_1.defaults.sla = Some(sla.clone());

        let mut policy_10 = static_policy();
        policy_10.defaults.max_rounds = 10;
        policy_10.defaults.sla = Some(sla);

        let req_1 = build_request("r1", &policy_1, "task").unwrap();
        let req_10 = build_request("r10", &policy_10, "task").unwrap();

        assert_eq!(req_1.timeout_seconds, Some(300));
        assert_eq!(req_10.timeout_seconds, Some(300));
        assert_eq!(req_1.timeout_seconds, req_10.timeout_seconds);
    }

    #[test]
    fn build_request_timeout_is_none_when_sla_job_timeout_is_zero() {
        // The `0` sentinel on `job_timeout_secs` means "no explicit budget"
        // and must be surfaced as `None`, not forwarded as a real deadline.
        // Workspace validation rejects a zero SLA at load time, but other
        // code paths (raw API payloads) could still hit `build_request`
        // with a zero value, so the conversion must be defensive here.
        let mut policy = static_policy();
        policy.defaults.sla = Some(PolicySla {
            job_timeout_secs: 0,
            response_sla_secs: None,
            max_tokens: None,
        });
        let req = build_request("room", &policy, "task").unwrap();
        assert_eq!(req.timeout_seconds, None);
    }

    #[test]
    fn build_request_timeout_handles_u64_max_without_overflow() {
        // Regression guard: the previous `x + x/10` overhead buffer could
        // overflow on extreme values. The new implementation forwards the
        // value verbatim, so `u64::MAX` must round-trip unchanged.
        let mut policy = static_policy();
        policy.defaults.sla = Some(PolicySla {
            job_timeout_secs: u64::MAX,
            response_sla_secs: None,
            max_tokens: None,
        });
        let req = build_request("room", &policy, "task").unwrap();
        assert_eq!(req.timeout_seconds, Some(u64::MAX));
    }

    #[test]
    fn build_request_serializes_to_expected_json() {
        let req = build_request("room", &static_policy(), "task").unwrap();
        let json = serde_json::to_value(&req).unwrap();
        assert!(json["room_id"].as_str().unwrap().starts_with("room_"));
        assert_eq!(json["agent_names"][0], "agent-a");
        // effort should be serialized under its new key
        assert!(json.get("effort").is_some(), "effort field must be present");
        let effort_val = json["effort"].as_f64().unwrap();
        assert!(
            (effort_val - 0.85).abs() < 1e-6,
            "effort should be ~0.85, got {effort_val}"
        );
        // Optional None fields should be absent
        assert!(json.get("policy_id").is_none());
        assert!(json.get("scope").is_none());
        assert!(json.get("timeout_seconds").is_none());
    }

    #[test]
    fn build_request_roles_serializes_policy_id() {
        let req = build_request("room", &roles_policy(), "task").unwrap();
        let json = serde_json::to_value(&req).unwrap();
        assert!(
            json.get("agent_names").is_none(),
            "role-based should omit agent_names"
        );
        assert!(
            json["policy_id"].is_string(),
            "role-based should have policy_id"
        );
    }

    #[test]
    fn build_request_raw_policy_id_creates_adhoc_room() {
        let hash = "a".repeat(64);
        let req = build_request_raw_policy_id(&hash, "audit this");
        assert!(
            req.room_id.starts_with("adhoc_"),
            "room_id should start with 'adhoc_', got: {}",
            req.room_id
        );
        assert_eq!(req.user_query, "audit this");
        assert_eq!(req.policy_id.as_deref(), Some(hash.as_str()));
        assert!(req.agent_names.is_none());
        assert_eq!(req.deliberation_rounds, 3);
        assert!(req.effort.is_none());
    }

    #[test]
    fn build_request_adhoc_named_policy() {
        let policy = roles_policy();
        let req = build_request("adhoc", &policy, "review this").unwrap();
        assert!(req.room_id.starts_with("adhoc_"));
        assert!(req.policy_id.is_some());
        assert_eq!(req.policy_id.unwrap(), policy.policy_id());
    }

    #[test]
    fn a_policy_s_variables_reach_the_request_verbatim() {
        let mut vars = std::collections::BTreeMap::new();
        vars.insert("deliberation_type".to_string(), "addressed".to_string());
        vars.insert("anything_else".to_string(), "still carried".to_string());
        let mut policy = static_policy();
        policy.defaults.variables = Some(vars.clone());
        let req = build_request("room", &policy, "task").expect("valid");
        assert_eq!(req.variables, vars, "carried, never interpreted");

        let unset = build_request("room", &static_policy(), "task").expect("valid");
        assert!(unset.variables.is_empty());
    }

    fn request_without_new_fields() -> DeliberationRequest {
        DeliberationRequest {
            room_id: "room_1".into(),
            conversation_id: Some("room".into()),
            user_query: "task".into(),
            deliberation_rounds: 3,
            agent_names: Some(vec!["a".into(), "b".into()]),
            effort: Some(0.5),
            ..Default::default()
        }
    }

    #[test]
    fn a_request_without_requirements_serialises_as_before() {
        let json = serde_json::to_string(&request_without_new_fields()).unwrap();
        assert_eq!(
            json,
            r#"{"room_id":"room_1","conversation_id":"room","user_query":"task","deliberation_rounds":3,"agent_names":["a","b"],"effort":0.5}"#
        );
    }

    #[test]
    fn requirements_priorities_router_mode_and_messages_serialise_as_the_api_documents() {
        let req = DeliberationRequest {
            router_mode: Some("sphera".into()),
            requirements: Requirements {
                policies: vec!["p".into()],
                capabilities: vec!["lang:rust".into(), "tool:*".into()],
                regions: vec!["eu".into()],
                cost_ceiling: Some(0.5),
                own_first: true,
                models: vec!["deepseek_v4_flash_eu".into()],
                agents: vec!["hosted--op_ann--peer-01".into()],
            },
            priorities: Some(Priorities {
                cost: 1.0,
                accuracy: 0.5,
                speed: 0.0,
            }),
            messages: Some(vec![
                ConversationTurn {
                    role: "user".into(),
                    content: "first".into(),
                },
                ConversationTurn {
                    role: "assistant".into(),
                    content: "answer".into(),
                },
            ]),
            ..request_without_new_fields()
        };
        let json = serde_json::to_value(&req).unwrap();
        assert_eq!(json["router_mode"], "sphera");
        assert_eq!(
            json["requirements"],
            serde_json::json!({
                "policies": ["p"],
                "capabilities": ["lang:rust", "tool:*"],
                "regions": ["eu"],
                "cost_ceiling": 0.5,
                "own_first": true,
                "models": ["deepseek_v4_flash_eu"],
                "agents": ["hosted--op_ann--peer-01"]
            })
        );
        assert_eq!(
            json["priorities"],
            serde_json::json!({"cost": 1.0, "accuracy": 0.5, "speed": 0.0})
        );
        assert_eq!(
            json["messages"],
            serde_json::json!([
                {"role": "user", "content": "first"},
                {"role": "assistant", "content": "answer"}
            ])
        );
    }

    #[test]
    fn a_requirement_sends_only_its_own_fields() {
        let req = DeliberationRequest {
            requirements: Requirements {
                regions: vec!["eu".into()],
                ..Default::default()
            },
            ..request_without_new_fields()
        };
        let json = serde_json::to_value(&req).unwrap();
        assert_eq!(json["requirements"], serde_json::json!({"regions": ["eu"]}));
        assert!(Requirements::default().is_empty());
        assert!(
            !Requirements {
                own_first: true,
                ..Default::default()
            }
            .is_empty()
        );
    }

    #[test]
    fn a_routed_request_names_no_policy_or_agents() {
        let req = build_request_routed("sphera", "task");
        assert!(req.room_id.starts_with("adhoc_"), "{}", req.room_id);
        assert_eq!(req.router_mode.as_deref(), Some("sphera"));
        assert!(req.policy_id.is_none());
        assert!(req.agent_names.is_none());
        assert_eq!(req.user_query, "task");
        assert!(req.user_tools.is_some_and(|t| t[0].name == "ask_user"));
    }
}
