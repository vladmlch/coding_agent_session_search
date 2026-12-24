#![recursion_limit = "512"]
#![cfg_attr(not(test), deny(unsafe_code))]

#[cfg(test)]
use cass_connectors::source_onboarding;
#[cfg(test)]
pub use cass_connectors::connectors;
pub mod sources {
    pub mod provenance {
        pub use cass_model::path_to_safe_dirname;
        pub use cass_provenance::{LOCAL_SOURCE_ID, Origin, Source, SourceFilter, SourceKind};
    }
}
use cass_model::model::paths::default_data_dir;
pub use cass_model::{model, search_defaults, subsystem_coverage_matrix};
pub mod bookmarks;
pub mod franken_sync;
pub mod raw_mirror;
pub mod storage;
