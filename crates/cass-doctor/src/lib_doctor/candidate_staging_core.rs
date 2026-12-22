#[allow(unused_imports)]
use crate::lib_doctor::*;
#[allow(unused_imports)]
use anyhow::Result;
#[allow(unused_imports)]
use cass_indexer::indexer::IndexOptions;
#[allow(unused_imports)]
use cass_model::model::cli_error_kind::ErrorKind as CliErrorKind;
#[allow(unused_imports)]
use cass_model::robot_budget_envelope::BudgetSnapshot;
#[allow(unused_imports)]
use cass_storage::franken_sync::compat::{
    ConnectionExt, OpenFlags as FrankenOpenFlags, RowExt,
    open_with_flags as open_franken_with_flags,
};
#[allow(unused_imports)]
use chrono::Utc;
#[allow(unused_imports)]
use serde::{Deserialize, Serialize};
#[allow(unused_imports)]
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
#[allow(unused_imports)]
use std::fs::{File, OpenOptions};
#[allow(unused_imports)]
use std::io::{self, BufRead, BufReader, IsTerminal, Read, Seek, SeekFrom, Write};
#[allow(unused_imports)]
use std::path::{Path, PathBuf};
#[allow(unused_imports)]
use std::sync::{Arc, Mutex};
#[allow(unused_imports)]
use std::time::{Duration, Instant};
#[allow(unused_imports)]
use tracing::{info, warn};

pub(crate) const DOCTOR_CANDIDATE_SCHEMA_VERSION: u32 = 1;
pub(crate) const DOCTOR_CANDIDATE_MANIFEST_KIND: &str = "cass_doctor_reconstruct_candidate_v1";

#[doc(hidden)]
pub fn doctor_candidate_root(data_dir: &Path) -> PathBuf {
    data_dir.join("doctor").join("candidates")
}

#[doc(hidden)]
pub fn doctor_candidate_id(operation_id: &str, created_at_ms: i64) -> String {
    let mut safe_operation: String = operation_id
        .chars()
        .filter(|ch| ch.is_ascii_alphanumeric() || *ch == '-')
        .take(32)
        .collect();
    if safe_operation.is_empty() {
        safe_operation.push_str("candidate");
    }
    format!("{created_at_ms}-{safe_operation}")
}

pub(crate) fn doctor_candidate_root_is_safe(
    data_dir: &Path,
    db_path: &Path,
    index_path: &Path,
    root: &Path,
) -> Result<(), String> {
    let data_dir_metadata = std::fs::symlink_metadata(data_dir).map_err(|err| {
        format!(
            "cannot inspect data directory {} before candidate staging: {err}",
            data_dir.display()
        )
    })?;
    if !data_dir_metadata.is_dir() || data_dir_metadata.file_type().is_symlink() {
        return Err(format!(
            "refusing candidate staging through unsafe data directory {}",
            data_dir.display()
        ));
    }
    if root == data_dir || root == db_path || root == index_path || !root.starts_with(data_dir) {
        return Err(format!(
            "refusing candidate staging root outside the dedicated doctor/candidates tree: {}",
            root.display()
        ));
    }
    if root.starts_with(index_path) || db_path.starts_with(root) || index_path.starts_with(root) {
        return Err(format!(
            "refusing candidate staging root that overlaps live archive or index paths: {}",
            root.display()
        ));
    }
    if let Ok(root_metadata) = std::fs::symlink_metadata(root)
        && (!root_metadata.is_dir() || root_metadata.file_type().is_symlink())
    {
        return Err(format!(
            "refusing unsafe candidate staging root {}",
            root.display()
        ));
    }
    if let Some(parent) = root.parent()
        && existing_path_has_symlink_below_root(parent, data_dir)
    {
        return Err(format!(
            "refusing candidate staging root with symlinked ancestor {}",
            root.display()
        ));
    }
    Ok(())
}

#[doc(hidden)]
pub fn doctor_candidate_live_inventory(
    db_path: &Path,
    index_path: &Path,
) -> DoctorCandidateLiveInventory {
    let wal_path = doctor_sqlite_sidecar_path(db_path, "-wal");
    let shm_path = doctor_sqlite_sidecar_path(db_path, "-shm");
    let sidecar = |path: Option<&PathBuf>| -> (bool, u64, Option<String>) {
        let Some(path) = path else {
            return (false, 0, None);
        };
        let exists = path.exists();
        let size = if exists { fs_dir_size(path) } else { 0 };
        let checksum = exists.then(|| file_blake3_hex(path).ok()).flatten();
        (exists, size, checksum)
    };
    let db_exists = db_path.exists();
    let (db_wal_exists, db_wal_size_bytes, db_wal_blake3) = sidecar(wal_path.as_ref());
    let (db_shm_exists, db_shm_size_bytes, db_shm_blake3) = sidecar(shm_path.as_ref());
    DoctorCandidateLiveInventory {
        db_exists,
        db_size_bytes: if db_exists { fs_dir_size(db_path) } else { 0 },
        db_blake3: db_exists.then(|| file_blake3_hex(db_path).ok()).flatten(),
        db_wal_exists,
        db_wal_size_bytes,
        db_wal_blake3,
        db_shm_exists,
        db_shm_size_bytes,
        db_shm_blake3,
        index_exists: index_path.exists(),
        index_size_bytes: if index_path.exists() {
            fs_dir_size(index_path)
        } else {
            0
        },
    }
}

pub(crate) fn doctor_candidate_relative_path(candidate_dir: &Path, path: &Path) -> Option<String> {
    path.strip_prefix(candidate_dir)
        .ok()
        .map(doctor_path_to_slash_string)
}

pub(crate) fn doctor_candidate_artifact_class(relative_path: &str) -> DoctorAssetClass {
    if relative_path == "database/candidate.db" {
        DoctorAssetClass::CanonicalArchiveDb
    } else if relative_path.starts_with("database/candidate.db-") {
        DoctorAssetClass::ArchiveDbSidecar
    } else if relative_path.starts_with("index/lexical/") {
        DoctorAssetClass::DerivedLexicalIndex
    } else if relative_path.starts_with("index/semantic/") {
        DoctorAssetClass::DerivedSemanticIndex
    } else if relative_path.starts_with("evidence/raw-mirror/") {
        DoctorAssetClass::RawMirrorBlob
    } else {
        DoctorAssetClass::OperationReceipt
    }
}

pub(crate) fn doctor_candidate_artifact_kind(relative_path: &str) -> String {
    match relative_path {
        "database/candidate.db" => "candidate_archive_db".to_string(),
        "database/candidate.db-wal" => "candidate_archive_db_wal_sidecar".to_string(),
        "database/candidate.db-shm" => "candidate_archive_db_shm_sidecar".to_string(),
        "logs/skipped-records.jsonl" => "candidate_skipped_record_log".to_string(),
        "logs/parse-errors.jsonl" => "candidate_parse_error_log".to_string(),
        "index/lexical/candidate-generation.json" => "candidate_lexical_metadata".to_string(),
        "index/semantic/metadata.json" => "candidate_semantic_metadata".to_string(),
        _ => "candidate_artifact".to_string(),
    }
}

pub(crate) fn doctor_candidate_artifact_for_path(
    data_dir: &Path,
    candidate_dir: &Path,
    path: &Path,
) -> Option<DoctorCandidateArtifact> {
    let relative_path = doctor_candidate_relative_path(candidate_dir, path)?;
    if relative_path == "manifest.json" || relative_path.contains(".manifest.tmp.") {
        return None;
    }
    let path_text = path.display().to_string();
    let metadata = std::fs::symlink_metadata(path).ok();
    let exists = metadata.is_some();
    let is_file = metadata
        .as_ref()
        .is_some_and(|metadata| metadata.is_file() && !metadata.file_type().is_symlink());
    let checksum = if is_file {
        file_blake3_hex(path).ok()
    } else {
        None
    };
    let checksum_status = if !exists {
        DoctorArtifactChecksumStatus::Missing
    } else if checksum.is_some() {
        DoctorArtifactChecksumStatus::Matched
    } else {
        DoctorArtifactChecksumStatus::Mismatched
    };
    Some(DoctorCandidateArtifact {
        artifact_kind: doctor_candidate_artifact_kind(&relative_path),
        asset_class: doctor_candidate_artifact_class(&relative_path),
        relative_path,
        path: path_text.clone(),
        redacted_path: doctor_redacted_path(&path_text, data_dir),
        exists,
        size_bytes: metadata.as_ref().map(|m| m.len()).unwrap_or_default(),
        checksum_blake3: checksum,
        checksum_status,
    })
}

pub(crate) fn collect_doctor_candidate_artifacts(
    data_dir: &Path,
    candidate_dir: &Path,
) -> Vec<DoctorCandidateArtifact> {
    if !candidate_dir.exists() {
        return Vec::new();
    }
    let mut artifacts = walkdir::WalkDir::new(candidate_dir)
        .follow_links(false)
        .into_iter()
        .filter_map(Result::ok)
        .filter(|entry| entry.file_type().is_file() || entry.file_type().is_symlink())
        .filter_map(|entry| {
            doctor_candidate_artifact_for_path(data_dir, candidate_dir, entry.path())
        })
        .collect::<Vec<_>>();
    artifacts.sort_by(|left, right| left.relative_path.cmp(&right.relative_path));
    artifacts
}

pub(crate) fn doctor_candidate_checksum_set(
    artifacts: &[DoctorCandidateArtifact],
) -> BTreeMap<String, String> {
    artifacts
        .iter()
        .filter_map(|artifact| {
            artifact
                .checksum_blake3
                .as_ref()
                .map(|hash| (artifact.relative_path.clone(), hash.clone()))
        })
        .collect()
}

pub(crate) fn doctor_candidate_write_manifest_atomic(
    data_dir: &Path,
    candidate_dir: &Path,
    manifest: &DoctorCandidateManifest,
) -> Result<String, String> {
    if !doctor_staging_target_path_is_safe(
        &candidate_dir.join("manifest.json"),
        candidate_dir,
        data_dir,
    ) {
        return Err(format!(
            "refusing to write unsafe candidate manifest under {}",
            candidate_dir.display()
        ));
    }
    let manifest_path = candidate_dir.join("manifest.json");
    if let Ok(metadata) = std::fs::symlink_metadata(&manifest_path)
        && (!metadata.is_file() || metadata.file_type().is_symlink())
    {
        return Err(format!(
            "refusing to replace unsafe candidate manifest {}",
            manifest_path.display()
        ));
    }
    let encoded = serde_json::to_vec_pretty(manifest)
        .map_err(|err| format!("failed to encode candidate manifest: {err}"))?;
    let mut tmp_path = candidate_dir.join(format!(
        ".manifest.tmp.{}.{}",
        std::process::id(),
        doctor_now_ms()
    ));
    let mut tmp_file = None;
    for suffix in 0..100 {
        let candidate_tmp = if suffix == 0 {
            tmp_path.clone()
        } else {
            candidate_dir.join(format!(
                ".manifest.tmp.{}.{}.{}",
                std::process::id(),
                doctor_now_ms(),
                suffix
            ))
        };
        match doctor_forensic_create_private_file(&candidate_tmp) {
            Ok(file) => {
                tmp_path = candidate_tmp;
                tmp_file = Some(file);
                break;
            }
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(err) => {
                return Err(format!(
                    "failed to create candidate manifest temp file {}: {err}",
                    candidate_tmp.display()
                ));
            }
        }
    }
    let Some(mut file) = tmp_file else {
        return Err(format!(
            "failed to allocate candidate manifest temp file under {}",
            candidate_dir.display()
        ));
    };
    file.write_all(&encoded).map_err(|err| {
        format!(
            "failed to write candidate manifest temp file {}: {err}",
            tmp_path.display()
        )
    })?;
    file.flush().map_err(|err| {
        format!(
            "failed to flush candidate manifest temp file {}: {err}",
            tmp_path.display()
        )
    })?;
    file.sync_all().map_err(|err| {
        format!(
            "failed to sync candidate manifest temp file {}: {err}",
            tmp_path.display()
        )
    })?;
    drop(file);
    std::fs::rename(&tmp_path, &manifest_path).map_err(|err| {
        format!(
            "failed to publish candidate manifest {} from {}: {err}",
            manifest_path.display(),
            tmp_path.display()
        )
    })?;
    sync_directory(candidate_dir)?;
    file_blake3_hex(&manifest_path)
}

pub(crate) fn doctor_candidate_write_bytes_to_staging(
    operation_id: &str,
    action_id: &str,
    data_dir: &Path,
    candidate_dir: &Path,
    target_path: &Path,
    asset_class: DoctorAssetClass,
    bytes: &[u8],
) -> DoctorFsMutationReceipt {
    let expected_payload_blake3 = blake3::hash(bytes).to_hex().to_string();
    execute_doctor_fs_write_mutation(DoctorFsWriteMutationRequest {
        operation_id,
        action_id,
        mode: DoctorRepairMode::ReconstructPromote,
        asset_class,
        target_path,
        data_dir,
        staging_root: candidate_dir,
        payload: bytes,
        expected_payload_blake3: &expected_payload_blake3,
        planned_bytes: bytes.len() as u64,
    })
}

pub(crate) fn doctor_candidate_jsonl_bytes(records: &[serde_json::Value]) -> Vec<u8> {
    let mut out = Vec::new();
    for record in records {
        if let Ok(line) = serde_json::to_string(record) {
            out.extend_from_slice(line.as_bytes());
            out.push(b'\n');
        }
    }
    out
}

pub(crate) struct DoctorCandidateCopyContext<'a> {
    pub(crate) operation_id: &'a str,
    pub(crate) data_dir: &'a Path,
    pub(crate) db_path: &'a Path,
    pub(crate) index_path: &'a Path,
    pub(crate) candidate_dir: &'a Path,
}

pub(crate) fn doctor_candidate_copy_to_staging(
    context: &DoctorCandidateCopyContext<'_>,
    action_id: &str,
    source_path: &Path,
    target_path: &Path,
    asset_class: DoctorAssetClass,
) -> DoctorFsMutationReceipt {
    let source_hash = file_blake3_hex(source_path).ok();
    execute_doctor_fs_mutation(DoctorFsMutationRequest {
        operation_id: context.operation_id,
        action_id,
        mutation_kind: DoctorFsMutationKind::CopyFileToStaging,
        mode: DoctorRepairMode::ReconstructPromote,
        asset_class,
        source_path: Some(source_path),
        target_path,
        data_dir: context.data_dir,
        db_path: context.db_path,
        index_path: context.index_path,
        staging_root: Some(context.candidate_dir),
        expected_source_blake3: source_hash.as_deref(),
        planned_bytes: fs_dir_size(source_path),
        required_min_age_seconds: None,
    })
}

pub(crate) fn doctor_candidate_table_count(
    conn: &cass_storage::franken_sync::Connection,
    table: &str,
) -> Option<usize> {
    let table = match table {
        "conversations" | "messages" => table,
        _ => return None,
    };
    if !doctor_table_columns(conn, table).is_empty() {
        conn.query_row_map(
            &format!("SELECT COUNT(*) FROM {table}"),
            &[],
            |row: &cass_storage::franken_sync::Row| row.get_typed::<i64>(0),
        )
        .ok()
        .map(|count| count.max(0) as usize)
    } else {
        None
    }
}

pub(crate) fn doctor_candidate_probe_sqlite(
    candidate_db_path: &Path,
    candidate_id: &str,
) -> Result<(Option<usize>, Option<usize>), String> {
    let conn =
        cass_storage::franken_sync::Connection::open(candidate_db_path.to_string_lossy().as_ref())
            .map_err(|err| {
                format!(
                    "failed to open candidate archive DB with SQLite at {}: {err}",
                    candidate_db_path.display()
                )
            })?;
    conn.execute("PRAGMA journal_mode = WAL;").map_err(|err| {
        format!(
            "failed to set WAL mode on candidate archive DB {}: {err}",
            candidate_db_path.display()
        )
    })?;
    conn.execute("PRAGMA busy_timeout = 5000;").map_err(|err| {
        format!(
            "failed to set busy_timeout on candidate archive DB {}: {err}",
            candidate_db_path.display()
        )
    })?;
    conn.execute(
        "CREATE TABLE IF NOT EXISTS cass_doctor_candidate_metadata (
            candidate_id TEXT PRIMARY KEY,
            created_at_ms INTEGER NOT NULL,
            schema_version INTEGER NOT NULL
        );",
    )
    .map_err(|err| {
        format!(
            "failed to create candidate metadata table in {}: {err}",
            candidate_db_path.display()
        )
    })?;
    conn.execute_compat(
        "INSERT OR REPLACE INTO cass_doctor_candidate_metadata
         (candidate_id, created_at_ms, schema_version)
         VALUES (?1, ?2, ?3)",
        cass_storage::franken_sync::params![
            candidate_id,
            doctor_now_ms(),
            DOCTOR_CANDIDATE_SCHEMA_VERSION as i64
        ],
    )
    .map_err(|err| {
        format!(
            "failed to write candidate metadata row in {}: {err}",
            candidate_db_path.display()
        )
    })?;
    let conversations = doctor_candidate_table_count(&conn, "conversations");
    let messages = doctor_candidate_table_count(&conn, "messages");
    Ok((conversations, messages))
}

pub(crate) fn doctor_candidate_coverage_before_snapshot(
    coverage_summary: &DoctorCoverageSummary,
) -> DoctorCandidateCoverageSnapshot {
    DoctorCandidateCoverageSnapshot {
        coverage_source: "current_archive_coverage_summary".to_string(),
        conversation_count: Some(coverage_summary.archive_conversation_count),
        message_count: Some(coverage_summary.archived_message_count),
        raw_mirror_manifest_count: coverage_summary.raw_mirror_manifest_count,
        raw_mirror_db_link_count: coverage_summary.raw_mirror_db_link_count,
        missing_current_source_count: coverage_summary.missing_current_source_count,
        confidence_tier: coverage_summary.confidence_tier.clone(),
    }
}

pub(crate) fn doctor_candidate_coverage_after_snapshot(
    coverage_source: impl Into<String>,
    coverage_summary: &DoctorCoverageSummary,
    candidate_conversation_count: Option<usize>,
    candidate_message_count: Option<usize>,
) -> DoctorCandidateCoverageSnapshot {
    DoctorCandidateCoverageSnapshot {
        coverage_source: coverage_source.into(),
        conversation_count: candidate_conversation_count,
        message_count: candidate_message_count,
        raw_mirror_manifest_count: coverage_summary.raw_mirror_manifest_count,
        raw_mirror_db_link_count: coverage_summary.raw_mirror_db_link_count,
        missing_current_source_count: coverage_summary.missing_current_source_count,
        confidence_tier: coverage_summary.confidence_tier.clone(),
    }
}

pub(crate) fn doctor_candidate_live_archive_copy_probe(
    db_path: &Path,
) -> std::result::Result<(Option<usize>, Option<usize>), String> {
    if !db_path.exists() {
        return Err(format!(
            "live archive DB is absent at {}",
            db_path.display()
        ));
    }
    let mut conn =
        cass_storage::storage::sqlite::open_franken_raw_readonly_connection_with_timeout(
            db_path,
            Duration::from_secs(1),
        )
        .map_err(|err| {
            format!(
                "live archive DB is not a safe candidate copy source at {}: {err}",
                db_path.display()
            )
        })?;
    let result: std::result::Result<
        (Option<usize>, Option<usize>),
        cass_storage::franken_sync::FrankenError,
    > = (|| {
        let conversations =
            doctor_candidate_table_count(&conn, "conversations").ok_or_else(|| {
                cass_storage::franken_sync::FrankenError::Internal(
                    "live archive DB has no readable conversations table".to_string(),
                )
            })?;
        let messages = doctor_candidate_table_count(&conn, "messages").ok_or_else(|| {
            cass_storage::franken_sync::FrankenError::Internal(
                "live archive DB has no readable messages table".to_string(),
            )
        })?;
        Ok((Some(conversations), Some(messages)))
    })();
    if let Err(close_err) = conn.close_without_checkpoint_in_place() {
        tracing::warn!(
            target: "coding_agent_search::lib_doctor::candidate_staging_core",
            error = %close_err,
            db_path = %db_path.display(),
            "doctor candidate live archive read-only probe close failed; falling back to best-effort close"
        );
        conn.close_best_effort_in_place();
    }
    result.map_err(|err| {
        format!(
            "live archive DB is not a safe candidate copy source at {}: {err}",
            db_path.display()
        )
    })
}

pub(crate) fn doctor_candidate_verified_raw_mirror_db_link_count(
    raw_mirror: &DoctorRawMirrorReport,
) -> usize {
    raw_mirror
        .manifests
        .iter()
        .filter(|manifest| doctor_raw_mirror_manifest_is_verified(manifest))
        .map(|manifest| manifest.db_link_count)
        .sum()
}

pub(crate) fn doctor_candidate_raw_mirror_key(manifest: &DoctorRawMirrorManifestReport) -> String {
    if let Some(conversation_id) = manifest
        .db_links
        .iter()
        .find_map(|link| link.conversation_id)
    {
        return format!("archive-conversation-id:{conversation_id}");
    }
    doctor_canonical_blake3(
        "doctor-candidate-raw-mirror-dedupe-key-v2",
        serde_json::json!({
            "source_id": manifest.source_id,
            "origin_kind": manifest.origin_kind,
            "origin_host": manifest.origin_host,
            "original_path_blake3": manifest.original_path_blake3,
        }),
    )
}

pub(crate) fn doctor_candidate_read_verified_raw_mirror_blob(
    data_dir: &Path,
    manifest: &DoctorRawMirrorManifestReport,
) -> std::result::Result<Vec<u8>, String> {
    if !doctor_raw_mirror_manifest_is_verified(manifest) {
        return Err(format!(
            "raw mirror manifest {} is not verified",
            manifest.manifest_id
        ));
    }
    if manifest.compression_state != "none" || manifest.encryption_state != "none" {
        return Err(format!(
            "raw mirror manifest {} uses compression_state={} encryption_state={} and cannot be reconstructed by the v1 raw parser",
            manifest.manifest_id, manifest.compression_state, manifest.encryption_state
        ));
    }
    cass_storage::raw_mirror::read_source_bytes(data_dir, &manifest.manifest_id).map_err(|error| {
        format!(
            "raw mirror source verification changed before reconstruction for manifest {}: {error}",
            manifest.manifest_id
        )
    })
}

pub(crate) fn doctor_candidate_message_role(
    value: &serde_json::Value,
) -> cass_model::model::types::MessageRole {
    let role = value
        .get("role")
        .or_else(|| value.get("author_role"))
        .or_else(|| value.get("type"))
        .and_then(serde_json::Value::as_str)
        .unwrap_or("other")
        .trim()
        .to_ascii_lowercase();
    match role.as_str() {
        "user" | "human" => cass_model::model::types::MessageRole::User,
        "assistant" | "agent" | "model" => cass_model::model::types::MessageRole::Agent,
        "tool" | "function" => cass_model::model::types::MessageRole::Tool,
        "system" => cass_model::model::types::MessageRole::System,
        "" | "other" => cass_model::model::types::MessageRole::Other("raw_mirror".to_string()),
        other => cass_model::model::types::MessageRole::Other(other.to_string()),
    }
}

pub(crate) fn doctor_candidate_json_message_content(value: &serde_json::Value) -> String {
    for key in ["content", "message", "text", "body", "delta"] {
        if let Some(value) = value.get(key) {
            if let Some(text) = value.as_str() {
                return text.to_string();
            }
            if !value.is_null() {
                return serde_json::to_string(value).unwrap_or_default();
            }
        }
    }
    serde_json::to_string(value).unwrap_or_default()
}

pub(crate) fn doctor_candidate_json_message_timestamp(value: &serde_json::Value) -> Option<i64> {
    for key in [
        "created_at_ms",
        "timestamp_ms",
        "time_ms",
        "createdAtMs",
        "created_at",
        "timestamp",
    ] {
        if let Some(number) = value.get(key).and_then(serde_json::Value::as_i64) {
            return Some(number);
        }
    }
    None
}

pub(crate) fn doctor_candidate_parse_raw_mirror_messages(
    manifest: &DoctorRawMirrorManifestReport,
    bytes: &[u8],
    parse_errors: &mut Vec<serde_json::Value>,
) -> Vec<cass_model::model::types::Message> {
    let mut messages = Vec::new();
    for (line_idx, raw_line) in bytes.split(|byte| *byte == b'\n').enumerate() {
        if raw_line.iter().all(|byte| byte.is_ascii_whitespace()) {
            continue;
        }
        let line_number = line_idx + 1;
        match serde_json::from_slice::<serde_json::Value>(raw_line) {
            Ok(value) => {
                let content = doctor_candidate_json_message_content(&value);
                messages.push(cass_model::model::types::Message {
                    id: None,
                    idx: messages.len() as i64,
                    role: doctor_candidate_message_role(&value),
                    author: value
                        .get("author")
                        .and_then(serde_json::Value::as_str)
                        .map(str::to_string),
                    created_at: doctor_candidate_json_message_timestamp(&value),
                    content,
                    extra_json: serde_json::json!({
                        "cass": {
                            "doctor_reconstruct": {
                                "schema_version": 1,
                                "source": "verified_raw_mirror",
                                "manifest_id": manifest.manifest_id,
                                "line_number": line_number
                            }
                        }
                    }),
                    snippets: Vec::new(),
                });
            }
            Err(err) => {
                parse_errors.push(serde_json::json!({
                    "manifest_id": manifest.manifest_id,
                    "redacted_blob_path": manifest.redacted_blob_path,
                    "line_number": line_number,
                    "reason": format!("raw mirror JSONL line could not be parsed: {err}"),
                    "raw_content_included": false
                }));
                messages.push(cass_model::model::types::Message {
                    id: None,
                    idx: messages.len() as i64,
                    role: cass_model::model::types::MessageRole::Other(
                        "raw_mirror_unparsed".to_string(),
                    ),
                    author: None,
                    created_at: None,
                    content: String::from_utf8_lossy(raw_line).into_owned(),
                    extra_json: serde_json::json!({
                        "cass": {
                            "doctor_reconstruct": {
                                "schema_version": 1,
                                "source": "verified_raw_mirror",
                                "manifest_id": manifest.manifest_id,
                                "line_number": line_number,
                                "parse_status": "jsonl_parse_error_preserved_losslessly"
                            }
                        }
                    }),
                    snippets: Vec::new(),
                });
            }
        }
    }
    if messages.is_empty() {
        messages.push(cass_model::model::types::Message {
            id: None,
            idx: 0,
            role: cass_model::model::types::MessageRole::Other("raw_mirror_blob".to_string()),
            author: None,
            created_at: None,
            content: String::from_utf8_lossy(bytes).into_owned(),
            extra_json: serde_json::json!({
                "cass": {
                    "doctor_reconstruct": {
                        "schema_version": 1,
                        "source": "verified_raw_mirror",
                        "manifest_id": manifest.manifest_id,
                        "parse_status": "empty_or_binary_blob_preserved_as_single_message"
                    }
                }
            }),
            snippets: Vec::new(),
        });
    }
    messages
}

pub(crate) fn doctor_candidate_conversation_from_raw_mirror(
    manifest: &DoctorRawMirrorManifestReport,
    bytes: &[u8],
    parse_errors: &mut Vec<serde_json::Value>,
) -> cass_model::model::types::Conversation {
    let provider = doctor_normalized_provider_slug(&manifest.provider);
    let source_id = normalized_provenance_source_id(
        &manifest.source_id,
        Some(&manifest.origin_kind),
        manifest.origin_host.as_deref(),
    );
    let origin_host = normalized_provenance_origin_host(manifest.origin_host.as_deref());
    let started_at = manifest
        .db_links
        .iter()
        .filter_map(|link| link.started_at_ms)
        .min()
        .or(manifest.source_mtime_ms)
        .or(Some(manifest.captured_at_ms));
    let messages = doctor_candidate_parse_raw_mirror_messages(manifest, bytes, parse_errors);
    let db_link_conversation_ids = manifest
        .db_links
        .iter()
        .filter_map(|link| link.conversation_id)
        .collect::<Vec<_>>();
    cass_model::model::types::Conversation {
        id: None,
        agent_slug: provider,
        workspace: None,
        external_id: Some(doctor_canonical_blake3(
            "doctor-reconstruct-raw-mirror-external-id-v1",
            serde_json::json!({
                "manifest_id": manifest.manifest_id,
                "source_content_blake3": manifest.source_content_blake3,
                "db_link_conversation_ids": db_link_conversation_ids,
            }),
        )),
        title: Some(format!(
            "Recovered {} session from raw mirror",
            manifest.provider
        )),
        source_path: PathBuf::from(&manifest.original_path),
        started_at,
        ended_at: None,
        approx_tokens: None,
        metadata_json: serde_json::json!({
            "cass": {
                "doctor_reconstruct": {
                    "schema_version": 1,
                    "source": "verified_raw_mirror",
                    "manifest_id": manifest.manifest_id,
                    "blob_blake3": manifest.blob_blake3,
                    "blob_size_bytes": manifest.blob_size_bytes,
                    "storage_kind": manifest.storage_kind,
                    "source_content_blake3": manifest.source_content_blake3,
                    "source_size_bytes": manifest.source_size_bytes,
                    "chunk_count": manifest.chunk_count,
                    "redacted_original_path": manifest.redacted_original_path,
                    "original_path_blake3": manifest.original_path_blake3,
                    "db_link_count": manifest.db_link_count,
                    "db_link_conversation_ids": db_link_conversation_ids,
                    "raw_content_in_metadata": false
                }
            }
        }),
        messages,
        source_id,
        origin_host,
    }
}

/// Re-reads verified raw-mirror sources through their providers' connectors
/// for one candidate build (zp0fp). It caches each provider's connector and
/// detected roots and owns the scratch tree the source copies are parsed
/// from; the tree is removed when the build drops it.
pub(crate) struct DoctorConnectorReparse {
    pub(crate) scratch: tempfile::TempDir,
    pub(crate) providers: HashMap<String, Option<DoctorReparseConnector>>,
}

/// A provider's connector and the roots it detects on this machine.
pub(crate) type DoctorReparseConnector = (
    Box<dyn cass_connectors::connectors::Connector + Send>,
    Vec<PathBuf>,
);

impl DoctorConnectorReparse {
    pub(crate) fn new(candidate_dir: &Path) -> std::io::Result<Self> {
        Ok(Self {
            scratch: tempfile::Builder::new()
                .prefix(".connector-reparse-")
                .tempdir_in(candidate_dir)?,
            providers: HashMap::new(),
        })
    }

    /// The source as the indexer would read it at its original path: the
    /// verified bytes are written under a scratch root at the same path
    /// relative to the root the provider's connector detects, scanned by
    /// that connector, and given back their original source path and local
    /// provenance. The rows then carry the connector's agent, conversation
    /// identity (`external_id`), titles and roles, so the next `cass index`
    /// of the untouched source updates them instead of adding a second copy
    /// of every session. `Err` names why a source does not qualify (not
    /// local, no registered connector, outside every detected root, or not
    /// parseable); the caller keeps the lossless line salvage for it.
    pub(crate) fn conversations(
        &mut self,
        manifest: &DoctorRawMirrorManifestReport,
        bytes: &[u8],
    ) -> std::result::Result<Vec<cass_connectors::connectors::NormalizedConversation>, String> {
        if manifest.origin_kind != "local" {
            return Err(format!("its origin is {}, not local", manifest.origin_kind));
        }
        let provider = match doctor_normalized_provider_slug(&manifest.provider).as_str() {
            // The connector registry keys Claude Code as `claude`.
            "claude_code" => "claude".to_string(),
            other => other.to_string(),
        };
        let entry = self.providers.entry(provider.clone()).or_insert_with(|| {
            cass_connectors::connectors::get_connector_factories()
                .into_iter()
                .find(|(name, _)| *name == provider)
                .map(|(_, factory)| {
                    let connector = factory();
                    let roots = connector.detect().root_paths;
                    (connector, roots)
                })
        });
        let Some((connector, roots)) = entry.as_ref() else {
            return Err(format!("no connector is registered as {provider}"));
        };
        let original = Path::new(&manifest.original_path);
        let Some((original_root, relative)) = roots
            .iter()
            .filter_map(|root| {
                original
                    .strip_prefix(root)
                    .ok()
                    .filter(|relative| {
                        relative.components().next().is_some()
                            && relative
                                .components()
                                .all(|c| matches!(c, std::path::Component::Normal(_)))
                    })
                    .map(|relative| (root, relative))
            })
            .min_by_key(|(_, relative)| relative.components().count())
        else {
            return Err(format!(
                "it is outside every root the {provider} connector detects"
            ));
        };
        let staged_dir = self.scratch.path().join(&manifest.manifest_id);
        let staged_root = staged_dir.join("root");
        let staged = staged_root.join(relative); // ubs:ignore[rust.security.path-traversal] — relative validated to contain only Normal components after strip_prefix
        let parent = staged
            .parent()
            .ok_or_else(|| "its staged copy has no parent directory".to_string())?;
        std::fs::create_dir_all(parent)
            .and_then(|()| std::fs::write(&staged, bytes))
            .map_err(|err| format!("staging a copy for its connector failed: {err}"))?;
        let ctx = cass_connectors::connectors::ScanContext::with_roots(
            staged_dir.join("data"),
            vec![cass_connectors::connectors::ScanRoot::local(
                staged_root.clone(),
            )],
            None,
        );
        let mut conversations = connector
            .scan(&ctx)
            .map_err(|err| format!("the {provider} connector could not parse it: {err:#}"))?;
        if conversations.is_empty() {
            return Err(format!(
                "the {provider} connector found no conversation in it"
            ));
        }
        let canonical_root = staged_root.canonicalize().ok();
        for conversation in &mut conversations {
            let relative = conversation
                .source_path
                .strip_prefix(&staged_root)
                .ok()
                .or_else(|| {
                    canonical_root
                        .as_deref()
                        .and_then(|root| conversation.source_path.strip_prefix(root).ok())
                })
                .filter(|relative| {
                    relative
                        .components()
                        .all(|c| matches!(c, std::path::Component::Normal(_)))
                })
                .map(Path::to_path_buf)
                .ok_or_else(|| {
                    format!(
                        "the {provider} connector returned a conversation from outside the staged source"
                    )
                })?;
            conversation.source_path = original_root.join(relative); // ubs:ignore[rust.security.path-traversal] — relative validated to contain only Normal components after strip_prefix
            cass_indexer::indexer::inject_provenance(
                conversation,
                &cass_connectors::connectors::Origin::local(),
            );
        }
        Ok(conversations)
    }
}

/// zp0fp: a source is re-read by its connector only when it is local, its
/// provider has a registered connector, and it lies under a root that
/// connector detects. Otherwise the reason comes back and the build keeps the
/// line salvage for it.
#[cfg(test)]
#[test]
pub(crate) fn doctor_connector_reparse_reports_why_a_source_keeps_the_line_salvage() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut reparse = DoctorConnectorReparse::new(dir.path()).expect("scratch directory");
    let mut manifest = doctor_raw_mirror_invalid_manifest_report(
        dir.path(),
        &dir.path().join("manifest.json"),
        String::new(),
    );
    manifest.manifest_id = "zp0fp-manifest".to_string();
    manifest.provider = "codex".to_string();
    manifest.origin_kind = "ssh".to_string();
    manifest.original_path = "/zp0fp-nowhere/sessions/rollout-1.jsonl".to_string();
    let remote = reparse.conversations(&manifest, b"{}").unwrap_err();
    assert!(remote.contains("its origin is ssh, not local"), "{remote}");

    manifest.origin_kind = "local".to_string();
    manifest.provider = "zp0fp-unknown-agent".to_string();
    let unknown = reparse.conversations(&manifest, b"{}").unwrap_err();
    assert!(
        unknown.contains("no connector is registered as zp0fp_unknown_agent"),
        "{unknown}"
    );

    manifest.provider = "codex".to_string();
    let outside = reparse.conversations(&manifest, b"{}").unwrap_err();
    assert!(
        outside.contains("outside every root the codex connector detects"),
        "{outside}"
    );
}
