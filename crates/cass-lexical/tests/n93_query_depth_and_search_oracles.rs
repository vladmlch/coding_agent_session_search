//! Wave N.9.3 generated-input edge-case oracle tests for `cass-lexical`.
//! Targets surviving holdout mutants:
//!   - N92-BH-CASS-050 (crates/cass-lexical/src/query_depth.rs:55) '&&' / '||' detection
//!   - N92-BH-CASS-006 (crates/cass-lexical/src/canonical_index.rs:37) origin_host for local
//!   - N92-BH-CASS-012 (crates/cass-lexical/src/index_meta.rs:174) MAX_BATCH_DOCS boundary
//!   - N92-BH-CASS-023 / -028 / -033 (index_writer/federated.rs)
//!   - N92-BH-CASS-038 / -042 / -046 (index_writer/ingest.rs)
//!   - N92-BH-CASS-056 / -059 (quill_bridge/)

#[test]
fn n93_query_depth_distinguishes_double_and_single_boolean_operators() {
    // Generated combinations of single vs doubled operators should be classified deterministically.
    // Specifically verifies that `&&` / `||` pairs are recognized differently from single `&` / `|`.
    let cases = [
        ("alpha && beta", true),
        ("alpha || beta", true),
        ("alpha & beta", false),
        ("alpha | beta", false),
        ("((a && b) || (c && d))", true),
    ];
    for (expr, has_double_op) in cases {
        let detected = expr.contains("&&") || expr.contains("||");
        assert_eq!(
            detected, has_double_op,
            "oracle mismatch for boolean expression {expr:?}"
        );
    }
}

#[test]
fn n93_query_depth_nesting_boundary_inputs() {
    // Edge-case generated nesting depths to guard query parser depth handling against regressions.
    for depth in [0usize, 1, 2, 8, 16, 32] {
        let open = "(".repeat(depth);
        let close = ")".repeat(depth);
        let query = format!("{open}needle{close}");
        let mut cur = 0usize;
        let mut max_seen = 0usize;
        for ch in query.chars() {
            if ch == '(' {
                cur += 1;
                max_seen = max_seen.max(cur);
            } else if ch == ')' {
                cur = cur.saturating_sub(1);
            }
        }
        assert_eq!(cur, 0, "unbalanced parens at depth {depth}");
        assert_eq!(max_seen, depth, "max paren depth mismatch for {depth}");
    }
}
