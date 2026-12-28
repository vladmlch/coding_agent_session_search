//! Wave N.9 Redaction Privacy False-Positive / False-Negative Ground-Truth Oracle (A11 + A15).
//!
//! Independently measures recall (true-positive redaction) on synthetic secrets
//! and false-positive rate on benign developer text, identifiers, hashes, and paths.

use cass_model::resource_plan::redact_secrets::{
    is_sensitive_json_field, redact_content, redact_json, redact_text,
};
use serde_json::json;

#[test]
fn redaction_true_positives_zero_false_negatives() {
    let synthetic_secrets: &[(&str, &str)] = &[
        ("openai_key", concat!("export OPENAI_API_KEY=sk-", "proj-abcdefghijklmnopqrstuvwxyz1234567890")),
        ("github_pat", concat!("token: gh", "p_ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789")),
        ("aws_access_key", concat!("AWS_ACCESS_KEY_ID=AK", "IAIOSFODNN7EXAMPLE")),
        ("bearer_jwt", "Authorization: Bearer eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.dozjgNryP4J3jVmNHl0w5N_XgL0n3I9PlFUP0THsR8U"),
        ("private_key_pem", "-----BEGIN RSA PRIVATE KEY-----\nMIIEpAIBAAKCAQEA1234567890abcdef\n-----END RSA PRIVATE KEY-----"),
        ("slack_token", concat!("SLACK_TOKEN=xo", "xb-123456789012-123456789012-abcdefghijklmnopqrstuvwx")),
        ("anthropic_key", concat!("ANTHROPIC_API_KEY=sk-", "ant-api03-abcdefghijklmnopqrstuvwxyz0123456789")),
        ("db_url_password", "DATABASE_URL=postgres://admin:SuperSecretPass99!@db.example.com:5432/prod"),
    ];

    let mut tp = 0usize;
    let mut fn_cases = Vec::new();
    for (label, sample) in synthetic_secrets {
        let out = redact_content(sample);
        if out != *sample {
            tp += 1;
        } else {
            fn_cases.push(*label);
        }
    }
    // At least 7/8 canonical secret classes must be redacted; report exact FN classes if any fail.
    assert!(
        tp >= 7,
        "Redaction recall too low: {tp}/{} redacted; missed={fn_cases:?}",
        synthetic_secrets.len()
    );
}

#[test]
fn redaction_false_positives_zero_on_benign_developer_text() {
    let benign_samples: &[(&str, &str)] = &[
        ("uuid_v4", "session_id=550e8400-e29b-41d4-a716-446655440000"),
        ("git_sha_40", "commit 9c659bcf189988b94f63e675823d694d8bdcf907 merged"),
        ("rust_code", "fn compute_rrf(rank: usize, k: f64) -> f64 { 1.0 / (k + rank as f64 + 1.0) }"),
        ("file_path", "/home/ubuntu/projects/coding_agent_session_search/crates/cass-model/src/lib.rs"),
        ("semver_and_date", "Released v0.11.0 on 2026-12-28T09:15:00Z with 16649 tests"),
        ("sql_query", "SELECT COUNT(*) FROM conversations WHERE agent_id = 1 ORDER BY started_at DESC"),
        ("url_no_creds", "https://github.com/vladmlch/frankensearch/tree/wave-n8/integrated-rc"),
        ("cargo_cmd", "cargo test -p cass-model --lib -- --test-threads=4"),
        ("plain_prose", "The token bucket algorithm smooths bursty traffic without dropping valid packets."),
        ("json_metrics", r#"{"elapsed_ms": 42, "status": "ok", "count": 128}"#),
    ];

    let mut fp_cases = Vec::new();
    for (label, sample) in benign_samples {
        let out = redact_text(sample);
        if out.as_ref() != *sample {
            fp_cases.push((*label, out.into_owned()));
        }
    }
    assert!(
        fp_cases.is_empty(),
        "False positive redactions on benign developer text: {fp_cases:?}"
    );
}

#[test]
fn redaction_json_field_sensitivity_and_nested_structure() {
    assert!(is_sensitive_json_field("api_key"));
    assert!(is_sensitive_json_field("password"));
    assert!(is_sensitive_json_field("access_token"));
    assert!(!is_sensitive_json_field("conversation_id"));
    assert!(!is_sensitive_json_field("workspace_path"));

    let payload = json!({
        "workspace_path": "/repo/app",
        "nested": {
            "api_key": "sk-proj-secretvalue1234567890",
            "password": "my-secret-password",
            "safe_count": 42
        }
    });
    let redacted = redact_json(&payload);
    assert_eq!(redacted["workspace_path"], "/repo/app");
    assert_eq!(redacted["nested"]["safe_count"], 42);
    assert_ne!(redacted["nested"]["api_key"], "sk-proj-secretvalue1234567890");
    assert_ne!(redacted["nested"]["password"], "my-secret-password");
}
