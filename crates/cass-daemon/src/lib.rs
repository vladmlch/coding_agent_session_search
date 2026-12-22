#![recursion_limit = "512"]
#![cfg_attr(not(test), deny(unsafe_code))]

#[cfg(unix)]
pub mod daemon;
