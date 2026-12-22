use std::path::Path;

use anyhow::Result;
use cass_connectors::sources::SourceFilter;
use cass_model::model::types::Conversation;
use cass_search::search::query::SearchFilters;
use cass_viewer_extensions::viewer_extensions::search_regions;
use frankensearch::quill::cass::CassDocument;

#[derive(Default)]
struct RecordingSink {
    batches: usize,
    docs: usize,
}

impl search_regions::RegionDocSink for RecordingSink {
    fn upsert_cass_documents(&mut self, documents: &[CassDocument]) -> Result<()> {
        self.batches += 1;
        self.docs += documents.len();
        Ok(())
    }
}

#[test]
fn canonical_lower_types_are_shared() {
    fn accept_sink(
        sink: &mut impl search_regions::RegionDocSink,
        docs: &[CassDocument],
    ) -> Result<()> {
        sink.upsert_cass_documents(docs)
    }
    fn roundtrip_conversation(conv: Conversation) -> Conversation {
        conv
    }
    fn roundtrip_source_filter(filter: SourceFilter) -> SourceFilter {
        filter
    }
    fn roundtrip_search_filters(filters: SearchFilters) -> SearchFilters {
        filters
    }

    let mut sink = RecordingSink::default();
    let empty: &[CassDocument] = &[];
    accept_sink(&mut sink, empty).expect("empty RegionDocSink upsert");
    assert_eq!(sink.batches, 1);
    assert_eq!(sink.docs, 0);

    let filter = roundtrip_source_filter(SourceFilter::Local);
    let filters = SearchFilters {
        source_filter: filter,
        ..Default::default()
    };
    let filters = roundtrip_search_filters(filters);
    assert_eq!(filters.source_filter, SourceFilter::Local);

    let _ = roundtrip_conversation;
}

#[test]
fn resolver_sees_search_and_include_sources() {
    use cass_model::subsystem_coverage_matrix::workspace_paths::{
        resolve_workspace_source_file, workspace_root_from_manifest_dir,
    };

    let root = workspace_root_from_manifest_dir(Path::new(env!("CARGO_MANIFEST_DIR")));
    let cases = [
        (
            "src/search/query.rs",
            "crates/cass-search/src/search/query.rs",
        ),
        (
            "src/crash_replay.rs",
            "crates/cass-search/src/crash_replay.rs",
        ),
        (
            "src/explainability.rs",
            "crates/cass-search/src/explainability.rs",
        ),
        (
            "src/policy_registry.rs",
            "crates/cass-search/src/policy_registry.rs",
        ),
        (
            "src/query_cost_planner.rs",
            "crates/cass-search/src/query_cost_planner.rs",
        ),
        (
            "src/root_cause_projection.rs",
            "crates/cass-search/src/root_cause_projection.rs",
        ),
        (
            "src/search_quality_eval.rs",
            "crates/cass-search/src/search_quality_eval.rs",
        ),
        (
            "src/search/query/ann_shards/mixed_tests.rs",
            "crates/cass-search/src/search/query/ann_shards/mixed_tests.rs",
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
