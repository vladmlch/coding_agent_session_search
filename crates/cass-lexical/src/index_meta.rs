//! Lightweight published-index path, fingerprint, and Quill search-region doc
//! convergence helpers shared by `cass-viewer-bridge` and `cass-search`.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use cass_viewer_extensions::viewer_extensions::{changes, facts::FactsDb, search_regions};
use frankensearch_quill::cass::{CASS_SCHEMA_VERSION, CassDocument};

use crate::quill_bridge::{QUILL_INDEX_MARKER, QuillCassIndex, manifest_live_doc_count};

pub const FEDERATED_SEARCH_MANIFEST_FILE: &str = "federated_search_manifest.json";

/// Canonical published lexical index directory under `base` (`data_dir`).
pub fn expected_index_dir(base: &Path) -> PathBuf {
    base.join("index").join(CASS_SCHEMA_VERSION)
}

/// Stable BLAKE3 fingerprint of the published lexical index manifest (Quill
/// `MANIFEST`, legacy Tantivy `meta.json`, or federated search manifest).
pub fn searchable_index_fingerprint(index_path: &Path) -> Result<Option<String>> {
    let quill_manifest = index_path.join(QUILL_INDEX_MARKER);
    match fs::read(&quill_manifest) {
        Ok(bytes) => return Ok(Some(blake3::hash(&bytes).to_hex().to_string())),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => {
            return Err(err).with_context(|| {
                format!("reading Quill index manifest {}", quill_manifest.display())
            });
        }
    }

    let meta_path = index_path.join("meta.json");
    match fs::read(&meta_path) {
        Ok(bytes) => Ok(Some(blake3::hash(&bytes).to_hex().to_string())),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            let manifest_path = index_path.join(FEDERATED_SEARCH_MANIFEST_FILE);
            match fs::read(&manifest_path) {
                Ok(bytes) => Ok(Some(blake3::hash(&bytes).to_hex().to_string())),
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
                Err(err) => Err(err).with_context(|| {
                    format!(
                        "reading federated search manifest {}",
                        manifest_path.display()
                    )
                }),
            }
        }
        Err(err) => {
            Err(err).with_context(|| format!("reading Tantivy meta file {}", meta_path.display()))
        }
    }
}

/// Converge pending viewer search-region documents directly into a published
/// Quill lexical index and certify the sealed generation in SQLite.
///
/// A missing published index is skipped outright so we never fabricate an
/// index containing only region documents.
pub fn converge_search_region_docs(index_path: &Path, db: &impl FactsDb) -> Result<()> {
    if searchable_index_fingerprint(index_path)
        .context("reading the published index fingerprint for region-doc convergence")?
        .is_none()
    {
        return Ok(());
    }
    let floor = changes::current_journal_revisions(db).ok().flatten();
    let pending = search_regions::pending_region_doc_sessions(db, i64::MAX)?;
    let mut index = QuillCassIndex::open_or_create(index_path)
        .context("opening the published lexical index for region-doc convergence")?;

    let mut staged_sessions = HashSet::new();
    let mut all_stamps = Vec::new();
    let mut batch: Vec<CassDocument> = Vec::new();
    let mut batch_chars = 0_usize;
    const MAX_BATCH_DOCS: usize = 2048;
    const MAX_BATCH_CHARS: usize = 4 * 1024 * 1024;

    for conversation_id in pending {
        if staged_sessions.contains(&conversation_id) {
            continue;
        }
        if let Some((session_docs, stamp)) = search_regions::region_doc_stage(db, conversation_id)? {
            for doc in session_docs {
                batch_chars = batch_chars.saturating_add(doc.content.len());
                batch.push(doc);
            }
            staged_sessions.insert(conversation_id);
            all_stamps.push(stamp);
            if batch.len() >= MAX_BATCH_DOCS || batch_chars >= MAX_BATCH_CHARS {
                index.upsert_cass_documents(&batch)?;
                batch.clear();
                batch_chars = 0;
            }
        }
    }
    if !batch.is_empty() {
        index.upsert_cass_documents(&batch)?;
        batch.clear();
    }

    index.commit().context("committing converged search-region documents")?;

    let mut stale_ids: Vec<String> = Vec::new();
    for stamp in &all_stamps {
        let ids: Vec<String> =
            serde_json::from_str(&stamp.pending_doc_deletes).unwrap_or_default();
        if ids.is_empty() {
            continue;
        }
        let keep: HashSet<&str> = stamp.keep_ids.iter().map(String::as_str).collect();
        stale_ids.extend(ids.into_iter().filter(|id| !keep.contains(id.as_str())));
    }
    stale_ids.sort();
    stale_ids.dedup();
    if !stale_ids.is_empty() {
        index.delete_cass_document_ids(&stale_ids)?;
    }

    let _ = search_regions::stamp_region_docs_published(db, &all_stamps)?;

    if let Some(manifest) = manifest_live_doc_count(index_path) {
        let _ = changes::certify_lexical_publication(
            db,
            manifest.generation.min(i64::MAX as u64) as i64,
            manifest.live_docs.min(i64::MAX as u64) as i64,
            floor,
        );
    }

    Ok(())
}

#[derive(Debug, serde::Deserialize)]
struct FederatedShardEntry {
    relative_path: String,
}

#[derive(Debug, serde::Deserialize)]
struct FederatedManifest {
    #[serde(default)]
    schema_hash: Option<String>,
    #[serde(default)]
    shards: Vec<FederatedShardEntry>,
}

fn validate_schema_hash_file(dir: &Path) -> Result<()> {
    let hash_file = dir.join("schema_hash.txt");
    if hash_file.is_file() {
        let raw = fs::read_to_string(&hash_file)
            .with_context(|| format!("reading schema hash file {}", hash_file.display()))?;
        if !frankensearch_quill::cass::cass_schema_hash_matches(raw.trim()) {
            anyhow::bail!(
                "schema hash mismatch in {}: expected {}, found {}",
                hash_file.display(),
                frankensearch_quill::cass::CASS_SCHEMA_HASH,
                raw.trim()
            );
        }
    }
    Ok(())
}

/// Open federated Quill lexical shard readers if `federated_search_manifest.json`
/// exists at `index_path`; returns `Ok(None)` for a regular single-directory index.
pub fn open_federated_search_readers(
    index_path: &Path,
) -> Result<Option<Vec<(frankensearch_quill::QuillSearchIndex, ())>>> {
    let manifest_path = index_path.join(FEDERATED_SEARCH_MANIFEST_FILE);
    let raw = match fs::read_to_string(&manifest_path) {
        Ok(raw) => raw,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => {
            return Err(err).with_context(|| {
                format!(
                    "reading federated search manifest {}",
                    manifest_path.display()
                )
            });
        }
    };
    let manifest: FederatedManifest = serde_json::from_str(&raw).with_context(|| {
        format!(
            "parsing federated search manifest {}",
            manifest_path.display()
        )
    })?;
    if let Some(ref hash) = manifest.schema_hash {
        if !frankensearch_quill::cass::cass_schema_hash_matches(hash.trim()) {
            anyhow::bail!(
                "federated search manifest schema hash mismatch: {}",
                hash.trim()
            );
        }
    }
    if manifest.shards.is_empty() {
        anyhow::bail!(
            "federated search manifest {} has no shards",
            manifest_path.display()
        );
    }
    let mut readers = Vec::with_capacity(manifest.shards.len());
    for shard in manifest.shards {
        let shard_path = index_path.join(&shard.relative_path);
        validate_schema_hash_file(&shard_path)?;
        let reader = crate::quill_bridge::open_cass_reader(&shard_path).with_context(|| {
            format!(
                "opening federated lexical shard reader {}",
                shard_path.display()
            )
        })?;
        readers.push((reader, ()));
    }
    Ok(Some(readers))
}

/// Validate that `index_path` satisfies the published CASS Quill index contract
/// (federated manifest or single-directory Quill index with matching schema hash).
pub fn validate_searchable_index_contract(index_path: &Path) -> Result<()> {
    if open_federated_search_readers(index_path)?.is_some() {
        return Ok(());
    }
    validate_schema_hash_file(index_path)?;
    let _ = crate::quill_bridge::open_cass_reader(index_path)
        .with_context(|| format!("validating Quill index at {}", index_path.display()))?;
    Ok(())
}
