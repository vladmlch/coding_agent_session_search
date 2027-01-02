//! Wave N.9.5 WP-3 (CASS): Source Policy Ancestor Resolution & Exclusions Oracles.
use cass_source_policy::{ScanExclusions, resolve_existing_ancestor};
use tempfile::TempDir;

#[test]
fn wp_3_cass_resolve_existing_ancestor_and_exclusions() {
    let dir = TempDir::new().expect("tempdir");
    let missing_leaf = dir.path().join("nonexistent_a").join("nonexistent_b");
    let resolved = resolve_existing_ancestor(&missing_leaf).expect("resolve ancestor");
    assert_eq!(
        resolved,
        dir.path()
            .canonicalize()
            .expect("canon")
            .join("nonexistent_a")
            .join("nonexistent_b")
    );

    let excl = ScanExclusions::parse("");
    assert!(!excl.excludes(dir.path()));

    let policy = ScanExclusions::parse_in(
        "  excluded ,\n also-excluded  ",
        Some(dir.path().to_path_buf()),
    );
    let excluded = dir.path().join("excluded").join("future.jsonl");
    let also_excluded = dir.path().join("also-excluded").join("future.jsonl");
    let lookalike = dir.path().join("excluded-sibling").join("future.jsonl");
    assert!(policy.try_excludes(&excluded).expect("excluded path"));
    assert!(
        policy
            .try_excludes(&also_excluded)
            .expect("second exclusion")
    );
    assert!(!policy.try_excludes(&lookalike).expect("sibling path"));
}
