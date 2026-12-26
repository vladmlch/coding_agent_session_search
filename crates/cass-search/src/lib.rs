#![recursion_limit = "512"]
#![cfg_attr(not(test), deny(unsafe_code))]

#[cfg(test)]
mod connectors {
    pub use franken_agent_types::{NormalizedConversation, NormalizedMessage, NormalizedSnippet};
}
mod sources {
    pub use cass_provenance as provenance;
}
use cass_model::model::paths::{path_identities_match, stored_path_identity_matches};
#[cfg(test)]
use cass_model::{model, subsystem_coverage_matrix};
#[cfg(feature = "answer-pack")]
use cass_model::robot_budget_envelope;
use cass_model::{
    daemon_runtime_state, resource_plan, root_cause_taxonomy, search_defaults,
};
use cass_storage::{franken_sync, storage};
use cass_viewer_extensions::viewer_extensions;

pub mod crash_replay;
pub mod explainability;
pub mod policy_registry;
pub mod query_cost_planner;
pub mod root_cause_projection;
pub mod search;
pub mod search_quality_eval;
