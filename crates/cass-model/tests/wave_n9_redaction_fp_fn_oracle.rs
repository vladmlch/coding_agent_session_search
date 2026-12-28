//! Wave N.9.1 Redaction Privacy False-Positive / False-Negative Ground-Truth Oracle (G04).
//!
//! Enforces 100% recall (zero false negatives) and zero residual sensitive fragments across
//! all supported secret classes, plus redaction idempotence and zero false positives on
//! benign developer text, identifiers, hashes, code, and paths.

use cass_model::resource_plan::redact_secrets::{
    is_sensitive_json_field, redact_content, redact_json, redact_text,
};
use serde_json::json;

#[test]
fn redaction_true_positives_zero_false_negatives_and_zero_residual_fragments() {
    let synthetic_secrets: &[(&str, &str, &[&str])] = &[
        (
            "openai_key",
            concat!("export OPENAI_API_KEY=sk-", "proj-abcdefghijklmnopqrstuvwxyz1234567890"),
            &["abcdefghijklmnopqrstuvwxyz1234567890", "sk-proj-"],
        ),
        (
            "github_pat",
            concat!("token: gh", "p_ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789"),
            &["ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789"],
        ),
        (
            "aws_access_key",
            concat!("AWS_ACCESS_KEY_ID=AK", "IAIOSFODNN7EXAMPLE"),
            &["IAIOSFODNN7EXAMPLE"],
        ),
        (
            "aws_session_token",
            "aws_session_token=FwoGZXIvYXdzEBYaDExampleSessionTokenValue1234567890",
            &["FwoGZXIvYXdzEBYaDExampleSessionTokenValue1234567890"],
        ),
        (
            "bearer_jwt",
            "Authorization: Bearer eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.dozjgNryP4J3jVmNHl0w5N_XgL0n3I9PlFUP0THsR8U",
            &["eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9", "dozjgNryP4J3jVmNHl0w5N_XgL0n3I9PlFUP0THsR8U"],
        ),
        (
            "private_key_pem",
            "-----BEGIN RSA PRIVATE KEY-----\nMIIEpAIBAAKCAQEA1234567890abcdef\n-----END RSA PRIVATE KEY-----",
            &["MIIEpAIBAAKCAQEA1234567890abcdef"],
        ),
        (
            "slack_token",
            concat!("SLACK_TOKEN=xo", "xb-123456789012-123456789012-abcdefghijklmnopqrstuvwx"),
            &["123456789012-123456789012", "abcdefghijklmnopqrstuvwx"],
        ),
        (
            "anthropic_key",
            concat!("ANTHROPIC_API_KEY=sk-", "ant-api03-abcdefghijklmnopqrstuvwxyz0123456789"),
            &["ant-api03-abcdefghijklmnopqrstuvwxyz0123456789"],
        ),
        (
            "db_url_password",
            "DATABASE_URL=postgres://admin:SuperSecretPass99!@db.example.com:5432/prod",
            &["SuperSecretPass99!"],
        ),
        (
            "stripe_live_key",
            concat!("STRIPE_KEY=sk_", "live_51H9xY2zAbCdEfGhIjKlMnOpQrStUvWx"),
            &["51H9xY2zAbCdEfGhIjKlMnOpQrStUvWx"],
        ),
        (
            "google_api_key",
            concat!("GOOGLE_KEY=AI", "zaSyDaGmWKa4JsXZ-HjGw7ISLn_3namBGewQe"),
            &["SyDaGmWKa4JsXZ-HjGw7ISLn_3namBGewQe"],
        ),
        (
            "gitlab_pat",
            concat!("GITLAB_TOKEN=gl", "pat-AbCdEfGhIjKlMnOpQrStUvWx"),
            &["AbCdEfGhIjKlMnOpQrStUvWx"],
        ),
        (
            "generic_password_assignment",
            "db_password=UltraSecretDbPassword2026",
            &["UltraSecretDbPassword2026"],
        ),
    ];

    let mut fn_cases = Vec::new();
    let mut residual_cases = Vec::new();
    for (label, sample, forbidden_fragments) in synthetic_secrets {
        let out = redact_content(sample);
        if out == *sample {
            fn_cases.push(*label);
        }
        for frag in *forbidden_fragments {
            if out.contains(frag) {
                residual_cases.push((*label, *frag, out.clone()));
            }
        }
        let out2 = redact_content(&out);
        assert_eq!(out2, out, "Redaction is not idempotent for {label}");
    }
    assert!(
        fn_cases.is_empty(),
        "False negatives in redaction (100% recall required): missed={fn_cases:?}"
    );
    assert!(
        residual_cases.is_empty(),
        "Residual sensitive fragments leaked after redaction: {residual_cases:?}"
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
        ("url_no_creds", "https://github.com/vladmlch/frankensearch/tree/wave-n9.1/integrated-rc"),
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
        let out_content = redact_content(sample);
        if out_content != *sample {
            fp_cases.push((*label, format!("redact_content:{out_content}")));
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
            "api_key": concat!("sk-", "proj-secretvalue1234567890"),
            "password": "my-secret-password",
            "safe_count": 42
        }
    });
    let redacted = redact_json(&payload);
    assert_eq!(redacted["workspace_path"], "/repo/app");
    assert_eq!(redacted["nested"]["safe_count"], 42);
    let ak = redacted["nested"]["api_key"].as_str().unwrap_or_default();
    let pw = redacted["nested"]["password"].as_str().unwrap_or_default();
    assert!(!ak.contains("secretvalue1234567890"), "residual api_key fragment: {ak}");
    assert!(!pw.contains("my-secret-password"), "residual password fragment: {pw}");
}
