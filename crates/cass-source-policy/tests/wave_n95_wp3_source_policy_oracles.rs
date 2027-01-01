//! Wave N.9.5 WP-3 (CASS): Source Policy Ancestor Resolution & Exclusions Oracles.
use cass_source_policy::{resolve_existing_ancestor, ScanExclusions};
use tempfile::TempDir;

#[test]
fn wp_3_cass_resolve_existing_ancestor_and_exclusions() {
    let dir = TempDir::new().expect("tempdir");
    let missing_leaf = dir.path().join("nonexistent_a").join("nonexistent_b");
    let resolved = resolve_existing_ancestor(&missing_leaf).expect("resolve ancestor");
    assert_eq!(resolved, dir.path().canonicalize().expect("canon").join("nonexistent_a").join("nonexistent_b"));

    let excl = ScanExclusions::parse("");
    assert!(!excl.excludes(dir.path()));
}
