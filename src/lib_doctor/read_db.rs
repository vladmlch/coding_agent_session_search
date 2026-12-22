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

pub(crate) fn open_franken_cli_read_db(
    path: PathBuf,
    reason: &str,
    busy_timeout: Duration,
) -> CliResult<crate::franken_sync::Connection> {
    if !path.exists() {
        return Err(CliError {
            code: 3,
            kind: CliErrorKind::MissingDb.kind_str(),
            message: format!(
                "Database not found at {}. Run 'cass index --full' first.",
                path.display()
            ),
            hint: Some("Run 'cass index --full' to create the database.".into()),
            retryable: true,
        });
    }

    let conn = match crate::storage::sqlite::open_franken_readonly_storage_with_timeout(
        &path,
        busy_timeout,
    ) {
        Ok(storage) => storage.into_raw(),
        Err(err) => {
            let readonly_retryable = crate::storage::sqlite::retryable_franken_anyhow(&err);
            match crate::storage::sqlite::open_franken_raw_readonly_connection_with_timeout(
                &path,
                busy_timeout,
            ) {
                Ok(conn) => conn,
                Err(raw_readonly_err) => {
                    let raw_readonly_retryable =
                        crate::storage::sqlite::retryable_franken_anyhow(&raw_readonly_err);
                    let message = format!(
                        "Failed to open {reason} database at {}: readonly storage open failed ({err}); raw readonly open failed ({raw_readonly_err})",
                        path.display()
                    );
                    if let Some(fts_err) =
                        crate::storage::sqlite::fts_messages_integrity_error_from_message(&message)
                    {
                        return Err(fts_messages_integrity_cli_error(reason, fts_err.into()));
                    }
                    return Err(CliError {
                        code: 9,
                        kind: CliErrorKind::DbOpen.kind_str(),
                        message,
                        hint: None,
                        retryable: readonly_retryable || raw_readonly_retryable,
                    });
                }
            }
        }
    };

    let timeout_ms = busy_timeout.as_millis().clamp(1, u128::from(u32::MAX));
    let _ = conn.execute(&format!("PRAGMA busy_timeout = {timeout_ms};"));
    let _ = conn.execute("PRAGMA query_only = 1;");

    Ok(conn)
}

pub(crate) fn open_franken_cli_read_db_with_hard_timeout(
    path: PathBuf,
    reason: &str,
    timeout: Duration,
) -> CliResult<crate::storage::sqlite::FrankenOwnerConnection> {
    let display_path = path.display().to_string();
    let reason = reason.to_string();
    if let Some(err) = sqlite_header_preflight_error(&path, &display_path, &reason) {
        return Err(err);
    }
    let (tx, rx) = std::sync::mpsc::channel();
    let _open_worker = std::thread::spawn({
        let reason = reason.clone();
        move || {
            let result = open_franken_cli_owner_read_db(path, &reason, timeout);
            if let Err(std::sync::mpsc::SendError(Ok(mut conn))) = tx.send(result)
                && let Err(err) = conn.close_without_checkpoint_sync()
            {
                warn!(
                    error = %err,
                    reason = %reason,
                    "hard-timeout CLI read open completed after its receiver exited; owner-thread cleanup failed"
                );
            }
        }
    });

    receive_franken_cli_read_db_open_result_with_hard_timeout(rx, display_path, reason, timeout)
}

/// Open a read-only handle whose raw engine state never leaves its dedicated
/// owner thread. This is the only handle the CLI hard-timeout lane may send
/// between the open worker, probe worker, and caller.
pub(crate) fn open_franken_cli_owner_read_db(
    path: PathBuf,
    reason: &str,
    busy_timeout: Duration,
) -> CliResult<crate::storage::sqlite::FrankenOwnerConnection> {
    if !path.exists() {
        return Err(CliError {
            code: 3,
            kind: CliErrorKind::MissingDb.kind_str(),
            message: format!(
                "Database not found at {}. Run 'cass index --full' first.",
                path.display()
            ),
            hint: Some("Run 'cass index --full' to create the database.".into()),
            retryable: true,
        });
    }

    let conn = crate::storage::sqlite::open_franken_owner_readonly_connection_with_timeout(
        &path,
        busy_timeout,
    )
    .map_err(|err| {
        let retryable = crate::storage::sqlite::retryable_franken_anyhow(&err);
        let message = format!(
            "Failed to open {reason} database at {}: dedicated-owner readonly open failed ({err})",
            path.display()
        );
        if let Some(fts_err) =
            crate::storage::sqlite::fts_messages_integrity_error_from_message(&message)
        {
            return fts_messages_integrity_cli_error(reason, fts_err.into());
        }
        CliError {
            code: 9,
            kind: CliErrorKind::DbOpen.kind_str(),
            message,
            hint: None,
            retryable,
        }
    })?;

    let timeout_ms = busy_timeout.as_millis().clamp(1, u128::from(u32::MAX));
    let _ = conn.execute(&format!("PRAGMA busy_timeout = {timeout_ms};"));
    let _ = conn.execute("PRAGMA query_only = 1;");
    let _ = conn.execute("PRAGMA cache_size = -65536;");
    let _ = conn.execute("PRAGMA foreign_keys = ON;");
    Ok(conn)
}

pub(crate) fn sqlite_header_preflight_error(
    path: &Path,
    display_path: &str,
    reason: &str,
) -> Option<CliError> {
    const SQLITE_HEADER: &[u8; 16] = b"SQLite format 3\0";

    let metadata = path.metadata().ok()?;
    if !metadata.is_file() {
        return None;
    }
    if metadata.len() < SQLITE_HEADER.len() as u64 {
        return Some(CliError {
            code: 9,
            kind: CliErrorKind::DbOpen.kind_str(),
            message: format!(
                "Failed to open {reason} database at {display_path}: file is too small to contain a SQLite header (possible corruption)"
            ),
            hint: None,
            retryable: true,
        });
    }

    let mut file = std::fs::File::open(path).ok()?;
    let mut header = [0_u8; SQLITE_HEADER.len()];
    if file.read_exact(&mut header).is_err() {
        return None;
    }
    if &header == SQLITE_HEADER {
        return None;
    }

    Some(CliError {
        code: 9,
        kind: CliErrorKind::DbOpen.kind_str(),
        message: format!(
            "Failed to open {reason} database at {display_path}: file header is not SQLite format 3 (possible corruption)"
        ),
        hint: None,
        retryable: true,
    })
}

pub(crate) fn receive_franken_cli_read_db_open_result_with_hard_timeout(
    rx: std::sync::mpsc::Receiver<CliResult<crate::storage::sqlite::FrankenOwnerConnection>>,
    display_path: String,
    reason: String,
    timeout: Duration,
) -> CliResult<crate::storage::sqlite::FrankenOwnerConnection> {
    match rx.recv_timeout(timeout) {
        Ok(Ok(conn)) => Ok(conn),
        Ok(Err(err)) => Err(err),
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => Err(CliError {
            code: 9,
            kind: CliErrorKind::DbOpen.kind_str(),
            message: format!(
                "Failed to open {reason} database at {display_path}: open timed out after {}s (possible corruption or lock contention)",
                timeout.as_secs()
            ),
            hint: None,
            retryable: true,
        }),
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => Err(CliError {
            code: 9,
            kind: CliErrorKind::DbOpen.kind_str(),
            message: format!(
                "Failed to open {reason} database at {display_path}: open worker disconnected"
            ),
            hint: None,
            retryable: true,
        }),
    }
}

pub(crate) fn close_franken_cli_owner_read_db(
    mut conn: crate::storage::sqlite::FrankenOwnerConnection,
    path: &Path,
    reason: &str,
) -> CliResult<()> {
    if let Err(err) = conn.close_without_checkpoint_sync() {
        warn!(
            error = %err,
            db_path = %path.display(),
            reason,
            "dedicated-owner CLI read probe close failed; dropping the handle for owner-thread cleanup"
        );
    }
    Ok(())
}

pub(crate) fn close_franken_cli_read_db(
    mut conn: crate::franken_sync::Connection,
    path: &Path,
    reason: &str,
) -> CliResult<()> {
    if let Err(err) = conn.close_in_place() {
        warn!(
            error = %err,
            db_path = %path.display(),
            reason,
            "close_in_place failed for CLI read probe; falling back to best-effort close"
        );
        conn.close_best_effort_in_place();
    }
    Ok(())
}

pub(crate) fn close_franken_cli_read_db_without_checkpoint(
    mut conn: crate::franken_sync::Connection,
    path: &Path,
    reason: &str,
) -> CliResult<()> {
    if let Err(err) = conn.close_without_checkpoint_in_place() {
        warn!(
            error = %err,
            db_path = %path.display(),
            reason,
            "checkpoint-free close failed for CLI read probe; falling back to best-effort owner-thread cleanup"
        );
        conn.close_best_effort_in_place();
    }
    Ok(())
}

pub(crate) fn fts_messages_integrity_cli_error(surface: &str, err: anyhow::Error) -> CliError {
    CliError {
        code: 5,
        kind: CliErrorKind::Storage.kind_str(),
        message: format!("{surface} cannot continue: {err:#}"),
        hint: Some(crate::storage::sqlite::FTS_MESSAGES_CORRUPTION_RECOVERY_HINT.to_string()),
        retryable: false,
    }
}
