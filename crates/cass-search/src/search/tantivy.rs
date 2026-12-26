pub use cass_lexical::index_writer::*;

#[cfg(test)]
mod tests {
    use super::TantivyIndex;
    use crate::search::query::{FieldMask, SearchClient, SearchFilters};
    use crate::search::quill_bridge::manifest_live_doc_count;
    use frankensearch::quill::cass::CassDocument;

    #[test]
    fn gh499_date_window_over_a_tombstoned_sealed_segment() {
        let directory = tempfile::tempdir().expect("temp dir");
        let source_path = directory.path().join("gh499.jsonl").to_string_lossy().into_owned();
        let document = |msg_idx, timestamp, content: &str| CassDocument {
            agent: "codex".into(),
            workspace: None,
            workspace_original: None,
            source_path: source_path.clone(),
            msg_idx,
            created_at: Some(timestamp),
            title: Some("window".into()),
            content: content.into(),
            source_id: "local".into(),
            origin_kind: "local".into(),
            origin_host: None,
            conversation_id: None,
        };
        let index_dir = directory.path().join("index");
        let mut index = TantivyIndex::open_or_create(&index_dir).expect("index");
        index
            .add_prebuilt_documents_slice(&[
                document(0, 100, "window early"),
                document(1, 500, "window middle"),
                document(2, 900, "window late"),
            ])
            .expect("seed");
        index.commit().expect("seal the first segment");
        index
            .upsert_prebuilt_documents_slice(&[document(1, 500, "window middle, edited")])
            .expect("upsert");
        index.commit().expect("publish the replacement");

        let live = manifest_live_doc_count(&index_dir).expect("published manifest");
        assert!(
            live.tombstones > 0 && live.segments >= 2,
            "the fixture needs a tombstone in a sealed segment: {live:?}"
        );
        let client = SearchClient::open(&index_dir, None)
            .expect("open search client")
            .expect("index present");
        let filters = SearchFilters {
            created_from: Some(400),
            created_to: Some(1_000),
            ..Default::default()
        };
        let hits = client
            .search("window", filters, 10, 0, FieldMask::FULL)
            .expect("a date-filtered search over a tombstoned segment must succeed");
        let mut stamps: Vec<i64> = hits.iter().filter_map(|hit| hit.created_at).collect();
        stamps.sort_unstable();
        assert_eq!(stamps, vec![500, 900], "{hits:?}");
        assert!(
            hits.iter().any(|hit| hit.content.contains("edited")),
            "the live replacement is served, not the tombstoned row: {hits:?}"
        );
    }
}
