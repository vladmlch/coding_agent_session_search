#![recursion_limit = "512"]
#![cfg_attr(not(test), deny(unsafe_code))]

pub mod command;
pub mod database;
pub mod fixtures;

pub use fixtures::{
    ConversationFixtureBuilder, MultiSourceConversationBuilder, SnippetSpec, fixture_amp,
    fixture_claude_code, fixture_cline, fixture_codex, fixture_gemini, fixture_opencode,
    multi_source_fixtures,
};
