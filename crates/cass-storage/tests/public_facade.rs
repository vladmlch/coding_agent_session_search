#[test]
fn public_storage_paths_are_available() {
    fn assert_send<T: Send>() {}
    assert_send::<cass_storage::storage::sqlite::FrankenStorage>();
    assert_send::<cass_storage::storage::sqlite::SqliteStorage>();
    assert_send::<cass_storage::storage::sqlite::WriterGuard<'static>>();
}
