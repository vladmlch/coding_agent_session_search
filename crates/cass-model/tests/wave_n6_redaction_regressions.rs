use cass_model::resource_plan::redact_secrets::{
    MemoizingRedactor, is_sensitive_json_field, redact_json, redact_text,
};
use serde_json::json;

#[test]
fn def_n6_a10_01_memoizing_redactor_redact_json_matches_embedded_json() {
    let payload = json!({
        "embedded": "{\"api_key\": \"super_secret_embedded_value_9999\", \"safe\": \"ok\"}",
        "truncated": "\"password\": \"truncated_secret_value_8888\""
    });
    let uncached = redact_json(&payload);
    let mut memo = MemoizingRedactor::default();
    let cached = memo.redact_json(&payload);
    assert_eq!(uncached, cached);
    let rendered = serde_json::to_string(&cached).unwrap();
    assert!(!rendered.contains("super_secret_embedded_value_9999"));
    assert!(!rendered.contains("truncated_secret_value_8888"));
    assert!(rendered.contains("ok"));
}

#[test]
fn def_n6_a10_02_expanded_secret_classes_and_github_len() {
    let gh40 = format!("ghp_{}", "a1b2c3d4e5".repeat(4));
    let gh_under = format!("ghp_{}_{}", "a1b2c3d4e5".repeat(2), "f6g7h8i9j0".repeat(2));
    let samples: [(&str, &[&str]); 9] = [
        (gh40.as_str(), &["a1b2c3d4e5"]),
        (gh_under.as_str(), &["a1b2c3d4e5", "f6g7h8i9j0"]),
        ("sk-svcacct-abcdefghij1234567890XYZ", &["abcdefghij1234567890XYZ"]),
        ("AIzaSyDaGmWKa4JsXZ-HjGw7ISLn_3namBGewQe", &["DaGmWKa4JsXZ", "3namBGewQe"]),
        ("glpat-abcdefghijklmnopqrst1234", &["abcdefghijklmnopqrst1234"]),
        ("xapp-1-A0123456789-9876543210-abcdef", &["A0123456789", "9876543210"]),
        ("whsec_1234567890abcdefghijklmnop", &["1234567890abcdefghijklmnop"]),
        ("rediss://user:pass@redis.internal:6379/0", &["user:pass"]),
        ("amqps://user:pass@mq.internal:5671/vhost", &["user:pass"]),
    ];
    for (s, forbidden) in samples {
        let out = redact_text(s);
        assert_ne!(out.as_ref(), s, "secret leaked: {s}");
        for frag in forbidden {
            assert!(!out.contains(frag), "residual secret fragment '{frag}' leaked in '{out}'");
        }
    }
}

#[test]
fn def_n6_a10_05_06_http_auth_schemes_and_env_keys() {
    let samples: [(&str, &[&str]); 9] = [
        ("Authorization: Basic dXNlcjpwYXNzMTIzNDU=", &["dXNlcjpwYXNzMTIzNDU="]),
        ("Authorization: Token abcdef1234567890", &["abcdef1234567890"]),
        ("Proxy-Authorization: Basic cHJveHk6c2VjcmV0", &["cHJveHk6c2VjcmV0"]),
        ("export DB_PASSWORD=supersecretpassword123", &["supersecretpassword123"]),
        ("GITHUB_TOKEN=\"my_env_token_secret_val\"", &["my_env_token_secret_val"]),
        ("Cookie: sessionid=abcdef1234567890", &["abcdef1234567890"]),
        (
            "Authorization: Digest username=\"alice\", realm=\"api\", nonce=\"NONCE_SECRET_777\", response=\"DIGEST_RESP_SECRET_999\"",
            &["NONCE_SECRET_777", "DIGEST_RESP_SECRET_999"],
        ),
        (
            "Authorization: AWS4-HMAC-SHA256 Credential=AKIAIOSFODNN7EXAMPLE/20261227/us-east-1/s3/aws4_request, SignedHeaders=host;x-amz-date, Signature=AWS4_SIG_SECRET_DEADBEEF999",
            &["AKIAIOSFODNN7EXAMPLE", "AWS4_SIG_SECRET_DEADBEEF999"],
        ),
        (
            "Cookie: theme=dark; session=MULTI_COOKIE_SECRET_111; csrf=MULTI_COOKIE_CSRF_222",
            &["MULTI_COOKIE_SECRET_111", "MULTI_COOKIE_CSRF_222"],
        ),
    ];
    for (s, forbidden) in samples {
        let out = redact_text(s);
        assert_ne!(out.as_ref(), s, "header/env leaked: {s}");
        for frag in forbidden {
            assert!(!out.contains(frag), "residual fragment '{frag}' leaked in '{out}' from '{s}'");
        }
    }
    assert!(is_sensitive_json_field("Proxy-Authorization"));
    assert!(is_sensitive_json_field("signing_key"));
    assert!(is_sensitive_json_field("encryption_key"));
    assert!(is_sensitive_json_field("master_key"));
}

#[test]
fn wave_n7_memoizing_redactor_10k_differential_parity() {
    let mut memo = MemoizingRedactor::default();
    let templates = [
        "Authorization: Bearer tok_{i}_secretvalue999",
        "Authorization: Digest username=\"u{i}\", nonce=\"n{i}_secret\", response=\"r{i}_secret\"",
        "Authorization: AWS4-HMAC-SHA256 Credential=AKIA{i}/20261227/eu-central-1/s3/aws4_request, Signature=sig_{i}_secret",
        "Cookie: a=1; sid=cookie_{i}_secret; csrf=csrf_{i}_secret",
        "{\"api_key\": \"json_key_{i}_secret\", \"ok\": \"hello_{i}\"}",
        "benign text without secrets number {i}",
    ];
    for i in 0..10_000usize {
        // Reuse every 500th index to exercise memoization cache hits
        let idx = i % 500;
        let t = templates[i % templates.len()].replace("{i}", &idx.to_string());
        let val = json!({
            "msg": t,
            "nested": {
                "token": format!("nested_tok_{idx}_secret"),
                "note": format!("plain_{idx}")
            }
        });
        let expected = redact_json(&val);
        let actual = memo.redact_json(&val);
        assert_eq!(expected, actual, "MemoizingRedactor parity mismatch at iter {i}");
        let s = serde_json::to_string(&actual).unwrap();
        assert!(!s.contains("_secret"), "secret leaked at iter {i}: {s}");
    }
}
