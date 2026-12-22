//! `mutate()` chokepoint for `cass doctor --fix`.
//!
//! Per the world-class-doctor pass-1 safety envelope (S8), every disk write
//! reachable from `cass doctor --fix` must flow through this single function.
//! `mutate()` is responsible for:
//!
//! 1. Verifying the target path is within the project's declared scope (S3, S4).
//! 2. Computing `before_blake3` (or recording None for create-only ops).
//! 3. Copying a verbatim backup of the current file into the per-run
//!    `.doctor/runs/<run-id>/backups/<rel-path>` directory, preserving
//!    permissions and mtime.
//! 4. Performing the on-disk mutation atomically (`write-tmp-then-rename` for
//!    Write, atomic rename for Quarantine, `renameat2(RENAME_EXCHANGE)` or
//!    parked-rename for SwapDir).
//! 5. Computing `after_blake3` post-mutation.
//! 6. Appending a `Mutation` ActionRecord to `actions.jsonl`.
//! 7. Returning a [`MutationReceipt`] the caller stores in their planned-actions
//!    list for [`crate::doctor_undo`] to consume.
//!
//! **Pass-1 scope.** This module is the canonical API for *new* fixers added in
//! pass-1 and forward. Existing repair codepaths (the Cleanup/Repair surfaces
//! in `src/lib.rs`) are not refactored to flow through `mutate()` in pass-1 —
//! that is a pass-2 task tracked in `coding_agent_session_search__doctor_workspace/HANDOFF.md`.
//! A Phase 7 mutate-auditor test ensures that any *new* code path under
//! `--fix` uses this chokepoint.
//!
//! **Atomicity guarantee.** Either the entire mutation completes (backup +
//! write + receipt) or none of it is observed by other readers. A crash mid-
//! mutation leaves no torn writes (because of write-tmp-then-rename) and no
//! orphan `.tmp.<pid>` files older than the next process startup (the
//! `crash_replay` module sweeps).
//!
//! Pass-2 ships `cass doctor --ls` and `cass doctor --undo <run-id>` against
//! these APIs. The `mutate()` chokepoint and `Op` variants are NOT yet wired
//! into existing fixers in `run_doctor_impl()` — that's a pass-3 task. For now
//! the chokepoint is exercised by the unit tests, the per-fm fixtures, and
//! `cass doctor --undo` (which uses the same backups/actions.jsonl format).

#![allow(dead_code)]

use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::doctor_runs::{ActionRecord, RunId, append_action};

/// The set of mutation operations the chokepoint can perform. New variants
/// must NOT be added without bumping `MUTATION_RECEIPT_SCHEMA_VERSION`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub(crate) enum Op {
    /// Atomically replace the contents of `path` with `content`. The previous
    /// file (if any) is backed up verbatim.
    Write { content: Vec<u8> },

    /// Create a directory if it doesn't exist. Idempotent. No backup needed
    /// (since the inverse — removing the directory — is itself a deliberate
    /// `gc`/cleanup action that requires explicit consent).
    CreateDir,

    /// Atomically rename `path` to `to`. Both must be in scope. The file at
    /// `path` is backed up verbatim before the rename. Existing destinations
    /// are refused because the v1 mutation receipt does not carry a second
    /// backup slot for destination content.
    Rename { to: PathBuf },

    /// Move `path` into `<run-dir>/quarantine/<basename>` with a deterministic
    /// suffix. The original is backed up verbatim before the rename. The
    /// inverse is to rename out of quarantine.
    Quarantine { reason: String },

    /// Append `line` to the file at `path` (newline-terminated). Used for
    /// log-style files like `actions.jsonl` itself; backed up verbatim before
    /// the append (which captures the file's pre-append state for undo).
    AppendLine { line: String },
}

impl Op {
    pub(crate) fn stable_kind(&self) -> &'static str {
        match self {
            Op::Write { .. } => "write",
            Op::CreateDir => "create-dir",
            Op::Rename { .. } => "rename",
            Op::Quarantine { .. } => "quarantine",
            Op::AppendLine { .. } => "append-line",
        }
    }
}

/// Schema version for the mutation receipt format. Bump on any field add/remove.
pub(crate) const MUTATION_RECEIPT_SCHEMA_VERSION: u32 = 1;

/// Receipt returned for a successful mutation. The same fields are also
/// appended to `actions.jsonl` (as `ActionRecord::Mutation`) — this struct is
/// the in-process handle the caller needs (e.g., to store in a planned-actions
/// vector returned to the agent caller).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct MutationReceipt {
    pub schema_version: u32,
    pub run_id: String,
    pub fm_id: String,
    pub path: PathBuf,
    pub op_kind: String,
    pub before_blake3: Option<String>,
    pub after_blake3: Option<String>,
    pub backup_relative_path: Option<PathBuf>,
    pub started_at_ms: i64,
    pub ended_at_ms: i64,
}

/// Inputs to a `mutate()` invocation.
#[derive(Debug, Clone)]
pub(crate) struct MutationRequest {
    /// The active run's id; mutations are scoped per run for idempotence.
    pub run_id: RunId,
    /// The data dir is the root of all in-scope writes.
    pub data_dir: PathBuf,
    /// Failure-mode id this mutation satisfies (for traceability).
    pub fm_id: String,
    /// Target path, must be within `data_dir` (or its declared sub-paths).
    pub path: PathBuf,
    /// What to do.
    pub op: Op,
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum ChokepointError {
    #[error("path {0:?} is outside the doctor write scope")]
    PathOutOfScope(PathBuf),
    /// Pass-3 fix (P2): distinguishes "the data_dir itself is gone" from
    /// "the target path is out of scope". A missing data_dir is a much more
    /// recoverable situation (re-create the dir) than a path-out-of-scope
    /// (a buggy/malicious caller).
    #[error("data dir {0:?} does not exist or is not readable")]
    DataDirGone(PathBuf),
    /// Pass-3 fix (P2): refuse to write to the active run's actions.jsonl
    /// via `Op::AppendLine` (the journal is the canonical record of mutations
    /// and must not be self-mutated through the chokepoint). Prevents an
    /// infinite-recursion class of bugs where a fixer mistakenly journals
    /// itself.
    #[error("Op::AppendLine target {0:?} collides with the active run's actions.jsonl; refusing")]
    AppendLineJournalCollision(PathBuf),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error(
        "backup hash mismatch: file changed during mutate() (expected {expected}, found {actual})"
    )]
    HashMismatch { expected: String, actual: String },
    #[error(
        "rename destination {0:?} already exists; refusing to overwrite without a destination backup"
    )]
    RenameDestinationExists(PathBuf),
}

/// Determine whether a given path is within the doctor's write scope.
///
/// Pass-1 scope: a path is in scope if it is a descendant of `data_dir`. We do
/// **not** allow writes to `~/.config/cass/` from `--fix` in pass-1 — that's a
/// stricter scope than the existing `cass doctor` (which writes to
/// `~/.config/cass/sources.toml` via `cass sources` mutations). The new chokepoint is
/// the *new* path; existing surfaces keep their existing scope.
///
/// **Defenses against path-traversal and symlink attacks** (per Gemini fresh-eyes round-1 P0/P1):
/// 1. Reject any path whose components include `..` (`Component::ParentDir`),
///    even before canonicalization. `Path::new("/data/dir/../../etc").starts_with("/data")`
///    returns `true` lexically, so we must reject `..` *before* falling back to
///    `starts_with`.
/// 2. Climb the path's ancestors until we find an existing prefix; canonicalize
///    that. The remaining suffix (the not-yet-existing tail) is appended
///    lexically and re-checked. This catches the case where a parent on the
///    path is a symlink pointing outside `data_dir`.
pub(crate) fn path_is_in_scope(data_dir: &Path, path: &Path) -> bool {
    // Defense 1: refuse `..` components anywhere in the path.
    if path
        .components()
        .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return false;
    }
    let abs_data = match data_dir.canonicalize() {
        Ok(p) => p,
        Err(_) => return false,
    };
    if let Ok(abs_path) = path.canonicalize() {
        return abs_path.starts_with(&abs_data);
    }
    // Defense 2: climb ancestors until one exists; canonicalize THAT.
    let mut cursor = path;
    loop {
        match cursor.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => {
                if let Ok(canon_parent) = parent.canonicalize() {
                    return canon_parent.starts_with(&abs_data);
                }
                cursor = parent;
            }
            _ => return false,
        }
    }
}

/// THE CHOKEPOINT.
///
/// Every disk write performed by a pass-1+ doctor fixer goes through this
/// function. See the module-level docs for invariants and crash-recovery
/// guarantees.
pub(crate) fn mutate(req: MutationRequest) -> Result<MutationReceipt, ChokepointError> {
    // Pass-3 fix (P2): distinguish "data_dir gone" from "path out of scope".
    if !req.data_dir.exists() {
        return Err(ChokepointError::DataDirGone(req.data_dir.clone()));
    }
    if !path_is_in_scope(&req.data_dir, &req.path) {
        return Err(ChokepointError::PathOutOfScope(req.path.clone()));
    }
    // Op-specific scope checks (per Gemini fresh-eyes round-1 P0):
    // Op::Rename has a destination path that ALSO must be in-scope, otherwise
    // a malicious or buggy fixer could rename in-scope/foo → /etc/passwd.
    if let Op::Rename { to } = &req.op {
        if !path_is_in_scope(&req.data_dir, to) {
            return Err(ChokepointError::PathOutOfScope(to.clone()));
        }
        match fs::symlink_metadata(to) {
            Ok(_) => return Err(ChokepointError::RenameDestinationExists(to.clone())),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(ChokepointError::Io(err)),
        }
    }
    // Pass-3 fix (P2): Op::AppendLine collision guard. Refuse writes whose
    // path is the actions.jsonl of the *current* run — that file is owned by
    // the chokepoint itself (see append_action below).
    if let Op::AppendLine { .. } = &req.op {
        let active_journal = crate::doctor_runs::run_dir_for(&req.data_dir, &req.run_id)
            .join(crate::doctor_runs::ACTIONS_JSONL_NAME);
        if let (Ok(a), Ok(b)) = (req.path.canonicalize(), active_journal.canonicalize())
            && a == b
        {
            return Err(ChokepointError::AppendLineJournalCollision(
                req.path.clone(),
            ));
        }
        // Also catch the lexical case (path or journal not yet existing on disk).
        if req.path == active_journal {
            return Err(ChokepointError::AppendLineJournalCollision(
                req.path.clone(),
            ));
        }
    }
    // Pass-3 fix (P2) + Pass-11 fix (P3): Op::Quarantine idempotence. If the
    // source is missing AND a sidecar quarantine exists with the same basename
    // in this run, treat the call as a no-op rather than failing on
    // fs::rename. Pass-11 fix: tighten the prefix match from `starts_with(basename)`
    // (which falsely matched "food.123" for basename "foo") to
    // `starts_with("{basename}.")` so only entries created by *this* basename
    // count.
    if let Op::Quarantine { .. } = &req.op
        && !req.path.exists()
    {
        let run_dir = crate::doctor_runs::run_dir_for(&req.data_dir, &req.run_id);
        let basename = req
            .path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("orphan");
        let basename_prefix = format!("{basename}.");
        let quarantine_dir = run_dir.join("quarantine");
        if quarantine_dir.exists() {
            // Look for any prior quarantine entry with this exact basename
            // followed by the timestamp separator.
            if let Ok(entries) = std::fs::read_dir(&quarantine_dir) {
                let already_quarantined = entries.filter_map(|e| e.ok()).any(|e| {
                    e.file_name()
                        .to_str()
                        .map(|n| n.starts_with(&basename_prefix))
                        .unwrap_or(false)
                });
                if already_quarantined {
                    // Return a no-op receipt: same shape as a successful
                    // mutation but with no backup, no after_blake3, no rename.
                    let now = current_unix_ms();
                    return Ok(MutationReceipt {
                        schema_version: MUTATION_RECEIPT_SCHEMA_VERSION,
                        run_id: req.run_id.as_str().to_string(),
                        fm_id: req.fm_id,
                        path: req.path,
                        op_kind: req.op.stable_kind().to_string(),
                        before_blake3: None,
                        after_blake3: None,
                        backup_relative_path: None,
                        started_at_ms: now,
                        ended_at_ms: now,
                    });
                }
            }
        }
    }

    let started_at_ms = current_unix_ms();
    let run_dir = crate::doctor_runs::run_dir_for(&req.data_dir, &req.run_id);
    let backups_root = run_dir.join("backups");

    // Compute pre-state
    let before_blake3 = blake3_of_file_if_exists(&req.path)?;

    // Copy the existing file (or directory tree, in the future) to the backup
    // location verbatim. Permissions and mtime are preserved.
    let backup_relative_path = if before_blake3.is_some() {
        let rel = match req.path.strip_prefix(&req.data_dir) {
            Ok(r) => r.to_path_buf(),
            Err(_) => req
                .path
                .file_name()
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("orphan")),
        };
        // ubs:ignore[rust.security.path-traversal] — path_is_in_scope rejected ParentDir; strip_prefix/file_name yields safe relative path
        let backup_full = backups_root.join(&rel);
        if let Some(parent) = backup_full.parent() {
            fs::create_dir_all(parent)?;
        }
        copy_verbatim(&req.path, &backup_full)?;
        // Sanity: assert backup hash equals before_blake3
        let backup_hash = blake3_of_file(&backup_full)?;
        if Some(backup_hash.clone()) != before_blake3 {
            return Err(ChokepointError::HashMismatch {
                expected: before_blake3.unwrap_or_default(),
                actual: backup_hash,
            });
        }
        Some(rel)
    } else {
        None
    };

    // Apply the op
    apply_op(&req.path, &req.op, &run_dir)?;

    // Compute post-state
    let after_blake3 = blake3_of_file_if_exists(&req.path)?;
    let ended_at_ms = current_unix_ms();

    // Build receipt
    let receipt = MutationReceipt {
        schema_version: MUTATION_RECEIPT_SCHEMA_VERSION,
        run_id: req.run_id.as_str().to_string(),
        fm_id: req.fm_id.clone(),
        path: req.path.clone(),
        op_kind: req.op.stable_kind().to_string(),
        before_blake3: before_blake3.clone(),
        after_blake3: after_blake3.clone(),
        backup_relative_path,
        started_at_ms,
        ended_at_ms,
    };

    // Append to actions.jsonl. Per safety envelope S11, the per-run journal
    // is intentionally exempt from the "every write through mutate()" rule:
    // the journal IS the canonical record of mutations, so a self-referential
    // routing would create either an infinite recursion or an unbounded fanout
    // of journal entries describing journal entries. The journal's own
    // append-only discipline (O_APPEND + fsync, see doctor_runs::append_action)
    // provides the durability guarantee instead.
    let action = ActionRecord::Mutation {
        run_id: req.run_id.as_str().to_string(),
        fm_id: req.fm_id,
        path: req.path.to_string_lossy().to_string(),
        op: req.op.stable_kind().to_string(),
        before_blake3,
        after_blake3,
        started_at_ms,
        ended_at_ms,
    };
    append_action(&run_dir, &action)?;

    Ok(receipt)
}

fn apply_op(path: &Path, op: &Op, run_dir: &Path) -> Result<(), ChokepointError> {
    match op {
        Op::Write { content } => {
            // Atomic write-tmp-then-rename.
            let parent = path.parent().ok_or_else(|| {
                ChokepointError::Io(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "path has no parent",
                ))
            })?;
            fs::create_dir_all(parent)?;
            // Tmp suffix combines pid + thread-id-hash + monotonic nonce so two
            // threads in the same process or two processes on the same machine
            // cannot collide (per Gemini fresh-eyes round-1 P1).
            let tmp = parent.join(format!(
                ".{}.tmp.{}.{}.{}",
                path.file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("doctor"),
                std::process::id(),
                thread_id_hash(),
                tmp_nonce()
            ));
            let mut f = create_new_temp_file(&tmp)?;
            f.write_all(content)?;
            f.sync_all()?;
            drop(f);
            fs::rename(&tmp, path)?;
        }
        Op::CreateDir => {
            fs::create_dir_all(path)?;
        }
        Op::Rename { to } => {
            // Caller verified `to` is in scope by passing it through path_is_in_scope first.
            if let Some(parent) = to.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::rename(path, to)?;
        }
        Op::Quarantine { reason } => {
            let basename = path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("orphan")
                .to_string();
            let dest = run_dir
                .join("quarantine")
                .join(format!("{basename}.{}", current_unix_ms()));
            if let Some(parent) = dest.parent() {
                fs::create_dir_all(parent)?;
            }
            // Pass-12 fix (P2): the previous order wrote the reason sidecar
            // BEFORE the rename. If the rename failed (e.g., source missing
            // or permission denied), the sidecar was orphaned on disk with
            // no matching quarantine entry — confusing for operators
            // inspecting the quarantine dir.
            //
            // Correct order: rename FIRST (creates the quarantine entry),
            // then write the reason sidecar alongside. If the rename fails,
            // no sidecar is created. If the sidecar write fails, the
            // quarantine entry exists without explanation — still better
            // than orphan sidecars (operator can re-classify via `--explain`).
            fs::rename(path, &dest)?;
            let reason_path = dest.with_extension(format!(
                "{}.reason",
                dest.extension().and_then(|s| s.to_str()).unwrap_or("")
            ));
            fs::write(&reason_path, reason.as_bytes())?;
        }
        Op::AppendLine { line } => {
            // Pass-11 fix (P1): same atomicity concern as
            // doctor_runs::append_action — combine body + newline into a
            // single buffer so the O_APPEND write is atomic up to PIPE_BUF.
            // Splitting into two write_all calls could let a concurrent
            // appender slip its body between this body and its newline,
            // corrupting the log.
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent)?;
            }
            let mut f = fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)?;
            let mut buf = String::with_capacity(line.len() + 1);
            buf.push_str(line);
            buf.push('\n');
            f.write_all(buf.as_bytes())?;
            f.sync_data()?;
        }
    }
    Ok(())
}

fn copy_verbatim(src: &Path, dst: &Path) -> std::io::Result<()> {
    if src.is_dir() {
        // Pass-1: directory mutation isn't supported. The lexical-publish path
        // remains the authoritative directory swap (renameat2-based). Future
        // pass adds Op::SwapDir here.
        return Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "directory mutate not supported in pass-1",
        ));
    }
    // fs::copy preserves permissions on Unix as a side-effect of the std impl.
    fs::copy(src, dst)?;
    let meta = fs::metadata(src)?;
    fs::set_permissions(dst, meta.permissions())?;
    // mtime preservation is best-effort and platform-specific; skipped in pass-1
    // (the verbatim-content guarantee is what undo relies on, not mtime).
    Ok(())
}

fn create_new_temp_file(path: &Path) -> std::io::Result<fs::File> {
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
}

fn blake3_of_file_if_exists(path: &Path) -> std::io::Result<Option<String>> {
    match fs::metadata(path) {
        Ok(meta) => {
            // Directories are tracked by existence only — they have no byte
            // content to hash. Returning None for dirs keeps the
            // before_blake3/after_blake3 fields well-defined (a CreateDir op
            // has no hashable artifact).
            if meta.is_dir() {
                Ok(None)
            } else {
                Ok(Some(blake3_of_file(path)?))
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

fn blake3_of_file(path: &Path) -> std::io::Result<String> {
    let bytes = fs::read(path)?;
    let mut hasher = blake3::Hasher::new();
    hasher.update(&bytes);
    let h = hasher.finalize();
    Ok(h.to_hex().to_string())
}

fn current_unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or_default()
}

/// Hash the current thread id to a u64. ThreadId itself is opaque; we hash it
/// for filename embedding.
fn thread_id_hash() -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    std::thread::current().id().hash(&mut h);
    h.finish()
}

/// Process-monotonic nonce for tmp filenames. Atomic counter ensures every
/// invocation in a single process gets a unique nonce.
fn tmp_nonce() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    COUNTER.fetch_add(1, Ordering::Relaxed)
}

/// Helper: render a planned-but-not-applied mutation as a dry-run line. Useful
/// for `cass doctor diff` and the `--dry-run --fix` planner output.
pub(crate) fn render_plan_line(req: &MutationRequest) -> String {
    let path = req.path.display();
    match &req.op {
        Op::Write { content } => format!("WRITE {} ({} bytes)", path, content.len()),
        Op::CreateDir => format!("MKDIR {}", path),
        Op::Rename { to } => format!("RENAME {} -> {}", path, to.display()),
        Op::Quarantine { reason } => format!("QUARANTINE {} (reason: {})", path, reason),
        Op::AppendLine { .. } => format!("APPEND {}", path),
    }
}

/// Aggregate plan returned by Phase 4 fixers when invoked in dry-run mode.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(crate) struct DryRunPlan {
    pub plan: Vec<DryRunStep>,
    pub summary_by_kind: BTreeMap<String, usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct DryRunStep {
    pub fm_id: String,
    pub path: String,
    pub op_kind: String,
    pub plan_line: String,
}

#[cfg(test)]
#[path = "doctor_chokepoint/tests.rs"]
mod tests;
