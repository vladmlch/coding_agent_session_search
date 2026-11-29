#![recursion_limit = "512"]
#![cfg_attr(not(test), deny(unsafe_code))]

pub use cass_connectors::{connectors, sources};
pub use cass_model::{model, search_defaults, subsystem_coverage_matrix};
use cass_model::model::paths::default_data_dir;
#[cfg(test)]
use cass_connectors::source_onboarding;
pub mod bookmarks;
pub mod franken_sync;
pub mod raw_mirror;
pub mod storage;
