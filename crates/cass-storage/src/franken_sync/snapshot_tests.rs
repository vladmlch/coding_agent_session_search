use super::{Connection, SnapshotBudget, stable_stamp};
use super::super::{FrankenError, compat};
use super::super::sidecar_probes::{SnapshotGuard, compute_open_identity};
use std::io::{Seek, SeekFrom, Write};
use std::sync::{Arc, Barrier, mpsc};
use std::time::Duration;

#[test]
fn snapshot_blocks_new_native_opens_until_raw_descriptors_are_closed() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("source.db");
    Connection::open(path.to_str().unwrap()).unwrap()
        .execute_batch("CREATE TABLE t(x);").unwrap();
    let guard = SnapshotGuard::acquire(&path).unwrap();
    let barrier = Arc::new(Barrier::new(5));
    let (tx, rx) = mpsc::channel();
    let workers: Vec<_> = (0..4).map(|mode| {
        let path = path.clone();
        let barrier = Arc::clone(&barrier);
        let tx = tx.clone();
        std::thread::spawn(move || {
            barrier.wait();
            let path = path.to_str().unwrap();
            let result = match mode {
                0 => Connection::open(path),
                1 => Connection::open_schema_only_with_wal_index_recovery(path),
                2 => Connection::open_in_place_readonly_for_pool(path),
                _ => compat::open_with_flags(path,
                    compat::OpenFlags::SQLITE_OPEN_READ_ONLY
                        | compat::OpenFlags::SQLITE_OPEN_STRICT_READ_ONLY),
            };
            tx.send(result.map(|conn| conn.close())).unwrap();
        })
    }).collect();
    barrier.wait();
    assert!(matches!(rx.recv_timeout(Duration::from_millis(50)),
        Err(mpsc::RecvTimeoutError::Timeout)));
    drop(guard);
    for _ in 0..4 {
        rx.recv_timeout(Duration::from_secs(5)).unwrap().unwrap().unwrap();
    }
    for worker in workers {
        worker.join().unwrap();
    }
}

#[cfg(unix)]
#[test]
fn snapshot_coordination_uses_inode_identity_for_uri_and_hardlink_aliases() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("source space.db");
    let alias = dir.path().join("alias.db");
    Connection::open(path.to_str().unwrap()).unwrap()
        .execute_batch("CREATE TABLE t(x);").unwrap();
    std::fs::hard_link(&path, &alias).unwrap();
    let uri = format!("file:{}?mode=ro", path.to_str().unwrap().replace(' ', "%20"));
    assert_eq!(compute_open_identity(&uri, None, None).unwrap(),
        compute_open_identity(alias.to_str().unwrap(), None, None).unwrap());
    let live = Connection::open(&uri).unwrap();
    assert!(matches!(SnapshotGuard::acquire(&alias), Err(FrankenError::BusyRecovery)));
    drop(live);
    drop(SnapshotGuard::acquire(&alias).unwrap());
}

#[test]
fn snapshot_error_releases_admission_and_live_handle_refuses_copy() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("source.db");
    let live = Connection::open(path.to_str().unwrap()).unwrap();
    live.execute_batch("CREATE TABLE t(x);").unwrap();
    let budget = SnapshotBudget { max_bytes: 0, free_bytes: u64::MAX };
    assert!(matches!(Connection::open_snapshot_copy_with_budget(&path, &budget),
        Err(FrankenError::BusyRecovery)));
    drop(live);
    assert!(matches!(Connection::open_snapshot_copy_with_budget(&path, &budget),
        Err(FrankenError::Internal(_))));
    Connection::open(path.to_str().unwrap()).unwrap()
        .execute_batch("INSERT INTO t VALUES (1);").unwrap();
}

#[test]
fn snapshot_stamps_detect_same_size_same_mtime_header_changes() {
    let dir = tempfile::tempdir().unwrap();
    // DB change counter/page count, WAL checkpoint sequence and both salts.
    for (name, offsets) in [("db", vec![24, 28]), ("wal", vec![12, 16, 20])] {
        let path = dir.path().join(name);
        std::fs::write(&path, [0_u8; 100]).unwrap();
        for offset in offsets {
            let before = stable_stamp(&path).unwrap().unwrap();
            let mut file = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
            file.seek(SeekFrom::Start(offset)).unwrap();
            file.write_all(&[1]).unwrap();
            file.set_times(std::fs::FileTimes::new().set_modified(before.mtime)).unwrap();
            drop(file);
            let after = stable_stamp(&path).unwrap().unwrap();
            assert_eq!(before.len, after.len);
            assert_eq!(before.mtime, after.mtime);
            assert_ne!(before, after, "{name} offset {offset} must invalidate copy");
        }
    }
}

#[test]
fn rollback_journal_counts_toward_snapshot_size_and_free_space_budgets() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("source.db");
    Connection::open(path.to_str().unwrap()).unwrap()
        .execute_batch("CREATE TABLE t(x);").unwrap();
    let original = std::fs::read(&path).unwrap();
    let journal = super::super::sidecar_probes::sidecar_path(&path, "-journal");
    std::fs::write(&journal, [0_u8; 4096]).unwrap();
    let db_bytes = original.len() as u64;
    for (budget, reason) in [
        (SnapshotBudget { max_bytes: db_bytes, free_bytes: u64::MAX }, "snapshot limit"),
        (SnapshotBudget { max_bytes: u64::MAX, free_bytes: db_bytes * 2 }, "too little free space"),
    ] {
        let error = Connection::open_snapshot_copy_with_budget(&path, &budget).unwrap_err();
        assert!(error.to_string().contains(reason), "{error}");
        assert_eq!(std::fs::read(&path).unwrap(), original);
        assert_eq!(std::fs::read(&journal).unwrap(), [0_u8; 4096]);
    }
}
