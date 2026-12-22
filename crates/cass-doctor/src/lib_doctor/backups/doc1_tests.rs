use super::*;
use cass_storage::franken_sync::{Connection as FrankenConnection, SqliteValue};
use serde_json::json;
use std::sync::mpsc;

fn collect_dir_blake3(root: &Path) -> BTreeMap<PathBuf, String> {
    fn walk(root: &Path, dir: &Path, out: &mut BTreeMap<PathBuf, String>) {
        for entry in std::fs::read_dir(dir).expect("read_dir") {
            let entry = entry.expect("dir entry");
            let path = entry.path();
            if entry.file_type().expect("file_type").is_dir() {
                walk(root, &path, out);
            } else {
                out.insert(
                    path.strip_prefix(root).expect("strip_prefix").to_path_buf(),
                    file_blake3_hex(&path).expect("file_blake3_hex"),
                );
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(root, root, &mut out);
    out
}

fn write_backup_manifest(data_dir: &Path, backup_id: &str, backup_db: &Path) -> (PathBuf, PathBuf) {
    let backup_dir = data_dir
        .join("doctor")
        .join("candidate-promotions")
        .join(backup_id)
        .join("backup");
    let mut artifacts = Vec::new();
    for (suffix, role) in [
        ("", "prior_live_archive_db_backup"),
        ("-wal", "prior_live_archive_wal_backup"),
        ("-shm", "prior_live_archive_shm_backup"),
    ] {
        let path = if suffix.is_empty() {
            backup_db.to_path_buf()
        } else {
            doctor_sqlite_sidecar_path(backup_db, suffix).expect("sidecar path")
        };
        if path.exists() {
            artifacts.push(json!({
                "artifact_kind": role,
                "backup_path": path,
                "checksum_blake3": file_blake3_hex(&path).expect("blake3"),
                "size_bytes": std::fs::metadata(&path).expect("metadata").len(),
            }));
        }
    }
    let manifest_path = backup_dir.join("manifest.json");
    let manifest = json!({
        "schema_version": 1,
        "manifest_kind": DOCTOR_BACKUP_MANIFEST_KIND,
        "promotion_id": backup_id,
        "backup_dir": backup_dir,
        "artifacts": artifacts,
    });
    std::fs::write(
        &manifest_path,
        serde_json::to_vec_pretty(&manifest).expect("serialize manifest"),
    )
    .expect("write manifest");
    (backup_dir, manifest_path)
}

fn seed_wal_db(db_path: &Path, with_wal_frames: bool) {
    if let Some(parent) = db_path.parent() {
        std::fs::create_dir_all(parent).expect("create_dir_all");
    }
    let conn = FrankenConnection::open(db_path.to_string_lossy()).expect("open");
    conn.query("PRAGMA journal_mode = WAL;").expect("wal mode");
    conn.execute("PRAGMA wal_autocheckpoint = 0;")
        .expect("disable autocheckpoint");
    conn.execute_batch(
        "CREATE TABLE items(id INTEGER PRIMARY KEY, body TEXT NOT NULL);
             INSERT INTO items VALUES (1, 'checkpointed');",
    )
    .expect("seed");
    conn.query("PRAGMA wal_checkpoint(TRUNCATE);")
        .expect("checkpoint truncate");
    if with_wal_frames {
        conn.execute_with_params(
            "INSERT INTO items VALUES (2, ?1);",
            &[SqliteValue::Text("wal-frame-row".into())],
        )
        .expect("insert wal row");
        conn.close_without_checkpoint()
            .expect("close_without_checkpoint");
    } else {
        conn.close().expect("clean close");
    }
}

#[test]
fn backup_verify_immutable_without_wal_frames_preserves_blake3_and_creates_no_sidecars() {
    for wal_bytes_kind in ["absent", "zero_byte", "header_only_32"] {
        let temp = tempfile::tempdir().expect("tempdir");
        let data_dir = temp.path().join("cass-data");
        let backup_id = format!("immutable_no_wal_{wal_bytes_kind}");
        let backup_dir = data_dir
            .join("doctor")
            .join("candidate-promotions")
            .join(&backup_id)
            .join("backup");
        let backup_db = backup_dir.join("live/agent_search.db");
        seed_wal_db(&backup_db, false);

        let backup_wal = doctor_sqlite_sidecar_path(&backup_db, "-wal").expect("wal path");
        let backup_shm = doctor_sqlite_sidecar_path(&backup_db, "-shm").expect("shm path");
        assert!(!backup_wal.exists());
        assert!(!backup_shm.exists());

        match wal_bytes_kind {
            "absent" => {}
            "zero_byte" => std::fs::write(&backup_wal, []).expect("write 0-byte wal"),
            "header_only_32" => {
                let mut wal_hdr = [0u8; 32];
                wal_hdr[0..4].copy_from_slice(&0x377f_0682u32.to_be_bytes());
                wal_hdr[4..8].copy_from_slice(&3_007_000u32.to_be_bytes());
                wal_hdr[8..12].copy_from_slice(&4096u32.to_be_bytes());
                std::fs::write(&backup_wal, wal_hdr).expect("write 32-byte wal");
            }
            _ => unreachable!(),
        }

        let (_, manifest_path) = write_backup_manifest(&data_dir, &backup_id, &backup_db);
        let before_hashes = collect_dir_blake3(&backup_dir);
        let record = doctor_backup_manifest_record_from_path(&data_dir, &manifest_path)
            .expect("load record");
        let verification = verify_doctor_backup_record(&data_dir, record);

        assert_eq!(
            verification.status, "verified",
            "{wal_bytes_kind}: {verification:#?}"
        );
        assert_eq!(verification.storage_probe_status, "passed");
        assert!(verification.restore_rehearsal_allowed);
        assert_eq!(
            collect_dir_blake3(&backup_dir),
            before_hashes,
            "immutable backup verification must not create -wal/-shm or alter BLAKE3 ({wal_bytes_kind})"
        );
        assert!(!backup_shm.exists());
        if wal_bytes_kind == "absent" {
            assert!(!backup_wal.exists());
        }

        let live_db = temp.path().join("live.db");
        seed_wal_db(&live_db, false);
        let (plan, _) = doctor_restore_plan_payload(
            &data_dir,
            &live_db,
            &backup_id,
            &verification,
            false,
            None,
        );
        let rehearsal = run_doctor_backup_restore_rehearsal(
            &data_dir,
            &live_db,
            &backup_id,
            &verification,
            &plan,
        );
        assert_eq!(
            rehearsal["status"], "passed",
            "{wal_bytes_kind}: {rehearsal:#}"
        );
        assert_eq!(rehearsal["storage_probe_status"], "passed");
        assert_eq!(collect_dir_blake3(&backup_dir), before_hashes);
    }
}

#[test]
fn backup_verify_with_wal_frames_and_coherent_shm_preserves_wal_and_shm_blake3() {
    let temp = tempfile::tempdir().expect("tempdir");
    let data_dir = temp.path().join("cass-data");
    let staging_db = temp.path().join("staging.db");

    let conn = FrankenConnection::open(staging_db.to_string_lossy()).expect("open");
    conn.query("PRAGMA journal_mode = WAL;").expect("wal");
    conn.execute("PRAGMA wal_autocheckpoint = 0;")
        .expect("no autockpt");
    conn.execute_batch(
        "CREATE TABLE items(id INTEGER PRIMARY KEY, body TEXT NOT NULL);
             INSERT INTO items VALUES (1, 'checkpointed');",
    )
    .expect("seed");
    conn.query("PRAGMA wal_checkpoint(TRUNCATE);")
        .expect("truncate");
    conn.execute("INSERT INTO items VALUES (2, 'uncheckpointed-wal-frame');")
        .expect("insert");

    let backup_id = "wal_with_coherent_shm";
    let backup_dir = data_dir
        .join("doctor")
        .join("candidate-promotions")
        .join(backup_id)
        .join("backup");
    let backup_db = backup_dir.join("live/agent_search.db");
    std::fs::create_dir_all(backup_db.parent().expect("parent")).expect("mkdir");
    std::fs::copy(&staging_db, &backup_db).expect("copy db");
    let staging_wal = doctor_sqlite_sidecar_path(&staging_db, "-wal").expect("staging wal");
    let staging_shm = doctor_sqlite_sidecar_path(&staging_db, "-shm").expect("staging shm");
    let backup_wal = doctor_sqlite_sidecar_path(&backup_db, "-wal").expect("backup wal");
    let backup_shm = doctor_sqlite_sidecar_path(&backup_db, "-shm").expect("backup shm");
    assert!(std::fs::metadata(&staging_wal).expect("wal meta").len() > 32);
    assert!(staging_shm.exists());
    std::fs::copy(&staging_wal, &backup_wal).expect("copy wal");
    std::fs::copy(&staging_shm, &backup_shm).expect("copy shm");
    conn.close_without_checkpoint().expect("close staging");

    let (_, manifest_path) = write_backup_manifest(&data_dir, backup_id, &backup_db);
    let before_hashes = collect_dir_blake3(&backup_dir);
    let record =
        doctor_backup_manifest_record_from_path(&data_dir, &manifest_path).expect("record");
    let verification = verify_doctor_backup_record(&data_dir, record);

    assert_eq!(verification.status, "verified", "{verification:#?}");
    assert_eq!(verification.storage_probe_status, "passed");
    assert_eq!(
        collect_dir_blake3(&backup_dir),
        before_hashes,
        "WAL-backed backup verification must preserve DB, WAL, and SHM BLAKE3"
    );
}

#[test]
fn concurrent_writer_read_uses_wal_path_while_backup_stays_immutable() {
    let temp = tempfile::tempdir().expect("tempdir");
    let data_dir = temp.path().join("cass-data");
    let live_db = temp.path().join("live_concurrent.db");
    seed_wal_db(&live_db, false);

    // Capture a clean single-file backup before starting the concurrent writer.
    let backup_id = "immutable_during_concurrent_writer";
    let backup_dir = data_dir
        .join("doctor")
        .join("candidate-promotions")
        .join(backup_id)
        .join("backup");
    let backup_db = backup_dir.join("live/agent_search.db");
    std::fs::create_dir_all(backup_db.parent().expect("parent")).expect("mkdir");
    std::fs::copy(&live_db, &backup_db).expect("copy backup db");
    let (_, manifest_path) = write_backup_manifest(&data_dir, backup_id, &backup_db);
    let backup_before = collect_dir_blake3(&backup_dir);

    let (writer_committed_tx, writer_committed_rx) = mpsc::channel::<()>();
    let (allow_second_write_tx, allow_second_write_rx) = mpsc::channel::<()>();
    let (second_committed_tx, second_committed_rx) = mpsc::channel::<()>();
    let (finish_writer_tx, finish_writer_rx) = mpsc::channel::<()>();

    let writer_db_path = live_db.clone();
    let writer_thread = std::thread::spawn(move || {
        let writer =
            FrankenConnection::open(writer_db_path.to_string_lossy()).expect("writer open");
        writer
            .execute("PRAGMA wal_autocheckpoint = 0;")
            .expect("disable autocheckpoint");
        writer
            .execute("PRAGMA busy_timeout = 5000;")
            .expect("busy_timeout");
        writer
            .execute("INSERT INTO items VALUES (2, 'concurrent-writer-1');")
            .expect("writer insert 1");
        writer_committed_tx.send(()).expect("signal commit 1");

        allow_second_write_rx.recv().expect("wait second write");
        writer
            .execute("INSERT INTO items VALUES (3, 'concurrent-writer-2');")
            .expect("writer insert 2");
        second_committed_tx.send(()).expect("signal commit 2");

        finish_writer_rx.recv().expect("wait finish");
        writer
            .close_without_checkpoint()
            .expect("writer close without checkpoint");
    });

    writer_committed_rx
        .recv_timeout(Duration::from_secs(10))
        .expect("writer commit 1");

    // Live database with concurrent writer: must NOT use `?immutable=1`;
    // `open_schema_only_with_wal_index_recovery` reads WAL snapshot consistently
    // and closes via `SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE` without truncating `-wal`.
    let mut reader1 =
        FrankenConnection::open_schema_only_with_wal_index_recovery(live_db.to_string_lossy())
            .expect("live WAL read-only open");
    reader1.execute("BEGIN DEFERRED;").expect("begin snapshot");
    let rows_before: Vec<(i64, String)> = reader1
        .query("SELECT id, body FROM items ORDER BY id;")
        .expect("query snapshot 1")
        .into_iter()
        .map(|r| (r.get_typed(0).expect("id"), r.get_typed(1).expect("body")))
        .collect();
    assert_eq!(
        rows_before,
        vec![
            (1, "checkpointed".to_string()),
            (2, "concurrent-writer-1".to_string()),
        ]
    );

    allow_second_write_tx.send(()).expect("allow second write");
    second_committed_rx
        .recv_timeout(Duration::from_secs(10))
        .expect("writer commit 2");

    // Snapshot isolation: held transaction on reader1 still sees only rows 1..=2.
    let rows_still_isolated: Vec<(i64, String)> = reader1
        .query("SELECT id, body FROM items ORDER BY id;")
        .expect("query snapshot isolated")
        .into_iter()
        .map(|r| (r.get_typed(0).expect("id"), r.get_typed(1).expect("body")))
        .collect();
    assert_eq!(rows_still_isolated, rows_before);
    reader1
        .close_without_checkpoint_in_place()
        .expect("close reader1 without checkpoint");

    // A new WAL-aware read-only connection sees commit 2 immediately.
    let mut reader2 =
        FrankenConnection::open_schema_only_with_wal_index_recovery(live_db.to_string_lossy())
            .expect("live WAL read-only open 2");
    let rows_after: Vec<(i64, String)> = reader2
        .query("SELECT id, body FROM items ORDER BY id;")
        .expect("query after commit 2")
        .into_iter()
        .map(|r| (r.get_typed(0).expect("id"), r.get_typed(1).expect("body")))
        .collect();
    assert_eq!(
        rows_after,
        vec![
            (1, "checkpointed".to_string()),
            (2, "concurrent-writer-1".to_string()),
            (3, "concurrent-writer-2".to_string()),
        ]
    );
    reader2
        .close_without_checkpoint_in_place()
        .expect("close reader2 without checkpoint");

    // Verify the boundary: opening the live WAL DB with `?immutable=1` ignores `-wal`
    // (sees only row 1), confirming `?immutable=1` must never be used on live DBs.
    let live_immutable_uri = sqlite_readonly_immutable_uri(&live_db).expect("immutable uri");
    let mut live_imm = open_franken_with_flags(
        &live_immutable_uri,
        FrankenOpenFlags::SQLITE_OPEN_READ_ONLY | FrankenOpenFlags::SQLITE_OPEN_URI,
    )
    .expect("open immutable probe");
    let rows_imm: Vec<(i64, String)> = live_imm
        .query("SELECT id, body FROM items ORDER BY id;")
        .expect("query immutable")
        .into_iter()
        .map(|r| (r.get_typed(0).expect("id"), r.get_typed(1).expect("body")))
        .collect();
    live_imm.close_in_place().expect("close immutable");
    assert_eq!(rows_imm, vec![(1, "checkpointed".to_string())]);

    // Meanwhile, verifying the immutable backup in `backup_dir` passes without
    // creating sidecars or changing BLAKE3 while the concurrent live writer is open.
    let record =
        doctor_backup_manifest_record_from_path(&data_dir, &manifest_path).expect("record");
    let verification = verify_doctor_backup_record(&data_dir, record);
    assert_eq!(verification.status, "verified", "{verification:#?}");
    assert_eq!(verification.storage_probe_status, "passed");
    assert_eq!(collect_dir_blake3(&backup_dir), backup_before);

    finish_writer_tx.send(()).expect("finish writer");
    writer_thread.join().expect("join writer thread");
}
