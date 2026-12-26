//! Lightweight published-index path, fingerprint, and Quill search-region doc
//! convergence helpers shared by `cass-viewer-bridge` and `cass-search`.

use std::collections::{BTreeSet, HashSet};
use std::fs;
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result};
use cass_viewer_extensions::viewer_extensions::{changes, facts::FactsDb, search_regions};
use frankensearch_quill::QuillSearchIndex;
use frankensearch_quill::cass::{CASS_SCHEMA_HASH, CASS_SCHEMA_VERSION, CassDocument};

use crate::quill_bridge::{
    QUILL_INDEX_MARKER, QuillCassFields, QuillCassIndex, manifest_live_doc_count, open_cass_reader,
};

pub const FEDERATED_SEARCH_MANIFEST_FILE: &str = "federated-search-manifest.json";
pub const FEDERATED_SEARCH_MANIFEST_VERSION: u32 = 1;
pub const FEDERATED_SEARCH_MANIFEST_KIND: &str = "cass-federated-lexical-index";
const SCHEMA_HASH_FILE: &str = "schema_hash.json";

/// Canonical published lexical index directory under `base` (`data_dir`).
pub fn expected_index_dir(base: &Path) -> PathBuf {
    base.join("index").join(CASS_SCHEMA_VERSION)
}

pub fn federated_search_manifest_path(index_path: &Path) -> PathBuf {
    index_path.join(FEDERATED_SEARCH_MANIFEST_FILE)
}

pub fn write_root_schema_hash_file(index_path: &Path) -> Result<()> {
    let path = index_path.join(SCHEMA_HASH_FILE);
    fs::write(&path, format!("{{\"schema_hash\":\"{CASS_SCHEMA_HASH}\"}}"))
        .with_context(|| format!("writing cass schema hash metadata {}", path.display()))
}

pub fn current_schema_hash_file_matches(index_path: &Path) -> Result<()> {
    let path = index_path.join(SCHEMA_HASH_FILE);
    let raw = fs::read(&path)
        .with_context(|| format!("reading cass schema hash metadata {}", path.display()))?;
    let value: serde_json::Value = serde_json::from_slice(&raw)
        .with_context(|| format!("parsing cass schema hash metadata {}", path.display()))?;
    let hash = value
        .get("schema_hash")
        .and_then(serde_json::Value::as_str)
        .with_context(|| format!("missing schema_hash in {}", path.display()))?;
    anyhow::ensure!(
        hash == CASS_SCHEMA_HASH,
        "lexical artifact schema mismatch: expected {CASS_SCHEMA_HASH}, got {hash}"
    );
    Ok(())
}

fn manifest_fingerprint(path: &Path) -> Result<Option<String>> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(blake3::hash(&bytes).to_hex().to_string())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => {
            Err(error).with_context(|| format!("reading index metadata {}", path.display()))
        }
    }
}

fn index_dir_fingerprint(path: &Path) -> Result<Option<String>> {
    if let Some(hash) = manifest_fingerprint(&path.join(QUILL_INDEX_MARKER))? {
        return Ok(Some(hash));
    }
    manifest_fingerprint(&path.join("meta.json"))
}

pub fn meta_fingerprint_for_existing_index_dir(path: &Path) -> Result<String> {
    index_dir_fingerprint(path)?
        .with_context(|| format!("missing lexical shard metadata in {}", path.display()))
}

/// Stable BLAKE3 fingerprint of the published lexical index manifest (Quill
/// `MANIFEST`, legacy Tantivy `meta.json`, or federated search manifest).
pub fn searchable_index_fingerprint(index_path: &Path) -> Result<Option<String>> {
    if let Some(hash) = index_dir_fingerprint(index_path)? {
        return Ok(Some(hash));
    }
    manifest_fingerprint(&federated_search_manifest_path(index_path))
}

/// Converge pending viewer search-region documents directly into a published
/// Quill lexical index and certify the sealed generation in SQLite.
///
pub fn converge_search_region_docs(index_path: &Path, db: &impl FactsDb) -> Result<()> {
    anyhow::ensure!(
        !federated_search_manifest_path(index_path).try_exists()?,
        "region-doc convergence needs a writable Quill generation; run CASS index maintenance for the federated index"
    );
    current_schema_hash_file_matches(index_path)?;
    let floor = changes::current_journal_revisions(db)?;
    let pending = search_regions::pending_region_doc_sessions(db, i64::MAX)?;
    let mut index = QuillCassIndex::open_existing(index_path)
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
        if let Some((session_docs, stamp)) = search_regions::region_doc_stage(db, conversation_id)?
        {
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

    index
        .commit()
        .context("committing converged search-region documents")?;

    let mut stale_ids: Vec<String> = Vec::new();
    for stamp in &all_stamps {
        let ids: Vec<String> = serde_json::from_str(&stamp.pending_doc_deletes).unwrap_or_default();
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

    let manifest = manifest_live_doc_count(index_path)
        .context("reading durable Quill publication for region-doc certification")?;
    changes::certify_lexical_publication(
        db,
        manifest.generation.min(i64::MAX as u64) as i64,
        manifest.live_docs.min(i64::MAX as u64) as i64,
        floor,
    )?;

    Ok(())
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct FederatedSearchShardManifest {
    pub relative_path: String,
    pub docs: usize,
    pub segments: usize,
    pub meta_fingerprint: String,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct FederatedSearchManifest {
    pub version: u32,
    pub kind: String,
    pub schema_hash: String,
    pub shards: Vec<FederatedSearchShardManifest>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchableIndexSummary {
    pub docs: usize,
    pub segments: usize,
}

pub fn validate_federated_shard_relative_path(relative_path: &str) -> Result<()> {
    let mut components = Path::new(relative_path).components();
    anyhow::ensure!(
        matches!(components.next(), Some(Component::Normal(name)) if name == "shards"),
        "federated lexical shard path must stay under shards/: {relative_path}"
    );
    anyhow::ensure!(
        matches!(components.next(), Some(Component::Normal(_)))
            && components.all(|component| matches!(component, Component::Normal(_))),
        "federated lexical shard path must be a clean relative path to a shard: {relative_path}"
    );
    Ok(())
}

pub fn validate_federated_shard_meta_fingerprint(fingerprint: &str) -> Result<()> {
    anyhow::ensure!(
        fingerprint.len() == 64 && fingerprint.bytes().all(|byte| byte.is_ascii_hexdigit()),
        "federated lexical shard meta fingerprint must be a 64-character hex BLAKE3 digest"
    );
    Ok(())
}

pub fn federated_search_manifest_summary(
    index_path: &Path,
    manifest: &FederatedSearchManifest,
) -> Result<SearchableIndexSummary> {
    let mut summary = SearchableIndexSummary {
        docs: 0,
        segments: 0,
    };
    for shard in &manifest.shards {
        summary.docs = summary.docs.checked_add(shard.docs).with_context(|| {
            format!(
                "federated search manifest doc count overflows platform usize: {}",
                index_path.display()
            )
        })?;
        summary.segments = summary
            .segments
            .checked_add(shard.segments)
            .with_context(|| {
                format!(
                    "federated search manifest segment count overflows platform usize: {}",
                    index_path.display()
                )
            })?;
    }
    Ok(summary)
}

pub fn validate_federated_search_manifest(
    index_path: &Path,
    manifest: &FederatedSearchManifest,
    verify_shard_fingerprints: bool,
) -> Result<()> {
    anyhow::ensure!(
        manifest.version == FEDERATED_SEARCH_MANIFEST_VERSION,
        "unsupported federated search manifest version: expected {FEDERATED_SEARCH_MANIFEST_VERSION}, got {}",
        manifest.version
    );
    anyhow::ensure!(
        manifest.kind == FEDERATED_SEARCH_MANIFEST_KIND,
        "unexpected federated search manifest kind: expected {FEDERATED_SEARCH_MANIFEST_KIND}, got {}",
        manifest.kind
    );
    anyhow::ensure!(
        manifest.schema_hash == CASS_SCHEMA_HASH,
        "federated search manifest schema mismatch: expected {CASS_SCHEMA_HASH}, got {}",
        manifest.schema_hash
    );
    anyhow::ensure!(
        !manifest.shards.is_empty(),
        "federated search manifest must contain at least one shard"
    );
    let mut seen = BTreeSet::new();
    for shard in &manifest.shards {
        validate_federated_shard_relative_path(&shard.relative_path)?;
        validate_federated_shard_meta_fingerprint(&shard.meta_fingerprint)?;
        anyhow::ensure!(
            seen.insert(shard.relative_path.as_str()),
            "federated search manifest contains duplicate shard path: {}",
            shard.relative_path
        );
        if verify_shard_fingerprints {
            let path = index_path.join(&shard.relative_path);
            let actual = meta_fingerprint_for_existing_index_dir(&path)?;
            anyhow::ensure!(
                actual == shard.meta_fingerprint,
                "federated lexical shard fingerprint mismatch for {}: expected {}, got {actual}",
                path.display(),
                shard.meta_fingerprint
            );
        }
    }
    federated_search_manifest_summary(index_path, manifest)?;
    Ok(())
}

pub fn load_federated_search_manifest(
    index_path: &Path,
) -> Result<Option<FederatedSearchManifest>> {
    let manifest_path = federated_search_manifest_path(index_path);
    let raw = match fs::read(&manifest_path) {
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
    let manifest: FederatedSearchManifest = serde_json::from_slice(&raw).with_context(|| {
        format!(
            "parsing federated search manifest {}",
            manifest_path.display()
        )
    })?;
    validate_federated_search_manifest(index_path, &manifest, false).with_context(|| {
        format!(
            "validating federated search manifest {}",
            manifest_path.display()
        )
    })?;
    Ok(Some(manifest))
}

#[derive(Debug)]
pub struct FederatedShardLimit {
    max_shards: usize,
}

impl std::fmt::Display for FederatedShardLimit {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "reader set exceeds the {}-shard profile",
            self.max_shards
        )
    }
}

impl std::error::Error for FederatedShardLimit {}

pub fn open_federated_search_readers(
    index_path: &Path,
) -> Result<Option<Vec<(QuillSearchIndex, QuillCassFields)>>> {
    open_federated_search_readers_with_limit(index_path, usize::MAX)
}

pub fn open_federated_search_readers_with_limit(
    index_path: &Path,
    max_shards: usize,
) -> Result<Option<Vec<(QuillSearchIndex, QuillCassFields)>>> {
    let Some(manifest) = load_federated_search_manifest(index_path)? else {
        return Ok(None);
    };
    if manifest.shards.len() > max_shards {
        return Err(FederatedShardLimit { max_shards }.into());
    }
    validate_federated_search_manifest(index_path, &manifest, true)?;
    manifest
        .shards
        .iter()
        .map(|shard| {
            let path = index_path.join(&shard.relative_path);
            open_cass_reader(&path)
                .map(|reader| (reader, QuillCassFields::compiled()))
                .with_context(|| {
                    format!("opening federated lexical shard reader {}", path.display())
                })
        })
        .collect::<Result<Vec<_>>>()
        .map(Some)
}

pub fn open_single_search_reader(index_path: &Path) -> Result<QuillSearchIndex> {
    anyhow::ensure!(
        index_path.join(QUILL_INDEX_MARKER).try_exists()?,
        "standard lexical index metadata is missing in {}",
        index_path.display()
    );
    current_schema_hash_file_matches(index_path)?;
    open_cass_reader(index_path).with_context(|| {
        format!(
            "opening standard lexical index reader in {}",
            index_path.display()
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use cass_storage::franken_sync::Connection;

    #[test]
    fn viewer_writer_does_not_create_quill_from_legacy_metadata() -> Result<()> {
        let fixture = tempfile::tempdir()?;
        let path = fixture.path();
        write_root_schema_hash_file(path)?;
        fs::write(path.join("meta.json"), "{}")?;
        let database = Connection::open(":memory:")?;
        assert!(converge_search_region_docs(path, &database).is_err());
        assert!(!path.join(QUILL_INDEX_MARKER).exists());
        Ok(())
    }

    #[test]
    fn viewer_applies_shard_limit_before_opening_index_files() -> Result<()> {
        let fixture = tempfile::tempdir()?;
        let manifest = FederatedSearchManifest {
            version: FEDERATED_SEARCH_MANIFEST_VERSION,
            kind: FEDERATED_SEARCH_MANIFEST_KIND.into(),
            schema_hash: CASS_SCHEMA_HASH.into(),
            shards: (0..33)
                .map(|shard| FederatedSearchShardManifest {
                    relative_path: format!("shards/shard-{shard:05}"),
                    docs: 0,
                    segments: 0,
                    meta_fingerprint: "0".repeat(64),
                })
                .collect(),
        };
        fs::write(
            federated_search_manifest_path(fixture.path()),
            serde_json::to_vec(&manifest)?,
        )?;
        let Err(error) = open_federated_search_readers_with_limit(fixture.path(), 32) else {
            panic!("expected the Viewer shard limit to reject this bundle");
        };
        assert!(error.is::<FederatedShardLimit>(), "{error:#}");
        Ok(())
    }
}
