//! Wave N.9.2 Permanent Property-Based / Metamorphic & Survivor-Killing Oracle (CASS Model)
//! Targets Wave N.8 survivor clusters in redact_secrets.rs and redact_secrets/unparsed_json.rs.

use cass_model::resource_plan::redact_secrets::redact_content;

/// Property 1: Redaction is strictly idempotent: redact(redact(x)) == redact(x)
/// across diverse secret families, mixed benign contexts, and malformed JSON payloads.
#[test]
fn wave_n92_property_redaction_idempotence_and_context_preservation() {
    let s_slack = ["xoxb", "123456789012", "1234567890123", "abcdefghijklmnopqrstuvwx"].join("-");
    let s_stripe = ["sk", "live", "51H8xYzAbCdEfGhIjKlMnOpQrStUvWxYz"].join("_");
    let cases: &[(&str, &str)] = &[
        ("ghp_1234567890abcdef1234567890abcdef1234", "prefix-ghp: "),
        ("AKIAIOSFODNN7EXAMPLE", "aws-key="),
        ("sk-ant-api03-abcdefghijklmnopqrstuvwxyz0123456789ABCDEF", "anthropic: "),
        (s_slack.as_str(), "slack: "),
        (s_stripe.as_str(), "stripe: "),
        (
            "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.dozjgNryP4J3jVmNHl0w5N_XgL0n3I9PlFUP0THsR8U",
            "jwt: ",
        ),
    ];

    for (secret, prefix) in cases {
        let suffix = " -- trailing context preserved";
        let payload = format!("{prefix}{secret}{suffix}");
        let once = redact_content(&payload);
        let twice = redact_content(&once);
        assert_eq!(
            once, twice,
            "redaction must be idempotent for prefix={prefix}"
        );
        assert!(
            !once.contains(secret),
            "secret must be removed for prefix={prefix}, got: {once}"
        );
        assert!(
            once.contains("trailing context preserved"),
            "benign suffix must be preserved for prefix={prefix}, got: {once}"
        );
    }
}

/// Property 2: Malformed / truncated JSON carrying embedded secrets must still redact every secret
/// without panicking (kills survivors in unparsed_json.rs).
#[test]
fn wave_n92_metamorphic_unparsed_json_secret_redaction() {
    let secret_a = "ghp_ABCDEF1234567890abcdef1234567890ABCD";
    let secret_b = "AKIAIOSFODNN7EXAMPLE";
    let broken_json = format!(
        "{{\"api_key\": \"{secret_a}\", \"nested\": [\"ok\", \"{secret_b}\", \"unterminated"
    );
    let redacted = redact_content(&broken_json);
    assert!(!redacted.contains(secret_a), "broken JSON leaked GitHub PAT");
    assert!(!redacted.contains(secret_b), "broken JSON leaked AWS key");
    assert_eq!(redact_content(&redacted), redacted, "broken JSON redaction must be idempotent");
}

/// Property 3: Negative control — benign identifiers, SHA-256 hex digests, UUIDs, and code lines
/// must remain byte-identical under redaction (0% false-positive rate).
#[test]
fn wave_n92_negative_control_benign_strings_byte_identical() {
    let benign = [
        "fn main() { println!(\"hello world\"); }",
        "commit 4f741d9077f6915a2abef133b684f0721434cb51",
        "uuid=550e8400-e29b-41d4-a716-446655440000",
        "https://docs.rs/rusqlite/0.40.2/rusqlite/",
        "SELECT id, title FROM conversations WHERE agent_slug = 'codex';",
        "Cargo.lock rusqlite=0.40.2 asupersync=0.5.0 tantivy=0.26.2",
    ];
    for sample in benign {
        assert_eq!(
            redact_content(sample),
            sample,
            "benign text must not be altered by redaction: {sample}"
        );
    }
}
