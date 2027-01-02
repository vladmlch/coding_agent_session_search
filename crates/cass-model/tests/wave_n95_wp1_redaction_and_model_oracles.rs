//! Wave N.9.5 WP-1 (CASS): Secret Redaction Idempotence & Zero-FP Oracles.
use cass_model::resource_plan::redact_secrets::redact_content;

#[test]
fn wp_1_cass_redaction_idempotent_and_preserves_benign_code() {
    let tok = [
        "g",
        "h",
        "p",
        "_",
        "abcdef1234567890",
        "abcdef1234567890",
        "abcd",
    ]
    .join("");
    let input = format!("token={tok} and safe_var=rust_2027_index");
    let once = redact_content(&input);
    let twice = redact_content(&once);
    assert!(!once.contains(&tok), "synthetic secret must be redacted");
    assert!(
        once.contains("safe_var=rust_2027_index"),
        "benign identifier must remain intact"
    );
    assert_eq!(once, twice, "redaction must be strictly idempotent");
}
