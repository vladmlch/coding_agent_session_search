#![recursion_limit = "512"]
#![cfg_attr(not(test), deny(unsafe_code))]

use cass_model::{model, resource_plan};
use cass_storage::franken_sync;
#[cfg(test)]
use cass_storage::storage;
pub mod viewer_extensions;
