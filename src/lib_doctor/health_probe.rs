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
use crate::{lib_doctor::*, *};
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

pub(crate) fn rebuild_tantivy_from_db(
    db_path: &Path,
    data_dir: &Path,
    total_conversations: usize,
    progress: Option<std::sync::Arc<indexer::IndexingProgress>>,
) -> CliResult<usize> {
    indexer::rebuild_tantivy_from_db(db_path, data_dir, total_conversations, progress)
        .map(|outcome| outcome.indexed_docs)
        .map_err(|e| CliError {
            code: 5,
            kind: CliErrorKind::Doctor.kind_str(),
            message: format!("failed to rebuild Tantivy index from database: {e}"),
            hint: None,
            retryable: true,
        })
}

pub(crate) fn wait_with_progress<T>(
    handle: std::thread::JoinHandle<CliResult<T>>,
    progress: std::sync::Arc<indexer::IndexingProgress>,
    show_progress: bool,
    show_plain: bool,
    initial_message: &str,
) -> CliResult<T> {
    use std::sync::atomic::Ordering;
    use std::time::{Duration, Instant};

    let mut progress_completion: Option<(indicatif::ProgressBar, usize, usize)> = None;

    if show_progress {
        use indicatif::{ProgressBar, ProgressStyle};

        let pb = ProgressBar::new_spinner();
        pb.set_style(
            ProgressStyle::default_spinner()
                .template("{spinner:.green} {msg}")
                .unwrap_or_else(|_| ProgressStyle::default_spinner()),
        );
        pb.set_message(initial_message.to_string());
        pb.enable_steady_tick(Duration::from_millis(80));

        let mut last_phase = usize::MAX;
        let mut last_current = usize::MAX;
        let mut last_agents = usize::MAX;
        let mut last_update = Instant::now();

        loop {
            if handle.is_finished() {
                break;
            }

            let phase = progress.phase.load(Ordering::Relaxed);
            let total = progress.total.load(Ordering::Relaxed);
            let current = progress.current.load(Ordering::Relaxed);
            let agents = progress.discovered_agents.load(Ordering::Relaxed);
            let is_rebuilding = progress.is_rebuilding.load(Ordering::Relaxed);

            let agent_names: Vec<String> = progress
                .discovered_agent_names
                .lock()
                .map(|names| names.clone())
                .unwrap_or_default();

            let phase_str = match phase {
                1 => "Scanning",
                2 => "Indexing",
                indexer::INDEX_PHASE_ANALYTICS_REBUILD => "Rebuilding analytics",
                _ => "Preparing",
            };

            let rebuild_indicator = if is_rebuilding { " (rebuilding)" } else { "" };

            let msg = if phase == 1 {
                let scan_progress = if total > 0 {
                    std::borrow::Cow::Owned(format!("{current}/{total} connectors"))
                } else {
                    std::borrow::Cow::Borrowed("scanning connectors")
                };
                if agents > 0 {
                    let names_preview = if agent_names.len() <= 3 {
                        agent_names.join(", ")
                    } else {
                        format!(
                            "{}, ... +{} more",
                            agent_names[..3].join(", "),
                            agent_names.len() - 3
                        )
                    };
                    format!(
                        "{}{}: {} · {} agent(s): {}",
                        phase_str, rebuild_indicator, scan_progress, agents, names_preview
                    )
                } else {
                    format!(
                        "{}{}: {} · detecting agents...",
                        phase_str, rebuild_indicator, scan_progress
                    )
                }
            } else if phase == 2 || phase == indexer::INDEX_PHASE_ANALYTICS_REBUILD {
                if total > 0 {
                    let pct = (current as f64 / total as f64 * 100.0).min(100.0);
                    format!(
                        "{}{}: {}/{} {} ({:.0}%)",
                        phase_str,
                        rebuild_indicator,
                        current,
                        total,
                        indexer::IndexingProgress::phase_unit_for(phase),
                        pct
                    )
                } else {
                    format!("{}{}: Processing...", phase_str, rebuild_indicator)
                }
            } else {
                format!("{}{}...", phase_str, rebuild_indicator)
            };

            let now = Instant::now();
            let should_update = phase != last_phase
                || current != last_current
                || agents != last_agents
                || now.duration_since(last_update).as_millis() > 500;

            if should_update {
                pb.set_message(msg);
                last_phase = phase;
                last_current = current;
                last_agents = agents;
                last_update = now;
            }

            std::thread::sleep(Duration::from_millis(50));
        }

        let total = progress.total.load(Ordering::Relaxed);
        let current = progress.current.load(Ordering::Relaxed);
        let agents = progress.discovered_agents.load(Ordering::Relaxed);
        progress_completion = Some((pb, current.max(total), agents));
    } else if show_plain {
        eprintln!("Starting index...");
        let mut last_phase = usize::MAX;
        let mut last_agents = 0;
        let mut last_current = 0;
        let mut last_scan_current = 0;

        loop {
            if handle.is_finished() {
                break;
            }

            let phase = progress.phase.load(Ordering::Relaxed);
            let total = progress.total.load(Ordering::Relaxed);
            let current = progress.current.load(Ordering::Relaxed);
            let agents = progress.discovered_agents.load(Ordering::Relaxed);

            if phase != last_phase {
                match phase {
                    1 => eprintln!("Scanning for agents..."),
                    2 => eprintln!("Indexing conversations..."),
                    indexer::INDEX_PHASE_ANALYTICS_REBUILD => {
                        eprintln!("Rebuilding analytics...")
                    }
                    _ => {}
                }
                last_phase = phase;
            }

            if phase == 1 && current != last_scan_current {
                if total > 0 {
                    eprintln!("  Scanned {}/{} connectors", current, total);
                } else {
                    eprintln!("  Scanned {} connectors", current);
                }
                last_scan_current = current;
            }

            if agents > last_agents {
                eprintln!("  Found {} agent(s)", agents);
                last_agents = agents;
            }

            if phase == indexer::INDEX_PHASE_ANALYTICS_REBUILD && current != last_current {
                eprintln!("  Rebuilt analytics for {current}/{total} messages");
                last_current = current;
            } else if phase == 2 && current > last_current && current.is_multiple_of(100) {
                if total > 0 {
                    eprintln!("  Indexed {}/{} conversations", current, total);
                } else {
                    eprintln!("  Indexed {} conversations", current);
                }
                last_current = current;
            }

            std::thread::sleep(Duration::from_millis(200));
        }
    } else {
        while !handle.is_finished() {
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    let result = match handle.join() {
        Ok(result) => result,
        Err(_) => Err(CliError {
            code: 9,
            kind: CliErrorKind::Doctor.kind_str(),
            message: "doctor worker thread panicked".to_string(),
            hint: None,
            retryable: true,
        }),
    };

    if let Some((pb, conversations, agents)) = progress_completion {
        match &result {
            Ok(_) => pb.finish_with_message(format!(
                "Done: {} conversations from {} agent(s)",
                conversations, agents
            )),
            Err(err) => pb.abandon_with_message(format!("Failed: {}", err)),
        }
    }

    result
}

/// Legacy VFS namespace lock sidecars (`-fsqlite-ns-gate`,
/// `-fsqlite-ns-use`) are created next to any database the moment it is
/// opened — including by an export verification's own read-only probe of
/// the copy it is checking. They are runtime droppings, never archive
/// content, so manifest walkers must not report them as extra files.
pub(crate) fn is_fsqlite_runtime_lock_sidecar(relative_path: &str) -> bool {
    relative_path.ends_with("-fsqlite-ns-gate") || relative_path.ends_with("-fsqlite-ns-use")
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum DoctorFtsTableState {
    QueryableViaFrankensqlite,
    PartialParity {
        indexable_messages: i64,
        indexed_messages: i64,
    },
    Missing {
        sqlite_error: String,
        /// The persisted reason when the shadow was dropped for size
        /// (`fts_shadow_not_viable`, GH #413 follow-up).
        not_viable: Option<String>,
    },
    /// The FTS virtual table answers queries but its docsize shadow cannot
    /// even be counted — the #362/#368 corruption class. Distinct from
    /// `Missing` (a benign absent shadow) so doctor warns instead of
    /// passing (adversarial-review F6).
    ShadowCorrupt {
        sqlite_error: String,
    },
}

pub(crate) fn probe_doctor_fts_table<C: DoctorArchiveReadConnection>(
    conn: &C,
) -> DoctorFtsTableState {
    if let Err(sqlite_error) = conn.doctor_query("SELECT rowid FROM fts_messages LIMIT 1;") {
        // GH #413 follow-up (iify0): an absent shadow may be a deliberate drop
        // (the corpus is too large for the engine to materialize); say so.
        let not_viable = conn
            .doctor_query_row_map(
                "SELECT value FROM meta WHERE key = 'fts_shadow_not_viable'",
                &[] as &[crate::franken_sync::compat::ParamValue],
                |row| row.get_typed::<String>(0),
            )
            .ok()
            .filter(|detail| !detail.is_empty());
        return DoctorFtsTableState::Missing {
            sqlite_error: sqlite_error.to_string(),
            not_viable,
        };
    }
    // Queryable is necessary but not sufficient (#355): an interrupted
    // canonical FTS rebuild leaves a queryable-but-partial shadow that
    // `index --full` then fails against. Compare the cheap docsize row count
    // to the canonical indexable count — the exact-intersection scan stays in
    // the repair path. A docsize count failure is itself a corruption signal.
    let indexed_messages = match conn.doctor_query_row_map(
        "SELECT COUNT(*) FROM fts_messages_docsize",
        &[] as &[crate::franken_sync::compat::ParamValue],
        |row| row.get_typed::<i64>(0),
    ) {
        Ok(count) => count,
        Err(sqlite_error) => {
            return DoctorFtsTableState::ShadowCorrupt {
                sqlite_error: sqlite_error.to_string(),
            };
        }
    };
    let Ok(indexable_messages) = conn.doctor_query_row_map(
        crate::storage::sqlite::FTS_INDEXABLE_MESSAGE_COUNT_SQL,
        &[] as &[crate::franken_sync::compat::ParamValue],
        |row| row.get_typed::<i64>(0),
    ) else {
        return DoctorFtsTableState::QueryableViaFrankensqlite;
    };
    if indexed_messages != indexable_messages {
        return DoctorFtsTableState::PartialParity {
            indexable_messages,
            indexed_messages,
        };
    }
    DoctorFtsTableState::QueryableViaFrankensqlite
}
