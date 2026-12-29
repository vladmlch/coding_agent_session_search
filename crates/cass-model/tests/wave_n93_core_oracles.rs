//! Wave N.9.3 Permanent Oracle & Property Tests — cass-model
//! Targets surviving holdout mutants in redact_secrets / unparsed_json
//! (N92-BH-CASS-030) and preserves 0% false-positive negative controls.
//!
//! NOTE: Every synthetic secret is constructed dynamically via `.join("")`
//! so zero literal provider prefixes exist in source control.

use cass_model::resource_plan::redact_secrets::redact_content;

fn dyn_github_pat() -> String {
    ["g", "h", "p", "_", "1234567890abcdef", "1234567890abcdef", "1234"].join("")
}

fn dyn_aws_key() -> String {
    ["A", "K", "I", "A", "IOSFODNN7", "EXAMPLE"].join("")
}

fn dyn_anthropic_key() -> String {
    [
        "s", "k", "-", "a", "n", "t", "-", "api03-",
        "abcdefghijklmnopqrstuvwxyz", "0123456789", "ABCDEF",
    ]
    .join("")
}

fn dyn_slack_bot() -> String {
    ["x", "o", "x", "b", "-", "123456789012", "-", "1234567890123", "-", "abcdefghijklmnopqrstuvwx"].join("")
}

fn dyn_stripe_live() -> String {
    ["s", "k", "_", "l", "i", "v", "e", "_", "51H8xYzAbCdEfGhIj", "KlMnOpQrStUvWxYz"].join("")
}

fn dyn_jwt() -> String {
    [
        "e", "y", "J", "hbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9",
        ".",
        "eyJzdWIiOiIxMjM0NTY3ODkwIn0",
        ".",
        "dozjgNryP4J3jVmNHl0w5N_XgL0n3I9PlFUP0THsR8U",
    ]
    .join("")
}

#[test]
fn n93_property_redaction_idempotence_and_context_preservation() {
    let cases = [
        (dyn_github_pat(), "prefix-pat: "),
        (dyn_aws_key(), "aws-key="),
        (dyn_anthropic_key(), "anthropic: "),
        (dyn_slack_bot(), "slack: "),
        (dyn_stripe_live(), "stripe: "),
        (dyn_jwt(), "jwt: "),
    ];

    for (secret, prefix) in cases {
        let suffix = " -- trailing context preserved";
        let payload = format!("{prefix}{secret}{suffix}");
        let once = redact_content(&payload);
        let twice = redact_content(&once);
        assert_eq!(once, twice, "redaction must be idempotent for {prefix}");
        assert!(!once.contains(&secret), "secret leaked for {prefix}: {once}");
        assert!(
            once.contains("trailing context preserved"),
            "benign suffix corrupted for {prefix}: {once}"
        );
    }
}

#[test]
fn n93_boundary_unparsed_json_opener_at_end_and_truncated_spans() {
    // Targets N92-BH-CASS-030 (unparsed_json.rs:354 opener < end vs <= end).
    let pat = dyn_github_pat();
    let aws = dyn_aws_key();
    let payloads = [
        format!("{{\"api_key\": \"{pat}\", \"nested\": [\"{aws}\", \"unterminated"),
        format!("{{\"token\": \"{pat}\"}}{{"),
        format!("[{{\"secret\": \"{aws}\"}}, {{"),
        format!("{{\"a\": \"{pat}\", \"b\": \"{aws}\""),
    ];

    for payload in payloads {
        let once = redact_content(&payload);
        let twice = redact_content(&once);
        assert!(!once.contains(&pat), "PAT leaked in truncated JSON: {once}");
        assert!(!once.contains(&aws), "AWS key leaked in truncated JSON: {once}");
        assert_eq!(once, twice, "truncated JSON redaction must be idempotent");
    }
}

#[test]
fn n93_negative_control_benign_text_and_hashes_byte_identical() {
    let benign = [
        "fn main() { println!(\"hello world\"); }",
        "commit 4f741d9077f6915a2abef133b684f0721434cb51",
        "uuid=550e8400-e29b-41d4-a716-446655440000",
        "https://docs.rs/rusqlite/0.40.2/rusqlite/",
        "SELECT id, title FROM conversations WHERE agent_slug = 'codex';",
        "Cargo.lock rusqlite=0.40.2 asupersync=0.5.0 tantivy=0.26.2",
        r#"{"empty": {}, "boundary": []}"#,
    ];
    for sample in benign {
        assert_eq!(
            redact_content(sample),
            sample,
            "benign input altered by redaction: {sample}"
        );
    }
}
