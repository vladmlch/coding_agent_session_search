// INC-N93-002: real cass_lexical::query_depth behavioral oracle tests (N93-A05-004)
use cass_lexical::query_depth::{
    MAX_QUERY_NESTING_DEPTH, ensure_query_nesting_depth, query_nesting_depth,
};

fn nested_query(depth: usize) -> String {
    format!("{}term{}", "(".repeat(depth), ")".repeat(depth))
}

#[test]
fn n93_query_depth_allows_exact_limit_and_rejects_limit_plus_one() {
    let at_limit = nested_query(MAX_QUERY_NESTING_DEPTH);
    assert_eq!(query_nesting_depth(&at_limit), MAX_QUERY_NESTING_DEPTH);
    assert!(
        ensure_query_nesting_depth(&at_limit).is_ok(),
        "query at exact MAX_QUERY_NESTING_DEPTH ({MAX_QUERY_NESTING_DEPTH}) must pass"
    );

    let over_limit = nested_query(MAX_QUERY_NESTING_DEPTH + 1);
    assert_eq!(query_nesting_depth(&over_limit), MAX_QUERY_NESTING_DEPTH + 1);
    let err = ensure_query_nesting_depth(&over_limit)
        .expect_err("query exceeding MAX_QUERY_NESTING_DEPTH must fail");
    assert_eq!(err.depth, MAX_QUERY_NESTING_DEPTH + 1);
    assert_eq!(err.limit, MAX_QUERY_NESTING_DEPTH);
}

#[test]
fn n93_query_depth_distinguishes_boolean_operators_and_flat_queries() {
    assert_eq!(query_nesting_depth("alpha AND beta OR gamma"), 0);
    assert!(ensure_query_nesting_depth("alpha && beta || gamma").is_ok());
    assert_eq!(query_nesting_depth("((a && b) || (c && d))"), 2);
}
