//! Shared scheduling types used by both orchestrators and agents: the
//! deliberation policy a client writes, its content address (`policy_id`),
//! and the SLA it sets.

use serde::{Deserialize, Serialize};
use std::time::Duration;
use utoipa::ToSchema;

/// SLA constraints attached to a policy.
///
/// Defines the operational boundaries for a deliberation: timeouts, token limits,
/// and per-agent response deadlines. Agents receive this to configure their
/// LLM calls and timeout behavior.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct PolicySla {
    /// Total job timeout in seconds. The BudgetManager uses this as the
    /// wall-clock envelope for the entire deliberation and divides it
    /// adaptively across rounds and phases.
    ///
    /// The sentinel `0` means "no explicit budget" — callers should go
    /// through [`PolicySla::job_timeout`] rather than reading this field
    /// directly, so the `0 → None` rule lives in exactly one place.
    #[serde(alias = "phase_timeout_secs")]
    pub job_timeout_secs: u64,
    /// Maximum seconds an individual agent has to respond within a phase.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response_sla_secs: Option<u64>,
    /// Maximum tokens per agent response (maps to LLM `max_tokens` parameter).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u32>,
}

impl PolicySla {
    /// Return the whole-job wall-clock budget as an [`Option<Duration>`],
    /// mapping the sentinel `0` to `None`.
    ///
    /// This is the canonical accessor for `job_timeout_secs`. Readers that
    /// translate the SLA into a deadline — the CLI request builder, the
    /// OpenAI compat layer's JIT budget calculation, the scheduler's
    /// resolved-policy construction — must go through this helper so the
    /// "`0` means no explicit budget" rule is enforced in exactly one
    /// place and no caller accidentally forwards `0` as a real expiry.
    pub fn job_timeout(&self) -> Option<Duration> {
        if self.job_timeout_secs == 0 {
            None
        } else {
            Some(Duration::from_secs(self.job_timeout_secs))
        }
    }
}

/// Execution mode for a policy: which orchestration path runs its jobs.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, ToSchema, Default, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PolicyMode {
    /// One agent answers directly, with no room state or rounds.
    Passthrough,
    /// The role with `moderator: true` answers, with the room's moderation state.
    Moderator,
    /// Full propose, evaluate and converge rounds.
    #[default]
    Deliberation,
}

/// A deliberation policy in three parts: the council it convenes (hashed into
/// [`policy_id`](PolicyConfig::policy_id)), the defaults its jobs run with,
/// and how it is listed. On the wire and in a config file the three parts are
/// one flat object, as before the split.
///
/// `PolicyConfig` (role context as text) is the orchestrator's wire type.
/// `PolicyConfig<Vec<ContextRef>>` is the `nsed.yaml` form, whose roles name
/// context files; the workspace resolves it into the wire type.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(bound(deserialize = "C: Deserialize<'de> + Default"))]
pub struct PolicyConfig<C = String> {
    /// Who deliberates and how the seats interact. The policy id is the hash
    /// of this part only.
    #[serde(flatten)]
    pub council: PolicyCouncil<C>,
    /// What a job of this policy runs with unless the job sets its own.
    #[serde(flatten)]
    pub defaults: JobDefaults,
    /// Who finds the policy in listings and grant matches.
    #[serde(flatten)]
    pub listing: PolicyListing,
}

impl<C> Default for PolicyConfig<C> {
    fn default() -> Self {
        Self {
            council: PolicyCouncil::default(),
            defaults: JobDefaults::default(),
            listing: PolicyListing::default(),
        }
    }
}

/// The part of a policy its id is computed from: the seats, the capabilities
/// every seat needs, and the mode the seats run in.
///
/// Its JSON, fields in this order and unset fields left out, is the policy's
/// canonical form. A field added here later must be left out of the JSON when
/// unset, so the ids of policies that do not use it stay as they are.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(bound(deserialize = "C: Deserialize<'de> + Default"))]
pub struct PolicyCouncil<C = String> {
    /// Static agent list for fixed-roster deliberations. Mutually exclusive with `roles`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agents: Option<Vec<String>>,
    /// Role-based assignment: each role names required capabilities and a count.
    /// Mutually exclusive with `agents`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub roles: Option<Vec<RoleConfig<C>>>,
    /// Capability patterns every seated agent must satisfy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capabilities: Option<Vec<String>>,
    /// Execution mode; `Deliberation` when unset. Part of the council because
    /// it decides which roles a policy needs and which path runs its jobs.
    #[serde(default, skip_serializing_if = "is_deliberation")]
    pub mode: PolicyMode,
}

impl<C> Default for PolicyCouncil<C> {
    fn default() -> Self {
        Self {
            agents: None,
            roles: None,
            capabilities: None,
            mode: PolicyMode::default(),
        }
    }
}

/// The rounds, effort and SLA a job of the policy runs with when the job does
/// not set them.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct JobDefaults {
    /// Maximum number of deliberation rounds.
    #[serde(default = "default_rounds", alias = "rounds")]
    pub max_rounds: u32,
    /// Effort parameter (0.0–1.0) for the evidence threshold.
    #[serde(alias = "convergence_threshold", default = "default_effort")]
    pub effort: f32,
    /// Optional SLA constraints (job timeout, response deadline, token limit).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sla: Option<PolicySla>,
    /// Variables the CLI reads from a local config file and sends with each
    /// job it submits for this policy. A registered policy must not carry them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub variables: Option<std::collections::BTreeMap<String, String>>,
}

impl Default for JobDefaults {
    fn default() -> Self {
        Self {
            max_rounds: default_rounds(),
            effort: default_effort(),
            sla: None,
            variables: None,
        }
    }
}

/// Who finds a policy: its discovery tags and whether it is listed for
/// everyone. A room's visibility is a separate setting on the room: it decides
/// who sees the room's jobs.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct PolicyListing {
    /// Discovery tags: `GET /policies` filtering, grant matching, and the
    /// placement facts Sphera reads (`sphera`, `jurisdiction:<region>`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tags: Option<Vec<String>>,
    /// When `true`, the policy is listed on `/v1/models` for unauthenticated
    /// callers and any caller may run it. Read as `public` too, for one release.
    #[serde(default, alias = "public", skip_serializing_if = "is_false")]
    pub listed: bool,
}

fn is_deliberation(mode: &PolicyMode) -> bool {
    *mode == PolicyMode::Deliberation
}

fn is_false(b: &bool) -> bool {
    !*b
}

/// A role context longer than this many bytes fails [`PolicyConfig::validate`].
pub const MAX_ROLE_CONTEXT_BYTES: usize = 64 * 1024;

fn sha256_hex<T: Serialize>(value: &T) -> String {
    use sha2::{Digest, Sha256};
    let canonical = serde_json::to_string(value).unwrap_or_default();
    format!("{:x}", Sha256::digest(canonical.as_bytes()))
}

/// The flat policy JSON whose hash was the policy id before the policy was
/// split into parts: every field but `variables`, in this order.
#[derive(Serialize)]
struct LegacyIdForm<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    agents: &'a Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    roles: &'a Option<Vec<RoleConfig>>,
    max_rounds: u32,
    effort: f32,
    #[serde(skip_serializing_if = "Option::is_none")]
    sla: &'a Option<PolicySla>,
    #[serde(skip_serializing_if = "Option::is_none")]
    capabilities: &'a Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tags: &'a Option<Vec<String>>,
    #[serde(skip_serializing_if = "is_deliberation")]
    mode: PolicyMode,
    #[serde(skip_serializing_if = "is_false")]
    public: bool,
}

impl PolicyConfig {
    /// The policy id: SHA-256 hex of the council's canonical JSON (see
    /// [`PolicyCouncil`]). Job defaults, tags and the listing flag are not part
    /// of it, so changing them keeps the id.
    pub fn policy_id(&self) -> String {
        sha256_hex(&self.council)
    }

    /// The id this policy had before the policy was split into parts: the hash
    /// of the whole flat policy, job defaults, tags and listing flag included.
    /// The orchestrator keeps it as an alias of [`policy_id`](Self::policy_id),
    /// so ids handed out before the split still resolve.
    pub fn legacy_policy_id(&self) -> String {
        sha256_hex(&LegacyIdForm {
            agents: &self.council.agents,
            roles: &self.council.roles,
            max_rounds: self.defaults.max_rounds,
            effort: self.defaults.effort,
            sla: &self.defaults.sla,
            capabilities: &self.council.capabilities,
            tags: &self.listing.tags,
            mode: self.council.mode,
            public: self.listing.listed,
        })
    }

    /// The policy as the orchestrator registers it: this one with `variables` unset.
    #[cfg_attr(not(feature = "cli"), allow(dead_code))]
    pub(crate) fn without_variables(&self) -> Self {
        let mut policy = self.clone();
        policy.defaults.variables = None;
        policy
    }

    /// Check the rules the orchestrator enforces when it registers a policy.
    ///
    /// Returns `Err` when `max_rounds` is `0`; both `agents` and `roles` are
    /// set; the policy has too few agent slots for its mode (passthrough and
    /// moderator need 1, deliberation 2); more than one role is a moderator;
    /// moderator mode lacks a moderator role with `count >= 1`; a role's `min`
    /// exceeds its `count`; or a role's context is over
    /// [`MAX_ROLE_CONTEXT_BYTES`].
    pub fn validate(&self) -> Result<(), String> {
        if self.defaults.max_rounds == 0 {
            return Err("max_rounds must be >= 1".to_string());
        }
        self.council.validate()
    }
}

impl PolicyCouncil {
    fn validate(&self) -> Result<(), String> {
        if self.agents.is_some() && self.roles.is_some() {
            return Err("cannot specify both agents and roles — use one or the other".to_string());
        }
        self.validate_slots()?;
        self.validate_moderator()?;
        self.roles
            .iter()
            .flatten()
            .try_for_each(RoleConfig::validate)
    }

    fn validate_slots(&self) -> Result<(), String> {
        let static_slots = self.agents.as_ref().map(|a| a.len()).unwrap_or(0);
        let role_slots: usize = self.roles.iter().flatten().map(|r| r.count as usize).sum();
        let total_slots = static_slots + role_slots;
        match self.mode {
            PolicyMode::Passthrough if total_slots == 0 => {
                Err("mode: passthrough requires at least 1 effective agent slot".into())
            }
            PolicyMode::Moderator if total_slots == 0 => {
                Err("mode: moderator requires at least 1 effective agent slot".into())
            }
            PolicyMode::Deliberation if total_slots < 2 => Err(format!(
                "mode: deliberation requires at least 2 effective agent slots, got {total_slots}"
            )),
            _ => Ok(()),
        }
    }

    fn validate_moderator(&self) -> Result<(), String> {
        let moderator_roles: Vec<&RoleConfig> = self
            .roles
            .iter()
            .flatten()
            .filter(|r| r.moderator)
            .collect();
        if moderator_roles.len() > 1 {
            return Err(format!(
                "At most one role may have moderator: true, found {}",
                moderator_roles.len()
            ));
        }
        match (self.mode, moderator_roles.first()) {
            (PolicyMode::Moderator, None) => {
                Err("mode: moderator requires exactly one role with moderator: true".into())
            }
            (PolicyMode::Moderator, Some(r)) if r.count == 0 => {
                Err("mode: moderator role has count == 0; must be >= 1".into())
            }
            _ => Ok(()),
        }
    }
}

impl RoleConfig {
    /// Check that `min` is at most `count` and the context is at most
    /// [`MAX_ROLE_CONTEXT_BYTES`].
    fn validate(&self) -> Result<(), String> {
        if let Some(min) = self.min
            && min > self.count
        {
            return Err(format!(
                "role '{}' has min ({}) greater than count ({}) — unfillable",
                self.role, min, self.count
            ));
        }
        if let Some(context) = &self.context
            && context.len() > MAX_ROLE_CONTEXT_BYTES
        {
            return Err(format!(
                "role '{}' context is {} bytes; at most {MAX_ROLE_CONTEXT_BYTES}",
                self.role,
                context.len()
            ));
        }
        Ok(())
    }
}

/// A named role within a role-based policy. `C` is the context type, as on
/// [`PolicyConfig`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct RoleConfig<C = String> {
    /// Role identifier (e.g. "security", "coder", "reviewer").
    pub role: String,
    /// Desired number of agents for this role, the fill target (default: 1).
    #[serde(default = "default_role_count")]
    pub count: u8,
    /// Fewest agents the role runs with. Unset means `count`: the role must
    /// fill completely. Below `count`, the scheduler fills up to `count` and
    /// rejects the job only when fewer than `min` agents can be assigned.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min: Option<u8>,
    /// Capability glob patterns an agent must satisfy to fill this role.
    pub capabilities: Vec<String>,
    /// Pre-assigned agent IDs for this role. Must be ≤ `count`.
    /// Remaining slots are filled at runtime by capability matching.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pinned_agents: Option<Vec<String>>,
    /// If true, this role receives moderator-routed traffic.
    /// At most one role per policy may set this.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub moderator: bool,
    /// What every seat in this role, and no other seat, is told. Reaches the
    /// agent as `AgentContext.role_context` and is part of the policy id.
    /// At most [`MAX_ROLE_CONTEXT_BYTES`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<C>,
}

impl<C> Default for RoleConfig<C> {
    fn default() -> Self {
        Self {
            role: String::new(),
            count: default_role_count(),
            min: None,
            capabilities: Vec::new(),
            pinned_agents: None,
            moderator: false,
            context: None,
        }
    }
}

/// A named file reference in `nsed.yaml`, relative to the file's directory.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct ContextRef {
    pub name: String,
    pub path: String,
}

fn default_rounds() -> u32 {
    3
}

fn default_effort() -> f32 {
    0.6
}

fn default_role_count() -> u8 {
    1
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn job_timeout_nonzero_returns_some_duration() {
        let sla = PolicySla {
            job_timeout_secs: 600,
            response_sla_secs: None,
            max_tokens: None,
        };
        assert_eq!(sla.job_timeout(), Some(Duration::from_secs(600)));
    }

    #[test]
    fn job_timeout_zero_maps_to_none() {
        // Regression guard: `0` is the sentinel for "no explicit budget"
        // and must never be forwarded as a real deadline.
        let sla = PolicySla {
            job_timeout_secs: 0,
            response_sla_secs: None,
            max_tokens: None,
        };
        assert_eq!(sla.job_timeout(), None);
    }

    #[test]
    fn job_timeout_u64_max_preserved() {
        // Extreme value still round-trips — the helper is not a cap.
        let sla = PolicySla {
            job_timeout_secs: u64::MAX,
            response_sla_secs: None,
            max_tokens: None,
        };
        assert_eq!(sla.job_timeout(), Some(Duration::from_secs(u64::MAX)));
    }

    #[test]
    fn phase_timeout_secs_alias_deserializes() {
        // Legacy wire payloads still use `phase_timeout_secs`; the alias
        // must resolve it into the canonical `job_timeout_secs` field.
        let json = r#"{"phase_timeout_secs": 900}"#;
        let sla: PolicySla = serde_json::from_str(json).unwrap();
        assert_eq!(sla.job_timeout_secs, 900);
        assert_eq!(sla.job_timeout(), Some(Duration::from_secs(900)));
    }

    #[test]
    fn serialization_emits_canonical_job_timeout_secs_key() {
        let sla = PolicySla {
            job_timeout_secs: 120,
            response_sla_secs: None,
            max_tokens: None,
        };
        let json = serde_json::to_string(&sla).unwrap();
        assert!(
            json.contains("\"job_timeout_secs\":120"),
            "serialization must emit the canonical key, got: {json}"
        );
        assert!(
            !json.contains("phase_timeout_secs"),
            "legacy key must not appear in canonical output: {json}"
        );
    }
}

#[cfg(test)]
mod policy_tests {
    use super::*;

    /// Policies with the ids the orchestrator computed for them before the
    /// split (`sphera::scheduling::policy_registry::PolicyConfig::policy_id`
    /// at nsed-orchestrator cf4d2e3), one JSON document per fixture. They pin
    /// [`PolicyConfig::legacy_policy_id`].
    const LEGACY_GOLDEN: &[(&str, &str)] = &[
        (
            r#"{"agents":["alice","bob"],"max_rounds":2,"effort":0.7,"tags":["test"]}"#,
            "0aec63900ed825f742ca541d8f58fe88a75ab9d9ecc40a08e5f3fd76d48e5477",
        ),
        (
            r#"{"roles":[{"role":"reviewer","count":2,"capabilities":["lang:rust"]}],"max_rounds":3,"effort":0.85}"#,
            "c8ebbc096178394c35c57ee15116daa6fd015e7c0320bff87bc72453ce417a39",
        ),
        (
            r#"{"roles":[{"role":"council","count":3,"min":2,"capabilities":[]}],"max_rounds":3,"effort":0.6,"tags":["nsed:mid:0v1"],"public":true}"#,
            "2a1f452bcbbc8fd19bc08c5f97790634b742d569abe32bcbed1bebd22df60531",
        ),
        (
            r#"{"public":true,"tags":["nsed:mid:0v1"],"rounds":3,"roles":[{"capabilities":[],"min":2,"count":3,"role":"council"}]}"#,
            "2a1f452bcbbc8fd19bc08c5f97790634b742d569abe32bcbed1bebd22df60531",
        ),
        (
            r#"{"roles":[{"role":"moderator","count":1,"capabilities":["moderate"],"moderator":true,"context":"You chair the room."},{"role":"security","count":2,"min":1,"capabilities":["security:*"],"pinned_agents":["sec-1"],"context":"Check auth paths first.\nThen input handling."}],"max_rounds":4,"effort":0.75,"sla":{"job_timeout_secs":600,"response_sla_secs":120,"max_tokens":4096},"capabilities":["lang:rust"],"tags":["review"],"mode":"moderator","public":true}"#,
            "c0d1f6bc433a4fec03f7e04b8a7622d06029e99e346cd0f74e2815882b946296",
        ),
        (
            r#"{"roles":[{"role":"reviewer","count":2,"capabilities":["lang:rust"]}],"max_rounds":3,"effort":0.85,"variables":{"repo":"quorum-rs"}}"#,
            "c8ebbc096178394c35c57ee15116daa6fd015e7c0320bff87bc72453ce417a39",
        ),
    ];

    /// The canonical council JSON of each [`LEGACY_GOLDEN`] fixture and its
    /// policy id (SHA-256 of that JSON, computed outside this crate).
    const GOLDEN: &[(&str, &str)] = &[
        (
            r#"{"agents":["alice","bob"]}"#,
            "fa9607ec8d457643cfe221af8927514419a22667f00c2dfd28ec36c5e426f314",
        ),
        (
            r#"{"roles":[{"role":"reviewer","count":2,"capabilities":["lang:rust"]}]}"#,
            "a648ad3c54ac1f4feb3e83654f48550b9aff26e6c1f3d8025087c29ade64fe4a",
        ),
        (
            r#"{"roles":[{"role":"council","count":3,"min":2,"capabilities":[]}]}"#,
            "e8d9904421e544a3e443ccb036d91802d0d5d653e6b3fc1511fccd9e2accc6c8",
        ),
        (
            r#"{"roles":[{"role":"council","count":3,"min":2,"capabilities":[]}]}"#,
            "e8d9904421e544a3e443ccb036d91802d0d5d653e6b3fc1511fccd9e2accc6c8",
        ),
        (
            r#"{"roles":[{"role":"moderator","count":1,"capabilities":["moderate"],"moderator":true,"context":"You chair the room."},{"role":"security","count":2,"min":1,"capabilities":["security:*"],"pinned_agents":["sec-1"],"context":"Check auth paths first.\nThen input handling."}],"capabilities":["lang:rust"],"mode":"moderator"}"#,
            "2a6af458a51fd785e00fd023fa1cecf6189d0cf922fdf980e86bcec8aa75653f",
        ),
        (
            r#"{"roles":[{"role":"reviewer","count":2,"capabilities":["lang:rust"]}]}"#,
            "a648ad3c54ac1f4feb3e83654f48550b9aff26e6c1f3d8025087c29ade64fe4a",
        ),
    ];

    fn policy(json: &str) -> PolicyConfig {
        serde_json::from_str(json).unwrap()
    }

    #[test]
    fn legacy_ids_equal_the_ids_the_orchestrator_handed_out() {
        for (json, id) in LEGACY_GOLDEN {
            assert_eq!(policy(json).legacy_policy_id(), *id, "fixture {json}");
        }
    }

    #[test]
    fn the_policy_id_is_the_hash_of_the_canonical_council() {
        for ((json, _), (canonical, id)) in LEGACY_GOLDEN.iter().zip(GOLDEN) {
            let p = policy(json);
            assert_eq!(serde_json::to_string(&p.council).unwrap(), *canonical);
            assert_eq!(p.policy_id(), *id, "fixture {json}");
        }
    }

    #[test]
    fn the_flat_wire_json_reads_and_writes_listed() {
        let (json, _) = LEGACY_GOLDEN[4];
        let p = policy(json);
        assert!(p.listing.listed, "`public` is read as `listed`");
        assert_eq!(p.listing.tags, Some(vec!["review".to_string()]));
        assert_eq!(p.defaults.max_rounds, 4);
        let council = GOLDEN[4].0.trim_end_matches('}');
        assert_eq!(
            serde_json::to_string(&p).unwrap(),
            format!(
                r#"{council},"max_rounds":4,"effort":0.75,"sla":{{"job_timeout_secs":600,"response_sla_secs":120,"max_tokens":4096}},"tags":["review"],"listed":true}}"#
            ),
            "the council first, then the job defaults, then the listing"
        );
        assert_eq!(policy(&serde_json::to_string(&p).unwrap()), p);
    }

    #[test]
    fn variables_round_trip_and_stay_out_of_the_registered_policy() {
        let p = policy(LEGACY_GOLDEN[5].0);
        let again: PolicyConfig =
            serde_json::from_str(&serde_json::to_string(&p).unwrap()).unwrap();
        assert_eq!(
            again.defaults.variables.as_ref().unwrap()["repo"],
            "quorum-rs"
        );
        assert_eq!(p.without_variables(), policy(LEGACY_GOLDEN[1].0));
    }

    #[test]
    fn listing_and_job_defaults_keep_the_id() {
        let base = policy(LEGACY_GOLDEN[4].0);
        let mut changed = base.clone();
        changed.listing.listed = false;
        changed.listing.tags = Some(vec!["other".into(), "jurisdiction:eu".into()]);
        changed.defaults.max_rounds = 9;
        changed.defaults.effort = 0.1;
        changed.defaults.sla = None;
        assert_eq!(changed.policy_id(), base.policy_id());
        assert_ne!(changed.legacy_policy_id(), base.legacy_policy_id());
    }

    #[test]
    fn every_council_field_is_part_of_the_id() {
        let base = policy(LEGACY_GOLDEN[1].0);
        let mut with_min = base.clone();
        with_min.council.roles.as_mut().unwrap()[0].min = Some(1);
        let mut with_context = base.clone();
        with_context.council.roles.as_mut().unwrap()[0].context = Some("Review for safety.".into());
        let mut gated = base.clone();
        gated.council.capabilities = Some(vec!["lang:go".into()]);
        let mut passthrough = base.clone();
        passthrough.council.mode = PolicyMode::Passthrough;
        let ids: std::collections::HashSet<_> =
            [&base, &with_min, &with_context, &gated, &passthrough]
                .iter()
                .map(|p| p.policy_id())
                .collect();
        assert_eq!(ids.len(), 5);
    }

    fn valid() -> PolicyConfig {
        policy(LEGACY_GOLDEN[4].0)
    }

    fn rejected(p: PolicyConfig, needle: &str) {
        let err = p.validate().unwrap_err();
        assert!(err.contains(needle), "{err:?} should mention {needle:?}");
    }

    #[test]
    fn default_is_what_an_empty_document_reads_as() {
        let empty = policy("{}");
        assert_eq!(PolicyConfig::default(), empty);
        assert_eq!(
            serde_json::to_string(&PolicyConfig::<String>::default()).unwrap(),
            serde_json::to_string(&empty).unwrap()
        );
        assert_eq!(PolicyConfig::default().policy_id(), empty.policy_id());
        let role: RoleConfig = serde_json::from_str(r#"{"role":"","capabilities":[]}"#).unwrap();
        assert_eq!(RoleConfig::default(), role);
    }

    #[test]
    fn validate_accepts_the_golden_policies() {
        for (json, _) in LEGACY_GOLDEN {
            policy(json).validate().unwrap();
        }
        valid().validate().unwrap();
    }

    #[test]
    fn validate_rejects_zero_rounds() {
        let mut p = valid();
        p.defaults.max_rounds = 0;
        rejected(p, "max_rounds");
    }

    #[test]
    fn validate_rejects_agents_with_roles() {
        let mut p = valid();
        p.council.agents = Some(vec!["a".into(), "b".into()]);
        rejected(p, "both agents and roles");
    }

    #[test]
    fn validate_counts_slots_per_mode() {
        let mut empty = valid();
        empty.council.roles = Some(vec![]);
        let mut passthrough = empty.clone();
        passthrough.council.mode = PolicyMode::Passthrough;
        rejected(passthrough, "passthrough requires at least 1");
        rejected(empty.clone(), "moderator requires at least 1");
        empty.council.mode = PolicyMode::Deliberation;
        rejected(empty, "at least 2 effective agent slots, got 0");
        let one = policy(r#"{"agents":["solo"],"max_rounds":1,"mode":"passthrough"}"#);
        one.validate().unwrap();
    }

    #[test]
    fn validate_enforces_one_working_moderator_role() {
        let mut two = valid();
        two.council.roles.as_mut().unwrap()[1].moderator = true;
        rejected(two, "At most one role");

        let mut none = valid();
        none.council.roles.as_mut().unwrap()[0].moderator = false;
        rejected(none, "exactly one role with moderator: true");

        let mut idle = valid();
        idle.council.roles.as_mut().unwrap()[0].count = 0;
        rejected(idle, "count == 0");
    }

    #[test]
    fn validate_rejects_min_above_count() {
        let mut p = valid();
        p.council.roles.as_mut().unwrap()[1].min = Some(3);
        rejected(p, "min (3) greater than count (2)");
    }

    #[test]
    fn validate_caps_role_context() {
        let mut p = valid();
        p.council.roles.as_mut().unwrap()[0].context = Some("x".repeat(MAX_ROLE_CONTEXT_BYTES));
        p.validate().unwrap();
        p.council.roles.as_mut().unwrap()[0].context = Some("x".repeat(MAX_ROLE_CONTEXT_BYTES + 1));
        rejected(p, "at most 65536");
    }
}
