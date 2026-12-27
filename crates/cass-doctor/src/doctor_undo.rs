//! `cass doctor undo <run-id>` — restore byte-identically from a per-run
//! backup directory.
//!
//! Walks `<run-dir>/actions.jsonl` in reverse. For each `Mutation` record:
//!
//! 1. Verify the current on-disk file's Blake3 matches the recorded
//!    `after_blake3` (proves no third-party touched the file since the
//!    mutation). If mismatch, refuse with `UndoError::AfterHashMismatch`.
//! 2. If `before_blake3` is `None`, the original mutation was a CREATE — the
//!    inverse is to remove the file. Pass-1 undo refuses removal (per
//!    AGENTS.md RULE NUMBER 1) and instead quarantines the file into the
//!    undo run's quarantine dir.
//! 3. Otherwise, copy the verbatim backup back over the live path (atomic
//!    write-tmp-then-rename) and verify the post-undo Blake3 matches
//!    `before_blake3`.
//!
//! The undo itself is a fresh doctor run with its own `run-id`, but undo
//! restores files directly and does not journal inverse `Mutation` records;
//! invoking undo again on the undo run therefore does not re-apply the
//! original mutation as a recorded operation.
//!
//! Lock admission is non-blocking (`try_lock`/try-acquire): contention is a
//! clean `UndoError::LockContention` refusal before validation or mutation,
//! never a wait behind a live writer. If a step fails after earlier steps were
//! applied, the undo journal records `exit_code: 5` with
//! `partial-failure`; `exit_code: 0` is reserved for a completely verified
//! rollback.
//!
//! Pass-2 wires `undo_run()` into `cass doctor --undo <run-id>` in
//! `src/lib.rs::run_doctor_undo`. The error variants in `UndoError` are
//! mapped to specific `CliError` codes there.

#![allow(dead_code)]

use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::io;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::doctor_runs::{
    ActionRecord, RUN_ARTIFACT_SCHEMA_VERSION, RunId, append_action, create_run_dir, read_actions,
    run_dir_for,
};

#[derive(Debug, thiserror::Error)]
pub(crate) enum UndoError {
    #[error("run id {0:?} not found in {1:?}")]
    RunNotFound(String, PathBuf),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error(
        "after-hash mismatch on {path}: actions.jsonl recorded {expected}, current file is {actual}"
    )]
    AfterHashMismatch {
        path: PathBuf,
        expected: String,
        actual: String,
    },
    #[error("undo target file missing for path {0:?} (was deleted out-of-band)")]
    TargetMissing(PathBuf),
    #[error("backup file missing: {0:?}")]
    BackupMissing(PathBuf),
    #[error("backup hash mismatch on {path:?}: expected {expected}, found {actual}")]
    BackupHashMismatch {
        path: PathBuf,
        expected: String,
        actual: String,
    },
    #[error("actions.jsonl unparseable at {0}")]
    ActionsParseError(String),
    /// Pass-12 fix: Op::Rename records the stable_kind "rename" but drops the
    /// destination `to` field on serialization. Without `to`, undo cannot
    /// rename the file back to its original location — restoring from backup
    /// would create a duplicate rather than reverse the rename. Until the
    /// MutationRecord schema is extended to carry op-specific detail (pass-13+),
    /// undo refuses Op::Rename mutations explicitly.
    #[error(
        "op::rename is not reversible in pass-1+ schema: {path:?} (the rename destination is not recorded in actions.jsonl)"
    )]
    OpRenameNotReversible { path: PathBuf },
    #[error("undo quarantine destination {0:?} already exists; refusing to overwrite it")]
    QuarantineDestinationExists(PathBuf),
    #[error("undo refused because required mutation locks are unavailable: {0}")]
    LockContention(String),
    #[error(
        "undo stopped after {completed} completed step(s); {remaining} mutation(s) were not reversed: {source}"
    )]
    PartialFailure {
        completed: usize,
        remaining: usize,
        #[source]
        source: Box<UndoError>,
    },
}

/// Per-action outcome of an undo step. Returned in undo order (i.e., reverse
/// of original mutation order).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct UndoStepReceipt {
    pub original_mutation_path: String,
    pub original_mutation_op: String,
    pub action_taken: String,
    pub before_hash_after_undo: Option<String>,
    pub elapsed_ms: i64,
}

/// Aggregate result of `cass doctor undo <run-id>`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct UndoReceipt {
    pub schema_version: u32,
    pub original_run_id: String,
    pub undo_run_id: String,
    pub steps_total: usize,
    pub steps_succeeded: usize,
    pub steps_skipped: usize,
    pub steps_failed: usize,
    pub steps: Vec<UndoStepReceipt>,
}

/// Map a journaled SQLite bundle member to the canonical `.db` path whose
/// writer lease admits mutations to the whole bundle.
fn undo_sqlite_archive_base_path(path: &Path) -> Option<PathBuf> {
    let text = path.as_os_str().to_string_lossy();
    if text.ends_with(".db") {
        return Some(path.to_path_buf());
    }
    for suffix in ["-wal", "-shm", "-journal"] {
        let bundle_suffix = format!(".db{suffix}");
        if text.ends_with(&bundle_suffix) {
            let base_len = text.len().saturating_sub(suffix.len());
            return Some(PathBuf::from(&text[..base_len]));
        }
    }
    None
}

/// Every non-default archive targeted by the journaled mutations, sorted and
/// deduplicated before lock admission. The canonical data-dir archive is
/// already covered by the maintenance lock acquired at undo startup.
fn undo_additional_archive_targets(data_dir: &Path, records: &[ActionRecord]) -> Vec<PathBuf> {
    let canonical_db = data_dir.join("agent_search.db");
    let mut targets = BTreeSet::new();
    for record in records {
        let ActionRecord::Mutation { path, .. } = record else {
            continue;
        };
        let target = PathBuf::from(path);
        let Some(base) = undo_sqlite_archive_base_path(&target) else {
            continue;
        };
        let base = cass_model::model::paths::normalize_path_identity(&base);
        if !cass_model::model::paths::path_identities_match(&base, &canonical_db) {
            targets.insert(base);
        }
    }
    targets.into_iter().collect()
}

/// Run undo for `original_run_id`. The new undo run's id is generated and
/// returned. The function fails closed: at the first hash mismatch the undo
/// refuses to proceed (rather than producing a half-undone state).
///
/// `target_sha` should be the cass build sha (used only to seed the new
/// undo-run's id); if unknown, "unknown" is acceptable.
pub(crate) fn undo_run(
    data_dir: &Path,
    original_run_id: &RunId,
    target_sha: &str,
) -> Result<UndoReceipt, UndoError> {
    // Undo mutates the same archive/data-dir surfaces as repair. The unified
    // maintenance order is archive/index admission first and the per-archive
    // doctor repair lock second; both guards then live through journal
    // validation, file replacement, fsyncs and receipt publication.
    let db_path = data_dir.join("agent_search.db");
    let (_ordered_locks, doctor_lock_observation) =
        crate::lib_doctor::doctor_acquire_ordered_mutation_locks(data_dir, &db_path).map_err(
            |error| match error {
                crate::lib_doctor::DoctorOrderedLockError::ArchiveMaintenance(error) => {
                    UndoError::LockContention(format!(
                        "canonical archive writer lock at {db_path:?} is contested or unavailable: {error:#}"
                    ))
                }
                crate::lib_doctor::DoctorOrderedLockError::Doctor(observation) => {
                    UndoError::LockContention(doctor_lock_observation_diagnostic(&observation))
                }
            },
        )?;
    let _ = doctor_lock_observation;

    let original_run_dir = run_dir_for(data_dir, original_run_id);
    if !original_run_dir.exists() {
        return Err(UndoError::RunNotFound(
            original_run_id.as_str().to_string(),
            original_run_dir,
        ));
    }

    let (records, parse_errors) = read_actions(&original_run_dir)?;
    if !parse_errors.is_empty() {
        // Conservative: refuse to undo a run whose actions.jsonl is partially
        // unparseable — operator must inspect first.
        return Err(UndoError::ActionsParseError(format!(
            "{} bad lines in actions.jsonl",
            parse_errors.len()
        )));
    }

    // A repair run can target an archive selected with `--db <other>` rather
    // than the canonical data-dir database. Lease every distinct target bundle
    // base before whole-run preflight or creation of the undo directory; the
    // canonical archive remains covered by the maintenance lease above.
    let additional_archive_targets = undo_additional_archive_targets(data_dir, &records);
    let mut additional_archive_leases = Vec::with_capacity(additional_archive_targets.len());
    for archive_path in &additional_archive_targets {
        match cass_storage::storage::archive_lease::ArchiveWriteLease::try_acquire(archive_path) {
            Ok(cass_storage::storage::archive_lease::ArchiveLeaseAttempt::Acquired(lease)) => {
                additional_archive_leases.push(lease);
            }
            Ok(cass_storage::storage::archive_lease::ArchiveLeaseAttempt::Busy(lock_path)) => {
                return Err(UndoError::LockContention(format!(
                    "archive writer lease for targeted archive {} is contested at {}",
                    archive_path.display(),
                    lock_path.display()
                )));
            }
            Err(error) => {
                return Err(UndoError::LockContention(format!(
                    "archive writer lease for targeted archive {} is unavailable: {error}",
                    archive_path.display()
                )));
            }
        }
    }
    let _additional_archive_leases = additional_archive_leases;

    // Collect Mutation records in reverse order
    let mut mutations_rev: Vec<&ActionRecord> = records
        .iter()
        .filter(|r| matches!(r, ActionRecord::Mutation { .. }))
        .collect();
    mutations_rev.reverse();

    // Validate every reversible ingredient and every recorded post-mutation
    // hash before touching the first target. A rename without its destination,
    // a missing/tampered backup, or third-party post-mutation writes are
    // therefore refused as a whole-run precondition rather than discovered
    // after earlier files were already restored.
    let mut simulated_states: HashMap<PathBuf, Option<String>> = HashMap::new();
    for rec in &mutations_rev {
        let ActionRecord::Mutation {
            path,
            op,
            before_blake3,
            after_blake3,
            ..
        } = rec
        else {
            continue;
        };
        let target = PathBuf::from(path);
        let current = match simulated_states.get(&target) {
            Some(state) => state.clone(),
            None => blake3_of_file_if_exists(&target)?,
        };
        preflight_undo_step(
            data_dir,
            &original_run_dir,
            &target,
            op,
            before_blake3.as_deref(),
            after_blake3.as_deref(),
            current.as_deref(),
        )?;
        simulated_states.insert(target, before_blake3.clone());
    }

    #[cfg(test)]
    undo_test_remove_after_preflight();

    // Initialize the undo run dir only after the whole mutation list has
    // preflighted; a clean refusal must not mutate disk or invent a partial run.
    let undo_run_id = RunId::new(target_sha);
    let undo_dir = create_run_dir(data_dir, &undo_run_id)?;

    let started_at_ms = current_unix_ms();
    append_action(
        &undo_dir,
        &ActionRecord::RunStarted {
            schema_version: RUN_ARTIFACT_SCHEMA_VERSION,
            run_id: undo_run_id.as_str().to_string(),
            target_sha: target_sha.to_string(),
            mode: format!("undo:{}", original_run_id.as_str()),
            started_at_ms,
        },
    )?;

    let mut steps = Vec::with_capacity(mutations_rev.len());
    let mut succeeded = 0usize;
    let mut skipped = 0usize;
    let mut failed = 0usize;

    for rec in &mutations_rev {
        let ActionRecord::Mutation {
            path,
            op,
            before_blake3,
            after_blake3,
            ..
        } = rec
        else {
            continue;
        };
        let target = PathBuf::from(path);
        let step_start = current_unix_ms();
        let step_result = undo_one(
            data_dir,
            &original_run_dir,
            &target,
            op,
            before_blake3.as_deref(),
            after_blake3.as_deref(),
        );
        let elapsed_ms = current_unix_ms() - step_start;
        let receipt = match step_result {
            Ok(action) => {
                succeeded += 1;
                UndoStepReceipt {
                    original_mutation_path: path.clone(),
                    original_mutation_op: op.clone(),
                    action_taken: action.to_string(),
                    before_hash_after_undo: before_blake3.clone(),
                    elapsed_ms,
                }
            }
            Err(e) => {
                // Distinguish "skipped because target already missing" from "failed because hash mismatch"
                let action: &'static str = match &e {
                    UndoError::TargetMissing(_) => {
                        skipped += 1;
                        "skipped-target-missing"
                    }
                    _ => {
                        failed += 1;
                        "failed"
                    }
                };
                let receipt = UndoStepReceipt {
                    original_mutation_path: path.clone(),
                    original_mutation_op: op.clone(),
                    action_taken: action.to_string(),
                    before_hash_after_undo: None,
                    elapsed_ms,
                };
                steps.push(receipt);
                // Conservative: stop on first hard failure. Operator inspects.
                // Pass-11 fix: dropped a dead-code `let receipt = ...; let _ =
                // receipt;` block that constructed an UndoReceipt and then
                // discarded it before returning Err. The receipt was never
                // surfaced; the journal's RunEnded record is the canonical
                // failure signal here.
                if !matches!(e, UndoError::TargetMissing(_)) {
                    let ended_at_ms = current_unix_ms();
                    append_action(
                        &undo_dir,
                        &ActionRecord::RunEnded {
                            run_id: undo_run_id.as_str().to_string(),
                            exit_code: 5,
                            exit_code_kind: "partial-failure".to_string(),
                            ended_at_ms,
                        },
                    )?;
                    // The failed head mutation is itself unreversed; only
                    // successful or deliberately skipped steps may be
                    // subtracted from the outstanding count.
                    let remaining = mutations_rev.len().saturating_sub(succeeded + skipped);
                    return Err(UndoError::PartialFailure {
                        completed: succeeded,
                        remaining,
                        source: Box::new(e),
                    });
                }
                continue;
            }
        };
        steps.push(receipt);
    }

    let ended_at_ms = current_unix_ms();
    append_action(
        &undo_dir,
        &ActionRecord::RunEnded {
            run_id: undo_run_id.as_str().to_string(),
            exit_code: 0,
            exit_code_kind: "success".to_string(),
            ended_at_ms,
        },
    )?;

    Ok(UndoReceipt {
        schema_version: 1,
        original_run_id: original_run_id.as_str().to_string(),
        undo_run_id: undo_run_id.as_str().to_string(),
        steps_total: mutations_rev.len(),
        steps_succeeded: succeeded,
        steps_skipped: skipped,
        steps_failed: failed,
        steps,
    })
}

fn doctor_lock_observation_diagnostic(
    observation: &crate::lib_doctor::DoctorMutationLockObservation,
) -> String {
    use crate::lib_doctor::DoctorMutationLockObservation as Observation;
    match observation {
        Observation::Active { path, metadata } => {
            let owner = metadata
                .get("pid")
                .map(|pid| format!(" pid {pid}"))
                .unwrap_or_default();
            format!("doctor repair lock {} is active{owner}", path.display())
        }
        Observation::Unavailable { path, reason } => {
            format!(
                "doctor repair lock {} is unavailable: {reason}",
                path.display()
            )
        }
        other => format!(
            "doctor repair lock {} was not acquired",
            other.path().display()
        ),
    }
}

fn backup_path_for_target(data_dir: &Path, original_run_dir: &Path, target: &Path) -> PathBuf {
    let rel = target
        .strip_prefix(data_dir)
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|_| {
            target
                .file_name()
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("orphan"))
        });
    original_run_dir.join("backups").join(rel)
}

fn verify_undo_backup(backup_path: &Path, expected_before: &str) -> Result<Vec<u8>, UndoError> {
    if !backup_path.exists() {
        return Err(UndoError::BackupMissing(backup_path.to_path_buf()));
    }
    let backup_bytes = fs::read(backup_path)?;
    let backup_hash = {
        let mut hasher = blake3::Hasher::new();
        hasher.update(&backup_bytes);
        hasher.finalize().to_hex().to_string()
    };
    if backup_hash != expected_before {
        return Err(UndoError::BackupHashMismatch {
            path: backup_path.to_path_buf(),
            expected: expected_before.to_string(),
            actual: backup_hash,
        });
    }
    Ok(backup_bytes)
}

fn preflight_undo_step(
    data_dir: &Path,
    original_run_dir: &Path,
    target: &Path,
    op_kind: &str,
    before_blake3: Option<&str>,
    after_blake3: Option<&str>,
    current: Option<&str>,
) -> Result<(), UndoError> {
    if op_kind == "rename" {
        return Err(UndoError::OpRenameNotReversible {
            path: target.to_path_buf(),
        });
    }
    let mut already_restored = false;
    match (current, after_blake3) {
        (Some(actual), Some(expected)) if actual == expected => {}
        (Some(actual), Some(expected)) => {
            if let Some(before) = before_blake3
                && actual == before
            {
                already_restored = true;
            } else {
                return Err(UndoError::AfterHashMismatch {
                    path: target.to_path_buf(),
                    expected: expected.to_string(),
                    actual: actual.to_string(),
                });
            }
        }
        (None, Some(_)) | (None, None) => {
            // A missing target is still reversible when before_blake3 names a
            // verified backup (restore it), and is already the inverse state
            // for a create mutation whose before_blake3 is None. The backup
            // validation below decides which precondition applies.
        }
        (Some(actual), None) => {
            if let Some(before) = before_blake3
                && actual == before
            {
                already_restored = true;
            } else {
                return Err(UndoError::AfterHashMismatch {
                    path: target.to_path_buf(),
                    expected: "<absent>".to_string(),
                    actual: actual.to_string(),
                });
            }
        }
    }
    if let Some(before) = before_blake3
        && !already_restored
    {
        let backup_path = backup_path_for_target(data_dir, original_run_dir, target);
        verify_undo_backup(&backup_path, before)?;
    }
    Ok(())
}

fn undo_one(
    data_dir: &Path,
    original_run_dir: &Path,
    target: &Path,
    op_kind: &str,
    before_blake3: Option<&str>,
    after_blake3: Option<&str>,
) -> Result<&'static str, UndoError> {
    // Pass-12 fix: Op::Rename is unsafe to undo because the rename
    // destination isn't recorded in actions.jsonl. Restoring from backup
    // would create a duplicate (file at both req.path AND `to`). Refuse
    // explicitly with a precise error variant so agents know the run
    // contains an un-reversible mutation — and the operator can manually
    // inspect / restore via `cass doctor --explain`.
    if op_kind == "rename" {
        return Err(UndoError::OpRenameNotReversible {
            path: target.to_path_buf(),
        });
    }
    // Step 1: tamper-check the post-mutation state. The recorded
    // `after_blake3` is what the chokepoint observed RIGHT after the
    // mutation; the current file's hash must match (or both must be None
    // for a mutation that moved/quarantined the file out of req.path).
    //
    // **Pass-11 fix:** the previous `(None, None) → noop` arm silently
    // skipped Op::Quarantine / Op::Rename undos because those mutations
    // record `after_blake3 = None` (the file is gone from req.path) but
    // `before_blake3 = Some(...)` (we still have a backup). We now fall
    // through to step 2 + step 3 in that case so the backup actually
    // gets restored. Genuine no-ops (where both `before` and `after` are
    // None — e.g. Op::CreateDir on an existing dir) are handled by the
    // step-2 branch returning early.
    let current = blake3_of_file_if_exists(target)?;
    if let (Some(actual), Some(before)) = (current.as_deref(), before_blake3)
        && actual == before
    {
        return Ok("noop-already-idempotent-restored");
    }
    match (current.as_deref(), after_blake3) {
        (Some(actual), Some(expected)) if actual == expected => {
            // OK — post-mutation state intact; proceed to restore.
        }
        (None, _) => {
            // No live bytes can be tampered with. If before_blake3 names a
            // backup, restore it deterministically; if the mutation was a
            // create, the absent target is already the inverse end state.
            // Both-absent is also the Op::Quarantine / Op::Rename case
            // (req.path was emptied) OR a true noop (Op::CreateDir on a
            // dir that's still missing). Step 2 below distinguishes via
            // before_blake3 and either restores or no-ops.
        }
        (Some(actual), Some(expected)) => {
            return Err(UndoError::AfterHashMismatch {
                path: target.to_path_buf(),
                expected: expected.to_string(),
                actual: actual.to_string(),
            });
        }
        (Some(actual), None) => {
            // The mutation moved/removed the file from req.path, but a
            // file is now back at req.path. Two sub-cases:
            //   1. Idempotent re-undo: the file matches before_blake3,
            //      so we're already in the desired post-undo state.
            //   2. Tamper: someone wrote arbitrary content to req.path.
            //      Refuse to overwrite.
            if let Some(before) = before_blake3
                && actual == before
            {
                return Ok("noop-already-idempotent-restored");
            }
            return Err(UndoError::AfterHashMismatch {
                path: target.to_path_buf(),
                expected: "<absent>".to_string(),
                actual: actual.to_string(),
            });
        }
    }

    // Step 2: if before_blake3 is None, the mutation was a CREATE; quarantine instead of unlink.
    // (Per AGENTS.md RULE NUMBER 1: never delete files; quarantine instead.)
    if before_blake3.is_none() {
        // Genuine no-op when there's nothing on disk to quarantine
        // (e.g., Op::CreateDir on a directory that was already removed
        // out of band).
        if !target.exists() {
            return Ok("noop-create-already-removed");
        }
        let undo_quarantine_dir = data_dir
            .join("doctor")
            .join("undo-quarantine")
            .join(format!("{}", current_unix_ms()));
        create_private_undo_quarantine_dir(&undo_quarantine_dir)?;
        let dest = undo_quarantine_dir.join(
            target
                .file_name()
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("orphan")),
        );
        match fs::symlink_metadata(&dest) {
            Ok(_) => return Err(UndoError::QuarantineDestinationExists(dest)),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(UndoError::Io(err)),
        }
        fs::rename(target, &dest)?;
        return Ok("quarantined-because-original-was-create");
    }

    // Step 3: locate and verify backup, then atomically restore.
    let backup_path = backup_path_for_target(data_dir, original_run_dir, target);
    let expected_before = before_blake3.expect("checked above");
    let backup_bytes = verify_undo_backup(&backup_path, expected_before)?;

    // Atomic restore: write-tmp-then-rename
    let parent = target.parent().ok_or_else(|| {
        UndoError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "target has no parent",
        ))
    })?;
    fs::create_dir_all(parent)?;
    let tmp = parent.join(format!(
        ".{}.undo.tmp.{}.{}.{}",
        target
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("doctor"),
        std::process::id(),
        thread_id_hash_undo(),
        tmp_nonce_undo(),
    ));
    {
        let mut f = create_new_undo_temp_file(&tmp)?;
        f.write_all(&backup_bytes)?;
        f.sync_all()?;
    }
    fs::rename(&tmp, target)?;

    // Verify post-undo hash
    let post = blake3_of_file(target)?;
    if post != expected_before {
        return Err(UndoError::BackupHashMismatch {
            path: target.to_path_buf(),
            expected: expected_before.to_string(),
            actual: post,
        });
    }

    Ok("restored-from-backup")
}

fn blake3_of_file_if_exists(path: &Path) -> std::io::Result<Option<String>> {
    match fs::metadata(path) {
        Ok(meta) if meta.is_dir() => Ok(None),
        Ok(_) => Ok(Some(blake3_of_file(path)?)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

fn blake3_of_file(path: &Path) -> std::io::Result<String> {
    let bytes = fs::read(path)?;
    let mut hasher = blake3::Hasher::new();
    hasher.update(&bytes);
    Ok(hasher.finalize().to_hex().to_string())
}

fn create_new_undo_temp_file(path: &Path) -> std::io::Result<fs::File> {
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
}

fn create_private_undo_quarantine_dir(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::fs::DirBuilder;
        use std::os::unix::fs::DirBuilderExt;
        let mut builder = DirBuilder::new();
        builder.recursive(true);
        builder.mode(0o700);
        builder.create(path)?;
    }
    #[cfg(not(unix))]
    {
        fs::create_dir_all(path)?;
    }

    let meta = fs::symlink_metadata(path)?;
    let file_type = meta.file_type();
    if file_type.is_symlink() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("undo quarantine directory {path:?} must not be a symlink"),
        ));
    }
    if !file_type.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("undo quarantine directory {path:?} is not a directory"),
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if meta.permissions().mode() & 0o777 != 0o700 {
            let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o700));
        }
    }
    Ok(())
}

fn current_unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or_default()
}

/// Hash the current thread id to a u64 — for tmp-filename uniqueness.
fn thread_id_hash_undo() -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    std::thread::current().id().hash(&mut h);
    h.finish()
}

/// Process-monotonic nonce for tmp filenames. Atomic counter ensures every
/// invocation in a single process gets a unique nonce.
fn tmp_nonce_undo() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    COUNTER.fetch_add(1, Ordering::Relaxed)
}

#[cfg(test)]
thread_local! {
    static UNDO_TEST_REMOVE_AFTER_PREFLIGHT: std::cell::RefCell<Option<PathBuf>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
fn undo_test_remove_after_preflight() {
    UNDO_TEST_REMOVE_AFTER_PREFLIGHT.with(|slot| {
        if let Some(path) = slot.borrow_mut().take() {
            let _ = fs::remove_file(path);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::doctor_chokepoint::{MutationRequest, Op, mutate};

    #[test]
    fn round_trip_write_then_undo_restores_byte_identical() {
        let tmp = tempfile::tempdir().unwrap();
        let data_dir = tmp.path().to_path_buf();
        let run_id = RunId::from_parts("sha", 1_700_000_000_000);
        let _ = create_run_dir(&data_dir, &run_id).unwrap();

        let target = data_dir.join("config.toml");
        fs::write(&target, b"original=1\n").unwrap();
        let before_bytes = fs::read(&target).unwrap();

        // Apply a Write mutation
        let _r = mutate(MutationRequest {
            run_id: run_id.clone(),
            data_dir: data_dir.clone(),
            fm_id: "fm-test".into(),
            path: target.clone(),
            op: Op::Write {
                content: b"replaced=2\n".to_vec(),
            },
        })
        .expect("mutate ok");

        assert_eq!(fs::read(&target).unwrap(), b"replaced=2\n");

        // Now undo
        let receipt = undo_run(&data_dir, &run_id, "sha2").expect("undo ok");
        assert_eq!(receipt.steps_succeeded, 1);
        assert_eq!(receipt.steps_failed, 0);
        assert_eq!(fs::read(&target).unwrap(), before_bytes);
    }

    #[cfg(unix)]
    #[test]
    fn undo_temp_file_creation_refuses_preexisting_symlink() {
        use std::os::unix::fs::symlink;

        let tmp = tempfile::tempdir().unwrap();
        let protected = tmp.path().join("protected.txt");
        let temp_path = tmp.path().join(".doctor.undo.tmp");
        fs::write(&protected, b"protected").unwrap();
        symlink(&protected, &temp_path).unwrap();

        let err = create_new_undo_temp_file(&temp_path).expect_err("symlink collision should fail");
        assert_eq!(err.kind(), std::io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read(&protected).unwrap(), b"protected");
    }

    #[cfg(unix)]
    #[test]
    fn undo_quarantine_dir_refuses_preexisting_symlink() {
        use std::os::unix::fs::symlink;

        let tmp = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let quarantine_dir = tmp.path().join("doctor/undo-quarantine/123");
        fs::create_dir_all(quarantine_dir.parent().unwrap()).unwrap();
        symlink(outside.path(), &quarantine_dir).unwrap();

        let err =
            create_private_undo_quarantine_dir(&quarantine_dir).expect_err("symlink must fail");
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
        assert!(
            fs::symlink_metadata(&quarantine_dir)
                .unwrap()
                .file_type()
                .is_symlink()
        );
    }

    #[test]
    fn undo_create_quarantines_instead_of_deleting() {
        let tmp = tempfile::tempdir().unwrap();
        let data_dir = tmp.path().to_path_buf();
        let run_id = RunId::from_parts("sha", 1_700_000_000_000);
        let _ = create_run_dir(&data_dir, &run_id).unwrap();

        // Create a file via mutate
        let target = data_dir.join("new.txt");
        let _r = mutate(MutationRequest {
            run_id: run_id.clone(),
            data_dir: data_dir.clone(),
            fm_id: "fm-test".into(),
            path: target.clone(),
            op: Op::Write {
                content: b"hello".to_vec(),
            },
        })
        .expect("create ok");
        assert!(target.exists());

        let receipt = undo_run(&data_dir, &run_id, "sha2").expect("undo ok");
        assert_eq!(receipt.steps_succeeded, 1);
        // Target was NOT deleted, was moved to undo-quarantine
        assert!(!target.exists(), "original target should be moved");
        let undo_quar_root = data_dir.join("doctor").join("undo-quarantine");
        assert!(undo_quar_root.exists());
    }

    #[test]
    fn undo_fails_closed_on_after_hash_mismatch() {
        let tmp = tempfile::tempdir().unwrap();
        let data_dir = tmp.path().to_path_buf();
        let run_id = RunId::from_parts("sha", 1_700_000_000_000);
        let _ = create_run_dir(&data_dir, &run_id).unwrap();

        let target = data_dir.join("file.txt");
        fs::write(&target, b"original").unwrap();
        let _r = mutate(MutationRequest {
            run_id: run_id.clone(),
            data_dir: data_dir.clone(),
            fm_id: "fm-test".into(),
            path: target.clone(),
            op: Op::Write {
                content: b"replaced".to_vec(),
            },
        })
        .expect("mutate ok");

        // Tamper with the post-mutation file
        fs::write(&target, b"third-party-edit").unwrap();

        let res = undo_run(&data_dir, &run_id, "sha2");
        assert!(matches!(res, Err(UndoError::AfterHashMismatch { .. })));
    }

    /// Pass-11 regression test for a P0 bug found via fresh-eyes review:
    /// `undo_one` previously matched `(None, None)` to "noop-already-restored"
    /// without checking `before_blake3`. For Op::Quarantine where the file
    /// was moved out of req.path, `after_blake3 = None` but `before_blake3 =
    /// Some(...)` and a backup exists at `backups/<rel>` — the file should
    /// be restored. Pre-fix: undo silently returned success without
    /// touching the file. Post-fix: undo restores from backup.
    #[test]
    fn pass11_undo_of_op_quarantine_restores_from_backup() {
        let tmp = tempfile::tempdir().unwrap();
        let data_dir = tmp.path().to_path_buf();
        let run_id = RunId::from_parts("sha-quar-undo", 1_700_000_000_000);
        let _ = create_run_dir(&data_dir, &run_id).unwrap();

        // Pre-existing file with content.
        let target = data_dir.join("config.toml");
        let pre = b"original=true\n";
        fs::write(&target, pre).unwrap();

        // Op::Quarantine via the chokepoint moves the file out + records a
        // backup at backups/<rel>.
        let _r = crate::doctor_chokepoint::mutate(crate::doctor_chokepoint::MutationRequest {
            run_id: run_id.clone(),
            data_dir: data_dir.clone(),
            fm_id: "fm-test-quarantine-undo".into(),
            path: target.clone(),
            op: crate::doctor_chokepoint::Op::Quarantine {
                reason: "regression test for pass-11 bug".into(),
            },
        })
        .expect("quarantine ok");
        assert!(!target.exists(), "post-fix: file moved out");

        // Undo MUST restore the file from backup byte-identically.
        let receipt = undo_run(&data_dir, &run_id, "sha-quar-undo").expect("undo ok");
        assert_eq!(receipt.steps_succeeded, 1);
        assert!(
            target.exists(),
            "post-undo: file restored at original location"
        );
        assert_eq!(fs::read(&target).unwrap(), pre.to_vec());
    }

    /// Pass-12 regression test: Op::Rename undo is refused with a precise
    /// error variant because the rename destination isn't recorded in
    /// actions.jsonl. Restoring from backup would create a duplicate file
    /// rather than reversing the rename. Operator can still inspect via
    /// `--explain` and restore manually.
    #[test]
    fn pass12_undo_of_op_rename_refuses_with_precise_error() {
        let tmp = tempfile::tempdir().unwrap();
        let data_dir = tmp.path().to_path_buf();
        let run_id = RunId::from_parts("sha-rename", 1_700_000_000_000);
        let _ = create_run_dir(&data_dir, &run_id).unwrap();

        // Set up a pre-existing file we'll rename.
        let src = data_dir.join("source.toml");
        let dst = data_dir.join("renamed.toml");
        fs::write(&src, b"content\n").unwrap();

        // Op::Rename via the chokepoint.
        let _r = crate::doctor_chokepoint::mutate(crate::doctor_chokepoint::MutationRequest {
            run_id: run_id.clone(),
            data_dir: data_dir.clone(),
            fm_id: "fm-test-rename".into(),
            path: src.clone(),
            op: crate::doctor_chokepoint::Op::Rename { to: dst.clone() },
        })
        .expect("rename ok");
        assert!(!src.exists(), "source moved");
        assert!(dst.exists(), "destination written");

        // Undo MUST refuse with OpRenameNotReversible.
        let res = undo_run(&data_dir, &run_id, "sha-rename");
        assert!(matches!(res, Err(UndoError::OpRenameNotReversible { .. })));

        // The original source is NOT restored (refusal means no action) AND
        // the destination is NOT removed. State is preserved exactly as
        // the chokepoint left it.
        assert!(!src.exists());
        assert!(dst.exists());
    }

    /// Pass-11 regression test: idempotent re-undo. After a successful
    /// undo, the file is back at req.path with `before_blake3` content.
    /// A second undo invocation against the same original run should now
    /// be classified as already-idempotent rather than fail.
    #[test]
    fn pass11_undo_of_quarantine_is_idempotent_on_re_undo() {
        let tmp = tempfile::tempdir().unwrap();
        let data_dir = tmp.path().to_path_buf();
        let run_id = RunId::from_parts("sha-idem", 1_700_000_000_000);
        let _ = create_run_dir(&data_dir, &run_id).unwrap();

        let target = data_dir.join("foo.bin");
        let pre = b"v1";
        fs::write(&target, pre).unwrap();

        let _r = crate::doctor_chokepoint::mutate(crate::doctor_chokepoint::MutationRequest {
            run_id: run_id.clone(),
            data_dir: data_dir.clone(),
            fm_id: "fm-test-idem".into(),
            path: target.clone(),
            op: crate::doctor_chokepoint::Op::Quarantine {
                reason: "test".into(),
            },
        })
        .expect("quar ok");

        // First undo: restores.
        let r1 = undo_run(&data_dir, &run_id, "sha-idem").expect("undo1 ok");
        assert_eq!(r1.steps_succeeded, 1);
        assert_eq!(fs::read(&target).unwrap(), pre.to_vec());

        // Second undo: should NOT fail with AfterHashMismatch — the file
        // at req.path matches before_blake3, so it's idempotent.
        let r2 = undo_run(&data_dir, &run_id, "sha-idem").expect("undo2 ok (idempotent)");
        // The second undo's first step succeeds via the
        // "noop-already-idempotent-restored" path — not classified as
        // failure.
        assert_eq!(r2.steps_failed, 0);
    }

    #[test]
    fn undo_restores_a_missing_target_from_its_verified_backup() {
        let tmp = tempfile::tempdir().unwrap();
        let data_dir = tmp.path().to_path_buf();
        let run_id = RunId::from_parts("sha", 1_700_000_000_000);
        let _ = create_run_dir(&data_dir, &run_id).unwrap();

        let target = data_dir.join("ephemeral.txt");
        fs::write(&target, b"x").unwrap();
        let _r = mutate(MutationRequest {
            run_id: run_id.clone(),
            data_dir: data_dir.clone(),
            fm_id: "fm-test".into(),
            path: target.clone(),
            op: Op::Write {
                content: b"y".to_vec(),
            },
        })
        .expect("ok");

        // Out-of-band delete
        fs::remove_file(&target).unwrap();

        let receipt = undo_run(&data_dir, &run_id, "sha2").expect("undo restores backup");
        assert_eq!(receipt.steps_skipped, 0);
        assert_eq!(receipt.steps_failed, 0);
        assert_eq!(receipt.steps_succeeded, 1);
        assert_eq!(fs::read(&target).unwrap(), b"x");
    }

    fn mutate_write(data_dir: &Path, run_id: &RunId, target: &Path, bytes: &'static [u8]) {
        mutate(MutationRequest {
            run_id: run_id.clone(),
            data_dir: data_dir.to_path_buf(),
            fm_id: "fm-test".into(),
            path: target.to_path_buf(),
            op: Op::Write {
                content: bytes.to_vec(),
            },
        })
        .expect("write mutation");
    }

    #[test]
    fn undo_refuses_while_doctor_repair_lock_is_held() {
        let tmp = tempfile::tempdir().unwrap();
        let data_dir = tmp.path().to_path_buf();
        let run_id = RunId::from_parts("sha", 1_700_000_000_000);
        create_run_dir(&data_dir, &run_id).unwrap();
        let target = data_dir.join("locked.txt");
        fs::write(&target, b"before").unwrap();
        mutate_write(&data_dir, &run_id, &target, b"after");

        let db_path = data_dir.join("agent_search.db");
        let (_held, _) = crate::lib_doctor::doctor_acquire_mutation_lock(&data_dir, &db_path)
            .expect("test holds doctor lock");
        let error = undo_run(&data_dir, &run_id, "sha2").expect_err("lock must refuse undo");
        assert!(matches!(error, UndoError::LockContention(_)));
    }

    #[test]
    fn undo_refuses_while_archive_writer_lock_is_held() {
        let tmp = tempfile::tempdir().unwrap();
        let data_dir = tmp.path().to_path_buf();
        let run_id = RunId::from_parts("sha", 1_700_000_000_000);
        create_run_dir(&data_dir, &run_id).unwrap();
        let target = data_dir.join("locked-db.txt");
        fs::write(&target, b"before").unwrap();
        mutate_write(&data_dir, &run_id, &target, b"after");

        let db_path = data_dir.join("agent_search.db");
        let _held = cass_indexer::indexer::acquire_search_maintenance_mutation_lock(
            &data_dir,
            &db_path,
            cass_search::search::asset_state::SearchMaintenanceJobKind::LexicalRefresh,
        )
        .expect("test holds archive writer lock");
        let error = undo_run(&data_dir, &run_id, "sha2").expect_err("lock must refuse undo");
        assert!(matches!(error, UndoError::LockContention(_)));
    }

    #[test]
    fn op_write_undo_is_idempotent_when_target_already_matches_before_bytes() {
        let tmp = tempfile::tempdir().unwrap();
        let data_dir = tmp.path().to_path_buf();
        let run_id = RunId::from_parts("sha", 1_700_000_000_000);
        create_run_dir(&data_dir, &run_id).unwrap();
        let target = data_dir.join("write.txt");
        fs::write(&target, b"before").unwrap();
        mutate_write(&data_dir, &run_id, &target, b"after");

        let first = undo_run(&data_dir, &run_id, "sha2").expect("first undo");
        assert_eq!(first.steps_succeeded, 1);
        assert_eq!(fs::read(&target).unwrap(), b"before");
        let second = undo_run(&data_dir, &run_id, "sha3").expect("idempotent re-undo");
        assert_eq!(second.steps_failed, 0);
        assert!(
            second
                .steps
                .iter()
                .any(|step| step.action_taken == "noop-already-idempotent-restored")
        );
    }

    #[test]
    fn preflight_replays_create_then_write_to_one_path_in_reverse_order() {
        let tmp = tempfile::tempdir().unwrap();
        let data_dir = tmp.path().to_path_buf();
        let run_id = RunId::from_parts("sha", 1_700_000_000_000);
        create_run_dir(&data_dir, &run_id).unwrap();
        let target = data_dir.join("repeated-create.txt");
        mutate_write(&data_dir, &run_id, &target, b"intermediate");
        mutate_write(&data_dir, &run_id, &target, b"after");

        let receipt = undo_run(&data_dir, &run_id, "sha2").expect("create then write must undo");
        assert_eq!(receipt.steps_total, 2);
        assert_eq!(receipt.steps_succeeded, 2);
        assert_eq!(receipt.steps_failed, 0);
        assert!(!target.exists());
    }

    #[test]
    fn preflight_refuses_overwritten_same_path_backup_before_any_restore() {
        let tmp = tempfile::tempdir().unwrap();
        let data_dir = tmp.path().to_path_buf();
        let run_id = RunId::from_parts("sha", 1_700_000_000_000);
        create_run_dir(&data_dir, &run_id).unwrap();
        let target = data_dir.join("repeated-overwrite.txt");
        fs::write(&target, b"before").unwrap();
        mutate_write(&data_dir, &run_id, &target, b"intermediate");
        mutate_write(&data_dir, &run_id, &target, b"after");

        let error = undo_run(&data_dir, &run_id, "sha2")
            .expect_err("the overwritten backup chain is not reversible");
        assert!(matches!(error, UndoError::BackupHashMismatch { .. }));
        assert_eq!(fs::read(&target).unwrap(), b"after");
    }

    #[test]
    fn preflight_missing_backup_refuses_before_any_target_is_restored() {
        let tmp = tempfile::tempdir().unwrap();
        let data_dir = tmp.path().to_path_buf();
        let run_id = RunId::from_parts("sha", 1_700_000_000_000);
        let run_dir = create_run_dir(&data_dir, &run_id).unwrap();
        let first = data_dir.join("first.txt");
        let second = data_dir.join("second.txt");
        fs::write(&first, b"first-before").unwrap();
        fs::write(&second, b"second-before").unwrap();
        mutate_write(&data_dir, &run_id, &first, b"first-after");
        mutate_write(&data_dir, &run_id, &second, b"second-after");
        fs::remove_file(run_dir.join("backups").join("first.txt")).unwrap();
        let runs_dir = run_dir.parent().expect("run dir parent").to_path_buf();
        let run_entries_before = fs::read_dir(&runs_dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect::<std::collections::BTreeSet<_>>();

        let error = undo_run(&data_dir, &run_id, "sha2").expect_err("preflight must refuse");
        assert!(matches!(error, UndoError::BackupMissing(_)));
        assert_eq!(fs::read(&first).unwrap(), b"first-after");
        assert_eq!(fs::read(&second).unwrap(), b"second-after");
        let run_entries_after = fs::read_dir(&runs_dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect::<std::collections::BTreeSet<_>>();
        assert_eq!(
            run_entries_after, run_entries_before,
            "a whole-run preflight refusal must not invent an undo run"
        );
    }

    #[test]
    fn mid_run_failure_is_recorded_as_partial_failure_not_rollback() {
        let tmp = tempfile::tempdir().unwrap();
        let data_dir = tmp.path().to_path_buf();
        let run_id = RunId::from_parts("sha", 1_700_000_000_000);
        let run_dir = create_run_dir(&data_dir, &run_id).unwrap();
        let first = data_dir.join("partial-first.txt");
        let second = data_dir.join("partial-second.txt");
        fs::write(&first, b"first-before").unwrap();
        fs::write(&second, b"second-before").unwrap();
        mutate_write(&data_dir, &run_id, &first, b"first-after");
        mutate_write(&data_dir, &run_id, &second, b"second-after");
        UNDO_TEST_REMOVE_AFTER_PREFLIGHT.with(|slot| {
            *slot.borrow_mut() = Some(run_dir.join("backups").join("partial-first.txt"));
        });

        let error = undo_run(&data_dir, &run_id, "sha2").expect_err("mid-run loss must fail");
        match error {
            UndoError::PartialFailure {
                completed,
                remaining,
                source,
            } => {
                assert_eq!(completed, 1);
                assert_eq!(remaining, 1);
                assert!(matches!(*source, UndoError::BackupMissing(_)));
            }
            other => panic!("expected partial failure, got {other:?}"),
        }
        assert_eq!(fs::read(&second).unwrap(), b"second-before");
        assert_eq!(fs::read(&first).unwrap(), b"first-after");
        let saw_partial_status = fs::read_dir(data_dir.join("doctor").join("runs"))
            .unwrap()
            .filter_map(|entry| entry.ok())
            .any(|entry| {
                let actions = entry.path().join("actions.jsonl");
                fs::read_to_string(actions).is_ok_and(|text| {
                    text.contains("\"exit_code\":5") && text.contains("partial-failure")
                })
            });
        assert!(
            saw_partial_status,
            "undo journal must record partial-failure"
        );
    }

    #[test]
    fn sqlite_archive_base_mapping_covers_every_bundle_sidecar() {
        let base = Path::new("archives").join("custom.db");
        assert_eq!(undo_sqlite_archive_base_path(&base), Some(base.clone()));
        for suffix in ["-wal", "-shm", "-journal"] {
            let mut sidecar = base.as_os_str().to_os_string();
            sidecar.push(suffix);
            assert_eq!(
                undo_sqlite_archive_base_path(&PathBuf::from(sidecar)),
                Some(base.clone()),
                "sidecar suffix {suffix}"
            );
        }
        assert_eq!(
            undo_sqlite_archive_base_path(Path::new("archives/custom.sqlite")),
            None
        );
    }

    #[test]
    fn undo_additional_archive_targets_dedupes_bundle_sidecars_and_sorts() {
        let tmp = tempfile::tempdir().unwrap();
        let data_dir = tmp.path().join("cass-data");
        fs::create_dir_all(&data_dir).unwrap();
        let z_db = tmp.path().join("z-custom.db");
        let a_db = tmp.path().join("a-custom.db");
        let record = |path: &Path| ActionRecord::Mutation {
            run_id: "run".to_string(),
            fm_id: "fm".to_string(),
            path: path.display().to_string(),
            op: "write".to_string(),
            before_blake3: None,
            after_blake3: None,
            started_at_ms: 1,
            ended_at_ms: 2,
        };
        let z_wal = PathBuf::from(format!("{}-wal", z_db.display()));
        let records = vec![
            record(&z_db),
            record(&z_wal),
            record(&data_dir.join("agent_search.db")),
            record(&data_dir.join("notes.txt")),
            record(&a_db),
        ];

        let targets = undo_additional_archive_targets(&data_dir, &records);

        assert_eq!(
            targets,
            vec![
                cass_model::model::paths::normalize_path_identity(&a_db),
                cass_model::model::paths::normalize_path_identity(&z_db),
            ]
        );
    }

    #[test]
    fn undo_refuses_when_non_default_target_archive_lease_is_held() {
        let tmp = tempfile::tempdir().unwrap();
        let data_dir = tmp.path().join("cass-data");
        fs::create_dir_all(&data_dir).unwrap();
        let external = tempfile::tempdir().unwrap();
        let custom_db = external.path().join("custom.db");
        let run_id = RunId::from_parts("sha", 1_700_000_000_000);
        let run_dir = create_run_dir(&data_dir, &run_id).unwrap();
        fs::write(&custom_db, b"before").unwrap();
        fs::create_dir_all(run_dir.join("backups")).unwrap();
        fs::write(run_dir.join("backups").join("custom.db"), b"before").unwrap();
        fs::write(&custom_db, b"after").unwrap();
        append_action(
            &run_dir,
            &ActionRecord::Mutation {
                run_id: run_id.as_str().to_string(),
                fm_id: "fm-test-external-db".to_string(),
                path: custom_db.display().to_string(),
                op: "write".to_string(),
                before_blake3: Some(blake3::hash(b"before").to_hex().to_string()),
                after_blake3: Some(blake3::hash(b"after").to_hex().to_string()),
                started_at_ms: 1,
                ended_at_ms: 2,
            },
        )
        .unwrap();

        let _held =
            match cass_storage::storage::archive_lease::ArchiveWriteLease::try_acquire(&custom_db)
                .expect("open external archive lease")
            {
                cass_storage::storage::archive_lease::ArchiveLeaseAttempt::Acquired(lease) => lease,
                cass_storage::storage::archive_lease::ArchiveLeaseAttempt::Busy(path) => {
                    panic!(
                        "test could not hold external archive lease at {}",
                        path.display()
                    )
                }
            };
        let error = undo_run(&data_dir, &run_id, "sha2")
            .expect_err("a held non-default archive lease must refuse undo");
        match error {
            UndoError::LockContention(detail) => {
                assert!(
                    detail.contains("custom.db"),
                    "contention diagnostic must name the external archive: {detail}"
                );
            }
            other => panic!("expected lock contention, got {other:?}"),
        }
        assert_eq!(
            fs::read(&custom_db).unwrap(),
            b"after",
            "lock refusal must happen before any undo mutation"
        );
    }
}
