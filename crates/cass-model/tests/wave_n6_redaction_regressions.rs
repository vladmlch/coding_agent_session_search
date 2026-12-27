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
    let samples = [
        gh40.as_str(),
        gh_under.as_str(),
        "sk-svcacct-abcdefghij1234567890XYZ",
        "AIzaSyDaGmWKa4JsXZ-HjGw7ISLn_3namBGewQe",
        "glpat-abcdefghijklmnopqrst1234",
        "xapp-1-A0123456789-9876543210-abcdef",
        "whsec_1234567890abcdefghijklmnop",
        "rediss://user:pass@redis.internal:6379/0",
        "amqps://user:pass@mq.internal:5671/vhost",
    ];
    for s in samples {
        let out = redact_text(s);
        assert_ne!(out.as_ref(), s, "secret leaked: {s}");
    }
}

#[test]
fn def_n6_a10_05_06_http_auth_schemes_and_env_keys() {
    let samples = [
        "Authorization: Basic dXNlcjpwYXNzMTIzNDU=",
        "Authorization: Token abcdef1234567890",
        "Proxy-Authorization: Basic cHJveHk6c2VjcmV0",
        "export DB_PASSWORD=supersecretpassword123",
        "GITHUB_TOKEN=\"my_env_token_secret_val\"",
        "Cookie: sessionid=abcdef1234567890",
    ];
    for s in samples {
        let out = redact_text(s);
        assert_ne!(out.as_ref(), s, "header/env leaked: {s}");
    }
    assert!(is_sensitive_json_field("Proxy-Authorization"));
    assert!(is_sensitive_json_field("signing_key"));
    assert!(is_sensitive_json_field("encryption_key"));
    assert!(is_sensitive_json_field("master_key"));
}
