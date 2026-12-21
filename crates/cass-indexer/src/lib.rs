#![recursion_limit = "512"]
#![cfg_attr(not(test), deny(unsafe_code))]

pub mod connector_ingest_diagnostics;
pub mod indexer;
pub mod topology_budget;
