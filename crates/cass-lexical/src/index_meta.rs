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
pub const LEGACY_FEDERATED_SEARCH_MANIFEST_FILE: &str = "federated_search_manifest.json";
pub const FEDERATED_SEARCH_MANIFEST_TEMP_FILE: &str = "federated-search-manifest.json.tmp";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResolvedFederatedManifest {
    Canonical { path: PathBuf, bytes: Vec<u8> },
    Legacy { path: PathBuf, bytes: Vec<u8> },
    BothIdentical { canonical_path: PathBuf, legacy_path: PathBuf, bytes: Vec<u8> },
}

#[must_use]
pub fn legacy_federated_search_manifest_path(index_path: &Path) -> PathBuf {
    index_path.join(LEGACY_FEDERATED_SEARCH_MANIFEST_FILE)
}

#[must_use]
pub fn federated_search_manifest_temp_path(index_path: &Path) -> PathBuf {
    index_path.join(FEDERATED_SEARCH_MANIFEST_TEMP_FILE)
}

#[must_use]
pub fn is_federated_search_manifest_filename(name: &str) -> bool {
    name == FEDERATED_SEARCH_MANIFEST_FILE || name == LEGACY_FEDERATED_SEARCH_MANIFEST_FILE
}

/// Read-only existence check across canonical and legacy manifest filenames.
pub fn resolve_existing_federated_manifest_path(index_path: &Path) -> Result<Option<PathBuf>> {
    let canonical = federated_search_manifest_path(index_path);
    if canonical.try_exists()? {
        return Ok(Some(canonical));
    }
    let legacy = legacy_federated_search_manifest_path(index_path);
    if legacy.try_exists()? {
        return Ok(Some(legacy));
    }
    Ok(None)
}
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
    use std::io::Write;
    use std::sync::atomic::{AtomicU64, Ordering};
    static TMP_SEQ: AtomicU64 = AtomicU64::new(0);
    let path = index_path.join(SCHEMA_HASH_FILE);
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path = index_path.join(format!(".{SCHEMA_HASH_FILE}.tmp.{}.{seq}", std::process::id()));
    let payload = format!("{{\"schema_hash\":\"{CASS_SCHEMA_HASH}\"}}");
    {
        let mut f = fs::File::create(&tmp_path)
            .with_context(|| format!("creating temp cass schema hash metadata {}", tmp_path.display()))?;
        f.write_all(payload.as_bytes())
            .with_context(|| format!("writing temp cass schema hash metadata {}", tmp_path.display()))?;
        f.sync_all()
            .with_context(|| format!("syncing temp cass schema hash metadata {}", tmp_path.display()))?;
    }
    fs::rename(&tmp_path, &path).with_context(|| {
        let _ = fs::remove_file(&tmp_path);
        format!("atomically publishing cass schema hash metadata {}", path.display())
    })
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
    match resolve_existing_federated_manifest_path(index_path)? {
        Some(path) => manifest_fingerprint(&path),
        None => Ok(None),
    }
}

/// Converge pending viewer search-region documents directly into a published
/// Quill lexical index and certify the sealed generation in SQLite.
///
pub fn converge_search_region_docs(index_path: &Path, db: &impl FactsDb) -> Result<()> {
    anyhow::ensure!(
        resolve_existing_federated_manifest_path(index_path)?.is_none(),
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

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct FederatedSearchShardManifest {
    pub relative_path: String,
    pub docs: usize,
    pub segments: usize,
    pub meta_fingerprint: String,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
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

fn read_optional_manifest_bytes(path: &Path) -> Result<Option<Vec<u8>>> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err).with_context(|| format!("reading federated search manifest {}", path.display())),
    }
}

fn parse_and_validate_manifest_bytes(
    index_path: &Path,
    manifest_path: &Path,
    bytes: &[u8],
) -> Result<FederatedSearchManifest> {
    let manifest: FederatedSearchManifest = serde_json::from_slice(bytes)
        .with_context(|| format!("parsing federated search manifest {}", manifest_path.display()))?;
    validate_federated_search_manifest(index_path, &manifest, false)
        .with_context(|| format!("validating federated search manifest {}", manifest_path.display()))?;
    Ok(manifest)
}

/// Read-only deterministic dual-manifest resolution across canonical hyphenated
/// (`federated-search-manifest.json`) and legacy underscore (`federated_search_manifest.json`).
pub fn resolve_federated_search_manifest(
    index_path: &Path,
) -> Result<Option<(ResolvedFederatedManifest, FederatedSearchManifest)>> {
    let canonical_path = federated_search_manifest_path(index_path);
    let legacy_path = legacy_federated_search_manifest_path(index_path);
    let canonical_bytes = read_optional_manifest_bytes(&canonical_path)?;
    let legacy_bytes = read_optional_manifest_bytes(&legacy_path)?;

    match (canonical_bytes, legacy_bytes) {
        (None, None) => Ok(None),
        (Some(bytes), None) => {
            let manifest = parse_and_validate_manifest_bytes(index_path, &canonical_path, &bytes)?;
            Ok(Some((
                ResolvedFederatedManifest::Canonical { path: canonical_path, bytes },
                manifest,
            )))
        }
        (None, Some(bytes)) => {
            let manifest = parse_and_validate_manifest_bytes(index_path, &legacy_path, &bytes)?;
            Ok(Some((
                ResolvedFederatedManifest::Legacy { path: legacy_path, bytes },
                manifest,
            )))
        }
        (Some(c_bytes), Some(l_bytes)) => {
            let c_manifest = parse_and_validate_manifest_bytes(index_path, &canonical_path, &c_bytes)?;
            let l_manifest = parse_and_validate_manifest_bytes(index_path, &legacy_path, &l_bytes)?;
            if c_bytes == l_bytes || c_manifest == l_manifest {
                Ok(Some((
                    ResolvedFederatedManifest::BothIdentical {
                        canonical_path,
                        legacy_path,
                        bytes: c_bytes,
                    },
                    c_manifest,
                )))
            } else {
                anyhow::bail!(
                    "conflicting federated search manifests in {}: {} and {} disagree (refusing ambiguous fallback)",
                    index_path.display(),
                    FEDERATED_SEARCH_MANIFEST_FILE,
                    LEGACY_FEDERATED_SEARCH_MANIFEST_FILE
                );
            }
        }
    }
}

pub fn load_federated_search_manifest(
    index_path: &Path,
) -> Result<Option<FederatedSearchManifest>> {
    Ok(resolve_federated_search_manifest(index_path)?.map(|(_, manifest)| manifest))
}

/// Atomically publish the canonical hyphenated federated search manifest
/// (write `.tmp`, fsync file, rename to canonical, fsync dir, then clean up any legacy underscore file).
pub fn write_federated_search_manifest_atomic(
    output_path: &Path,
    manifest: &FederatedSearchManifest,
) -> Result<PathBuf> {
    use std::io::Write;
    let bytes = serde_json::to_vec_pretty(manifest)
        .context("serializing federated search manifest")?;
    let temp_path = federated_search_manifest_temp_path(output_path);
    let canonical_path = federated_search_manifest_path(output_path);
    {
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&temp_path)
            .with_context(|| format!("creating temp federated manifest {}", temp_path.display()))?;
        f.write_all(&bytes)
            .with_context(|| format!("writing temp federated manifest {}", temp_path.display()))?;
        f.sync_all()
            .with_context(|| format!("syncing temp federated manifest {}", temp_path.display()))?;
    }
    if let Err(err) = fs::rename(&temp_path, &canonical_path) {
        let _ = fs::remove_file(&temp_path);
        return Err(err).with_context(|| {
            format!(
                "renaming {} to {}",
                temp_path.display(),
                canonical_path.display()
            )
        });
    }
    #[cfg(unix)]
    if let Ok(dir) = fs::File::open(output_path) {
        let _ = dir.sync_all();
    }
    match fs::remove_file(legacy_federated_search_manifest_path(output_path)) {
        Ok(()) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => {
            return Err(err).with_context(|| {
                format!(
                    "removing legacy federated manifest after atomic publish in {}",
                    output_path.display()
                )
            });
        }
    }
    Ok(canonical_path)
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


#[cfg(test)]
mod dual_manifest_a5_tests {
    use super::*;
    use tempfile::TempDir;

    fn make_valid_shard(root: &Path, rel: &str) -> FederatedSearchShardManifest {
        let shard_dir = root.join(rel);
        fs::create_dir_all(&shard_dir).unwrap();
        let manifest_bytes = b"quill-manifest-v2-fixture";
        fs::write(shard_dir.join(crate::quill_bridge::QUILL_INDEX_MARKER), manifest_bytes).unwrap();
        let fp = blake3::hash(manifest_bytes).to_hex().to_string();
        FederatedSearchShardManifest {
            relative_path: rel.to_string(),
            docs: 42,
            segments: 1,
            meta_fingerprint: fp,
        }
    }

    fn make_valid_manifest(root: &Path) -> FederatedSearchManifest {
        let shard = make_valid_shard(root, "shards/shard-00000");
        FederatedSearchManifest {
            version: FEDERATED_SEARCH_MANIFEST_VERSION,
            kind: FEDERATED_SEARCH_MANIFEST_KIND.to_string(),
            schema_hash: CASS_SCHEMA_HASH.to_string(),
            shards: vec![shard],
        }
    }

    #[test]
    fn a5_s01_s02_s03_s04_dual_manifest_resolution() {
        // S1: underscore-only
        let d1 = TempDir::new().unwrap();
        let m1 = make_valid_manifest(d1.path());
        fs::write(legacy_federated_search_manifest_path(d1.path()), serde_json::to_vec_pretty(&m1).unwrap()).unwrap();
        let (res1, loaded1) = resolve_federated_search_manifest(d1.path()).unwrap().unwrap();
        assert!(matches!(res1, ResolvedFederatedManifest::Legacy { .. }));
        assert_eq!(loaded1, m1);
        assert!(!federated_search_manifest_path(d1.path()).exists());
        validate_federated_search_manifest(d1.path(), &loaded1, true).unwrap();

        // S2: hyphen-only
        let d2 = TempDir::new().unwrap();
        let m2 = make_valid_manifest(d2.path());
        write_federated_search_manifest_atomic(d2.path(), &m2).unwrap();
        let (res2, loaded2) = resolve_federated_search_manifest(d2.path()).unwrap().unwrap();
        assert!(matches!(res2, ResolvedFederatedManifest::Canonical { .. }));
        assert_eq!(loaded2, m2);

        // S3: both present, identical (compact vs pretty whitespace)
        fs::write(legacy_federated_search_manifest_path(d2.path()), serde_json::to_vec(&m2).unwrap()).unwrap();
        let (res3, loaded3) = resolve_federated_search_manifest(d2.path()).unwrap().unwrap();
        assert!(matches!(res3, ResolvedFederatedManifest::BothIdentical { .. }));
        assert_eq!(loaded3, m2);

        // S4: both present, conflicting content -> explicit error
        let mut conflict = m2.clone();
        conflict.shards[0].docs = 999;
        fs::write(legacy_federated_search_manifest_path(d2.path()), serde_json::to_vec_pretty(&conflict).unwrap()).unwrap();
        let err = resolve_federated_search_manifest(d2.path()).unwrap_err().to_string();
        assert!(err.contains("conflicting federated search manifests"), "unexpected err: {err}");
    }

    #[test]
    fn a5_s05_s06_s07_s08_s09_validation_errors() {
        // S5: missing
        let d = TempDir::new().unwrap();
        assert!(resolve_federated_search_manifest(d.path()).unwrap().is_none());

        // S6: corrupt JSON (and corrupt legacy alongside valid canonical must still fail)
        let m = make_valid_manifest(d.path());
        write_federated_search_manifest_atomic(d.path(), &m).unwrap();
        fs::write(legacy_federated_search_manifest_path(d.path()), b"{corrupt").unwrap();
        assert!(resolve_federated_search_manifest(d.path()).is_err());
        fs::remove_file(legacy_federated_search_manifest_path(d.path())).unwrap();

        // S7: unsupported version
        let mut bad_v = m.clone();
        bad_v.version = 99;
        assert!(validate_federated_search_manifest(d.path(), &bad_v, false).is_err());

        // S8: incorrect kind
        let mut bad_k = m.clone();
        bad_k.kind = "wrong-kind".to_string();
        assert!(validate_federated_search_manifest(d.path(), &bad_k, false).is_err());

        // S9: invalid schema hash
        let mut bad_s = m.clone();
        bad_s.schema_hash = "deadbeef".to_string();
        assert!(validate_federated_search_manifest(d.path(), &bad_s, false).is_err());
    }

    #[test]
    fn a5_s10_s11_s12_s13_s14_paths_fingerprints_tmp_readonly_wal() {
        // S10: traversal & symlink escape
        let d = TempDir::new().unwrap();
        let outside = TempDir::new().unwrap();
        let m = make_valid_manifest(d.path());
        let mut trav = m.clone();
        trav.shards[0].relative_path = "shards/../escape".to_string();
        assert!(validate_federated_search_manifest(d.path(), &trav, false).is_err());

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let sym = d.path().join("shards/shard-symlink");
            symlink(outside.path(), &sym).unwrap();
            let mut sm = m.clone();
            sm.shards[0].relative_path = "shards/shard-symlink".to_string();
            assert!(validate_federated_search_manifest(d.path(), &sm, true).is_err());
        }

        // S11: invalid shard fingerprint
        let mut bad_fp = m.clone();
        bad_fp.shards[0].meta_fingerprint = "0".repeat(64);
        assert!(validate_federated_search_manifest(d.path(), &bad_fp, true).is_err());

        // S12: interrupted publication (.tmp only -> None; .tmp alongside valid -> readable)
        let d12 = TempDir::new().unwrap();
        fs::write(federated_search_manifest_temp_path(d12.path()), b"{partial").unwrap();
        assert!(resolve_federated_search_manifest(d12.path()).unwrap().is_none());
        let m12 = make_valid_manifest(d12.path());
        fs::write(legacy_federated_search_manifest_path(d12.path()), serde_json::to_vec_pretty(&m12).unwrap()).unwrap();
        assert!(resolve_federated_search_manifest(d12.path()).unwrap().is_some());
        // Atomic publish cleans up legacy file and replaces .tmp
        write_federated_search_manifest_atomic(d12.path(), &m12).unwrap();
        assert!(federated_search_manifest_path(d12.path()).exists());
        assert!(!legacy_federated_search_manifest_path(d12.path()).exists());
        assert!(!federated_search_manifest_temp_path(d12.path()).exists());

        // S13: read-only directory and files
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let ro = TempDir::new().unwrap();
            let mro = make_valid_manifest(ro.path());
            let leg = legacy_federated_search_manifest_path(ro.path());
            fs::write(&leg, serde_json::to_vec_pretty(&mro).unwrap()).unwrap();
            fs::set_permissions(&leg, fs::Permissions::from_mode(0o444)).unwrap();
            fs::set_permissions(ro.path(), fs::Permissions::from_mode(0o555)).unwrap();
            let got = resolve_federated_search_manifest(ro.path()).unwrap().unwrap();
            assert_eq!(got.1, mro);
            assert!(searchable_index_fingerprint(ro.path()).unwrap().is_some());
            fs::set_permissions(ro.path(), fs::Permissions::from_mode(0o755)).unwrap();
            fs::set_permissions(&leg, fs::Permissions::from_mode(0o644)).unwrap();
        }

        // S14: WAL v2 / shard MANIFEST drift invalidates stale federated manifest & MANIFEST.prev fallback works
        let d14 = TempDir::new().unwrap();
        let m14 = make_valid_manifest(d14.path());
        write_federated_search_manifest_atomic(d14.path(), &m14).unwrap();
        fs::write(d14.path().join("shards/shard-00000").join(crate::quill_bridge::QUILL_INDEX_MARKER), b"wal-v2-advanced-gen").unwrap();
        assert!(validate_federated_search_manifest(d14.path(), &m14, true).is_err());

        let d_prev = TempDir::new().unwrap();
        fs::write(d_prev.path().join("MANIFEST.prev"), b"prev-gen").unwrap();
        assert_eq!(
            crate::quill_bridge::published_manifest_path(d_prev.path()),
            Some(d_prev.path().join("MANIFEST.prev"))
        );
    }
}
