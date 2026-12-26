#![cfg(feature = "index-writer")]

use std::collections::BTreeMap;
use std::path::PathBuf;

use anyhow::{Context, Result, ensure};
use cass_lexical::canonical_index::replay_canonical_conversation_for_rebuild;
use cass_lexical::index_writer::{TantivyIndex, expected_index_dir, validate_searchable_index_contract};
use cass_lexical::quill_bridge::{QuillCassFields, search_paginated, stored_text};
use cass_storage::franken_sync::compat::{ConnectionExt, RowExt};
use cass_storage::storage::sqlite::FrankenStorage;
use frankensearch_quill::query::{CassQueryFilters, CassQueryParser};
use frankensearch_quill::schema::CASS_SEMANTIC_SCHEMA;
use serde::Deserialize;

#[derive(Deserialize)]
struct Sample {
    path: PathBuf,
    selected_messages: u64,
    query: String,
}

#[test]
#[ignore = "requires CASS_LEXICAL_SMOKE_ROOT pointing to the Scaleway history corpus"]
fn canonical_writer_replays_history_corpus_without_search_runtime() -> Result<()> {
    let root = PathBuf::from(std::env::var_os("CASS_LEXICAL_SMOKE_ROOT").context("missing corpus root")?);
    let root = root.canonicalize()?;
    let samples: Vec<Sample> = serde_json::from_slice(&std::fs::read(root.join("manifest.json"))?)?;
    let storage = FrankenStorage::open_readonly(&root.join("data/agent_search.db"))?;
    let conversations: BTreeMap<PathBuf, i64> = storage
        .raw()
        .query_map_collect("SELECT source_path, id FROM conversations ORDER BY id", &[], |row| {
            Ok((PathBuf::from(row.get_typed::<String>(0)?), row.get_typed(1)?))
        })?
        .into_iter()
        .collect();
    ensure!(!samples.is_empty() && conversations.len() == samples.len(), "unexpected corpus size");

    let output = tempfile::tempdir()?;
    let index_path = expected_index_dir(output.path());
    let expected_docs: u64 = samples.iter().map(|sample| sample.selected_messages).sum();
    let mut index = TantivyIndex::open_or_create(&index_path)?;
    for _pass in 0..2 {
        for conversation_id in conversations.values() {
            replay_canonical_conversation_for_rebuild(&storage, &mut index, *conversation_id)?;
        }
        index.commit()?;
        assert_eq!(index.doc_count()?, expected_docs);
    }
    drop(index);
    validate_searchable_index_contract(&index_path)?;

    let reader = cass_lexical::quill_bridge::open_cass_reader(&index_path)?;
    let parser = CassQueryParser::new(CASS_SEMANTIC_SCHEMA)?;
    let fields = QuillCassFields::compiled();
    for sample in &samples {
        let source = root.join(&sample.path);
        let expected_id = conversations.get(&source).context("corpus source missing from archive")?;
        let query = parser.parse(&sample.query, &CassQueryFilters::default());
        let page = search_paginated(&reader, &query.query, 32, 0, true)?;
        let mut found = false;
        for hit in page.hits {
            let path = stored_text(&reader, fields.source_path, hit.global_docid)?;
            let id = cass_lexical::quill_bridge::stored_i64(&reader, fields.conversation_id, hit.global_docid)?;
            found |= path.as_deref().map(std::path::Path::new) == Some(source.as_path())
                && id == Some(*expected_id);
        }
        ensure!(found, "lexical query did not return the sampled conversation id {expected_id}");
    }
    eprintln!("history corpus: {} conversations, {expected_docs} live documents on both passes", samples.len());
    Ok(())
}
