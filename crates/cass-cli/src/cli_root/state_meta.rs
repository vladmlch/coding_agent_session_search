#[allow(unused_imports)]
use crate::franken_sync::compat::{
    ConnectionExt, OpenFlags as FrankenOpenFlags, RowExt,
    open_with_flags as open_franken_with_flags,
};
#[allow(unused_imports)]
use crate::indexer::IndexOptions;
#[allow(unused_imports)]
use crate::model::cli_error_kind::ErrorKind as CliErrorKind;
#[allow(unused_imports)]
use crate::robot_budget_envelope::BudgetSnapshot;
#[allow(unused_imports)]
use crate::{cli_app::*, cli_root::*, lib_doctor::*, *};
#[allow(unused_imports)]
use anyhow::Result;
#[allow(unused_imports)]
use base64::prelude::*;
use cass_storage::storage::sqlite::open_and_locks::StateDbIntegrity;
#[allow(unused_imports)]
use chrono::Utc;
#[allow(unused_imports)]
use clap::{Arg, ArgAction, Command, CommandFactory, Parser, Subcommand, ValueEnum, ValueHint};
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
#[allow(unused_imports)]
use tracing_subscriber::{EnvFilter, layer::SubscriberExt, util::SubscriberInitExt};

#[allow(unused_imports)]
pub(crate) use crate::lib_doctor::{
    cass_not_initialized, cass_not_initialized_explanation,
    cass_not_initialized_recommended_action, lexical_manifest_indexed_doc_count,
    state_db_count_json, state_meta_json, state_meta_json_for_health, state_meta_json_for_status,
    state_meta_json_for_strict_read, state_meta_json_full, state_meta_json_inner,
    state_meta_json_with_counts,
};

pub(crate) fn cass_lexical_index_initialized(data_dir: &Path) -> bool {
    crate::search::tantivy::searchable_index_exists(&crate::search::tantivy::expected_index_dir(
        data_dir,
    ))
}

/// Project the `.14.1` storage-integrity block onto a lightweight readiness
/// surface (`cass status --json`, `cass search --robot-meta`) from the
/// `state_meta` JSON it already built plus a cheap `db_path.exists()` check, so
/// every truth surface speaks the same `StorageState` vocabulary the doctor
/// does (bead qfswx, follow-on to vl1cj's doctor wiring). Returns the report as
/// a JSON value (`null` only if serialization somehow fails).
///
/// The shared db-open/index signals derive the coarse readiness state first;
/// bounded dedicated probes then refine typed contention, on-disk schema drift,
/// legacy layouts, and structurally suspect WAL/SHM sidecars. Generic
/// `CliError.retryable` is never used to infer busy/locked.
pub(crate) fn storage_integrity_value_from_state(
    data_dir: &Path,
    db_path: &Path,
    state: &serde_json::Value,
    not_initialized: bool,
) -> serde_json::Value {
    use crate::search::storage_integrity::{
        DoctorStorageSignals, apply_dedicated_storage_probe, build_readiness_storage_integrity,
        load_matching_integrity_attestation, probe_dedicated_storage_state,
    };
    let db_file_present = db_path.exists();
    let db_opened = state
        .pointer("/database/opened")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    let open_skipped = state
        .pointer("/database/open_skipped")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    let lexical_index_drifted = state
        .pointer("/index/empty_with_messages")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    let signals = DoctorStorageSignals {
        // A deliberately skipped open proves only that a path is present, not
        // that the archive is readable. Feed the readiness classifier no
        // synthetic db-open signal so it emits unknown_deferred/not_checked
        // and records db_open as skipped instead of claiming a check ran.
        db_file_present: db_file_present && !open_skipped,
        not_initialized,
        // A present-but-unopened archive is an openread fault. status/search
        // open the DB for real (skip_db_open=false), so only claim the fault
        // when the open was attempted (never deliberately elided).
        db_open_failed: db_file_present && !db_opened && !open_skipped,
        probe_timed_out: false,
        integrity_failed: false,
        integrity_unverified: false,
        lexical_index_drifted,
    };
    // #331: consult the persisted deep-probe attestation so a successful
    // db_open alone projects `unchecked` (never a synthesized `ok`), while a
    // fingerprint-still-valid doctor/index quick_check verdict projects its
    // real pass/fail outcome with cached provenance.
    let attestation = load_matching_integrity_attestation(data_dir, db_path);
    let mut report = build_readiness_storage_integrity(signals, attestation.as_ref());
    if open_skipped
        && db_file_present
        && let Some(db_open) = report
            .checks_attempted
            .iter_mut()
            .find(|check| check.name == "db_open")
    {
        db_open.skipped_reason = Some("passive no-maintenance probe".to_string());
    }
    if open_skipped {
        return serde_json::to_value(report).unwrap_or(serde_json::Value::Null);
    }
    let dedicated = probe_dedicated_storage_state(
        db_path,
        crate::search::storage_integrity::dedicated_storage_probe_timeout(),
    );
    serde_json::to_value(apply_dedicated_storage_probe(report, dedicated))
        .unwrap_or(serde_json::Value::Null)
}

#[cfg(test)]
#[test]
fn readiness_projection_uses_only_fingerprint_matching_integrity_attestations() {
    use crate::search::storage_integrity::{
        IntegrityAttestationVerdict, store_integrity_attestation,
    };

    let temp = tempfile::tempdir().expect("tempdir");
    let data_dir = temp.path();
    let db_path = data_dir.join("agent_search.db");
    std::fs::write(&db_path, b"canonical archive bytes").expect("seed archive file");
    let opened_state = serde_json::json!({
        "database": { "opened": true, "open_skipped": false },
        "index": { "empty_with_messages": false }
    });

    let unchecked = storage_integrity_value_from_state(data_dir, &db_path, &opened_state, false);
    assert_eq!(unchecked["storage_state"], "unchecked");
    assert_eq!(unchecked["source_of_truth_risk"], "unknown");
    assert_eq!(unchecked["attestation_source"], "none");
    assert_eq!(unchecked["checks_not_attempted"][0]["name"], "quick_check");

    store_integrity_attestation(
        data_dir,
        &db_path,
        IntegrityAttestationVerdict::Fail,
        "quick_check",
        Some("fixture corruption".to_string()),
    )
    .expect("capture and persist fixture corruption attestation");
    let known_bad = storage_integrity_value_from_state(data_dir, &db_path, &opened_state, false);
    assert_eq!(known_bad["storage_state"], "integrity_failed");
    assert_eq!(known_bad["source_of_truth_risk"], "high");
    assert_eq!(known_bad["attestation_source"], "cached");

    // Any archive mutation invalidates the cached verdict. A successful open
    // without fresh structural evidence returns to the honest unchecked state.
    std::fs::write(&db_path, b"canonical archive bytes changed and longer")
        .expect("mutate archive fingerprint");
    let stale = storage_integrity_value_from_state(data_dir, &db_path, &opened_state, false);
    assert_eq!(stale["storage_state"], "unchecked");
    assert_eq!(stale["attestation_source"], "none");
}

#[cfg(test)]
#[test]
fn gh422_passive_search_metadata_never_claims_a_database_open() {
    let temp = tempfile::tempdir().expect("tempdir");
    let data_dir = temp.path();
    let db_path = data_dir.join("agent_search.db");
    std::fs::write(&db_path, b"present but deliberately unprobed")
        .expect("seed passive archive path");
    let passive_state = serde_json::json!({
        "database": { "opened": false, "open_skipped": true },
        "index": { "empty_with_messages": false }
    });

    let report = storage_integrity_value_from_state(data_dir, &db_path, &passive_state, false);
    assert_eq!(report["storage_state"], "unknown_deferred");
    assert_eq!(report["archive_readability"], "not_checked");
    let db_open = report["checks_attempted"]
        .as_array()
        .and_then(|checks| checks.iter().find(|check| check["name"] == "db_open"))
        .expect("passive report must retain an explicit db_open provenance row");
    assert_eq!(
        db_open["skipped_reason"], "passive no-maintenance probe",
        "robot metadata must say the DB open was skipped, never that it ran"
    );
}

/// Stale-on-read catch-up (see `indexer::background_refresh`).
///
/// Read paths (search, pack, TUI launch) call this *after* they have what
/// they need from the current index. If the index is stale/partial/behind,
/// a detached low-priority `cass index --background` is spawned so the next
/// read is fresh; the current read is never blocked or altered.
///
/// `precomputed` lets `--robot-meta` callers reuse the freshness block they
/// already built; otherwise the health-grade probe (no DB open) is used.
/// Returns the outcome JSON for robot metadata, or `None` when nothing was
/// attempted (policy off, scratch dir, headless test, index fresh).
pub(crate) fn maybe_auto_refresh_index_after_read(
    data_dir: &Path,
    db_path: &Path,
    precomputed: Option<&serde_json::Value>,
) -> Option<serde_json::Value> {
    use crate::indexer::background_refresh;

    if !background_refresh::AutoRefreshPolicy::from_env().enabled {
        return None;
    }
    // Scratch/test data dirs are ephemeral by definition; a detached child
    // indexing a tempdir after the test that created it has moved on is
    // pure noise (and a flake generator). Headless TUI harnesses likewise.
    if auto_refresh_is_scratch_data_dir(data_dir) || dotenvy::var("TUI_HEADLESS").is_ok() {
        return None;
    }
    let owned;
    let base_freshness = match precomputed {
        Some(value) => value,
        None => {
            let meta = state_meta_json_for_health(data_dir, db_path, DEFAULT_STALE_THRESHOLD_SECS);
            owned = state_index_freshness(&meta)?;
            &owned
        }
    };
    let mut trigger = background_refresh::catch_up_reason(base_freshness)?;
    let enriched;
    let freshness = if trigger == "source-scan-overdue"
        && let Some(with_scan) =
            background_refresh::enrich_freshness_with_source_scan_watermark(base_freshness, db_path)
    {
        enriched = with_scan;
        trigger = background_refresh::catch_up_reason(&enriched)?;
        &enriched
    } else {
        base_freshness
    };
    let outcome = background_refresh::maybe_spawn_background_index_refresh(
        data_dir,
        db_path,
        trigger,
        background_refresh::last_indexed_at_ms_from_freshness(freshness),
    );
    let mut value = serde_json::to_value(&outcome).unwrap_or(serde_json::Value::Null);
    if let serde_json::Value::Object(map) = &mut value {
        map.insert(
            "trigger".to_string(),
            serde_json::Value::String(trigger.to_string()),
        );
    }
    Some(value)
}

/// True when `data_dir` lives under the platform temp dir (or `CASS_DATA_DIR`
/// explicitly points at one). Auto-refresh never fires there, and neither
/// does the TUI's first-run index.
pub(crate) fn auto_refresh_is_scratch_data_dir(data_dir: &Path) -> bool {
    // Both sides resolve through their nearest existing ancestor, so a data
    // dir that does not exist yet shares the temp dir's canonical spelling
    // (`\\?\C:\...` on Windows, `/private/var/folders/...` on macOS).
    let canon_temp = normalize_path_identity(&std::env::temp_dir());
    let canon_dir = normalize_path_identity(data_dir);
    // `/tmp` is a symlink to `/private/tmp` on macOS, so a canonicalized
    // Linux-style `/tmp/...` data dir lands under `/private/tmp` there.
    canon_dir.starts_with(&canon_temp)
        || canon_dir.starts_with("/tmp")
        || canon_dir.starts_with("/private/tmp")
        || canon_dir.starts_with("/var/tmp")
        || canon_dir.starts_with("/private/var/tmp")
}

pub(crate) fn state_index_freshness(state: &serde_json::Value) -> Option<serde_json::Value> {
    let index = state.get("index")?;
    let pending = state.get("pending");
    Some(serde_json::json!({
        "exists": index.get("exists"),
        "status": index.get("status"),
        "reason": index.get("reason"),
        "fresh": index.get("fresh"),
        "last_indexed_at": index.get("last_indexed_at"),
        "age_seconds": index.get("age_seconds"),
        "stale": index.get("stale"),
        "stale_threshold_seconds": index.get("stale_threshold_seconds"),
        // b4uax: legacy Tantivy generation the current engine cannot read.
        "engine_incompatible": index.get("engine_incompatible"),
        // mknmt: readers serving MANIFEST.prev, not the newest publish.
        "manifest_source": index.get("manifest_source"),
        "rebuilding": index.get("rebuilding"),
        // [coding_agent_session_search #301] propagate the incomplete-index
        // markers so `cass search --robot-meta` can warn that the index is
        // PARTIAL (aborted/interrupted full index), not merely stale.
        "partial": index.get("partial"),
        "partial_reason": index.get("partial_reason"),
        "pending_sessions": pending.and_then(|p| p.get("sessions"))
    }))
}

pub(crate) fn rebuild_progress_summary_json(state: &serde_json::Value) -> serde_json::Value {
    let rebuild = state.get("rebuild").unwrap_or(&serde_json::Value::Null);
    let runtime = rebuild
        .get("pipeline")
        .and_then(|pipeline| pipeline.get("runtime"))
        .unwrap_or(&serde_json::Value::Null);
    let value_or_null =
        |value: Option<&serde_json::Value>| value.cloned().unwrap_or(serde_json::Value::Null);

    let active = rebuild
        .get("active")
        .and_then(|value| value.as_bool())
        .unwrap_or(false);
    let stalled = rebuild
        .get("stalled")
        .and_then(|value| value.as_bool())
        .unwrap_or(false);
    let last_progress_at = rebuild
        .get("last_progress_at")
        .cloned()
        .unwrap_or(serde_json::Value::Null);
    let last_progress_age_ms = rebuild
        .get("last_progress_age_ms")
        .cloned()
        .unwrap_or(serde_json::Value::Null);
    let processed = rebuild
        .get("processed_conversations")
        .and_then(|value| value.as_u64());
    let total = rebuild
        .get("total_conversations")
        .and_then(|value| value.as_u64());
    let remaining = total.map(|count| count.saturating_sub(processed.unwrap_or(0)));
    let completion_ratio = match (processed, total) {
        (Some(done), Some(total_conversations)) if total_conversations > 0 => {
            Some((done as f64 / total_conversations as f64).clamp(0.0, 1.0))
        }
        _ => None,
    };
    let updated_at = runtime
        .get("updated_at")
        .cloned()
        .or_else(|| rebuild.get("updated_at").cloned())
        .unwrap_or(serde_json::Value::Null);

    serde_json::json!({
        "active": active,
        // Issue #258: surface `stalled` distinctly so health/status
        // consumers can tell a wedged indexer apart from a slow rebuild.
        "stalled": stalled,
        "last_progress_at": last_progress_at,
        "last_progress_age_ms": last_progress_age_ms,
        "mode": value_or_null(rebuild.get("mode")),
        "phase": value_or_null(rebuild.get("phase")),
        "processed_conversations": processed,
        "total_conversations": total,
        "remaining_conversations": remaining,
        "completion_ratio": completion_ratio,
        "indexed_docs": value_or_null(rebuild.get("indexed_docs")),
        "runtime_available": runtime.is_object(),
        "queue_depth": value_or_null(runtime.get("queue_depth")),
        "queue_capacity": value_or_null(runtime.get("queue_capacity")),
        "queue_headroom": value_or_null(runtime.get("queue_headroom")),
        "pending_batch_conversations": value_or_null(runtime.get("pending_batch_conversations")),
        "pending_batch_message_bytes": value_or_null(runtime.get("pending_batch_message_bytes")),
        "inflight_message_bytes": value_or_null(runtime.get("inflight_message_bytes")),
        "max_message_bytes_in_flight": value_or_null(runtime.get("max_message_bytes_in_flight")),
        "inflight_message_bytes_headroom": value_or_null(runtime.get("inflight_message_bytes_headroom")),
        "controller_mode": value_or_null(runtime.get("controller_mode")),
        "controller_reason": value_or_null(runtime.get("controller_reason")),
        "updated_at": updated_at,
    })
}

pub(crate) fn state_database_counts_need_refresh(
    state: &serde_json::Value,
    db_path: &Path,
) -> bool {
    let current_opened = state
        .get("database")
        .and_then(|db| db.get("opened"))
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    let current_counts_skipped = state
        .get("database")
        .and_then(|db| db.get("counts_skipped"))
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(true);
    let current_conversations = state
        .get("database")
        .and_then(|db| db.get("conversations"))
        .and_then(serde_json::Value::as_i64)
        .unwrap_or(0);
    let current_messages = state
        .get("database")
        .and_then(|db| db.get("messages"))
        .and_then(serde_json::Value::as_i64)
        .unwrap_or(0);

    let count_refresh_allowed = std::fs::metadata(db_path).ok().is_some_and(|metadata| {
        metadata.is_file() && metadata.len() <= STATUS_COUNT_SCAN_MAX_DB_BYTES
    });
    ((!current_counts_skipped || count_refresh_allowed)
        && (!current_opened || current_conversations <= 0 || current_messages <= 0))
        && db_path.exists()
}

pub(crate) fn apply_state_database_count_snapshot(
    state: &mut serde_json::Value,
    refreshed: StateDbSnapshot,
) {
    let current_opened = state
        .get("database")
        .and_then(|db| db.get("opened"))
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    let current_counts_skipped = state
        .get("database")
        .and_then(|db| db.get("counts_skipped"))
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(true);
    let current_conversations = state
        .get("database")
        .and_then(|db| db.get("conversations"))
        .and_then(serde_json::Value::as_i64)
        .unwrap_or(0);
    let current_messages = state
        .get("database")
        .and_then(|db| db.get("messages"))
        .and_then(serde_json::Value::as_i64)
        .unwrap_or(0);

    let improved = (!current_opened && refreshed.opened)
        || (current_counts_skipped && !refreshed.counts_skipped)
        || (current_conversations <= 0 && refreshed.conversation_count > 0)
        || (current_messages <= 0 && refreshed.message_count > 0);
    if !improved {
        return;
    }

    let Some(database) = state.get_mut("database").and_then(|db| db.as_object_mut()) else {
        return;
    };
    database.insert(
        "opened".to_string(),
        serde_json::Value::Bool(refreshed.opened),
    );
    database.insert(
        "conversations".to_string(),
        state_db_count_json(refreshed.conversation_count, refreshed.counts_skipped),
    );
    database.insert(
        "messages".to_string(),
        state_db_count_json(refreshed.message_count, refreshed.counts_skipped),
    );
    database.insert(
        "open_error".to_string(),
        refreshed
            .open_error
            .map(serde_json::Value::String)
            .unwrap_or(serde_json::Value::Null),
    );
    database.insert(
        "open_retryable".to_string(),
        serde_json::Value::Bool(refreshed.open_retryable),
    );
    database.insert(
        "counts_skipped".to_string(),
        serde_json::Value::Bool(refreshed.counts_skipped),
    );
    // i6upe: a classified integrity verdict upgrades prior unknown state. A
    // transient refresh result never downgrades an existing verdict.
    if let Some(integrity) = refreshed.integrity {
        database.insert(
            "integrity".to_string(),
            serde_json::Value::String(
                match integrity {
                    StateDbIntegrity::Ok => "ok",
                    StateDbIntegrity::Corrupt => "corrupt",
                }
                .to_string(),
            ),
        );
        database.insert(
            "integrity_detail".to_string(),
            refreshed
                .integrity_detail
                .map(serde_json::Value::String)
                .unwrap_or(serde_json::Value::Null),
        );
    }
}

pub(crate) fn refresh_state_database_counts_if_needed(
    state: &mut serde_json::Value,
    db_path: &Path,
    reason: &str,
) {
    if !state_database_counts_need_refresh(state, db_path) {
        return;
    }

    let refreshed = probe_state_db(db_path, reason, Duration::from_secs(30), true);
    apply_state_database_count_snapshot(state, refreshed);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BoundedCountRefresh {
    NotNeeded,
    Completed,
    TimedOut,
}

pub(crate) fn maybe_test_triage_worker_delay(variable: &str) {
    if let Ok(raw) = dotenvy::var(variable)
        && let Ok(milliseconds) = raw.parse::<u64>()
        && milliseconds > 0
    {
        std::thread::sleep(Duration::from_millis(milliseconds));
    }
}

pub(crate) fn refresh_state_database_counts_with_hard_timeout(
    state: &mut serde_json::Value,
    db_path: &Path,
    reason: &str,
    timeout: Duration,
) -> BoundedCountRefresh {
    if !state_database_counts_need_refresh(state, db_path) {
        return BoundedCountRefresh::NotNeeded;
    }

    let path = db_path.to_path_buf();
    let reason = reason.to_string();
    let (tx, rx) = std::sync::mpsc::channel();
    let Ok(_count_worker) = std::thread::Builder::new()
        .name("cass-triage-count-probe".to_string())
        .spawn(move || {
            maybe_test_triage_worker_delay("CASS_TEST_TRIAGE_COUNT_SLOW_MS");
            let snapshot = probe_state_db(&path, &reason, timeout, true);
            let _ = tx.send(snapshot);
        })
    else {
        return BoundedCountRefresh::TimedOut;
    };

    match rx.recv_timeout(timeout) {
        Ok(snapshot) => {
            apply_state_database_count_snapshot(state, snapshot);
            BoundedCountRefresh::Completed
        }
        Err(
            std::sync::mpsc::RecvTimeoutError::Timeout
            | std::sync::mpsc::RecvTimeoutError::Disconnected,
        ) => BoundedCountRefresh::TimedOut,
    }
}
