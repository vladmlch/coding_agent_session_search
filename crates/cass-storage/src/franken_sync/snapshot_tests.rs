#[cfg(unix)]
use super::super::compat::RowExt as _;
use super::super::sidecar_probes::{SnapshotGuard, compute_open_identity};
use super::super::{FrankenError, compat};
use super::{Connection, SnapshotBudget, copy_snapshot_file, stable_stamp};
use std::io::{Seek, SeekFrom, Write};
use std::sync::{Arc, Barrier, mpsc};
use std::time::Duration;

#[test]
fn snapshot_blocks_new_native_opens_until_raw_descriptors_are_closed() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("source.db");
    Connection::open(path.to_str().unwrap())
        .unwrap()
        .execute_batch("CREATE TABLE t(x);")
        .unwrap();
    let guard = SnapshotGuard::acquire(&path).unwrap();
    let barrier = Arc::new(Barrier::new(5));
    let (tx, rx) = mpsc::channel();
    let workers: Vec<_> = (0..4)
        .map(|mode| {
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
                    _ => compat::open_with_flags(
                        path,
                        compat::OpenFlags::SQLITE_OPEN_READ_ONLY
                            | compat::OpenFlags::SQLITE_OPEN_STRICT_READ_ONLY,
                    ),
                };
                tx.send(result.map(|conn| conn.close())).unwrap();
            })
        })
        .collect();
    barrier.wait();
    assert!(matches!(
        rx.recv_timeout(Duration::from_millis(50)),
        Err(mpsc::RecvTimeoutError::Timeout)
    ));
    drop(guard);
    for _ in 0..4 {
        rx.recv_timeout(Duration::from_secs(5))
            .unwrap()
            .unwrap()
            .unwrap();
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
    Connection::open(path.to_str().unwrap())
        .unwrap()
        .execute_batch("CREATE TABLE t(x);")
        .unwrap();
    std::fs::hard_link(&path, &alias).unwrap();
    let uri = format!(
        "file:{}?mode=ro",
        path.to_str().unwrap().replace(' ', "%20")
    );
    assert_eq!(
        compute_open_identity(&uri, None, None).unwrap(),
        compute_open_identity(alias.to_str().unwrap(), None, None).unwrap()
    );
    let live = Connection::open(&uri).unwrap();
    assert!(matches!(
        SnapshotGuard::acquire(&alias),
        Err(FrankenError::BusyRecovery)
    ));
    drop(live);
    drop(SnapshotGuard::acquire(&alias).unwrap());
}

#[test]
fn snapshot_error_releases_admission_and_live_handle_refuses_copy() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("source.db");
    let live = Connection::open(path.to_str().unwrap()).unwrap();
    live.execute_batch("CREATE TABLE t(x);").unwrap();
    let budget = SnapshotBudget {
        max_bytes: 0,
        free_bytes: u64::MAX,
    };
    assert!(matches!(
        Connection::open_snapshot_copy_with_budget(&path, &budget),
        Err(FrankenError::BusyRecovery)
    ));
    drop(live);
    assert!(matches!(
        Connection::open_snapshot_copy_with_budget(&path, &budget),
        Err(FrankenError::Internal(_))
    ));
    Connection::open(path.to_str().unwrap())
        .unwrap()
        .execute_batch("INSERT INTO t VALUES (1);")
        .unwrap();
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
            file.set_times(std::fs::FileTimes::new().set_modified(before.mtime))
                .unwrap();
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
    Connection::open(path.to_str().unwrap())
        .unwrap()
        .execute_batch("CREATE TABLE t(x);")
        .unwrap();
    let original = std::fs::read(&path).unwrap();
    let journal = super::super::sidecar_probes::sidecar_path(&path, "-journal");
    std::fs::write(&journal, [0_u8; 4096]).unwrap();
    let db_bytes = original.len() as u64;
    for (budget, reason) in [
        (
            SnapshotBudget {
                max_bytes: db_bytes,
                free_bytes: u64::MAX,
            },
            "snapshot limit",
        ),
        (
            SnapshotBudget {
                max_bytes: u64::MAX,
                free_bytes: db_bytes * 2,
            },
            "too little free space",
        ),
    ] {
        let error = Connection::open_snapshot_copy_with_budget(&path, &budget).unwrap_err();
        assert!(error.to_string().contains(reason), "{error}");
        assert_eq!(std::fs::read(&path).unwrap(), original);
        assert_eq!(std::fs::read(&journal).unwrap(), [0_u8; 4096]);
    }
}

#[cfg(unix)]
#[test]
fn snapshot_source_fifos_fail_without_hanging_admission() {
    use std::process::{Child, Command, Stdio};
    use std::time::Instant;

    if let Some(root) = std::env::var_os("CASS_SNAPSHOT_FIFO_CHILD_DIR") {
        snapshot_fifo_child(std::path::Path::new(&root));
        return;
    }

    struct KillOnDrop(Option<Child>);
    impl Drop for KillOnDrop {
        fn drop(&mut self) {
            if let Some(child) = self.0.as_mut() {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let log_path = dir.path().join("child.log");
    let log = std::fs::File::create(&log_path).unwrap();
    let module = module_path!().split_once("::").unwrap().1;
    let mut child = KillOnDrop(Some(
        Command::new(std::env::current_exe().unwrap())
            .arg("--exact")
            .arg(format!(
                "{module}::snapshot_source_fifos_fail_without_hanging_admission"
            ))
            .arg("--nocapture")
            .env("CASS_SNAPSHOT_FIFO_CHILD_DIR", dir.path())
            .stdout(Stdio::from(log.try_clone().unwrap()))
            .stderr(Stdio::from(log))
            .spawn()
            .unwrap(),
    ));
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(status) = child.0.as_mut().unwrap().try_wait().unwrap() {
            let log = std::fs::read_to_string(&log_path).unwrap();
            assert!(status.success(), "FIFO child failed: {log}");
            assert!(
                log.contains("CASS_SNAPSHOT_FIFO_CHILD_COMPLETE"),
                "the child test must actually execute every probe: {log}"
            );
            break;
        }
        assert!(
            Instant::now() < deadline,
            "snapshot source open/copy or admission restoration hung: {}",
            std::fs::read_to_string(&log_path).unwrap()
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[cfg(unix)]
fn snapshot_fifo_child(root: &std::path::Path) {
    use std::os::unix::ffi::OsStrExt as _;
    use std::path::Path;

    fn fifo(path: &Path) {
        let name = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
        // SAFETY: name is a live NUL-terminated CString pointing inside the
        // private test directory; mkfifo does not retain its pointer.
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
    }

    let budget = SnapshotBudget {
        max_bytes: u64::MAX,
        free_bytes: u64::MAX,
    };
    for role in ["db", "wal", "journal", "wal-link"] {
        eprintln!("checking FIFO {role}");
        let dir = root.join(role);
        std::fs::create_dir(&dir).unwrap();
        let db = dir.join("source.db");
        Connection::open(db.to_str().unwrap())
            .unwrap()
            .execute_batch("CREATE TABLE t(x);")
            .unwrap();
        let original = std::fs::read(&db).unwrap();
        let named = match role {
            "db" => db.clone(),
            "journal" => super::super::sidecar_probes::sidecar_path(&db, "-journal"),
            _ => super::super::sidecar_probes::sidecar_path(&db, "-wal"),
        };
        if role == "db" {
            std::fs::remove_file(&db).unwrap();
        }
        let fifo_path = if role == "wal-link" {
            dir.join("pipe")
        } else {
            named.clone()
        };
        fifo(&fifo_path);
        if role == "wal-link" {
            std::os::unix::fs::symlink(&fifo_path, &named).unwrap();
        }
        let error = Connection::open_snapshot_copy_with_budget(&db, &budget).unwrap_err();
        assert!(matches!(error, FrankenError::Io(ref error)
            if error.kind() == std::io::ErrorKind::InvalidInput));
        std::fs::remove_file(&named).unwrap();
        if role == "wal-link" {
            std::fs::remove_file(&fifo_path).unwrap();
        }
        if role == "db" {
            std::fs::write(&db, &original).unwrap();
        }
        assert_eq!(std::fs::read(&db).unwrap(), original);
        // Both explicit snapshot admission and a native writer must resume.
        // A leaked snapshot flag hangs this child and fails the parent deadline.
        drop(SnapshotGuard::acquire(&db).unwrap());
        let writer = Connection::open(db.to_str().unwrap()).unwrap();
        writer.execute_batch("INSERT INTO t VALUES (1);").unwrap();
        writer.close().unwrap();
        let snapshot = Connection::open_snapshot_copy_with_budget(&db, &budget).unwrap();
        assert_eq!(
            snapshot
                .query_row("SELECT COUNT(*) FROM t")
                .unwrap()
                .get_typed::<i64>(0)
                .unwrap(),
            1
        );
        snapshot.close().unwrap();
    }

    // Replacement after a successful stamp must not reintroduce a blocking
    // pathname open in the copy phase. The destination must remain private.
    let source = root.join("replace-before-copy");
    let destination = root.join("copy-output");
    std::fs::write(&source, [7_u8; 100]).unwrap();
    let stamp = stable_stamp(&source).unwrap().unwrap();
    std::fs::remove_file(&source).unwrap();
    fifo(&source);
    let error = copy_snapshot_file(&source, &destination, stamp).unwrap_err();
    assert!(matches!(error, FrankenError::Io(ref error)
        if error.kind() == std::io::ErrorKind::InvalidInput));
    assert!(!destination.exists());
    std::fs::remove_file(&source).unwrap();
    std::fs::write(&source, [7_u8; 100]).unwrap();
    let stamp = stable_stamp(&source).unwrap().unwrap();
    copy_snapshot_file(&source, &destination, stamp).unwrap();
    assert_eq!(std::fs::read(&destination).unwrap(), [7_u8; 100]);
    eprintln!("CASS_SNAPSHOT_FIFO_CHILD_COMPLETE");
}

#[cfg(unix)]
#[test]
fn snapshot_copy_preserves_regular_symlink_sources_and_refuses_changed_size() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("regular");
    let link = dir.path().join("regular-link");
    let destination = dir.path().join("copied");
    std::fs::write(&source, [9_u8; 128]).unwrap();
    std::os::unix::fs::symlink(&source, &link).unwrap();
    let stamp = stable_stamp(&link).unwrap().unwrap();
    assert_eq!(Some(stamp), stable_stamp(&source).unwrap());
    copy_snapshot_file(&link, &destination, stamp).unwrap();
    assert_eq!(std::fs::read(&destination).unwrap(), [9_u8; 128]);
    std::fs::write(&source, [9_u8; 256]).unwrap();
    assert!(matches!(
        copy_snapshot_file(&link, &dir.path().join("changed"), stamp),
        Err(FrankenError::BusyRecovery)
    ));
    assert!(!dir.path().join("changed").exists());
}

#[cfg(unix)]
#[test]
fn snapshot_wal_blocks_and_coordinates_concurrent_post_snapshot_wakeups() {
    use std::io::BufRead as _;
    use std::process::{Command, Stdio};

    const CHILD_ENV: &str = "CASS_WAL_WAKEUP_CHILD_DB";
    if let Some(db_path) = std::env::var_os(CHILD_ENV) {
        let conn = Connection::open(db_path.to_str().unwrap()).unwrap();
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA wal_autocheckpoint = 0;
             CREATE TABLE t(x);
             INSERT INTO t VALUES (99);",
        )
        .unwrap();
        println!("WAL_SIDE_CARS_READY");
        let _ = std::io::stdout().flush();
        let mut line = String::new();
        let _ = std::io::stdin().read_line(&mut line);
        let _ = conn.close_without_checkpoint();
        return;
    }

    let wal_path = |db: &std::path::Path| super::super::sidecar_probes::sidecar_path(db, "-wal");
    let shm_path = |db: &std::path::Path| super::super::sidecar_probes::sidecar_path(db, "-shm");

    // 1. Clean 1-file WAL DB: concurrent mode 1 (RecoveryPlan::Snapshot) and
    //    mode 3 (CleanWalSnapshot) must both serialize on SnapshotGuard,
    //    succeed without TOCTOU BusyRecovery, and leave zero sidecars or edits.
    {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("clean_wal.db");
        Connection::open(path.to_str().unwrap())
            .unwrap()
            .execute_batch(
                "PRAGMA journal_mode = WAL; CREATE TABLE t(x); INSERT INTO t VALUES (42);",
            )
            .unwrap();
        assert!(!wal_path(&path).exists() && !shm_path(&path).exists());
        let original = std::fs::read(&path).unwrap();

        let guard = SnapshotGuard::acquire(&path).unwrap();
        let barrier = Arc::new(Barrier::new(3));
        let (tx, rx) = mpsc::channel();
        let workers: Vec<_> = [1, 3]
            .into_iter()
            .map(|mode| {
                let path = path.clone();
                let barrier = Arc::clone(&barrier);
                let tx = tx.clone();
                std::thread::spawn(move || {
                    barrier.wait();
                    let p = path.to_str().unwrap();
                    let conn = if mode == 1 {
                        Connection::open_schema_only_with_wal_index_recovery(p)
                    } else {
                        compat::open_with_flags(
                            p,
                            compat::OpenFlags::SQLITE_OPEN_READ_ONLY
                                | compat::OpenFlags::SQLITE_OPEN_STRICT_READ_ONLY,
                        )
                    }
                    .unwrap();
                    let val = conn
                        .query_row("SELECT x FROM t")
                        .unwrap()
                        .get_typed::<i64>(0)
                        .unwrap();
                    conn.close().unwrap();
                    tx.send((mode, val)).unwrap();
                })
            })
            .collect();
        barrier.wait();
        assert!(matches!(
            rx.recv_timeout(Duration::from_millis(50)),
            Err(mpsc::RecvTimeoutError::Timeout)
        ));
        drop(guard);
        for _ in 0..2 {
            let (mode, val) = rx.recv_timeout(Duration::from_secs(5)).unwrap();
            assert_eq!(val, 42, "mode {mode} read wrong value");
        }
        for worker in workers {
            worker.join().unwrap();
        }
        assert!(!wal_path(&path).exists() && !shm_path(&path).exists());
        assert_eq!(std::fs::read(&path).unwrap(), original);
    }

    // 2. Clean 1-file WAL DB: all 4 modes waking together after SnapshotGuard
    //    drop must block until release; modes 0/2 succeed, modes 1/3 either
    //    succeed with 42 or fail closed with BusyRecovery (never other errors).
    {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("clean_wal_all4.db");
        Connection::open(path.to_str().unwrap())
            .unwrap()
            .execute_batch(
                "PRAGMA journal_mode = WAL; CREATE TABLE t(x); INSERT INTO t VALUES (42);",
            )
            .unwrap();
        let guard = SnapshotGuard::acquire(&path).unwrap();
        let barrier = Arc::new(Barrier::new(5));
        let (tx, rx) = mpsc::channel();
        let workers: Vec<_> = (0..4)
            .map(|mode| {
                let path = path.clone();
                let barrier = Arc::clone(&barrier);
                let tx = tx.clone();
                std::thread::spawn(move || {
                    barrier.wait();
                    let p = path.to_str().unwrap();
                    let res = match mode {
                        0 => Connection::open(p),
                        1 => Connection::open_schema_only_with_wal_index_recovery(p),
                        2 => Connection::open_in_place_readonly_for_pool(p),
                        _ => compat::open_with_flags(
                            p,
                            compat::OpenFlags::SQLITE_OPEN_READ_ONLY
                                | compat::OpenFlags::SQLITE_OPEN_STRICT_READ_ONLY,
                        ),
                    };
                    let outcome = res.map(|conn| {
                        let val = conn
                            .query_row("SELECT x FROM t")
                            .unwrap()
                            .get_typed::<i64>(0)
                            .unwrap();
                        conn.close().unwrap();
                        val
                    });
                    tx.send((mode, outcome)).unwrap();
                })
            })
            .collect();
        barrier.wait();
        assert!(matches!(
            rx.recv_timeout(Duration::from_millis(50)),
            Err(mpsc::RecvTimeoutError::Timeout)
        ));
        drop(guard);
        for _ in 0..4 {
            let (mode, outcome) = rx.recv_timeout(Duration::from_secs(5)).unwrap();
            match (mode, outcome) {
                (_, Ok(val)) => assert_eq!(val, 42, "mode {mode} read wrong value"),
                (1 | 3, Err(FrankenError::BusyRecovery)) => {}
                (_, Err(err)) => panic!("unexpected error on clean WAL mode {mode}: {err:?}"),
            }
        }
        for worker in workers {
            worker.join().unwrap();
        }
    }

    // 3. Coherent sidecar WAL DB held by an external process: all 4 modes
    //    (including Mode2Wal and RecoveryPlan::Snapshot) wake together after
    //    SnapshotGuard drop and every one succeeds with the WAL row (99).
    {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("live_sidecar_wal.db");
        let module = module_path!().split_once("::").unwrap().1;
        let mut child = Command::new(std::env::current_exe().unwrap())
            .arg("--exact")
            .arg(format!(
                "{module}::snapshot_wal_blocks_and_coordinates_concurrent_post_snapshot_wakeups"
            ))
            .arg("--nocapture")
            .env(CHILD_ENV, &path)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdout = std::io::BufReader::new(child.stdout.take().unwrap());
        let mut line = String::new();
        loop {
            line.clear();
            let n = stdout.read_line(&mut line).unwrap();
            assert!(n > 0, "child exited before WAL_SIDE_CARS_READY");
            if line.trim() == "WAL_SIDE_CARS_READY" {
                break;
            }
        }
        assert!(wal_path(&path).exists() && shm_path(&path).exists());

        let guard = SnapshotGuard::acquire(&path).unwrap();
        let barrier = Arc::new(Barrier::new(5));
        let (tx, rx) = mpsc::channel();
        let workers: Vec<_> = (0..4)
            .map(|mode| {
                let path = path.clone();
                let barrier = Arc::clone(&barrier);
                let tx = tx.clone();
                std::thread::spawn(move || {
                    barrier.wait();
                    let p = path.to_str().unwrap();
                    let conn = match mode {
                        0 => Connection::open(p),
                        1 => Connection::open_schema_only_with_wal_index_recovery(p),
                        2 => Connection::open_in_place_readonly_for_pool(p),
                        _ => compat::open_with_flags(
                            p,
                            compat::OpenFlags::SQLITE_OPEN_READ_ONLY
                                | compat::OpenFlags::SQLITE_OPEN_STRICT_READ_ONLY,
                        ),
                    }
                    .unwrap_or_else(|e| panic!("mode {mode} failed on sidecar WAL: {e:?}"));
                    let val = conn
                        .query_row("SELECT x FROM t")
                        .unwrap()
                        .get_typed::<i64>(0)
                        .unwrap();
                    conn.close().unwrap();
                    tx.send((mode, val)).unwrap();
                })
            })
            .collect();
        barrier.wait();
        assert!(matches!(
            rx.recv_timeout(Duration::from_millis(50)),
            Err(mpsc::RecvTimeoutError::Timeout)
        ));
        drop(guard);
        for _ in 0..4 {
            let (mode, val) = rx.recv_timeout(Duration::from_secs(5)).unwrap();
            assert_eq!(val, 99, "mode {mode} read wrong WAL value");
        }
        for worker in workers {
            worker.join().unwrap();
        }
        drop(child.stdin.take());
        assert!(child.wait().unwrap().success());
    }
}
