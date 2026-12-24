use cass_model::model::types::{Agent, AgentKind, Conversation, Message, MessageRole};
use cass_storage::franken_sync::compat::{ParamValue, RowExt};
use cass_storage::storage::sqlite::FrankenStorage;
use cass_viewer_extensions::viewer_extensions::{
    backfill::{BackfillOptions, backfill_viewer_extensions},
    facts::{self, FactsDb},
    schema,
};

fn seed_archive() -> (tempfile::TempDir, FrankenStorage, i64) {
    let temp = tempfile::tempdir().expect("tempdir");
    let storage = FrankenStorage::open(&temp.path().join("archive.db")).expect("open storage");
    schema::ensure_schema(storage.raw()).expect("ensure viewer extension schema");

    let agent_id = storage
        .ensure_agent(&Agent {
            id: None,
            slug: "codex".into(),
            name: "Codex".into(),
            version: None,
            kind: AgentKind::Cli,
        })
        .expect("ensure agent");

    let conv = Conversation {
        id: None,
        agent_slug: "codex".into(),
        workspace: None,
        external_id: Some("ext-backfill-1".into()),
        title: Some("Backfill Convergence Fixture".into()),
        source_path: temp.path().join("fixture.jsonl"),
        started_at: Some(1_700_000_000_000),
        ended_at: Some(1_700_000_005_000),
        approx_tokens: Some(42),
        metadata_json: serde_json::json!({}),
        messages: vec![
            Message {
                id: None,
                idx: 0,
                role: MessageRole::User,
                author: None,
                created_at: Some(1_700_000_000_000),
                content: "Check backfill marker convergence".into(),
                extra_json: serde_json::json!({}),
                snippets: vec![],
            },
            Message {
                id: None,
                idx: 1,
                role: MessageRole::Agent,
                author: None,
                created_at: Some(1_700_000_005_000),
                content: "Verified across Quill and non-Quill builds.".into(),
                extra_json: serde_json::json!({}),
                snippets: vec![],
            },
        ],
        source_id: "local".into(),
        origin_host: None,
    };

    let conv_id = storage
        .insert_conversation_tree(agent_id, None, &conv)
        .expect("insert conversation")
        .conversation_id;

    (temp, storage, conv_id)
}

#[cfg(not(feature = "quill"))]
#[test]
fn non_quill_to_non_quill_backfill_converges_and_skips() {
    let (_temp, storage, conv_id) = seed_archive();

    let first = backfill_viewer_extensions(storage.raw(), &BackfillOptions::default(), |_| {})
        .expect("first non-quill backfill");
    assert_eq!(first.generations_republished, 1);
    assert_eq!(first.failures, 0);

    let receipt1 = facts::ingest_receipt_for(storage.raw(), conv_id)
        .expect("receipt query")
        .expect("receipt present");
    assert_eq!(receipt1.state, facts::RECEIPT_COMPLETE);
    assert_eq!(receipt1.attempts, 1);

    let second = backfill_viewer_extensions(storage.raw(), &BackfillOptions::default(), |_| {})
        .expect("second non-quill backfill");
    assert_eq!(second.generations_republished, 0);
    assert_eq!(second.facts_skipped_unchanged, 1);
    assert_eq!(second.structure_skipped_unchanged, 1);
    assert_eq!(second.failures, 0);

    let receipt2 = facts::ingest_receipt_for(storage.raw(), conv_id)
        .expect("receipt query")
        .expect("receipt present");
    assert_eq!(receipt2.state, facts::RECEIPT_COMPLETE);
    assert_eq!(receipt2.attempts, 1);
}

#[cfg(not(feature = "quill"))]
#[test]
fn quill_to_non_quill_backfill_skips_and_preserves_existing_marks() {
    let (_temp, storage, conv_id) = seed_archive();

    let first = backfill_viewer_extensions(storage.raw(), &BackfillOptions::default(), |_| {})
        .expect("initial backfill");
    assert_eq!(first.generations_republished, 1);
    let receipt = facts::ingest_receipt_for(storage.raw(), conv_id)
        .expect("receipt query")
        .expect("receipt present");

    // Simulate a Quill build having previously populated a region mark row.
    storage
        .raw()
        .facts_execute(
            "INSERT INTO viewer_search_region_marks              (conversation_id, source_revision, region_version, published_at_ms, pending_doc_deletes)              VALUES (?1, ?2, ?3, ?4, '[]')",
            &[
                ParamValue::from(conv_id),
                ParamValue::from(receipt.source_revision),
                ParamValue::from(1_i64),
                ParamValue::from(1_700_000_010_000_i64),
            ],
        )
        .expect("seed quill mark");

    let second = backfill_viewer_extensions(storage.raw(), &BackfillOptions::default(), |_| {})
        .expect("non-quill backfill after quill");
    assert_eq!(second.generations_republished, 0);
    assert_eq!(second.facts_skipped_unchanged, 1);
    assert_eq!(second.structure_skipped_unchanged, 1);

    // Existing Quill mark must remain intact.
    let mark_count: i64 = storage
        .raw()
        .facts_query_map(
            "SELECT COUNT(*) FROM viewer_search_region_marks WHERE conversation_id = ?1",
            &[ParamValue::from(conv_id)],
            |row| row.get_typed::<i64>(0),
        )
        .expect("count marks")[0];
    assert_eq!(mark_count, 1);
}

#[cfg(feature = "quill")]
#[test]
fn non_quill_to_quill_and_deleted_or_stale_marks_republish_then_converge() {
    let (_temp, storage, conv_id) = seed_archive();

    let first = backfill_viewer_extensions(storage.raw(), &BackfillOptions::default(), |_| {})
        .expect("first quill backfill");
    assert_eq!(first.generations_republished, 1);

    // Steady state Quill -> Quill skips.
    let steady = backfill_viewer_extensions(storage.raw(), &BackfillOptions::default(), |_| {})
        .expect("steady quill backfill");
    assert_eq!(steady.generations_republished, 0);
    assert_eq!(steady.facts_skipped_unchanged, 1);

    // Simulate an archive populated by a non-Quill build (receipt + facts +
    // projection present, but no viewer_search_region_marks row).
    storage
        .raw()
        .facts_execute(
            "DELETE FROM viewer_search_region_marks WHERE conversation_id = ?1",
            &[ParamValue::from(conv_id)],
        )
        .expect("delete region mark");
    storage
        .raw()
        .facts_execute(
            "DELETE FROM viewer_search_regions WHERE conversation_id = ?1",
            &[ParamValue::from(conv_id)],
        )
        .expect("delete region rows");

    let upgraded = backfill_viewer_extensions(storage.raw(), &BackfillOptions::default(), |_| {})
        .expect("non-quill -> quill backfill");
    assert_eq!(upgraded.generations_republished, 1);

    let mark_count: i64 = storage
        .raw()
        .facts_query_map(
            "SELECT COUNT(*) FROM viewer_search_region_marks WHERE conversation_id = ?1",
            &[ParamValue::from(conv_id)],
            |row| row.get_typed::<i64>(0),
        )
        .expect("count marks")[0];
    assert_eq!(mark_count, 1);

    // Simulate a stale region_version mark.
    storage
        .raw()
        .facts_execute(
            "UPDATE viewer_search_region_marks SET region_version = 0 WHERE conversation_id = ?1",
            &[ParamValue::from(conv_id)],
        )
        .expect("make mark stale");

    let repaired = backfill_viewer_extensions(storage.raw(), &BackfillOptions::default(), |_| {})
        .expect("stale mark repair backfill");
    assert_eq!(repaired.generations_republished, 1);

    // Converges again on next run.
    let converged = backfill_viewer_extensions(storage.raw(), &BackfillOptions::default(), |_| {})
        .expect("post-repair backfill");
    assert_eq!(converged.generations_republished, 0);
}

#[test]
fn interrupted_publish_republishes_and_reconciles() {
    let (_temp, storage, conv_id) = seed_archive();

    let first = backfill_viewer_extensions(storage.raw(), &BackfillOptions::default(), |_| {})
        .expect("initial backfill");
    assert_eq!(first.generations_republished, 1);

    // Simulate an interrupted publish by leaving a pending receipt and missing
    // projection rows.
    let mut receipt = facts::ingest_receipt_for(storage.raw(), conv_id)
        .expect("receipt query")
        .expect("receipt present");
    receipt.state = facts::RECEIPT_PENDING.to_string();
    facts::write_ingest_receipt(storage.raw(), &receipt).expect("write pending receipt");
    storage
        .raw()
        .facts_execute(
            "DELETE FROM viewer_session_projection WHERE conversation_id = ?1",
            &[ParamValue::from(conv_id)],
        )
        .expect("drop projection");

    let repaired = backfill_viewer_extensions(storage.raw(), &BackfillOptions::default(), |_| {})
        .expect("interrupted publish repair");
    assert_eq!(repaired.generations_republished, 1);
    assert_eq!(repaired.reconciled, 1);

    let after = facts::ingest_receipt_for(storage.raw(), conv_id)
        .expect("receipt query")
        .expect("receipt present");
    assert_eq!(after.state, facts::RECEIPT_COMPLETE);

    let steady = backfill_viewer_extensions(storage.raw(), &BackfillOptions::default(), |_| {})
        .expect("post-repair steady backfill");
    assert_eq!(steady.generations_republished, 0);
}
