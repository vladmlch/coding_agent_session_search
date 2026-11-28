#![recursion_limit = "512"]
#![cfg_attr(not(test), deny(unsafe_code))]

pub use cass_model::{model, resource_plan};
pub mod connectors;
pub mod source_onboarding;
pub mod sources;

#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub mod test_support;
