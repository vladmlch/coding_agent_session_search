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
