//! Wave N.9.5 WP-4 (CASS): Modern Codex Format Parsing & Output Cap Oracles.
use cass_codex_format::{MAX_INDEXED_TOOL_OUTPUT_CHARS, modern_codex_message};
use serde_json::json;

#[test]
fn wp_4_cass_codex_format_cap_and_rejects_malformed_payloads() {
    assert_eq!(MAX_INDEXED_TOOL_OUTPUT_CHARS, 128 * 1024);
    assert!(modern_codex_message(&json!({})).is_none());
    assert!(modern_codex_message(&json!({"type": "unknown_event"})).is_none());
}

#[test]
fn wp_4_cass_codex_bound_is_applied_to_unicode_output() {
    // Independent contractual value: this must catch a change to the cap.
    const LIMIT: usize = 128 * 1024;
    const PREFIX: &str = "[Tool output: unicode]\n";
    const MARKER: &str = "\n[truncated 3 additional chars from tool output]";
    let render = |output: String| {
        modern_codex_message(&json!({
            "type": "response_item",
            "payload": {
                "type": "function_call_output",
                "call_id": "unicode",
                "output": output,
            },
        }))
        .expect("valid function call output")
        .content
    };

    let below = "🦀".repeat(LIMIT - 1);
    let at = "🦀".repeat(LIMIT);
    assert!(render(below.clone()).strip_prefix(PREFIX) == Some(below.as_str()));
    assert!(render(at.clone()).strip_prefix(PREFIX) == Some(at.as_str()));
    let over = render(format!("{at}你好🙂"));
    assert!(
        over.strip_prefix(PREFIX)
            .and_then(|s| s.strip_suffix(MARKER))
            == Some(at.as_str())
    );
}
