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

pub(crate) fn sparse_threshold_for_visible_limit(
    sparse_threshold: usize,
    visible_limit: usize,
    has_aggregation: bool,
) -> usize {
    if has_aggregation || visible_limit == 0 {
        sparse_threshold
    } else {
        sparse_threshold.min(visible_limit)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SearchLexicalSelfHeal {
    pub(crate) action: &'static str,
    pub(crate) reason: Option<String>,
    pub(crate) indexed_docs: Option<usize>,
}

impl SearchLexicalSelfHeal {
    pub(crate) fn skipped() -> Self {
        Self {
            action: "skipped",
            reason: None,
            indexed_docs: None,
        }
    }
}

/// Whether a search request may bypass the pre-query lexical self-heal.
///
/// Only an *explicit* `--mode semantic` qualifies: it is served from the
/// vector/HNSW assets and never fails open to lexical, so a stale lexical
/// checkpoint is irrelevant to its answer. The default (hybrid) and lexical
/// requests must keep the repair path because lexical is their required tier.
pub(crate) fn search_request_skips_lexical_self_heal(
    requested_mode: Option<crate::search::query::SearchMode>,
) -> bool {
    matches!(
        requested_mode,
        Some(crate::search::query::SearchMode::Semantic)
    )
}

#[cfg(test)]
mod search_lexical_self_heal_gate_tests {
    use super::search_request_skips_lexical_self_heal;
    use crate::search::query::SearchMode;

    #[test]
    fn explicit_semantic_skips_lexical_self_heal() {
        assert!(search_request_skips_lexical_self_heal(Some(
            SearchMode::Semantic
        )));
    }

    #[test]
    fn lexical_hybrid_and_default_keep_lexical_self_heal() {
        assert!(!search_request_skips_lexical_self_heal(Some(
            SearchMode::Lexical
        )));
        assert!(!search_request_skips_lexical_self_heal(Some(
            SearchMode::Hybrid
        )));
        assert!(
            !search_request_skips_lexical_self_heal(None),
            "the default request resolves to hybrid and must still repair lexical"
        );
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SearchLexicalSelfHealDiagnosis {
    pub(crate) reason: String,
    pub(crate) checkpoint_refresh_allowed: bool,
    pub(crate) existing_index_search_allowed: bool,
}

impl SearchLexicalSelfHealDiagnosis {
    pub(crate) fn rebuild(reason: impl Into<String>) -> Self {
        Self {
            reason: reason.into(),
            checkpoint_refresh_allowed: false,
            existing_index_search_allowed: false,
        }
    }

    pub(crate) fn existing_index(reason: impl Into<String>) -> Self {
        Self {
            reason: reason.into(),
            checkpoint_refresh_allowed: false,
            existing_index_search_allowed: true,
        }
    }

    pub(crate) fn checkpoint(reason: impl Into<String>) -> Self {
        Self {
            reason: reason.into(),
            checkpoint_refresh_allowed: true,
            existing_index_search_allowed: false,
        }
    }

    pub(crate) fn permits_existing_index_during_active_rebuild(&self) -> bool {
        self.existing_index_search_allowed
    }
}

/// gh353: the repair step a deferred fingerprint-mismatch repair hands to
/// the operator. Above the incremental auto-repair size policy, plain
/// `cass index` defers the repair too — recommending it sent users in a
/// circle (search defers to index, index defers the repair), so the step
/// names `--full` exactly there.
pub(crate) fn deferred_repair_next_step(db_size_bytes: u64) -> &'static str {
    if db_size_bytes > crate::indexer::incremental_authoritative_lexical_repair_max_db_bytes() {
        "run `cass index --full` to repair the lexical checkpoint; plain `cass index` defers the repair on a database this size"
    } else {
        "run `cass index` to repair the lexical checkpoint"
    }
}

pub(crate) fn search_lexical_self_heal_diagnosis(
    index_path: &Path,
    db_path: &Path,
) -> CliResult<Option<SearchLexicalSelfHealDiagnosis>> {
    search_lexical_self_heal_diagnosis_admitting(index_path, db_path)
        .map(|(diagnosis, _)| diagnosis)
}

/// [`search_lexical_self_heal_diagnosis`], keeping the reader its contract
/// check opened. Every Quill open hashes every live segment, so a default
/// search that dropped this reader and let the client open another hashed
/// the whole index twice: about 9 s of a 20 s search on a 41 GB index
/// (coding_agent_session_search-o9ixv). The reader is `None` when the
/// contract check failed.
pub(crate) fn search_lexical_self_heal_diagnosis_admitting(
    index_path: &Path,
    db_path: &Path,
) -> CliResult<(
    Option<SearchLexicalSelfHealDiagnosis>,
    Option<crate::search::tantivy::OpenedLexicalIndex>,
)> {
    if !crate::search::tantivy::searchable_index_exists(index_path) {
        return Ok((
            Some(SearchLexicalSelfHealDiagnosis::rebuild(
                "searchable lexical metadata missing",
            )),
            None,
        ));
    }

    let opened = match crate::search::tantivy::open_validated_lexical_index(index_path) {
        Ok(opened) => opened,
        Err(err) => {
            return Ok((
                Some(SearchLexicalSelfHealDiagnosis::rebuild(format!(
                    "lexical artifact contract is unusable: {err:#}"
                ))),
                None,
            ));
        }
    };
    let diagnosis = search_lexical_checkpoint_diagnosis(index_path, db_path)?;
    Ok((diagnosis, Some(opened)))
}

/// The part of [`search_lexical_self_heal_diagnosis`] after the index
/// contract check: the rebuild checkpoint against the active database. It
/// never opens the index.
pub(crate) fn search_lexical_checkpoint_diagnosis(
    index_path: &Path,
    db_path: &Path,
) -> CliResult<Option<SearchLexicalSelfHealDiagnosis>> {
    let checkpoint =
        crate::storage::lexical_checkpoint_io::load_lexical_rebuild_checkpoint(index_path)
            .map_err(|e| CliError {
                code: 5,
                kind: CliErrorKind::LexicalRebuild.kind_str(),
                message: format!("failed to inspect lexical rebuild checkpoint: {e}"),
                hint: Some(
                    "cass will rebuild the derived lexical index on the next search attempt"
                        .to_string(),
                ),
                retryable: true,
            })?;
    let Some(checkpoint) = checkpoint else {
        return Ok(Some(SearchLexicalSelfHealDiagnosis::existing_index(
            "lexical rebuild checkpoint missing",
        )));
    };

    if !crate::storage::lexical_checkpoint_io::lexical_checkpoint_matches_db_strict(&checkpoint.db_path, checkpoint.archive_id.as_deref(), &checkpoint.storage_fingerprint, db_path) {
        return Ok(Some(SearchLexicalSelfHealDiagnosis::rebuild(format!(
            "lexical checkpoint references {}, but active database is {}",
            checkpoint.db_path,
            db_path.display()
        ))));
    }
    if !checkpoint.completed {
        if crate::indexer::has_usable_lexical_publication_receipt(index_path, db_path) {
            return Ok(Some(SearchLexicalSelfHealDiagnosis::existing_index(
                "lexical rebuild is incomplete; serving the independently certified prior generation and deferring refresh",
            )));
        }
        return Ok(Some(SearchLexicalSelfHealDiagnosis::checkpoint(
            "lexical rebuild checkpoint is incomplete",
        )));
    }
    if checkpoint.schema_hash != crate::search::tantivy::SCHEMA_HASH {
        return Ok(Some(SearchLexicalSelfHealDiagnosis::checkpoint(
            "lexical checkpoint schema no longer matches this cass binary",
        )));
    }
    if !crate::storage::run_lock::lexical_rebuild_page_size_is_compatible(checkpoint.page_size) {
        return Ok(Some(SearchLexicalSelfHealDiagnosis::checkpoint(
            "lexical checkpoint page-size contract is incompatible with this cass binary",
        )));
    }
    if !crate::storage::lexical_checkpoint_io::completed_lexical_storage_fingerprint_matches_total(
        &checkpoint.storage_fingerprint,
        checkpoint.total_conversations,
    ) {
        return Ok(Some(SearchLexicalSelfHealDiagnosis::checkpoint(
            "lexical checkpoint does not carry a completed canonical storage fingerprint",
        )));
    }
    // Memoized on the archive's physical identity: the uncached variant opens
    // a synchronous storage handle that replays the whole WAL on a large
    // archive, which cost every default `cass search` ~4 s before the engine
    // query even ran (see `lexical_storage_fingerprint_for_db_cached`).
    let cached_fingerprint =
        crate::storage::archive_fingerprint::lexical_storage_fingerprint_for_db_cached(
            db_path, index_path,
        );
    let current_storage_fingerprint = match cached_fingerprint {
        Ok(fingerprint) => fingerprint,
        Err(err) => {
            // Historical duplicate rows for the derived FTS table can stop
            // the strict reader before it reaches canonical conversations.
            // Keep serving the published lexical generation; the indexer's
            // writable opener owns the existing schema repair. A search-time
            // fingerprint probe must not perform that repair itself.
            if format!("{err:#}")
                .contains("conflicting virtual-table entries for `fts_messages` and `fts_messages`")
            {
                return Ok(Some(SearchLexicalSelfHealDiagnosis::existing_index(
                    "duplicate fallback FTS schema rows prevent archive validation; using the existing readable lexical index and deferring schema repair to cass index",
                )));
            }
            let dedicated = crate::search::storage_integrity::probe_dedicated_storage_state(
                db_path,
                crate::search::storage_integrity::dedicated_storage_probe_timeout(),
            );
            if dedicated.busy_or_locked {
                return Ok(Some(SearchLexicalSelfHealDiagnosis::existing_index(
                    "canonical database is busy or locked; using the existing readable lexical index and deferring validation",
                )));
            }
            if dedicated.wal_sidecar_suspect && dedicated.main_db_header_plausible {
                return Ok(Some(SearchLexicalSelfHealDiagnosis::existing_index(
                    "canonical database has a structurally suspect WAL/SHM sidecar; using the existing readable lexical index and deferring validation",
                )));
            }
            return Err(CliError {
                    code: 5,
                    kind: CliErrorKind::StorageFingerprint.kind_str(),
                    message: format!(
                        "failed to fingerprint cass database {} while validating lexical assets: {err:#}",
                        db_path.display()
                    ),
                    hint: Some(
                        "cass will rebuild the derived lexical index after the canonical database can be fingerprinted"
                            .to_string(),
                    ),
                    retryable: true,
            });
        }
    };
    if !crate::search::asset_state::lexical_storage_fingerprints_match(
        &current_storage_fingerprint,
        &checkpoint.storage_fingerprint,
    ) {
        return Ok(Some(SearchLexicalSelfHealDiagnosis::existing_index(
            "lexical checkpoint storage fingerprint no longer matches active database",
        )));
    }

    Ok(None)
}

pub(crate) fn search_active_rebuild_wait_duration(
    timeout_ms: Option<u64>,
    started_at: Instant,
) -> Duration {
    let configured_ms = dotenvy::var("CASS_SEARCH_ACTIVE_REBUILD_WAIT_MS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(30_000);
    let configured = Duration::from_millis(configured_ms);
    // Stop a tenth of the remaining time early: a bounded search runs setup on
    // a worker with the same deadline, and a wait that ends exactly there
    // loses the race, turning this busy verdict into an empty timed-out result.
    timeout_ms
        .map(Duration::from_millis)
        .map(|timeout| {
            let remaining = timeout.saturating_sub(started_at.elapsed());
            (remaining - remaining / 10).min(configured)
        })
        .unwrap_or(configured)
}

pub(crate) fn wait_for_searchable_index_after_active_rebuild(
    data_dir: &Path,
    db_path: &Path,
    index_path: &Path,
    max_wait: Duration,
) -> bool {
    let deadline = Instant::now() + max_wait;
    loop {
        let rebuild_active = probe_index_run_lock(data_dir, db_path, true).active;
        if crate::search::tantivy::searchable_index_exists(index_path) && !rebuild_active {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(
            Duration::from_millis(250).min(deadline.saturating_duration_since(Instant::now())),
        );
    }
}

pub(crate) fn search_lock_busy_error(data_dir: &Path) -> CliError {
    CliError {
        code: 7,
        kind: CliErrorKind::IndexBusy.kind_str(),
        message: format!(
            "cass is already repairing the search index in {}",
            data_dir.display()
        ),
        hint: Some("Wait for the active index run to finish; search will retry against the repaired lexical index afterward.".to_string()),
        retryable: true,
    }
}

pub(crate) fn search_lock_busy_error_with_progress(data_dir: &Path, index_path: &Path) -> CliError {
    let mut error = search_lock_busy_error(data_dir);
    if let Some(progress) = lexical_rebuild_progress_note(index_path) {
        error.message = format!("{} ({progress})", error.message);
    }
    error
}

pub(crate) fn lexical_repair_error_is_active_index_run(rendered: &str) -> bool {
    rendered.contains("already holds")
}

/// #287: bounded degraded refusal for robot search callers. `kind` carries the
/// stable machine-readable reason code (`checkpoint_incomplete` or
/// `quarantine_circuit_breaker`) so an agent can branch on the structured
/// error envelope instead of timing out against a silent multi-minute inline
/// lexical rebuild.
pub(crate) fn search_robot_degraded_error(
    reason_code: &'static str,
    reason: &str,
    next_action: &str,
) -> CliError {
    CliError {
        code: 5,
        kind: reason_code,
        message: format!(
            "search is degraded ({reason_code}): {reason}; robot mode refuses to launch a heavyweight inline lexical repair and returns this bounded verdict instead"
        ),
        hint: Some(next_action.to_string()),
        retryable: true,
    }
}

/// Start the lexical repair that search will not run inline as a detached
/// `cass index --background` child, and say what happened in words an agent can
/// act on. `None` means no spawn was attempted (scratch data dir or headless
/// harness, matching stale-on-read refresh), so the caller keeps its own hint.
///
/// Search used to leave this repair to whoever read the refusal, or to run it
/// inside the search process. Either way nothing built the index: an agent's
/// `cass index --full` or an inline repair dies with the command timeout that
/// wraps it, a large archive commits nothing before its first batch, and every
/// retry started again from zero. The detached child has its own process group
/// and outlives the search. The spawn guard, cooldown, failure breaker, and the
/// index-run lock keep repeated searches from stacking rebuilds.
pub(crate) fn start_background_lexical_repair_for_search(
    data_dir: &Path,
    db_path: &Path,
    trigger: &str,
    full: bool,
) -> Option<String> {
    use crate::indexer::background_refresh;

    if auto_refresh_is_scratch_data_dir(data_dir) || dotenvy::var("TUI_HEADLESS").is_ok() {
        return None;
    }
    let outcome = if full {
        background_refresh::maybe_spawn_background_full_index(data_dir, db_path, trigger)
    } else {
        background_refresh::maybe_spawn_background_index_refresh(data_dir, db_path, trigger, None)
    };
    Some(describe_background_lexical_repair(
        outcome,
        full,
        &background_refresh::log_path(data_dir),
    ))
}

/// Words for the caller of a search whose lexical repair was handed to (or
/// could not be handed to) a background `cass index`.
pub(crate) fn describe_background_lexical_repair(
    outcome: crate::indexer::background_refresh::AutoRefreshOutcome,
    full: bool,
    log: &Path,
) -> String {
    use crate::indexer::background_refresh::AutoRefreshOutcome;

    let command = if full {
        "cass index --full --json"
    } else {
        "cass index --json"
    };
    match outcome {
        AutoRefreshOutcome::Spawned { pid, .. } => format!(
            "cass started `{command} --background` as a detached process (pid {pid}) to rebuild the search index. Retry this search after it finishes; `cass status --json` shows its progress under .rebuild. Do not run `{command}` yourself meanwhile: it would exit 7 (index-busy)."
        ),
        AutoRefreshOutcome::IndexRunActive | AutoRefreshOutcome::GuardBusy => {
            "A cass index run is already rebuilding the search index. Retry this search after it finishes; `cass status --json` shows its progress under .rebuild."
                .to_string()
        }
        AutoRefreshOutcome::Cooldown { remaining_secs } => format!(
            "A background rebuild was started in the last few minutes but does not hold the index lock: it is either still starting or has already failed (log: {}). Retry this search shortly; automatic restarts resume in {remaining_secs}s, and to rebuild now, run `{command}` in a process that is not killed by a short timeout.",
            log.display()
        ),
        AutoRefreshOutcome::BackedOff {
            consecutive_failures,
            remaining_secs,
            detail,
        } => format!(
            "The last {consecutive_failures} background rebuild(s) ended without finishing ({detail}; log: {}). Automatic restarts resume in {remaining_secs}s; to rebuild now, run `{command}` in a process that is not killed by a short timeout.",
            log.display()
        ),
        AutoRefreshOutcome::Tripped {
            consecutive_failures,
            detail,
        } => format!(
            "Automatic background rebuilds stopped after {consecutive_failures} failures ({detail}; log: {}). Run `{command}` in a process that is not killed by a short timeout; automatic rebuilds resume after one finishes.",
            log.display()
        ),
        AutoRefreshOutcome::Disabled => format!(
            "Automatic background rebuilds are disabled (CASS_AUTO_REFRESH=0). Run `{command}` in a process that is not killed by a short timeout."
        ),
        AutoRefreshOutcome::SpawnFailed { error } => format!(
            "cass could not start a background rebuild ({error}). Run `{command}` in a process that is not killed by a short timeout."
        ),
    }
}

/// Progress of the lexical rebuild recorded under `index_path`, for messages
/// that tell a caller how far an active rebuild has come.
pub(crate) fn lexical_rebuild_progress_note(index_path: &Path) -> Option<String> {
    let checkpoint =
        crate::storage::lexical_checkpoint_io::load_lexical_rebuild_checkpoint(index_path)
            .ok()
            .flatten()?;
    if checkpoint.completed || checkpoint.total_conversations == 0 {
        return None;
    }
    Some(format!(
        "{} of {} conversations processed",
        checkpoint
            .processed_conversations
            .min(checkpoint.total_conversations),
        checkpoint.total_conversations
    ))
}

pub(crate) fn search_lexical_repair_failed_error(reason: &str, err: anyhow::Error) -> CliError {
    let rendered = format!("{err:#}");
    if lexical_repair_error_is_active_index_run(&rendered) {
        return CliError {
            code: 7,
            kind: CliErrorKind::IndexBusy.kind_str(),
            message: format!(
                "cass could not start automatic lexical repair because another index run is active: {rendered}"
            ),
            hint: Some(
                "Wait for the active index run to finish, then retry the search.".to_string(),
            ),
            retryable: true,
        };
    }

    CliError {
        code: 5,
        kind: CliErrorKind::LexicalRebuild.kind_str(),
        message: format!("automatic lexical repair failed after detecting {reason}: {rendered}"),
        hint: Some("Run 'cass status --json' for the current repair state; retryable derived-index repairs never discard the canonical database.".to_string()),
        retryable: true,
    }
}

/// Validate the lexical assets needed by `search --no-maintenance` without
/// waiting for, joining, spawning, or performing any maintenance. A readable
/// existing index may fail open when only its checkpoint metadata is stale;
/// missing or unsafe assets return a bounded error with an explicit repair
/// command for a later mutating invocation.
pub(crate) fn search_lexical_read_only_diagnosis(
    index_path: &Path,
    db_path: &Path,
    opened_index: &anyhow::Result<crate::search::tantivy::OpenedLexicalIndex>,
) -> CliResult<Option<SearchLexicalSelfHealDiagnosis>> {
    if !crate::search::tantivy::searchable_index_exists(index_path) {
        return Ok(Some(SearchLexicalSelfHealDiagnosis::rebuild(
            "searchable lexical metadata missing",
        )));
    }

    if let Err(err) = opened_index {
        return Ok(Some(SearchLexicalSelfHealDiagnosis::rebuild(format!(
            "lexical artifact contract is unusable: {err:#}"
        ))));
    }

    let checkpoint = crate::storage::lexical_checkpoint_io::load_lexical_rebuild_checkpoint(
        index_path,
    )
    .map_err(|err| CliError {
            code: 5,
            kind: CliErrorKind::LexicalRebuild.kind_str(),
            message: format!(
                "failed to passively inspect lexical rebuild checkpoint for --no-maintenance: {err}"
            ),
            hint: Some(
                "Run `cass index --full --json` from an explicitly mutating workflow to replace the unreadable derived checkpoint."
                    .to_string(),
            ),
            retryable: true,
        })?;
    let Some(checkpoint) = checkpoint else {
        return Ok(Some(SearchLexicalSelfHealDiagnosis::existing_index(
            "lexical rebuild checkpoint missing",
        )));
    };

    if !crate::storage::lexical_checkpoint_io::lexical_checkpoint_matches_db_strict(&checkpoint.db_path, checkpoint.archive_id.as_deref(), &checkpoint.storage_fingerprint, db_path) {
        return Ok(Some(SearchLexicalSelfHealDiagnosis::rebuild(format!(
            "lexical checkpoint references {}, but active database is {}",
            checkpoint.db_path,
            db_path.display()
        ))));
    }
    if !checkpoint.completed {
        if crate::indexer::has_usable_lexical_publication_receipt(index_path, db_path) {
            return Ok(Some(SearchLexicalSelfHealDiagnosis::existing_index(
                "lexical rebuild is incomplete; serving the independently certified prior generation without maintenance",
            )));
        }
        return Ok(Some(SearchLexicalSelfHealDiagnosis::checkpoint(
            "lexical rebuild checkpoint is incomplete",
        )));
    }
    if checkpoint.schema_hash != crate::search::tantivy::SCHEMA_HASH {
        return Ok(Some(SearchLexicalSelfHealDiagnosis::checkpoint(
            "lexical checkpoint schema no longer matches this cass binary",
        )));
    }
    if !crate::storage::run_lock::lexical_rebuild_page_size_is_compatible(checkpoint.page_size) {
        return Ok(Some(SearchLexicalSelfHealDiagnosis::checkpoint(
            "lexical checkpoint page-size contract is incompatible with this cass binary",
        )));
    }
    if !crate::storage::lexical_checkpoint_io::completed_lexical_storage_fingerprint_matches_total(
        &checkpoint.storage_fingerprint,
        checkpoint.total_conversations,
    ) {
        return Ok(Some(SearchLexicalSelfHealDiagnosis::existing_index(
            "lexical checkpoint fingerprint is incomplete or malformed",
        )));
    }

    // Deliberately do not compute the current canonical storage fingerprint.
    // That path uses FrankenStorage's recovery-capable read opener, which may
    // checkpoint a dirty WAL or repair duplicate schema rows. A strict read is
    // allowed to serve the last published generation and truthfully report its
    // passive metadata; freshness repair belongs to a mutating invocation.
    Ok(None)
}

pub(crate) fn inspect_lexical_assets_for_search_read_only(
    data_dir: &Path,
    db_path: &Path,
    index_path: &Path,
) -> CliResult<(
    SearchLexicalSelfHeal,
    Option<crate::search::tantivy::OpenedLexicalIndex>,
)> {
    if !db_path.exists() {
        return Ok((SearchLexicalSelfHeal::skipped(), None));
    }

    let index_exists = crate::search::tantivy::searchable_index_exists(index_path);
    let opened_index = crate::search::tantivy::open_validated_lexical_index(index_path);
    let diagnosis = search_lexical_read_only_diagnosis(index_path, db_path, &opened_index)?;
    let active = probe_index_run_lock(data_dir, db_path, false).active;
    if active {
        if index_exists
            && diagnosis.as_ref().is_none_or(
                SearchLexicalSelfHealDiagnosis::permits_existing_index_during_active_rebuild,
            )
        {
            return Ok((
                SearchLexicalSelfHeal {
                    action: "no-maintenance-active-rebuild-searching-existing-index",
                    reason: Some(
                        "lexical maintenance is active; --no-maintenance did not join it"
                            .to_string(),
                    ),
                    indexed_docs: None,
                },
                opened_index.ok(),
            ));
        }
        return Err(CliError {
            code: 7,
            kind: CliErrorKind::IndexBusy.kind_str(),
            message: format!(
                "lexical maintenance is active in {}, and no independently readable index is available",
                data_dir.display()
            ),
            hint: Some(
                "--no-maintenance returned immediately without joining the job. Retry after `cass status --json` reports it idle."
                    .to_string(),
            ),
            retryable: true,
        });
    }

    let Some(diagnosis) = diagnosis else {
        return Ok((SearchLexicalSelfHeal::skipped(), opened_index.ok()));
    };
    if index_exists && diagnosis.existing_index_search_allowed {
        tracing::warn!(
            target: "coding_agent_search::cli_root::search_self_heal",
            reason = %diagnosis.reason,
            data_dir = %data_dir.display(),
            "--no-maintenance is using the readable lexical index without changing its stale checkpoint metadata"
        );
        return Ok((
            SearchLexicalSelfHeal {
                action: "no-maintenance-searching-existing-index",
                reason: Some(diagnosis.reason),
                indexed_docs: None,
            },
            opened_index.ok(),
        ));
    }

    Err(CliError {
        code: 5,
        kind: "maintenance-required",
        message: format!(
            "search requires lexical maintenance, but --no-maintenance forbids it: {}",
            diagnosis.reason
        ),
        hint: Some(
            "Run `cass index --full --json` in a mutating workflow, or retry without --no-maintenance to permit normal self-healing."
                .to_string(),
        ),
        retryable: true,
    })
}

/// Run a search-triggered lexical repair under the same forward-progress
/// watchdog as an explicit `cass index`. The historical direct call ran on the
/// search thread, so a wedged `lexical_refresh` could heartbeat its lock for
/// hours with no supervisor capable of terminating the process (#422).
pub(crate) fn repair_lexical_index_for_search_with_stall_watchdog(
    db_path: &Path,
    data_dir: &Path,
) -> anyhow::Result<crate::indexer::SearchLexicalRepairOutcome> {
    let progress = Arc::new(crate::indexer::IndexingProgress::default());
    let worker_progress = Arc::clone(&progress);
    let worker_db_path = db_path.to_path_buf();
    let worker_data_dir = data_dir.to_path_buf();
    let worker = std::thread::spawn(move || {
        crate::indexer::repair_lexical_index_from_canonical_db_for_search(
            &worker_db_path,
            &worker_data_dir,
            Some(worker_progress),
        )
    });
    let poll_interval = Duration::from_millis(100);
    let mut watchdog =
        IndexStallWatchdog::aborting_lexical_phases(data_dir.to_path_buf(), Duration::from_secs(1));
    let started = Instant::now();
    while !worker.is_finished() {
        if let Some(payload) = watchdog.observe(&progress, started.elapsed().as_millis()) {
            let (summary, diagnostics) = index_stall_warning_lines(&payload);
            eprintln!("{summary}");
            eprintln!("{diagnostics}");
            abort_after_index_stall_if_requested(&payload, watchdog.data_dir());
        }
        std::thread::sleep(poll_interval);
    }

    worker.join().map_err(|panic_payload| {
        let message = panic_payload
            .downcast_ref::<String>()
            .map(String::as_str)
            .or_else(|| panic_payload.downcast_ref::<&'static str>().copied())
            .unwrap_or("<non-string panic payload>");
        anyhow::anyhow!("search-triggered lexical repair worker panicked: {message}")
    })?
}

// A lock race does not make the generation observed before the race safe.
// Reuse only a freshly diagnosed readable generation, including intentionally
// stale-but-readable ones. An incomplete rebuild can coexist with an independently
// certified publication; missing, foreign or unverified generations cannot become
// usable merely because another indexer acquired the lock.
pub(crate) fn search_existing_lexical_generation_is_usable(
    index_path: &Path,
    db_path: &Path,
) -> CliResult<bool> {
    if !crate::search::tantivy::searchable_index_exists(index_path) {
        return Ok(false);
    }
    Ok(search_lexical_self_heal_diagnosis(index_path, db_path)?
        .as_ref()
        .is_none_or(|diagnosis| diagnosis.permits_existing_index_during_active_rebuild()))
}

pub(crate) fn admit_search_lexical_repair(db_path: &Path, reason: &str) -> CliResult<()> {
    crate::search::inline_repair::admit(
        db_path,
        crate::indexer::incremental_authoritative_lexical_repair_max_db_bytes(),
    )
    .map(|_| ())
    .map_err(|error| CliError {
        code: 5,
        kind: "maintenance-required",
        message: format!(
            "Automatic lexical repair was not started after detecting {reason}: {error:#}"
        ),
        hint: Some(
            "Run `cass index --full --json` with the same --db and --data-dir as this search. \
             Explicit full indexing is not subject to the search repair budget."
                .to_owned(),
        ),
        retryable: true,
    })
}

pub(crate) fn verify_search_lexical_repair_publication(
    index_path: &Path,
    db_path: &Path,
    indexed_docs: usize,
) -> anyhow::Result<()> {
    let checkpoint =
        crate::storage::lexical_checkpoint_io::load_lexical_rebuild_checkpoint(index_path)?
            .ok_or_else(|| {
                anyhow::anyhow!("lexical repair returned success without a published checkpoint")
            })?;
    anyhow::ensure!(
        checkpoint.completed,
        "lexical repair returned success but publication is incomplete"
    );
    anyhow::ensure!(
        checkpoint.indexed_docs == indexed_docs,
        "lexical repair returned success with inconsistent publication counts \
         (repaired_docs={indexed_docs}, checkpoint_docs={})",
        checkpoint.indexed_docs
    );
    let diagnosis = search_lexical_self_heal_diagnosis(index_path, db_path).map_err(|error| {
        anyhow::anyhow!(
            "cannot verify repaired lexical publication: {}",
            error.message
        )
    })?;
    if let Some(diagnosis) = diagnosis {
        // A concurrent canonical append may make a completed, readable
        // publication stale. That is allowed; an incomplete/foreign/schema-
        // incompatible generation is not. The checkpoint above is mandatory.
        anyhow::ensure!(
            diagnosis.existing_index_search_allowed,
            "lexical repair returned success but its publication is unusable: {}",
            diagnosis.reason
        );
    }
    crate::indexer::verify_published_lexical_doc_count(
        index_path,
        indexed_docs,
        "search repair completion",
    )
}

#[cfg(test)]
pub(crate) fn ensure_lexical_assets_for_search(
    data_dir: &Path,
    db_path: &Path,
    index_path: &Path,
    timeout_ms: Option<u64>,
    started_at: Instant,
    dry_run: bool,
    robot_bounded_degraded: bool,
) -> CliResult<SearchLexicalSelfHeal> {
    // Only the self-heal tests need the verdict without the reader; the CLI
    // takes both from ensure_lexical_assets_for_search_admitting.
    ensure_lexical_assets_for_search_admitting(
        data_dir,
        db_path,
        index_path,
        timeout_ms,
        started_at,
        dry_run,
        robot_bounded_degraded,
    )
    .map(|(self_heal, _)| self_heal)
}

/// The search's lexical self-heal verdict, plus the reader its contract check
/// opened whenever the search will use that same generation, so the search
/// client does not open and hash the index a second time
/// (coding_agent_session_search-o9ixv). It returns `None` after a repair or a
/// wait for another process's rebuild, and drops the reader before either:
/// on Windows an open reader blocks the rename that publishes a generation
/// (coding_agent_session_search-lndgg). Tests that need only the verdict call
/// `ensure_lexical_assets_for_search`.
pub(crate) fn ensure_lexical_assets_for_search_admitting(
    data_dir: &Path,
    db_path: &Path,
    index_path: &Path,
    timeout_ms: Option<u64>,
    started_at: Instant,
    dry_run: bool,
    robot_bounded_degraded: bool,
) -> CliResult<(
    SearchLexicalSelfHeal,
    Option<crate::search::tantivy::OpenedLexicalIndex>,
)> {
    if dry_run || !db_path.exists() {
        return Ok((SearchLexicalSelfHeal::skipped(), None));
    }

    let initial_index_exists = crate::search::tantivy::searchable_index_exists(index_path);
    let initial_rebuild_active = probe_index_run_lock(data_dir, db_path, true).active;
    if initial_rebuild_active {
        if initial_index_exists {
            let (diagnosis, opened) =
                search_lexical_self_heal_diagnosis_admitting(index_path, db_path)?;
            if diagnosis
                .as_ref()
                .is_none_or(|diagnosis| diagnosis.permits_existing_index_during_active_rebuild())
            {
                return Ok((
                    SearchLexicalSelfHeal {
                        action: "active-rebuild-searching-existing-index",
                        reason: Some("lexical repair is already running".to_string()),
                        indexed_docs: None,
                    },
                    opened,
                ));
            }
            // Not searchable as it is: release it before waiting for the
            // rebuild that will replace it.
            drop(opened);
        }

        // With no searchable generation, the active run is a first build or a
        // full rebuild, which takes minutes on a large archive. Waiting out the
        // search budget for it almost never ends in results; it turned every
        // agent search during a rebuild into a long stall before this same
        // verdict. Robot callers get it at once, with progress.
        if robot_bounded_degraded && !initial_index_exists {
            return Err(search_lock_busy_error_with_progress(data_dir, index_path));
        }

        let waited = wait_for_searchable_index_after_active_rebuild(
            data_dir,
            db_path,
            index_path,
            search_active_rebuild_wait_duration(timeout_ms, started_at),
        );
        if !waited {
            return Err(search_lock_busy_error_with_progress(data_dir, index_path));
        }

        let (diagnosis, opened) =
            search_lexical_self_heal_diagnosis_admitting(index_path, db_path)?;
        if diagnosis.is_none() {
            return Ok((
                SearchLexicalSelfHeal {
                    action: "waited-for-active-rebuild",
                    reason: Some("foreground search waited for active lexical repair".to_string()),
                    indexed_docs: None,
                },
                opened,
            ));
        }
    }

    let (diagnosis, opened) = search_lexical_self_heal_diagnosis_admitting(index_path, db_path)?;
    let Some(diagnosis) = diagnosis else {
        return Ok((SearchLexicalSelfHeal::skipped(), opened));
    };
    let reason = diagnosis.reason;

    // Admit maintenance before even trying a checkpoint refresh: refreshing an
    // incomplete archive can reopen SQLite and perform substantial work. A
    // readable stale generation still takes the existing fail-open path below.
    // An archive over the inline budget gets its full rebuild started in the
    // background, so the refusal is not the end of it.
    if !diagnosis.existing_index_search_allowed
        && let Err(mut error) = admit_search_lexical_repair(db_path, &reason)
    {
        if let Some(note) = start_background_lexical_repair_for_search(
            data_dir,
            db_path,
            "search-lexical-repair-over-inline-budget",
            true,
        ) {
            error.hint = Some(note);
        }
        return Err(error);
    }

    if initial_index_exists && diagnosis.checkpoint_refresh_allowed {
        match crate::indexer::refresh_completed_lexical_rebuild_checkpoint_from_live_index(
            db_path, data_dir,
        ) {
            Ok(()) => {
                // The refresh rewrote checkpoint metadata, not the index, so
                // a reader that passed the contract check still stands and
                // only the checkpoint needs a second look.
                let refreshed = if opened.is_some() {
                    search_lexical_checkpoint_diagnosis(index_path, db_path)?
                } else {
                    search_lexical_self_heal_diagnosis(index_path, db_path)?
                };
                if refreshed.is_none() {
                    return Ok((
                        SearchLexicalSelfHeal {
                            action: "refreshed-checkpoint",
                            reason: Some(reason),
                            indexed_docs: None,
                        },
                        opened,
                    ));
                }
            }
            Err(err) => {
                tracing::debug!(
                    target: "coding_agent_search::cli_root::search_self_heal",
                    error = %err,
                    reason = %reason,
                    "live lexical checkpoint refresh did not repair search assets; falling back to canonical rebuild"
                );
            }
        }
    }

    if initial_index_exists && diagnosis.existing_index_search_allowed {
        // gh353: on an archive above the incremental-repair size policy,
        // plain `cass index` defers the authoritative lexical repair, so a
        // storage-fingerprint mismatch bounces between search (defers to
        // index) and index (defers the repair) forever. Name the repair
        // that actually runs in the step the deferral hands to the operator.
        let next_step = deferred_repair_next_step(
            crate::indexer::db_size_bytes_for_incremental_lexical_repair_policy(db_path),
        );
        tracing::warn!(
            target: "coding_agent_search::cli_root::search_self_heal",
            reason = %reason,
            data_dir = %data_dir.display(),
            db_path = %db_path.display(),
            next_step,
            "search detected stale lexical checkpoint metadata; using existing readable lexical index and deferring heavyweight repair"
        );
        return Ok((
            SearchLexicalSelfHeal {
                action: "deferred-repair-searching-existing-index",
                reason: Some(reason),
                indexed_docs: None,
            },
            opened,
        ));
    }
    // Everything below waits for or performs a rebuild that replaces this
    // generation: release it first.
    drop(opened);

    // #287: everything below launches a heavyweight inline lexical rebuild
    // that can run for minutes (and, behind an active ingest-quarantine
    // circuit breaker, may never converge) — during which a robot-mode search
    // produces zero output until an external timeout kills it. Robot callers
    // get a bounded structured refusal with a stable reason code instead;
    // human-mode searches keep the self-healing inline rebuild.
    if robot_bounded_degraded {
        let quarantine = crate::indexer::conversation_ingest_quarantine_summary(data_dir);
        if quarantine.circuit_breaker_active {
            return Err(search_robot_degraded_error(
                "quarantine_circuit_breaker",
                &reason,
                &format!(
                    "{} recently quarantined conversations keep the ingest circuit breaker active; inspect the quarantine files and retry repaired source paths with `cass index --watch-once <path>`",
                    quarantine.recent_quarantined_conversations
                ),
            ));
        }
        if diagnosis.checkpoint_refresh_allowed {
            // gh359: on a large populated archive, plain `cass index` defers
            // the authoritative lexical repair by size policy, so recommending
            // it here sent agents in a circle (search defers to index, index
            // defers the repair, search defers again). Point straight at
            // `--full` when this database exceeds the auto-repair threshold.
            let needs_full =
                crate::indexer::db_size_bytes_for_incremental_lexical_repair_policy(db_path)
                    > crate::indexer::incremental_authoritative_lexical_repair_max_db_bytes();
            let manual_action = if needs_full {
                "Run `cass index --full --json` to rebuild the lexical checkpoint: this database exceeds the automatic-repair size threshold, so plain `cass index` defers the repair (unless CASS_INCREMENTAL_AUTHORITATIVE_LEXICAL_REPAIR=1 forces it)."
            } else {
                "Run `cass index --json` to complete the lexical rebuild checkpoint, then retry the search."
            };
            let next_action = start_background_lexical_repair_for_search(
                data_dir,
                db_path,
                "search-checkpoint-incomplete",
                needs_full,
            )
            .unwrap_or_else(|| manual_action.to_string());
            return Err(search_robot_degraded_error(
                "checkpoint_incomplete",
                &reason,
                &next_action,
            ));
        }
    }

    tracing::warn!(
        target: "coding_agent_search::cli_root::search_self_heal",
        reason = %reason,
        data_dir = %data_dir.display(),
        db_path = %db_path.display(),
        "search detected unusable lexical assets; rebuilding from canonical database before running query"
    );
    let repair = match repair_lexical_index_for_search_with_stall_watchdog(db_path, data_dir) {
        Ok(repair) => repair,
        Err(err) => {
            let rendered = format!("{err:#}");
            if !lexical_repair_error_is_active_index_run(&rendered) {
                return Err(search_lexical_repair_failed_error(
                    &reason,
                    anyhow::anyhow!(rendered),
                ));
            }
            if search_existing_lexical_generation_is_usable(index_path, db_path)? {
                return Ok((
                    SearchLexicalSelfHeal {
                        action: "concurrent-repair-searching-existing-index",
                        reason: Some(reason),
                        indexed_docs: None,
                    },
                    None,
                ));
            }

            let waited = wait_for_searchable_index_after_active_rebuild(
                data_dir,
                db_path,
                index_path,
                search_active_rebuild_wait_duration(timeout_ms, started_at),
            );
            if !waited {
                return Err(search_lock_busy_error(data_dir));
            }
            if search_existing_lexical_generation_is_usable(index_path, db_path)? {
                return Ok((
                    SearchLexicalSelfHeal {
                        action: "waited-for-concurrent-lexical-repair",
                        reason: Some(reason),
                        indexed_docs: None,
                    },
                    None,
                ));
            }

            // The database or WAL can grow while the other indexer holds the
            // lock. A prior admission is not a permit for an unbounded retry.
            admit_search_lexical_repair(db_path, &reason)?;
            repair_lexical_index_for_search_with_stall_watchdog(db_path, data_dir)
                .map_err(|retry_err| search_lexical_repair_failed_error(&reason, retry_err))?
        }
    };

    verify_search_lexical_repair_publication(index_path, db_path, repair.indexed_docs)
        .map_err(|error| search_lexical_repair_failed_error(&reason, error))?;

    Ok((
        SearchLexicalSelfHeal {
            action: "rebuilt-from-canonical-db",
            reason: Some(reason),
            indexed_docs: Some(repair.indexed_docs),
        },
        None,
    ))
}
