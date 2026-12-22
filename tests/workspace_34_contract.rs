#[test]
fn root_and_members_share_types() {
    fn search_hit_id(
        hit: coding_agent_search::search::query::SearchHit,
    ) -> cass_search::search::query::SearchHit {
        hit
    }
    fn search_hit_rev(
        hit: cass_search::search::query::SearchHit,
    ) -> coding_agent_search::search::query::SearchHit {
        hit
    }
    fn conversation_id(
        conv: coding_agent_search::model::types::Conversation,
    ) -> cass_model::model::types::Conversation {
        conv
    }
    fn conversation_rev(
        conv: cass_model::model::types::Conversation,
    ) -> coding_agent_search::model::types::Conversation {
        conv
    }
    fn stamp_id(
        stamp: coding_agent_search::viewer_extensions::search_regions::RegionDocStamp,
    ) -> cass_viewer_extensions::viewer_extensions::search_regions::RegionDocStamp {
        stamp
    }
    fn stamp_rev(
        stamp: cass_viewer_extensions::viewer_extensions::search_regions::RegionDocStamp,
    ) -> coding_agent_search::viewer_extensions::search_regions::RegionDocStamp {
        stamp
    }
    fn storage_id(
        storage: coding_agent_search::storage::sqlite::FrankenStorage,
    ) -> cass_storage::storage::sqlite::FrankenStorage {
        storage
    }
    fn storage_rev(
        storage: cass_storage::storage::sqlite::FrankenStorage,
    ) -> coding_agent_search::storage::sqlite::FrankenStorage {
        storage
    }
    fn sqlite_storage_id(
        storage: coding_agent_search::storage::sqlite::SqliteStorage,
    ) -> cass_storage::storage::sqlite::SqliteStorage {
        storage
    }
    fn sqlite_storage_rev(
        storage: cass_storage::storage::sqlite::SqliteStorage,
    ) -> coding_agent_search::storage::sqlite::SqliteStorage {
        storage
    }
    fn writer_guard_id<'a>(
        guard: coding_agent_search::storage::sqlite::WriterGuard<'a>,
    ) -> cass_storage::storage::sqlite::WriterGuard<'a> {
        guard
    }
    fn writer_guard_rev<'a>(
        guard: cass_storage::storage::sqlite::WriterGuard<'a>,
    ) -> coding_agent_search::storage::sqlite::WriterGuard<'a> {
        guard
    }

    let _ = (
        search_hit_id,
        search_hit_rev,
        conversation_id,
        conversation_rev,
        stamp_id,
        stamp_rev,
        storage_id,
        storage_rev,
        sqlite_storage_id,
        sqlite_storage_rev,
        writer_guard_id,
        writer_guard_rev,
    );

    let root_register: fn(coding_agent_search::search::archive_rebuild::ArchiveLexicalRepairHook) =
        coding_agent_search::search::archive_rebuild::register_archive_lexical_repair_hook;
    let member_register: fn(cass_search::search::archive_rebuild::ArchiveLexicalRepairHook) =
        cass_search::search::archive_rebuild::register_archive_lexical_repair_hook;
    assert_eq!(root_register as usize, member_register as usize);

    let root_shutdown: fn() -> bool = coding_agent_search::shutdown_thread_local_bridge_runtimes;
    let member_shutdown: fn() -> bool =
        cass_search::search::quill_bridge::shutdown_thread_local_bridge_runtimes;
    assert_eq!(root_shutdown as usize, member_shutdown as usize);
}
