//! Safe-open archive stamping for the bundled-rusqlite `agent_search.db`
//! (Task C3).
//!
//! Every storage opener in `crates/cass-storage/src/storage/sqlite/` first calls
//! [`archive_disposition`] (or [`archive_disposition_with_doctor_guard`] under
//! a held `DoctorMutationDbOpenGuard`): an existing non-empty file that does
//! not carry the exact `(application_id = 0x43415353, user_version = 1)` stamp
//! is a legacy or foreign archive and is *refused* with
//! [`SchemaRebuildRequired`]. Refusal never modifies, deletes, quarantines, or
//! replaces the archive — the only remedy is an explicit rebuild via
//! `cass index --full`.
//!
//! When no `franken_sync::Connection` is open on the archive in this process,
//! the probe reads the two identity fields directly out of the 100-byte SQLite
//! database header (synchronized against `LIVE_DB_CONNECTIONS`) so it never
//! has to open — and therefore never has to recover, checkpoint, or create
//! `-wal`/`-shm` sidecars on — a refused archive. When a connection to that
//! inode IS already live in-process, the probe never calls `fs::File::open` and
//! `close()` on the live database file (which would drop POSIX `fcntl`
//! locks); instead it reads `PRAGMA application_id` / `PRAGMA user_version`
//! through a strict read-only SQLite connection. `meta.schema_version` is
//! probed only as best-effort diagnostic evidence through the facade's strict
//! in-place read-only open (no hardlinks, no `?immutable=1`).

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

use crate::franken_sync::{
    Connection as FrankenConnection, SqliteHeaderStamp,
    compat::{self, RowExt, open_with_flags as open_franken_with_flags},
    probe_sqlite_header_stamp_safely, record_live_archive_stamp,
};

use super::open_and_locks::DoctorMutationDbOpenGuard;
use super::schema_v1::{BASELINE_SCHEMA_V1_SQL, CASS_APPLICATION_ID, SCHEMA_V1_USER_VERSION};

/// A non-empty on-disk archive that is not stamped as schema v1.
///
/// Raised by every open lane (writable, read-only, strict read-only) before
/// the file is touched by the engine: the archive was left exactly as found —
/// no bytes modified, no file deleted or quarantined, no replacement created.
/// The operator remedy is `cass index --full`, which rebuilds the index
/// archive through the explicitly destructive full-index path.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error(
    "agent_search.db rebuild required at {}: {reason} \
     (found application_id={found_application_id:#x}, user_version={found_user_version}, \
     meta schema_version={found_meta_version:?}). \
     Run 'cass index --full' to rebuild the index archive. \
     agent_search.db was NOT modified or deleted.",
    .path.display()
)]
pub struct SchemaRebuildRequired {
    /// Path of the refused archive.
    pub path: PathBuf,
    /// `PRAGMA application_id` found in the 100-byte SQLite header (0 when the
    /// header is unreadable or not a SQLite database).
    pub found_application_id: i64,
    /// `PRAGMA user_version` found in the header.
    pub found_user_version: i64,
    /// `meta.schema_version` when it could be read strictly in place without
    /// mutating the archive; `None` when strict read-only open refused (e.g.
    /// a clean-closed WAL archive without `-wal`/`-shm` sidecars).
    pub found_meta_version: Option<i64>,
    /// Human-readable classification of why the stamp is unacceptable.
    pub reason: String,
}

/// What a path holds, as far as the schema-v1 open contract cares.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArchiveDisposition {
    /// Missing path (with no legacy sidecars), zero-byte regular file (with no
    /// non-empty legacy `-wal`/`-journal`), or `:memory:` — the caller may
    /// initialize a fresh schema-v1 archive (writable lanes) or must fail
    /// non-destructively (read-only lanes).
    Uninitialized,
    /// Existing file carrying the exact `(0x43415353, 1)` stamp.
    Current,
}

fn sidecar_path(path: &Path, suffix: &str) -> PathBuf {
    let mut sidecar = path.as_os_str().to_os_string();
    sidecar.push(suffix);
    PathBuf::from(sidecar)
}

fn rebuild_error(path: &Path, reason: String) -> SchemaRebuildRequired {
    SchemaRebuildRequired {
        path: path.to_path_buf(),
        found_application_id: 0,
        found_user_version: 0,
        found_meta_version: None,
        reason,
    }
}

/// Recognize a zero-committed-page SQLite rollback journal left behind by
/// interrupted bootstrap of a missing or zero-byte database. Also preserve
/// compatibility with a small, entirely zero-filled sector-aligned stub.
///
/// Real C SQLite writes a 512-byte rollback-journal header whose 8-byte magic
/// remains zeroed until `syncJournal` completes, with a random 4-byte
/// checksum nonce at bytes `12..16`, `page_count` (`nRec`) equal to `0`,
/// `0xffff_ffff` (`-1`), or `>= 1` once pages are appended, `initial_db_pages`
/// (`nPage`) equal to `0` at bytes `16..20`, `sector_size` at bytes `20..24`,
/// and `page_size` at bytes `24..28`. Trailing header padding within the first
/// sector (`28..sector_hdr_end`) must be all zero.
///
/// Reads at most 64 KiB (the maximum valid SQLite sector size) so a huge
/// corrupt `-journal` file is never loaded into memory.
fn is_empty_sqlite_bootstrap_journal(sidecar: &Path, len: u64) -> bool {
    use std::io::Read;

    const SQLITE_JOURNAL_MAGIC: [u8; 8] = [0xd9, 0xd5, 0x05, 0xf9, 0x20, 0xa1, 0x63, 0xd7];
    const MAX_HEADER_SECTOR_BYTES: u64 = 65_536;
    const DEFAULT_SECTOR_SIZE: usize = 512;

    if len < 28 {
        return false;
    }

    let to_read = len.min(MAX_HEADER_SECTOR_BYTES) as usize;
    let Ok(file) = fs::File::open(sidecar) else {
        return false;
    };
    let mut bytes = Vec::with_capacity(to_read);
    if file.take(to_read as u64).read_to_end(&mut bytes).is_err() || bytes.len() != to_read {
        return false;
    }

    if bytes[..28].iter().all(|&b| b == 0) {
        return len <= 4096
            && len.is_multiple_of(DEFAULT_SECTOR_SIZE as u64)
            && bytes.iter().all(|&b| b == 0);
    }

    let magic_is_zero = bytes[0..8] == [0u8; 8];
    let magic_is_sqlite = bytes[0..8] == SQLITE_JOURNAL_MAGIC;
    if !magic_is_zero && !magic_is_sqlite {
        return false;
    }

    let initial_db_pages = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
    if initial_db_pages != 0 {
        return false;
    }

    let is_valid_sector_or_page_size = |value: u32| -> bool {
        value == 0 || (value.is_power_of_two() && (512..=65_536).contains(&value))
    };
    let sector_size = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
    let page_size = u32::from_be_bytes([bytes[24], bytes[25], bytes[26], bytes[27]]);
    // SQLite's reader rejects a zero sector size in a structured header.
    // Page size zero is different: older journal formats permit it, and
    // the entirely zero-filled stub is handled above as a separate case.
    if sector_size == 0
        || !is_valid_sector_or_page_size(sector_size)
        || !is_valid_sector_or_page_size(page_size)
    {
        return false;
    }

    bytes
        .get(28..sector_size as usize)
        .is_some_and(|padding| padding.iter().all(|&b| b == 0))
}

/// Refuse `Uninitialized` when a missing or zero-byte `.db` is paired with
/// an unrecognized non-empty (or symlinked/non-regular) sidecar.
fn check_uninitialized_sidecars(path: &Path) -> std::result::Result<(), SchemaRebuildRequired> {
    for suffix in ["-wal", "-journal"] {
        let sidecar = sidecar_path(path, suffix);
        let lmeta = match fs::symlink_metadata(&sidecar) {
            Ok(meta) => meta,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => {
                return Err(rebuild_error(
                    path,
                    format!(
                        "could not inspect sidecar {} beside uninitialized archive ({error})",
                        sidecar.display()
                    ),
                ));
            }
        };
        if lmeta.file_type().is_symlink() {
            return Err(rebuild_error(
                path,
                format!(
                    "uninitialized archive has symlinked sidecar {} ({})",
                    suffix,
                    sidecar.display()
                ),
            ));
        }
        if !lmeta.is_file() || (lmeta.len() > 0 && !(suffix == "-journal" && is_empty_sqlite_bootstrap_journal(&sidecar, lmeta.len()))) {
            return Err(rebuild_error(
                path,
                format!(
                    "uninitialized or zero-byte archive has non-empty legacy {} sidecar ({}, {} bytes)",
                    suffix,
                    sidecar.display(),
                    lmeta.len()
                ),
            ));
        }
    }
    Ok(())
}

/// Read `(application_id, user_version)` without dropping in-process POSIX
/// locks on a live database file.
fn read_archive_stamp(path: &Path) -> io::Result<Option<(i64, i64)>> {
    match probe_sqlite_header_stamp_safely(path)? {
        SqliteHeaderStamp::NotSqlite => Ok(None),
        SqliteHeaderStamp::Stamp {
            application_id,
            user_version,
        } => Ok(Some((application_id, user_version))),
    }
}

/// Classify an existing path under a held [`DoctorMutationDbOpenGuard`] so
/// doctor repair cannot race between the disposition check and opening the
/// SQLite handle.
pub fn archive_disposition_with_doctor_guard(
    path: &Path,
    _guard: &DoctorMutationDbOpenGuard,
) -> std::result::Result<ArchiveDisposition, SchemaRebuildRequired> {
    archive_disposition(path)
}

/// Classify an existing path for every open lane.
///
/// * `:memory:`, a missing path without legacy sidecars, or a zero-byte regular
///   file without non-empty `-wal`/`-journal` →
///   [`ArchiveDisposition::Uninitialized`].
/// * Existing non-empty file stamped `(0x43415353, 1)` →
///   [`ArchiveDisposition::Current`].
/// * Anything else — dangling symlinks, non-regular files, zero-byte `.db`
///   paired with non-empty `-wal`/`-journal`, legacy v1-v23 archives
///   (`user_version = 0`), archives stamped by a newer schema, foreign SQLite
///   files, and non-SQLite content — refuses with `Err(SchemaRebuildRequired)`.
///   Nothing is created or modified either way.
pub fn archive_disposition(
    path: &Path,
) -> std::result::Result<ArchiveDisposition, SchemaRebuildRequired> {
    if path == Path::new(":memory:") {
        return Ok(ArchiveDisposition::Uninitialized);
    }
    let lmeta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            check_uninitialized_sidecars(path)?;
            return Ok(ArchiveDisposition::Uninitialized);
        }
        Err(error) => {
            return Err(rebuild_error(
                path,
                format!("could not stat archive file ({error})"),
            ));
        }
    };
    let metadata = if lmeta.file_type().is_symlink() {
        match fs::metadata(path) {
            Ok(target_meta) => target_meta,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Err(rebuild_error(
                    path,
                    "archive path is a dangling symlink; refusing to create target file"
                        .to_string(),
                ));
            }
            Err(error) => {
                return Err(rebuild_error(
                    path,
                    format!("could not stat symlinked archive target ({error})"),
                ));
            }
        }
    } else {
        lmeta
    };
    if !metadata.is_file() {
        return Err(rebuild_error(
            path,
            "archive path is not a regular file".to_string(),
        ));
    }
    if metadata.len() == 0 {
        check_uninitialized_sidecars(path)?;
        return Ok(ArchiveDisposition::Uninitialized);
    }

    let stamp = match read_archive_stamp(path) {
        Ok(stamp) => stamp,
        Err(error) => {
            return Err(rebuild_error(
                path,
                format!("could not read the SQLite header ({error})"),
            ));
        }
    };
    let (application_id, user_version) = stamp.unwrap_or((0, 0));
    if application_id == CASS_APPLICATION_ID && user_version == SCHEMA_V1_USER_VERSION {
        return Ok(ArchiveDisposition::Current);
    }

    let found_meta_version = probe_meta_schema_version(path);
    Err(SchemaRebuildRequired {
        path: path.to_path_buf(),
        found_application_id: application_id,
        found_user_version: user_version,
        found_meta_version,
        reason: rebuild_reason(stamp, found_meta_version),
    })
}

fn rebuild_reason(stamp: Option<(i64, i64)>, meta_version: Option<i64>) -> String {
    if let Some(version) = meta_version {
        return format!(
            "archive carries legacy cass meta.schema_version {version} and lacks the \
             schema-v1 identity stamp"
        );
    }
    match stamp {
        None => "file is not a SQLite database (short or bad 100-byte header)".to_string(),
        Some((application_id, user_version)) if application_id == CASS_APPLICATION_ID => {
            format!(
                "archive carries the cass application id but user_version {user_version} \
                 != {SCHEMA_V1_USER_VERSION}"
            )
        }
        Some((0, 0)) => {
            "unstamped SQLite archive (application_id=0, user_version=0): a pre-migration \
             cass database that must be rebuilt"
                .to_string()
        }
        Some((_, user_version)) if user_version > SCHEMA_V1_USER_VERSION => {
            format!(
                "archive reports user_version {user_version}, newer than schema \
                 v{SCHEMA_V1_USER_VERSION}"
            )
        }
        Some((application_id, _)) => {
            format!(
                "SQLite archive stamped with foreign application_id {application_id:#x} \
                 is not a cass index database"
            )
        }
    }
}

/// Best-effort `meta.schema_version` evidence for the refusal diagnostic.
///
/// Opens the file in place strictly through the facade's strict read-only
/// mode, which by contract cannot create or mutate the db, `-wal`, `-shm`, or
/// `-journal`. If strict read-only refuses (for example a WAL archive missing
/// `-shm`), returns `None` without creating hardlinks or throwaway sidecars.
fn probe_meta_schema_version(path: &Path) -> Option<i64> {
    probe_meta_schema_version_in_place(path)
}

fn read_meta_schema_version(conn: &FrankenConnection) -> Option<i64> {
    let rows = conn
        .query("SELECT value FROM meta WHERE key = 'schema_version';")
        .ok()?;
    let value: String = rows.first()?.get_typed(0).ok()?;
    value.trim().parse().ok()
}

fn probe_meta_schema_version_in_place(path: &Path) -> Option<i64> {
    let conn = open_franken_with_flags(
        path.to_string_lossy(),
        compat::OpenFlags::SQLITE_OPEN_READ_ONLY | compat::OpenFlags::SQLITE_OPEN_STRICT_READ_ONLY,
    )
    .ok()?;
    read_meta_schema_version(&conn)
}

/// Bootstrap a fresh archive to schema v1.
///
/// `PRAGMA application_id`, `PRAGMA user_version`, and the complete baseline
/// schema commit atomically inside one `BEGIN IMMEDIATE` transaction. The
/// caller enables `PRAGMA journal_mode = WAL` only *after* this returns — a
/// crashed bootstrap can therefore never leave a half-stamped WAL archive
/// looking like a valid schema-v1 one. Idempotent by construction
/// (`IF NOT EXISTS` / `INSERT OR REPLACE`), so re-running on a stamped
/// archive is a no-op.
pub fn initialize_schema_v1(conn: &FrankenConnection) -> Result<()> {
    conn.execute("BEGIN IMMEDIATE;")
        .with_context(|| "beginning schema-v1 bootstrap transaction")?;
    let result = (|| -> Result<()> {
        conn.execute(&format!("PRAGMA application_id = {CASS_APPLICATION_ID};"))
            .with_context(|| "stamping application_id for schema v1")?;
        conn.execute(&format!("PRAGMA user_version = {SCHEMA_V1_USER_VERSION};"))
            .with_context(|| "stamping user_version for schema v1")?;
        conn.execute_batch(BASELINE_SCHEMA_V1_SQL)
            .with_context(|| "creating baseline schema v1")?;
        Ok(())
    })();
    match result {
        Ok(()) => {
            conn.execute("COMMIT;")
                .with_context(|| "committing schema-v1 bootstrap transaction")?;
            if let Ok(Some(id)) = conn.file_identity() {
                record_live_archive_stamp(id, CASS_APPLICATION_ID, SCHEMA_V1_USER_VERSION);
            }
            Ok(())
        }
        Err(error) => {
            let _ = conn.execute("ROLLBACK;");
            Err(error)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::sqlite::FrankenStorage;

    /// Byte content, modification time, and sidecar presence of the archive
    /// bundle — the complete mutation surface a refused probe must leave
    /// untouched.
    #[derive(Debug, PartialEq)]
    struct BundleSnapshot {
        bytes: Option<Vec<u8>>,
        mtime: Option<std::time::SystemTime>,
        wal: bool,
        shm: bool,
        journal: bool,
    }

    fn snapshot_bundle(path: &Path) -> BundleSnapshot {
        BundleSnapshot {
            bytes: fs::read(path).ok(),
            mtime: fs::metadata(path).ok().and_then(|m| m.modified().ok()),
            wal: sidecar_path(path, "-wal").exists(),
            shm: sidecar_path(path, "-shm").exists(),
            journal: sidecar_path(path, "-journal").exists(),
        }
    }

    fn pragma_i64(storage: &FrankenStorage, pragma: &str) -> i64 {
        storage
            .raw()
            .query(&format!("PRAGMA {pragma};"))
            .unwrap()
            .first()
            .unwrap()
            .get_typed(0)
            .unwrap()
    }

    /// (a) A zero-byte `agent_search.db` bootstraps to schema v1 with the
    /// application id, user version, meta marker, and WAL all in place.
    #[test]
    fn zero_byte_archive_bootstraps_schema_v1() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("agent_search.db");
        fs::File::create(&path).unwrap();

        let storage = FrankenStorage::open(&path).unwrap();

        assert_eq!(pragma_i64(&storage, "application_id"), CASS_APPLICATION_ID);
        assert_eq!(pragma_i64(&storage, "user_version"), SCHEMA_V1_USER_VERSION);
        let journal_mode: String = storage
            .raw()
            .query("PRAGMA journal_mode;")
            .unwrap()
            .first()
            .unwrap()
            .get_typed(0)
            .unwrap();
        assert_eq!(journal_mode.to_ascii_lowercase(), "wal");
        let meta_version: String = storage
            .raw()
            .query("SELECT value FROM meta WHERE key = 'schema_version';")
            .unwrap()
            .first()
            .unwrap()
            .get_typed(0)
            .unwrap();
        assert_eq!(meta_version, "1");
        // Canonical objects exist.
        storage
            .raw()
            .query("SELECT id FROM conversations LIMIT 1;")
            .unwrap();
        storage
            .raw()
            .query("SELECT rowid, content, title FROM fts_messages LIMIT 1;")
            .unwrap();
    }

    /// (b) `:memory:` always bootstraps schema v1 (journal stays `memory`).
    #[test]
    fn memory_archive_bootstraps_schema_v1() {
        let storage = FrankenStorage::open(Path::new(":memory:")).unwrap();
        assert_eq!(pragma_i64(&storage, "application_id"), CASS_APPLICATION_ID);
        assert_eq!(pragma_i64(&storage, "user_version"), SCHEMA_V1_USER_VERSION);
        let meta_version: String = storage
            .raw()
            .query("SELECT value FROM meta WHERE key = 'schema_version';")
            .unwrap()
            .first()
            .unwrap()
            .get_typed(0)
            .unwrap();
        assert_eq!(meta_version, "1");
    }

    /// (c) A legacy v23 archive (`user_version = 0`,
    /// `meta.schema_version = '23'`) is refused on every open lane while its
    /// bytes, mtime, and sidecars stay untouched.
    #[test]
    fn legacy_v23_archive_is_refused_without_mutation() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("agent_search.db");
        {
            // Build a rollback-journal legacy archive via rusqlite itself.
            let conn = rusqlite::Connection::open(&path).unwrap();
            conn.execute_batch(
                "PRAGMA journal_mode = DELETE;
                 CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
                 INSERT INTO meta (key, value) VALUES ('schema_version', '23');
                 CREATE TABLE conversations (id INTEGER PRIMARY KEY);
                 INSERT INTO conversations (id) VALUES (1);",
            )
            .unwrap();
        }
        let before = snapshot_bundle(&path);

        let err = FrankenStorage::open(&path)
            .err()
            .expect("open must refuse legacy archive");
        let refusal = err
            .chain()
            .find_map(|cause| cause.downcast_ref::<SchemaRebuildRequired>())
            .expect("open must surface a typed SchemaRebuildRequired");
        assert_eq!(refusal.found_application_id, 0);
        assert_eq!(refusal.found_user_version, 0);
        assert_eq!(refusal.found_meta_version, Some(23));
        let detail = format!("{err:#}");
        assert!(
            detail.contains("cass index --full"),
            "refusal must instruct the operator to run 'cass index --full': {detail}"
        );
        assert!(
            detail.contains("was NOT modified or deleted"),
            "refusal must state the archive was not modified: {detail}"
        );

        // Read-only lanes refuse identically.
        assert!(FrankenStorage::open_readonly(&path).is_err());
        assert!(FrankenStorage::open_strict_readonly(&path).is_err());

        let after = snapshot_bundle(&path);
        assert_eq!(
            before, after,
            "refused legacy archive must keep identical bytes, mtime, and sidecars"
        );
    }

    /// A stamped archive is accepted by `archive_disposition` and re-opening
    /// it does not re-run the bootstrap.
    #[test]
    fn stamped_archive_opens_normally() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("agent_search.db");
        fs::File::create(&path).unwrap();
        let storage = FrankenStorage::open(&path).unwrap();
        storage.close().unwrap();

        assert!(matches!(
            archive_disposition(&path),
            Ok(ArchiveDisposition::Current)
        ));
        let reopened = FrankenStorage::open(&path).unwrap();
        assert_eq!(
            pragma_i64(&reopened, "user_version"),
            SCHEMA_V1_USER_VERSION
        );
    }

    /// Read-only opening of a missing or zero-byte file fails
    /// non-destructively (no file is created).
    #[test]
    fn readonly_open_of_uninitialized_archive_fails_without_creating() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("agent_search.db");
        assert!(FrankenStorage::open_readonly(&missing).is_err());
        assert!(FrankenStorage::open_strict_readonly(&missing).is_err());
        assert!(!missing.exists(), "readonly open must not create a file");

        let zero = dir.path().join("agent_search.db");
        fs::File::create(&zero).unwrap();
        let before = snapshot_bundle(&zero);
        assert!(FrankenStorage::open_readonly(&zero).is_err());
        assert!(FrankenStorage::open_strict_readonly(&zero).is_err());
        assert_eq!(
            before,
            snapshot_bundle(&zero),
            "zero-byte archive must stay byte-identical after a refused readonly open"
        );
    }

    /// P0-7: A zero-byte `.db` paired with a non-empty legacy `-wal` or
    /// `-journal` must refuse with `SchemaRebuildRequired` (never
    /// `Uninitialized`) without modifying the files.
    /// Wave N.9.1 G03: A zero-byte `.db` paired with a 512-byte zero-page SQLite
    /// bootstrap rollback journal (left by SIGKILL during initial DB creation) must
    /// classify as `Uninitialized` so recovery succeeds cleanly.
    #[test]
    fn zero_byte_db_with_empty_bootstrap_rollback_journal_is_uninitialized() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("agent_search.db");
        fs::File::create(&path).unwrap();
        let journal = sidecar_path(&path, "-journal");
        let mut hdr = vec![0u8; 512];
        hdr[0..8].copy_from_slice(&[0xd9, 0xd5, 0x05, 0xf9, 0x20, 0xa1, 0x63, 0xd7]);
        // page_count = 0, initial_db_pages = 0, sector_size = 512, page_size = 4096
        hdr[20..24].copy_from_slice(&512u32.to_be_bytes());
        hdr[24..28].copy_from_slice(&4096u32.to_be_bytes());
        fs::write(&journal, &hdr).unwrap();
        assert_eq!(
            archive_disposition(&path).expect("0-page bootstrap journal must be Uninitialized"),
            ArchiveDisposition::Uninitialized
        );
    }

    /// Issue #1: Real C SQLite writes a 512-byte zero-magic header with a non-zero
    /// random nonce, `nRec = 0xffff_ffff` (-1), `initial_db_pages = 0`,
    /// `sector_size = 512`, `page_size = 4096` before `syncJournal` finishes.
    #[test]
    fn zero_byte_or_missing_db_with_zero_magic_sqlite_bootstrap_journal_recovers() {
        for create_empty_db in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("agent_search.db");
            if create_empty_db {
                fs::File::create(&path).unwrap();
            }
            let journal = sidecar_path(&path, "-journal");
            let mut hdr = vec![0u8; 512];
            // bytes 0..8 remain zeroed (pre-syncJournal).
            hdr[8..12].copy_from_slice(&0xffff_ffffu32.to_be_bytes());
            hdr[12..16].copy_from_slice(&0x1234_5678u32.to_be_bytes()); // random nonce
            hdr[16..20].copy_from_slice(&0u32.to_be_bytes()); // initial_db_pages = 0
            hdr[20..24].copy_from_slice(&512u32.to_be_bytes()); // sector_size = 512
            hdr[24..28].copy_from_slice(&4096u32.to_be_bytes()); // page_size = 4096
            fs::write(&journal, &hdr).unwrap();

            assert_eq!(
                archive_disposition(&path)
                    .expect("zero-magic bootstrap journal must classify as Uninitialized"),
                ArchiveDisposition::Uninitialized
            );
            let storage = FrankenStorage::open(&path)
                .expect("FrankenStorage::open must bootstrap over zero-magic journal");
            assert_eq!(pragma_i64(&storage, "application_id"), CASS_APPLICATION_ID);
            assert_eq!(pragma_i64(&storage, "user_version"), SCHEMA_V1_USER_VERSION);
        }
    }

    /// Issue #1: Journaled page data appended past byte 512 (e.g. `len = 4616`,
    /// not divisible by 512, `len > 4096`) while `initial_db_pages == 0` and `.db`
    /// is still 0 bytes must still classify as `Uninitialized`.
    #[test]
    fn zero_byte_db_with_appended_bootstrap_journal_pages_is_uninitialized() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("agent_search.db");
        fs::File::create(&path).unwrap();
        let journal = sidecar_path(&path, "-journal");
        let mut payload = vec![0u8; 512 + 4 + 4096 + 4]; // 4616 bytes
        payload[8..12].copy_from_slice(&1u32.to_be_bytes()); // page_count = 1
        payload[12..16].copy_from_slice(&0xdead_beefu32.to_be_bytes()); // nonce
        payload[16..20].copy_from_slice(&0u32.to_be_bytes()); // initial_db_pages = 0
        payload[20..24].copy_from_slice(&512u32.to_be_bytes()); // sector_size = 512
        payload[24..28].copy_from_slice(&4096u32.to_be_bytes()); // page_size = 4096
        // Trailing header padding (28..512) stays zero; journaled page body is non-zero.
        payload[512..].fill(0x5a);
        fs::write(&journal, &payload).unwrap();

        assert_eq!(
            archive_disposition(&path)
                .expect("0-page-initial journal with appended page must be Uninitialized"),
            ArchiveDisposition::Uninitialized
        );
    }

    /// Issue #1: Deterministic real bundled C SQLite fixture — begin an uncommitted
    /// `BEGIN EXCLUSIVE` + `CREATE TABLE` transaction on a fresh database in
    /// `DELETE` journal mode, snapshot the 0-byte `.db` and live `-journal` before
    /// rollback, then verify `archive_disposition` and `FrankenStorage::open`
    /// recover cleanly without manual removal.
    #[test]
    fn zero_byte_db_with_real_rusqlite_uncommitted_journal_recovers() {
        let live_dir = tempfile::tempdir().unwrap();
        let live_path = live_dir.path().join("agent_search.db");
        let live_journal = sidecar_path(&live_path, "-journal");

        let copy_dir = tempfile::tempdir().unwrap();
        let copy_path = copy_dir.path().join("agent_search.db");
        let copy_journal = sidecar_path(&copy_path, "-journal");

        {
            let conn = rusqlite::Connection::open(&live_path).unwrap();
            conn.execute_batch(
                "PRAGMA journal_mode = DELETE;
                 PRAGMA page_size = 4096;
                 BEGIN EXCLUSIVE;
                 CREATE TABLE t (id INTEGER PRIMARY KEY, body TEXT);",
            )
            .unwrap();
            assert_eq!(
                fs::metadata(&live_path).unwrap().len(),
                0,
                "uncommitted fresh DB must still be 0 bytes"
            );
            let live_j_meta = fs::metadata(&live_journal).expect("C SQLite must create -journal");
            assert!(
                live_j_meta.len() >= 28,
                "C SQLite -journal must hold a header"
            );
            fs::copy(&live_path, &copy_path).unwrap();
            fs::copy(&live_journal, &copy_journal).unwrap();
        }

        assert_eq!(
            archive_disposition(&copy_path)
                .expect("real C SQLite 0-page bootstrap journal must be Uninitialized"),
            ArchiveDisposition::Uninitialized
        );
        let storage = FrankenStorage::open(&copy_path)
            .expect("FrankenStorage::open must recover from real C SQLite bootstrap journal");
        assert_eq!(pragma_i64(&storage, "application_id"), CASS_APPLICATION_ID);
        assert_eq!(pragma_i64(&storage, "user_version"), SCHEMA_V1_USER_VERSION);
    }

    #[test]
    fn zero_byte_db_preserves_sector_aligned_all_zero_journal_compatibility() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("agent_search.db");
        fs::File::create(&path).unwrap();
        fs::write(sidecar_path(&path, "-journal"), [0u8; 512]).unwrap();

        assert_eq!(
            archive_disposition(&path).unwrap(),
            ArchiveDisposition::Uninitialized
        );
    }

    #[test]
    fn zero_byte_db_accepts_structured_journal_with_legacy_implicit_page_size() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("agent_search.db");
        fs::File::create(&path).unwrap();
        let mut header = vec![0u8; 512];
        header[0..8].copy_from_slice(&[0xd9, 0xd5, 0x05, 0xf9, 0x20, 0xa1, 0x63, 0xd7]);
        header[12..16].copy_from_slice(&0x1122_3344u32.to_be_bytes());
        header[20..24].copy_from_slice(&512u32.to_be_bytes());
        // The serialized page-size field is zero, not the sector-size field.
        fs::write(sidecar_path(&path, "-journal"), header).unwrap();

        assert_eq!(
            archive_disposition(&path).unwrap(),
            ArchiveDisposition::Uninitialized
        );
    }

    /// Issue #1: Fail-closed checks for journals with committed initial pages,
    /// invalid sector/page sizes, non-zero trailing header padding, short headers,
    /// and WAL magic payloads.
    #[test]
    fn bootstrap_journal_rejects_committed_pages_wal_and_corrupt_headers() {
        let make_valid_header = || {
            let mut hdr = vec![0u8; 512];
            hdr[0..8].copy_from_slice(&[0xd9, 0xd5, 0x05, 0xf9, 0x20, 0xa1, 0x63, 0xd7]);
            hdr[12..16].copy_from_slice(&0x1122_3344u32.to_be_bytes());
            hdr[20..24].copy_from_slice(&512u32.to_be_bytes());
            hdr[24..28].copy_from_slice(&4096u32.to_be_bytes());
            hdr
        };

        let mut committed = make_valid_header();
        committed[16..20].copy_from_slice(&1u32.to_be_bytes()); // initial_db_pages = 1

        let mut bad_sector = make_valid_header();
        bad_sector[20..24].copy_from_slice(&300u32.to_be_bytes());

        let mut zero_sector = make_valid_header();
        zero_sector[20..24].fill(0);

        let mut bad_page = make_valid_header();
        bad_page[24..28].copy_from_slice(&131_072u32.to_be_bytes());

        let mut dirty_padding = make_valid_header();
        dirty_padding[40] = 0x01;

        let mut wal_magic = make_valid_header();
        wal_magic[0..4].copy_from_slice(&0x377f_0682u32.to_be_bytes());

        let mut incomplete_sector = make_valid_header();
        incomplete_sector.truncate(511);

        let mut data_after_empty_header = vec![0; 1024];
        data_after_empty_header[512] = 1;

        let cases = [
            ("initial_db_pages_nonzero", committed),
            ("invalid_sector_size", bad_sector),
            ("zero_sector_in_structured_header", zero_sector),
            ("invalid_page_size", bad_page),
            ("nonzero_header_padding", dirty_padding),
            ("short_header", vec![0u8; 27]),
            ("incomplete_sector", incomplete_sector),
            ("nonzero_body_after_empty_header", data_after_empty_header),
            ("wal_magic_in_journal", wal_magic.clone()),
        ];

        for (label, bytes) in cases {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("agent_search.db");
            fs::File::create(&path).unwrap();
            fs::write(sidecar_path(&path, "-journal"), &bytes).unwrap();
            let before = snapshot_bundle(&path);
            let err = archive_disposition(&path)
                .expect_err(&format!("{label} must fail closed with SchemaRebuildRequired"));
            assert!(
                err.reason.contains("-journal"),
                "{label} refusal should mention -journal: {}",
                err.reason
            );
            assert_eq!(before, snapshot_bundle(&path), "{label} must not mutate files");
        }

        // WAL sidecar must always fail closed even with a valid header shape.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("agent_search.db");
        fs::File::create(&path).unwrap();
        fs::write(sidecar_path(&path, "-wal"), &wal_magic).unwrap();
        let err = archive_disposition(&path).expect_err("-wal sidecar must fail closed");
        assert!(err.reason.contains("-wal"));
    }

    #[test]
    fn zero_byte_db_with_nonempty_legacy_sidecars_refuses_schema_rebuild_required() {
        for suffix in ["-wal", "-journal"] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("agent_search.db");
            fs::File::create(&path).unwrap();
            let sidecar = sidecar_path(&path, suffix);
            fs::write(&sidecar, b"non-empty-legacy-sidecar-bytes").unwrap();
            let before = snapshot_bundle(&path);

            let err = archive_disposition(&path).expect_err("must refuse");
            assert!(
                err.reason.contains(suffix),
                "refusal should name {suffix}: {}",
                err.reason
            );
            assert!(FrankenStorage::open(&path).is_err());
            assert_eq!(
                before,
                snapshot_bundle(&path),
                "zero-byte db and {suffix} must remain untouched"
            );
        }
    }

    /// P0-7: A dangling symlink must refuse with `SchemaRebuildRequired` and
    /// never cause `open()` to create the symlink's target file.
    #[cfg(unix)]
    #[test]
    fn dangling_symlink_refuses_without_creating_target() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("missing_target.db");
        let link = dir.path().join("agent_search.db");
        std::os::unix::fs::symlink(&target, &link).unwrap();

        let err = archive_disposition(&link).expect_err("dangling symlink must refuse");
        assert!(
            err.reason.contains("dangling symlink"),
            "unexpected refusal reason: {}",
            err.reason
        );
        assert!(FrankenStorage::open(&link).is_err());
        assert!(
            !target.exists(),
            "dangling symlink target must never be created"
        );
        assert!(fs::symlink_metadata(&link).is_ok());
    }

    /// P0-8: Probing `archive_disposition` while an in-process writer holds an
    /// open transaction lock must NOT drop the writer's POSIX `fcntl` lock.
    #[cfg(unix)]
    #[test]
    fn archive_disposition_preserves_writer_posix_lock() {
        const CHILD_ENV: &str = "CASS_TEST_OPEN_PROBE_LOCK_DB";
        const TEST_NAME: &str =
            "storage::sqlite::open::tests::archive_disposition_preserves_writer_posix_lock";

        if let Some(probe_db) = std::env::var_os(CHILD_ENV) {
            let probe_str = probe_db.to_string_lossy().into_owned();
            let probe = FrankenConnection::open(&probe_str).expect("child open");
            probe
                .execute("PRAGMA busy_timeout = 0")
                .expect("child timeout");
            match probe.execute("BEGIN IMMEDIATE") {
                Ok(_) => {
                    let _ = probe.execute_batch("ROLLBACK");
                    println!("\nLOCK_PROBE=ACQUIRED");
                }
                Err(
                    crate::franken_sync::FrankenError::Busy
                    | crate::franken_sync::FrankenError::BusyRecovery
                    | crate::franken_sync::FrankenError::BusySnapshot { .. }
                    | crate::franken_sync::FrankenError::DatabaseLocked { .. }
                    | crate::franken_sync::FrankenError::LockFailed { .. },
                ) => {
                    println!("\nLOCK_PROBE=HELD_BY_PARENT");
                }
                Err(error) => panic!("unexpected child lock probe error: {error:?}"),
            }
            return;
        }

        let probe_child = |db_path: &Path| -> String {
            let mut command =
                std::process::Command::new(std::env::current_exe().expect("current_exe"));
            cass_env_test_support::sanitize_cass_env(&mut command);
            let output = command
                .args(["--exact", TEST_NAME, "--test-threads=1", "--nocapture"])
                .env(CHILD_ENV, db_path)
                .output()
                .expect("spawn lock probe child");
            let stdout = String::from_utf8_lossy(&output.stdout);
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(
                output.status.success(),
                "child lock probe failed ({}):\nstdout:\n{stdout}\nstderr:\n{stderr}",
                output.status
            );
            stdout
                .lines()
                .find_map(|line| {
                    line.split_once("LOCK_PROBE=")
                        .and_then(|(_, rest)| rest.split_whitespace().next())
                })
                .map(str::to_owned)
                .unwrap_or_else(|| panic!("missing LOCK_PROBE line in stdout:\n{stdout}"))
        };

        let dir = tempfile::tempdir().unwrap();

        // 1) Rollback (DELETE) mode writer holding BEGIN IMMEDIATE.
        let rollback_db = dir.path().join("rollback_probe_lock.db");
        let rollback_str = rollback_db.to_string_lossy().into_owned();
        let rb_writer = FrankenConnection::open(&rollback_str).expect("open rollback writer");
        rb_writer
            .execute("PRAGMA journal_mode = DELETE;")
            .expect("delete mode");
        initialize_schema_v1(&rb_writer).expect("init v1");
        rb_writer
            .execute("BEGIN IMMEDIATE;")
            .expect("begin immediate rollback");
        assert_eq!(probe_child(&rollback_db), "HELD_BY_PARENT");
        assert!(matches!(
            archive_disposition(&rollback_db),
            Ok(ArchiveDisposition::Current)
        ));
        assert_eq!(
            probe_child(&rollback_db),
            "HELD_BY_PARENT",
            "archive_disposition must preserve rollback writer POSIX lock"
        );
        rb_writer.execute_batch("ROLLBACK;").expect("rollback");
        assert_eq!(probe_child(&rollback_db), "ACQUIRED");
        rb_writer.close().expect("close rollback writer");

        // 2) WAL mode writer holding BEGIN IMMEDIATE with uncommitted insert.
        let wal_db = dir.path().join("wal_probe_lock.db");
        let wal_storage = FrankenStorage::open(&wal_db).expect("open wal storage");
        wal_storage
            .raw()
            .execute("BEGIN IMMEDIATE;")
            .expect("begin immediate wal");
        wal_storage
            .raw()
            .execute(
                "INSERT INTO agents (id, slug, name, kind, created_at, updated_at)
                 VALUES (1, 'codex', 'Codex', 'local', 1, 1);",
            )
            .expect("insert under wal lock");
        assert_eq!(probe_child(&wal_db), "HELD_BY_PARENT");
        assert!(matches!(
            archive_disposition(&wal_db),
            Ok(ArchiveDisposition::Current)
        ));
        assert_eq!(
            probe_child(&wal_db),
            "HELD_BY_PARENT",
            "archive_disposition must preserve WAL writer POSIX lock"
        );
        wal_storage
            .raw()
            .execute_batch("ROLLBACK;")
            .expect("rollback wal");
        assert_eq!(probe_child(&wal_db), "ACQUIRED");
        wal_storage.close().expect("close wal storage");
    }
}
