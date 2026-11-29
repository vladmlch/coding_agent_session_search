#[test]
fn public_storage_paths_are_available() {
    fn assert_send<T: Send>() {}
    assert_send::<cass_storage::storage::sqlite::FrankenStorage>();
    assert_send::<cass_storage::storage::sqlite::SqliteStorage>();
    assert_send::<cass_storage::storage::sqlite::WriterGuard<'static>>();
}

#[test]
fn workspace_resolver_covers_root_and_extracted_production_sources() {
    use cass_storage::subsystem_coverage_matrix::workspace_paths::{
        resolve_workspace_source_file, workspace_root_from_manifest_dir,
    };

    let root = workspace_root_from_manifest_dir(std::path::Path::new(env!("CARGO_MANIFEST_DIR")));
    let cases = [
        ("src/lib.rs", "src/lib.rs"),
        ("src/model/types.rs", "crates/cass-model/src/model/types.rs"),
        (
            "src/connectors/mod.rs",
            "crates/cass-connectors/src/connectors/mod.rs",
        ),
        (
            "src/storage/sqlite.rs",
            "crates/cass-storage/src/storage/sqlite.rs",
        ),
        (
            "src/raw_mirror_cli.rs",
            "crates/cass-storage/src/raw_mirror_cli.rs",
        ),
    ];
    for (logical, canonical) in cases {
        let resolved = resolve_workspace_source_file(&root, logical);
        assert_eq!(
            resolved,
            root.join(canonical),
            "resolver output for {logical}"
        );
        assert!(
            resolved.is_file(),
            "resolved source is missing: {}",
            resolved.display()
        );
    }
}

#[test]
fn direct_member_type_paths_are_nameable_without_conversions() {
    fn accepts_types(
        _: Option<&cass_storage::storage::sqlite::FrankenStorage>,
        _: Option<&cass_model::model::types::Conversation>,
        _: Option<&cass_connectors::sources::Source>,
    ) {
    }

    accepts_types(None, None, None);
}
