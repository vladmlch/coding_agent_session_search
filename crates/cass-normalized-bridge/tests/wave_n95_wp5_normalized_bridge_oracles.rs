//! Wave N.9.5 WP-5 (CASS): FAD->CASS Normalized Bridge Conversion Oracles.
use cass_normalized_bridge::{packet_message_from_normalized, packet_snippet_from_normalized};
use franken_agent_types::{NormalizedMessage, NormalizedSnippet};
use serde_json::json;
use std::path::PathBuf;

#[test]
fn wp_5_cass_normalized_bridge_preserves_message_and_snippet_fields() {
    let snip = NormalizedSnippet {
        file_path: Some(PathBuf::from("src/main.rs")),
        start_line: Some(10),
        end_line: Some(20),
        language: Some("rust".into()),
        snippet_text: Some("fn main() {}".into()),
    };
    let ps = packet_snippet_from_normalized(&snip);
    assert_eq!(ps.file_path.as_deref(), Some("src/main.rs"));
    assert_eq!(ps.language.as_deref(), Some("rust"));
    assert_eq!(ps.start_line, Some(10));
    assert_eq!(ps.end_line, Some(20));
    assert_eq!(ps.snippet_text.as_deref(), Some("fn main() {}"));

    let msg = NormalizedMessage {
        idx: 3,
        role: "assistant".into(),
        author: Some("codex".into()),
        created_at: Some(1_700_000_000_000),
        content: "cross-repo bridge verified".into(),
        extra: json!({"ok": true}),
        snippets: vec![snip],
        invocations: Vec::new(),
    };
    let pm = packet_message_from_normalized(&msg);
    assert_eq!(pm.idx, 3);
    assert_eq!(pm.role, "assistant");
    assert_eq!(pm.author.as_deref(), Some("codex"));
    assert_eq!(pm.created_at, Some(1_700_000_000_000));
    assert_eq!(pm.content, "cross-repo bridge verified");
    assert_eq!(pm.extra_json, json!({"ok": true}));
    assert!(pm.message_id.is_none());
    assert_eq!(pm.snippets.len(), 1);
    let nested = &pm.snippets[0];
    assert_eq!(nested.file_path, ps.file_path);
    assert_eq!(nested.start_line, ps.start_line);
    assert_eq!(nested.end_line, ps.end_line);
    assert_eq!(nested.language, ps.language);
    assert_eq!(nested.snippet_text, ps.snippet_text);
}
