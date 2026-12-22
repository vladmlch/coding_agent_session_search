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

pub(crate) fn diagnostics_connector_paths(
    _home: &std::path::Path,
    _config_dir: &std::path::Path,
) -> Vec<(String, PathBuf)> {
    let opts = franken_agent_detection::AgentDetectOptions {
        include_undetected: true,
        ..Default::default()
    };
    let mut roots: Vec<(String, PathBuf)> =
        match franken_agent_detection::detect_installed_agents(&opts) {
            Ok(report) => report
                .installed_agents
                .into_iter()
                .flat_map(|entry| {
                    let slug = entry.slug;
                    entry
                        .root_paths
                        .into_iter()
                        .map(move |path| (slug.clone(), PathBuf::from(path)))
                })
                .collect(),
            Err(_) => Vec::new(),
        };
    // GH #448: the pinned registry probe ignores CLAUDE_CONFIG_DIR /
    // XDG_CONFIG_HOME, so doctor reported zero Claude Code roots for exactly
    // the redirected layouts the connector scans. Use the same env-aware
    // detection the indexer's connector factory uses.
    if !roots.iter().any(|(slug, _)| slug == "claude") {
        let detection =
            connectors::Connector::detect(&connectors::claude_code::ClaudeCodeConnector::new());
        if detection.detected {
            roots.extend(
                detection
                    .root_paths
                    .into_iter()
                    .map(|path| ("claude".to_string(), path)),
            );
        }
    }
    roots
}

pub(crate) fn gather_projection_signals_from_state(
    state: &serde_json::Value,
    host_disk_free_pct: Option<f64>,
    storage_integrity: Option<&serde_json::Value>,
) -> crate::root_cause_projection::ProjectionSignals {
    let mut signals = crate::root_cause_projection::ProjectionSignals {
        host_disk_free_pct,
        ..Default::default()
    };

    // SQLite storage: a non-retryable open failure whose error text names
    // a storage-engine fault (corruption / OpenRead / bad format) — not a
    // permission/not-found/busy condition, which are host/transient, not storage
    // corruption.
    let open_retryable = state
        .pointer("/database/open_retryable")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    if !open_retryable
        && let Some(err) = state
            .pointer("/database/open_error")
            .and_then(serde_json::Value::as_str)
    {
        let lower = err.to_ascii_lowercase();
        let storage_fault = lower.contains("openread")
            || lower.contains("malformed")
            || lower.contains("corrupt")
            || lower.contains("not a database")
            || lower.contains("disk image")
            || lower.contains("sqlite_");
        if storage_fault {
            signals.open_read_failure = true;
        }
    }

    // #374 Issue 3: the storage-integrity verdict is a first-class storage-fault
    // signal even when the failure is NOT surfaced as a `/database/open_error`
    // string — e.g. an archive that opened for the snapshot but fails the
    // dedicated OpenRead/integrity probe reports `storage_state: openread_failed`
    // / `archive_readability: unreadable` with an empty open_error, which
    // previously left `project_root_cause` unattributed. Consult the canonical
    // StorageState vocabulary so `archive-db-unreadable` attributes to the
    // frankensqlite-storage family. Busy/locked/derived-only/unchecked states are
    // deliberately NOT faults here (they are host/transient or non-canonical).
    if !signals.open_read_failure
        && let Some(integrity) = storage_integrity
    {
        let storage_state = integrity
            .get("storage_state")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default();
        let archive_readability = integrity
            .get("archive_readability")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default();
        let storage_fault = matches!(
            storage_state,
            "openread_failed"
                | "integrity_failed"
                | "legacy_interop_failed"
                | "fts_metadata_failed"
        ) || archive_readability == "unreadable";
        if storage_fault {
            signals.open_read_failure = true;
        }
    }

    // cass derived state: the lexical index is empty while the canonical DB has
    // messages — two cass-owned facts disagree. A cold/empty dir is not this.
    if state
        .pointer("/index/empty_with_messages")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false)
    {
        signals.derived_truth_table_mismatch = true;
    }

    // semantic assets: the model was present but failed to load. Absent /
    // not-initialized is opt-in policy, not a fault.
    if state
        .pointer("/semantic/availability")
        .and_then(serde_json::Value::as_str)
        == Some("load_failed")
    {
        signals.semantic_requested_but_missing = true;
    }

    signals
}

pub(crate) fn probe_daemon_runtime_for_diagnostics(
    data_dir: &std::path::Path,
) -> crate::daemon_runtime_state::DaemonRuntimeDiagnostic {
    #[cfg(unix)]
    {
        crate::daemon::client::probe_daemon_runtime(
            data_dir,
            crate::daemon::client::DEFAULT_RUNTIME_PROBE_TIMEOUT,
        )
    }

    #[cfg(not(unix))]
    {
        crate::daemon_runtime_state::DaemonRuntimeDiagnostic::from_observation(
            crate::daemon_runtime_state::DaemonRuntimeObservation {
                data_dir: Some(data_dir.display().to_string()),
                probe_incomplete: true,
                connect_error: Some(
                    "daemon runtime probing is unavailable on this platform".to_string(),
                ),
                ..Default::default()
            },
        )
    }
}
