//! Wave N.9.5 WP-4 (CASS): Modern Codex Format Parsing & Output Cap Oracles.
use cass_codex_format::{modern_codex_message, MAX_INDEXED_TOOL_OUTPUT_CHARS};
use serde_json::json;

#[test]
fn wp_4_cass_codex_format_cap_and_rejects_malformed_payloads() {
    assert_eq!(MAX_INDEXED_TOOL_OUTPUT_CHARS, 128 * 1024);
    assert!(modern_codex_message(&json!({})).is_none());
    assert!(modern_codex_message(&json!({"type": "unknown_event"})).is_none());
}
