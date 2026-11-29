#[test]
fn test_support_feature_exposes_in_memory_owner_connection() {
    let conn = cass_storage::storage::sqlite::FrankenOwnerConnection::open_in_memory_sync()
        .expect("open in-memory owner connection");
    conn.execute_batch_sync("CREATE TABLE w33_probe(id INTEGER PRIMARY KEY, body TEXT);")
        .expect("create probe table");
    let inserted = conn
        .execute_with_params_sync(
            "INSERT INTO w33_probe(body) VALUES (?1)",
            &[cass_storage::franken_sync::SqliteValue::from("probe")],
        )
        .expect("insert probe row");
    assert_eq!(inserted, 1);
}

#[test]
fn test_support_feature_exposes_schema_rebuild_lease_capture_and_omp_helpers() {
    use cass_storage::raw_mirror::{RawMirrorCaptureInput, capture_source_file_with_chunk_policy};
    use cass_storage::storage::archive_lease::ArchiveWriteLease;
    use cass_storage::storage::sqlite::{
        BASELINE_SCHEMA_V1_SQL, LEGACY_OMP_ANALYTICS_CURSOR_CONTEXT_META_KEY,
        LEGACY_OMP_ANALYTICS_CURSOR_LAST_ID_META_KEY,
        LEGACY_OMP_ANALYTICS_CURSOR_PROCESSED_META_KEY, rebuild_fts_via_rusqlite,
    };

    assert!(!LEGACY_OMP_ANALYTICS_CURSOR_CONTEXT_META_KEY.is_empty());
    assert!(!LEGACY_OMP_ANALYTICS_CURSOR_LAST_ID_META_KEY.is_empty());
    assert!(!LEGACY_OMP_ANALYTICS_CURSOR_PROCESSED_META_KEY.is_empty());

    let temp = tempfile::tempdir().expect("contract fixture");
    let db_path = temp.path().join("schema-v1.db");
    {
        let conn = rusqlite::Connection::open(&db_path).expect("open schema fixture");
        conn.execute_batch(BASELINE_SCHEMA_V1_SQL)
            .expect("apply baseline schema");
        conn.execute_batch("PRAGMA application_id = 0x43415353; PRAGMA user_version = 1;")
            .expect("stamp schema v1");
    }
    let rebuilt = rebuild_fts_via_rusqlite(&db_path).expect("rebuild empty schema-v1 FTS");
    assert_eq!(rebuilt, 0);

    let lease_path = ArchiveWriteLease::path(&db_path).expect("resolve archive lease path");
    assert!(
        lease_path
            .as_os_str()
            .to_string_lossy()
            .ends_with(".cass-index-run.lock"),
        "unexpected lease path {}",
        lease_path.display()
    );

    let data_dir = temp.path().join("data");
    let source_path = temp.path().join("capture.jsonl");
    let source_bytes = b"{\"message\":\"small chunk contract\"}\n";
    std::fs::write(&source_path, source_bytes).expect("write capture source");
    let record = capture_source_file_with_chunk_policy(
        RawMirrorCaptureInput {
            data_dir: &data_dir,
            provider: "codex",
            source_id: "local",
            origin_kind: "local",
            origin_host: None,
            source_path: &source_path,
            db_links: &[],
        },
        1,
        7,
    )
    .expect("capture with custom chunk policy");
    let captured = cass_storage::raw_mirror::read_source_bytes(&data_dir, &record.manifest_id)
        .expect("read captured source bytes");
    assert_eq!(captured, source_bytes);
}
