#![recursion_limit = "512"]
#![cfg_attr(not(test), deny(unsafe_code))]

#[cfg(test)]
use cass_connectors::source_onboarding;
pub use cass_connectors::{connectors, sources};
use cass_model::model::paths::default_data_dir;
pub use cass_model::{model, search_defaults, subsystem_coverage_matrix};
pub mod bookmarks;
pub mod franken_sync;
pub mod raw_mirror;
pub mod storage;
