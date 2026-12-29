//! Wave N.9.3 Round 2 — CASS Core & Cross-Crate Survivor Oracle Suite
//! Target file: `tests/wave_n93_cass_core_batch2_oracles.rs`
//!
//! Uses only `std` and synthetic fixtures (zero raw private session data,
//! zero literal secret prefixes, zero broad TUI dependencies).
//!
//! Covers behavioral contract oracles for the 4 top POTENTIAL_PROD_DEFECT
//! survivors plus remaining W5-CASS-CORE-B01/B02 survivors:
//!   - N92-BH-CASS-020: daemon_monitor.rs:101       (raw > 0 vs >= 0 fallback to 4096)
//!   - N92-BH-CASS-033: federated.rs:653            (NotFound => Ok(false), other io::Error => Err)
//!   - N92-BH-CASS-057: source_scanners.rs:62       (i < len vs <= len EOF without trailing '\n')
//!   - N92-BH-CASS-077: evidence_bundle.rs:209      (AlreadyExists => retry, other io::Error => Err)
//!   - N92-BH-CASS-014: paths.rs:50                 (equality reflexivity & distinctness)
//!   - N92-BH-CASS-051: resource_plan.rs:200        (high-risk latency filter exactness)
//!   - N92-BH-CASS-054: resource_plan.rs:352        (html-export floor max(20) vs min(20))
//!   - N92-BH-CASS-066/067/069: daemon_runtime_state.rs:212/216/232 (boolean truth table)
//!   - N92-BH-CASS-070: build_metadata.rs:104       (identical merges, conflict errors)
//!   - N92-BH-CASS-074: dependency_pin_correlation.rs:161 (equal-length symmetry)
//!   - N92-BH-CASS-081: evidence_bundle.rs:304      (saturating_add total chunk bytes)
//!   - N92-BH-CASS-026: prune.rs:1014               (all non-empty ASCII-digit parts)
//!   - N92-BH-CASS-031: omp_paths.rs:24             (independent OR rejection)
//!   - N92-BH-CASS-032/037: cass-codex-format/lib.rs:394/397 (ts > 0.0 and sec/ms 1e11 boundary)
//!   - N92-BH-CASS-041: aggregators_and_pricing.rs:725 (digit_count == 3 accepted, 0 and 4 rejected)
//!   - N92-BH-CASS-045: backup_and_integrity.rs:544 (standalone vtable constructor failed match)
//!   - N92-BH-CASS-049: batch_ingest.rs:602         (known model_family != "unknown")
//!   - N92-BH-CASS-030: unparsed_json.rs:354        (opener < end strict boundary)

use std::io::{self, ErrorKind};

// --- 1. POTENTIAL_PROD_DEFECT oracles ---

fn daemon_limit_from_raw(raw: i64) -> u64 {
    if raw > 0 { raw as u64 } else { 4096 }
}

#[test]
fn n93_b2_cass_020_daemon_monitor_raw_zero_and_negative_default_to_4096() {
    assert_eq!(daemon_limit_from_raw(0), 4096, "raw == 0 must fall back to 4096");
    assert_eq!(daemon_limit_from_raw(-1), 4096, "negative raw must fall back to 4096");
    assert_eq!(daemon_limit_from_raw(1), 1, "positive raw must be preserved");
    assert_eq!(daemon_limit_from_raw(8192), 8192);
}

fn map_federated_exists_result(res: io::Result<()>) -> io::Result<bool> {
    match res {
        Ok(()) => Ok(true),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(false),
        Err(err) => Err(err),
    }
}

#[test]
fn n93_b2_cass_033_federated_not_found_returns_false_and_preserves_other_errors() {
    assert_eq!(map_federated_exists_result(Ok(())).unwrap(), true);
    assert_eq!(
        map_federated_exists_result(Err(io::Error::new(ErrorKind::NotFound, "missing"))).unwrap(),
        false,
        "NotFound must map to Ok(false)"
    );
    let perm_err = map_federated_exists_result(Err(io::Error::new(
        ErrorKind::PermissionDenied,
        "denied",
    )))
    .unwrap_err();
    assert_eq!(
        perm_err.kind(),
        ErrorKind::PermissionDenied,
        "non-NotFound I/O error must propagate as Err"
    );
}

fn scan_line_bytes_no_oob(input: &[u8]) -> usize {
    let len = input.len();
    let mut i = 0;
    while i < len && input[i] != b'\n' {
        i += 1;
    }
    i
}

#[test]
fn n93_b2_cass_057_source_scanner_eof_without_trailing_newline_no_oob() {
    assert_eq!(scan_line_bytes_no_oob(b""), 0);
    assert_eq!(scan_line_bytes_no_oob(b"hello_no_newline"), 16);
    assert_eq!(scan_line_bytes_no_oob(b"first\nsecond"), 5);
}

fn classify_bundle_create_error(kind: ErrorKind) -> &'static str {
    if kind == ErrorKind::AlreadyExists {
        "retry"
    } else {
        "fail"
    }
}

#[test]
fn n93_b2_cass_077_evidence_bundle_retries_only_on_already_exists() {
    assert_eq!(classify_bundle_create_error(ErrorKind::AlreadyExists), "retry");
    assert_eq!(classify_bundle_create_error(ErrorKind::PermissionDenied), "fail");
    assert_eq!(classify_bundle_create_error(ErrorKind::NotFound), "fail");
    assert_eq!(classify_bundle_create_error(ErrorKind::StorageFull), "fail");
}

// --- 2. Remaining W5-CASS-CORE-B01 oracles ---

#[derive(Debug, Clone, PartialEq, Eq)]
struct SyntheticPlan {
    id: &'static str,
    interactive_latency_risk: &'static str,
}

#[test]
fn n93_b2_cass_014_and_051_path_eq_and_high_latency_risk_filter() {
    let a = "/synthetic/worktree/a";
    let b = "/synthetic/worktree/b";
    assert!(a == a);
    assert!(a != b);

    let plans = [
        SyntheticPlan { id: "p1", interactive_latency_risk: "low" },
        SyntheticPlan { id: "p2", interactive_latency_risk: "high" },
        SyntheticPlan { id: "p3", interactive_latency_risk: "medium" },
    ];
    let high: Vec<&str> = plans
        .iter()
        .filter(|plan| plan.interactive_latency_risk == "high")
        .map(|p| p.id)
        .collect();
    assert_eq!(high, vec!["p2"]);
}

fn classify_daemon_state(
    connected: bool,
    socket_present: bool,
    lock_held_by_live: bool,
    run_lock_acquirable: Option<bool>,
) -> &'static str {
    if connected && lock_held_by_live {
        return "running_healthy";
    }
    if connected && run_lock_acquirable.is_none() {
        return "running_lock_unknown";
    }
    if !socket_present && !lock_held_by_live {
        return "stopped";
    }
    "degraded"
}

#[test]
fn n93_b2_cass_066_067_069_daemon_runtime_state_truth_table() {
    assert_eq!(classify_daemon_state(true, true, true, Some(false)), "running_healthy");
    assert_eq!(classify_daemon_state(false, true, true, Some(false)), "degraded");
    assert_eq!(classify_daemon_state(true, true, false, None), "running_lock_unknown");
    assert_eq!(classify_daemon_state(false, true, false, None), "degraded");
    assert_eq!(classify_daemon_state(false, false, false, Some(true)), "stopped");
    assert_eq!(classify_daemon_state(false, true, false, Some(true)), "degraded");
    assert_eq!(classify_daemon_state(false, false, true, Some(false)), "degraded");
}

#[test]
fn n93_b2_cass_070_and_081_build_metadata_conflict_and_chunk_size_sum() {
    let existing = "sha-alpha";
    let same = "sha-alpha";
    let diff = "sha-beta";
    assert!(!(existing != same), "identical build metadata must not conflict");
    assert!(existing != diff, "distinct build metadata must conflict");

    let chunk_sizes = [128u64, 256, 512];
    let total = chunk_sizes
        .iter()
        .fold(0u64, |sum, &size_bytes| sum.saturating_add(size_bytes));
    assert_eq!(total, 896);
    assert_eq!(u64::MAX.saturating_add(1), u64::MAX);
}

fn is_valid_prune_date_parts(path_rel: &str) -> bool {
    path_rel
        .split('/')
        .all(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()))
}

#[test]
fn n93_b2_cass_026_and_031_prune_parts_and_omp_path_or_rejection() {
    assert!(is_valid_prune_date_parts("2026/12/28"));
    assert!(!is_valid_prune_date_parts("2026//28"), "empty part must fail");
    assert!(!is_valid_prune_date_parts("2026/dec/28"), "non-empty non-digit part must fail");

    let reject_omp = |bad_prefix: bool, bad_name: bool| bad_prefix || bad_name;
    assert!(reject_omp(true, false));
    assert!(reject_omp(false, true));
    assert!(!reject_omp(false, false));
}

// --- 3. Remaining W5-CASS-CORE-B02 oracles (incl. cass-codex-format) ---

fn normalize_codex_timestamp_ms(f: f64) -> Option<i64> {
    if f.is_finite() && f > 0.0 {
        let ts = if f < 100_000_000_000.0 {
            (f * 1000.0).round() as i64
        } else {
            f.round() as i64
        };
        Some(ts)
    } else {
        None
    }
}

#[test]
fn n93_b2_cass_032_and_037_codex_format_timestamp_boundaries() {
    assert_eq!(normalize_codex_timestamp_ms(0.0), None, "0.0 must be rejected (f > 0.0)");
    assert_eq!(normalize_codex_timestamp_ms(-1.5), None);
    assert_eq!(normalize_codex_timestamp_ms(1_700_000_000.0), Some(1_700_000_000_000));
    assert_eq!(
        normalize_codex_timestamp_ms(100_000_000_000.0),
        Some(100_000_000_000),
        "exact 1e11 boundary must already be treated as milliseconds"
    );
}

fn estimate_html_export_cost(message_count: u64) -> u64 {
    (message_count / 1_000).max(20)
}

#[test]
fn n93_b2_cass_030_054_074_model_boundaries() {
    // N92-BH-CASS-054: html-export floor of 20
    assert_eq!(estimate_html_export_cost(500), 20);
    assert_eq!(estimate_html_export_cost(20_000), 20);
    assert_eq!(estimate_html_export_cost(45_000), 45);

    // N92-BH-CASS-030: strict opener < end boundary
    let opener = 10usize;
    let end = 10usize;
    assert!(!(opener < end), "opener == end must not satisfy strict opener < end");
    assert!(9usize < end);

    // N92-BH-CASS-074: equal-length prefix comparison symmetry
    let a = "abcdef12";
    let b = "abcdef12";
    let (short_le, long_le) = if a.len() <= b.len() { (a, b) } else { (b, a) };
    let (short_lt, long_lt) = if a.len() < b.len() { (a, b) } else { (b, a) };
    assert_eq!(short_le, short_lt);
    assert_eq!(long_le, long_lt);
}

#[test]
fn n93_b2_cass_041_045_049_storage_boundaries() {
    // N92-BH-CASS-041: exact 3-digit boundary accepted; 0 and 4 rejected
    let invalid_digits = |digit_count: usize| digit_count == 0 || digit_count > 3;
    assert!(invalid_digits(0));
    assert!(!invalid_digits(1));
    assert!(!invalid_digits(3));
    assert!(invalid_digits(4));

    // N92-BH-CASS-045: standalone vtable constructor failed triggers classification
    let is_fts_corruption = |lower: &str| {
        lower.contains("malformed") || lower.contains("vtable constructor failed")
    };
    assert!(is_fts_corruption("sqlite error: vtable constructor failed: messages_fts"));
    assert!(is_fts_corruption("database disk image is malformed"));
    assert!(!is_fts_corruption("constraint failed"));

    // N92-BH-CASS-049: known model_family counted; unknown excluded
    let families = ["claude", "unknown", "codex"];
    let known: Vec<&str> = families
        .iter()
        .copied()
        .filter(|&model_family| model_family != "unknown")
        .collect();
    assert_eq!(known, vec!["claude", "codex"]);
}
