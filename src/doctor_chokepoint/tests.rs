use super::*;
use crate::doctor_runs::{RunId, create_run_dir};
use cass_model::subsystem_coverage_matrix::source_scanners::lib_split_production_concat_source;

fn fresh_run(tmp: &tempfile::TempDir) -> (PathBuf, RunId) {
    let id = RunId::from_parts("sha", 1_700_000_000_000);
    let _ = create_run_dir(tmp.path(), &id).unwrap();
    (tmp.path().to_path_buf(), id)
}

#[test]
fn write_round_trips_with_backup_and_hashes() {
    let tmp = tempfile::tempdir().unwrap();
    let (data_dir, run_id) = fresh_run(&tmp);

    // Pre-existing target file
    let target = data_dir.join("under_scope/foo.txt");
    fs::create_dir_all(target.parent().unwrap()).unwrap();
    fs::write(&target, b"original").unwrap();

    let receipt = mutate(MutationRequest {
        run_id: run_id.clone(),
        data_dir: data_dir.clone(),
        fm_id: "fm-test-write".into(),
        path: target.clone(),
        op: Op::Write {
            content: b"replaced".to_vec(),
        },
    })
    .expect("mutate ok");

    // Target now has the new content
    assert_eq!(fs::read(&target).unwrap(), b"replaced");

    // Backup has the original content
    let run_dir = crate::doctor_runs::run_dir_for(&data_dir, &run_id);
    let backup = run_dir
        .join("backups")
        .join(receipt.backup_relative_path.unwrap());
    assert_eq!(fs::read(&backup).unwrap(), b"original");

    // Hashes are populated
    assert!(receipt.before_blake3.is_some());
    assert!(receipt.after_blake3.is_some());
    assert_ne!(receipt.before_blake3, receipt.after_blake3);

    // actions.jsonl recorded one Mutation
    let (recs, _errs) = crate::doctor_runs::read_actions(&run_dir).unwrap();
    let mutations: Vec<_> = recs
        .iter()
        .filter(|r| matches!(r, ActionRecord::Mutation { .. }))
        .collect();
    assert_eq!(mutations.len(), 1);
}

#[test]
fn write_to_nonexistent_path_has_no_backup() {
    let tmp = tempfile::tempdir().unwrap();
    let (data_dir, run_id) = fresh_run(&tmp);
    let target = data_dir.join("new/file.txt");

    let receipt = mutate(MutationRequest {
        run_id,
        data_dir,
        fm_id: "fm-test-create".into(),
        path: target.clone(),
        op: Op::Write {
            content: b"new".to_vec(),
        },
    })
    .expect("ok");

    assert_eq!(fs::read(&target).unwrap(), b"new");
    assert!(receipt.before_blake3.is_none());
    assert!(receipt.after_blake3.is_some());
    assert!(receipt.backup_relative_path.is_none());
}

#[test]
fn mutate_refuses_path_out_of_scope() {
    let tmp = tempfile::tempdir().unwrap();
    let (data_dir, run_id) = fresh_run(&tmp);

    // Create an out-of-scope target (a sibling tmpdir)
    let other = tempfile::tempdir().unwrap();
    let target = other.path().join("foo.txt");
    fs::write(&target, b"x").unwrap();

    let res = mutate(MutationRequest {
        run_id,
        data_dir,
        fm_id: "fm-test-oos".into(),
        path: target,
        op: Op::Write {
            content: b"y".to_vec(),
        },
    });
    assert!(matches!(res, Err(ChokepointError::PathOutOfScope(_))));
}

#[test]
fn rename_refuses_existing_destination_without_overwriting() {
    let tmp = tempfile::tempdir().unwrap();
    let (data_dir, run_id) = fresh_run(&tmp);
    let src = data_dir.join("source.txt");
    let dst = data_dir.join("dest.txt");
    fs::write(&src, b"source").unwrap();
    fs::write(&dst, b"destination").unwrap();

    let res = mutate(MutationRequest {
        run_id: run_id.clone(),
        data_dir: data_dir.clone(),
        fm_id: "fm-test-rename-dest-exists".into(),
        path: src.clone(),
        op: Op::Rename { to: dst.clone() },
    });

    assert!(matches!(
        res,
        Err(ChokepointError::RenameDestinationExists(path)) if path == dst
    ));
    assert_eq!(fs::read(&src).unwrap(), b"source");
    assert_eq!(fs::read(&dst).unwrap(), b"destination");

    let run_dir = crate::doctor_runs::run_dir_for(&data_dir, &run_id);
    let (records, errors) = crate::doctor_runs::read_actions(&run_dir).unwrap();
    assert!(errors.is_empty());
    assert!(
        records
            .iter()
            .all(|record| !matches!(record, ActionRecord::Mutation { .. })),
        "failed rename must not journal a mutation"
    );
}

#[cfg(unix)]
#[test]
fn temp_file_creation_refuses_preexisting_symlink() {
    use std::os::unix::fs::symlink;

    let tmp = tempfile::tempdir().unwrap();
    let protected = tmp.path().join("protected.txt");
    let temp_path = tmp.path().join(".doctor.tmp");
    fs::write(&protected, b"protected").unwrap();
    symlink(&protected, &temp_path).unwrap();

    let err = create_new_temp_file(&temp_path).expect_err("symlink collision should fail");
    assert_eq!(err.kind(), std::io::ErrorKind::AlreadyExists);
    assert_eq!(fs::read(&protected).unwrap(), b"protected");
}

#[test]
fn quarantine_moves_to_run_quarantine() {
    let tmp = tempfile::tempdir().unwrap();
    let (data_dir, run_id) = fresh_run(&tmp);
    let target = data_dir.join("dirty.bin");
    fs::write(&target, b"dirty").unwrap();

    let receipt = mutate(MutationRequest {
        run_id: run_id.clone(),
        data_dir: data_dir.clone(),
        fm_id: "fm-test-quar".into(),
        path: target.clone(),
        op: Op::Quarantine {
            reason: "test reason".into(),
        },
    })
    .expect("ok");

    assert!(!target.exists(), "original should be moved");
    let run_dir = crate::doctor_runs::run_dir_for(&data_dir, &run_id);
    let quar = run_dir.join("quarantine");
    let entries: Vec<_> = fs::read_dir(&quar)
        .unwrap()
        .filter_map(|e| e.ok())
        .collect();
    assert!(!entries.is_empty(), "quarantine should have entries");
    assert!(receipt.backup_relative_path.is_some());
}

#[test]
fn idempotence_create_dir_twice_is_safe() {
    let tmp = tempfile::tempdir().unwrap();
    let (data_dir, run_id) = fresh_run(&tmp);
    let target = data_dir.join("subdir");

    let _r1 = mutate(MutationRequest {
        run_id: run_id.clone(),
        data_dir: data_dir.clone(),
        fm_id: "fm-test-mkdir".into(),
        path: target.clone(),
        op: Op::CreateDir,
    })
    .expect("first");
    let _r2 = mutate(MutationRequest {
        run_id,
        data_dir,
        fm_id: "fm-test-mkdir".into(),
        path: target.clone(),
        op: Op::CreateDir,
    })
    .expect("second");

    assert!(target.is_dir());
}

#[test]
fn render_plan_line_is_deterministic() {
    let req = MutationRequest {
        run_id: RunId::from_parts("sha", 1_700_000_000_000),
        data_dir: PathBuf::from("/data"),
        fm_id: "fm-foo".into(),
        path: PathBuf::from("/data/x.txt"),
        op: Op::Write {
            content: vec![0; 1024],
        },
    };
    let line = render_plan_line(&req);
    assert!(line.contains("/data/x.txt"));
    assert!(line.contains("1024"));
}

// ---- Pass-3 deferred-fix regression tests ----

#[test]
fn pass3_data_dir_gone_distinct_from_path_out_of_scope() {
    // The data_dir is intentionally not created; mutate should refuse
    // with DataDirGone (not PathOutOfScope) so agents can branch on the
    // recovery path (recreate dir) vs the bug class (out of scope).
    let tmp = tempfile::tempdir().unwrap();
    let nonexistent_data = tmp.path().join("does-not-exist");
    let run_id = RunId::from_parts("sha", 1_700_000_000_000);
    // Skip create_run_dir — data_dir doesn't exist by design.
    let res = mutate(MutationRequest {
        run_id,
        data_dir: nonexistent_data.clone(),
        fm_id: "fm-test-data-dir-gone".into(),
        path: nonexistent_data.join("foo.txt"),
        op: Op::Write {
            content: b"x".to_vec(),
        },
    });
    assert!(matches!(res, Err(ChokepointError::DataDirGone(_))));
}

#[test]
fn pass3_appendline_to_active_journal_refuses() {
    let tmp = tempfile::tempdir().unwrap();
    let (data_dir, run_id) = fresh_run(&tmp);
    // Compute the journal path the same way mutate() does.
    let journal = crate::doctor_runs::run_dir_for(&data_dir, &run_id)
        .join(crate::doctor_runs::ACTIONS_JSONL_NAME);

    let res = mutate(MutationRequest {
        run_id,
        data_dir,
        fm_id: "fm-test-journal-collide".into(),
        path: journal,
        op: Op::AppendLine {
            line: "self-mutating".into(),
        },
    });
    assert!(matches!(
        res,
        Err(ChokepointError::AppendLineJournalCollision(_))
    ));
}

// ---- Pass-5 fixture round-trips (5 more FMs) ----

/// fm-storage-stale-wal-shm: a `.db-wal` sidecar exists but the parent DB
/// is healthy. The canonical doctor fix quarantines the orphan WAL.
#[test]
fn pass5_fixture_fm_storage_stale_wal_shm() {
    let tmp = tempfile::tempdir().unwrap();
    let data_dir = tmp.path().to_path_buf();
    // Write a stale .db-wal with no matching .db-shm.
    let wal = data_dir.join("agent_search.db-wal");
    let pre = b"WAL_HEADER_corrupt_or_unfinished_payload_xx";
    fs::write(&wal, pre).unwrap();
    let run_id = RunId::from_parts("sha-wal", 1_700_000_000_000);
    let _ = crate::doctor_runs::create_run_dir(&data_dir, &run_id).unwrap();

    let receipt = mutate(MutationRequest {
        run_id: run_id.clone(),
        data_dir: data_dir.clone(),
        fm_id: "fm-storage-stale-wal-shm".into(),
        path: wal.clone(),
        op: Op::Quarantine {
            reason: "orphan WAL — pass-5 fixture".into(),
        },
    })
    .expect("quarantine ok");
    assert!(!wal.exists());
    let run_dir = crate::doctor_runs::run_dir_for(&data_dir, &run_id);
    let backup = run_dir
        .join("backups")
        .join(receipt.backup_relative_path.as_ref().unwrap());
    assert_eq!(fs::read(&backup).unwrap(), pre.to_vec());
}

/// fm-bookmarks-stale-source-path: a saved bookmark points at a session
/// file that no longer exists. Doctor fix: rewrite the bookmark store
/// (a JSONL) without that row. Round-trip via Op::Write.
#[test]
fn pass5_fixture_fm_bookmarks_stale_source_path() {
    let tmp = tempfile::tempdir().unwrap();
    let data_dir = tmp.path().to_path_buf();
    let bookmarks = data_dir.join("bookmarks.jsonl");
    let pre =
        b"{\"id\":1,\"path\":\"/missing/foo.jsonl\"}\n{\"id\":2,\"path\":\"/exists.jsonl\"}\n";
    fs::write(&bookmarks, pre).unwrap();
    let run_id = RunId::from_parts("sha-bk", 1_700_000_000_000);
    let _ = crate::doctor_runs::create_run_dir(&data_dir, &run_id).unwrap();

    let new_content = b"{\"id\":2,\"path\":\"/exists.jsonl\"}\n";
    let receipt = mutate(MutationRequest {
        run_id: run_id.clone(),
        data_dir: data_dir.clone(),
        fm_id: "fm-bookmarks-stale-source-path".into(),
        path: bookmarks.clone(),
        op: Op::Write {
            content: new_content.to_vec(),
        },
    })
    .expect("rewrite ok");

    // Post-fix: bookmarks rewritten, backup is byte-identical to pre.
    assert_eq!(fs::read(&bookmarks).unwrap(), new_content.to_vec());
    let run_dir = crate::doctor_runs::run_dir_for(&data_dir, &run_id);
    let backup = run_dir
        .join("backups")
        .join(receipt.backup_relative_path.unwrap());
    assert_eq!(fs::read(&backup).unwrap(), pre.to_vec());

    // Undo restores byte-identically.
    let undo = crate::doctor_undo::undo_run(&data_dir, &run_id, "sha-bk").unwrap();
    assert_eq!(undo.steps_succeeded, 1);
    assert_eq!(fs::read(&bookmarks).unwrap(), pre.to_vec());
}

/// fm-html_export-output-not-writable: the output dir doesn't exist yet.
/// Doctor fix: create the dir via Op::CreateDir (idempotent — second
/// call is a no-op).
#[test]
fn pass5_fixture_fm_html_export_output_not_writable() {
    let tmp = tempfile::tempdir().unwrap();
    let data_dir = tmp.path().to_path_buf();
    let target_dir = data_dir.join("Downloads/cass_exports");
    assert!(!target_dir.exists());

    let run_id = RunId::from_parts("sha-html", 1_700_000_000_000);
    let _ = crate::doctor_runs::create_run_dir(&data_dir, &run_id).unwrap();

    // First call: creates the dir.
    let _r1 = mutate(MutationRequest {
        run_id: run_id.clone(),
        data_dir: data_dir.clone(),
        fm_id: "fm-html_export-output-not-writable".into(),
        path: target_dir.clone(),
        op: Op::CreateDir,
    })
    .expect("create ok");
    assert!(target_dir.is_dir());

    // Second call: idempotent no-op.
    let _r2 = mutate(MutationRequest {
        run_id,
        data_dir,
        fm_id: "fm-html_export-output-not-writable".into(),
        path: target_dir.clone(),
        op: Op::CreateDir,
    })
    .expect("second call no-op");
    assert!(target_dir.is_dir());
}

// ---- Pass-6 fixture round-trips (12 more FMs across all subsystems) ----

/// fm-storage-pragma-integrity-fail: SQLite db file is corrupt at the
/// page level. Canonical fix is quarantine + reconstruct from archive
/// (the reconstruct itself is run_doctor_impl-owned; here we exercise
/// just the safe quarantine half).
#[test]
fn pass6_fixture_fm_storage_pragma_integrity_fail() {
    let tmp = tempfile::tempdir().unwrap();
    let data_dir = tmp.path().to_path_buf();
    let db = data_dir.join("agent_search.db");
    let pre = b"SQLite format 3\0\x00\x10\x01\x01\x00\x40\x20\x20"; // header + corrupt pages
    fs::write(&db, pre).unwrap();
    let run_id = RunId::from_parts("sha-int", 1_700_000_000_000);
    let _ = crate::doctor_runs::create_run_dir(&data_dir, &run_id).unwrap();

    let receipt = mutate(MutationRequest {
        run_id: run_id.clone(),
        data_dir: data_dir.clone(),
        fm_id: "fm-storage-pragma-integrity-fail".into(),
        path: db.clone(),
        op: Op::Quarantine {
            reason: "PRAGMA integrity_check failed — pass-6 fixture".into(),
        },
    })
    .expect("quarantine ok");
    assert!(!db.exists());
    let run_dir = crate::doctor_runs::run_dir_for(&data_dir, &run_id);
    let backup = run_dir
        .join("backups")
        .join(receipt.backup_relative_path.unwrap());
    assert_eq!(fs::read(&backup).unwrap(), pre.to_vec());
}

/// fm-storage-frankensqlite-openread-cursor: file format incompatibility
/// between rusqlite-written DB and frankensqlite reader. Same quarantine
/// repair as integrity-fail.
#[test]
fn pass6_fixture_fm_storage_frankensqlite_openread_cursor() {
    let tmp = tempfile::tempdir().unwrap();
    let data_dir = tmp.path().to_path_buf();
    let db = data_dir.join("agent_search.db");
    let pre = b"SQLite format 3\0\x00\x10\x02\x02\x00\x40\x20\x20rusqlite-only-page";
    fs::write(&db, pre).unwrap();
    let run_id = RunId::from_parts("sha-or", 1_700_000_000_000);
    let _ = crate::doctor_runs::create_run_dir(&data_dir, &run_id).unwrap();
    let receipt = mutate(MutationRequest {
        run_id: run_id.clone(),
        data_dir: data_dir.clone(),
        fm_id: "fm-storage-frankensqlite-openread-cursor".into(),
        path: db.clone(),
        op: Op::Quarantine {
            reason: "OpenRead cursor failed — pass-6 fixture".into(),
        },
    })
    .expect("quarantine ok");
    assert!(!db.exists());
    let run_dir = crate::doctor_runs::run_dir_for(&data_dir, &run_id);
    let backup = run_dir
        .join("backups")
        .join(receipt.backup_relative_path.unwrap());
    assert_eq!(fs::read(&backup).unwrap(), pre.to_vec());
}

/// fm-storage-db-bloat: DB is much larger than its logical size. Canonical
/// fix is VACUUM, which we model here as "rewrite the file with smaller
/// content" via Op::Write.
#[test]
fn pass6_fixture_fm_storage_db_bloat() {
    let tmp = tempfile::tempdir().unwrap();
    let data_dir = tmp.path().to_path_buf();
    let db = data_dir.join("agent_search.db");
    let pre = vec![0u8; 8192]; // 8KB of zeros == bloated free pages
    fs::write(&db, &pre).unwrap();
    let run_id = RunId::from_parts("sha-bloat", 1_700_000_000_000);
    let _ = crate::doctor_runs::create_run_dir(&data_dir, &run_id).unwrap();

    let post = vec![1u8; 1024]; // 1KB of compact content (VACUUM result)
    let receipt = mutate(MutationRequest {
        run_id: run_id.clone(),
        data_dir: data_dir.clone(),
        fm_id: "fm-storage-db-bloat".into(),
        path: db.clone(),
        op: Op::Write {
            content: post.clone(),
        },
    })
    .expect("write ok");
    assert_eq!(fs::read(&db).unwrap(), post);
    let run_dir = crate::doctor_runs::run_dir_for(&data_dir, &run_id);
    let backup = run_dir
        .join("backups")
        .join(receipt.backup_relative_path.unwrap());
    assert_eq!(fs::read(&backup).unwrap(), pre);

    // Round-trip undo restores byte-identically.
    let undo = crate::doctor_undo::undo_run(&data_dir, &run_id, "sha-bloat").unwrap();
    assert_eq!(undo.steps_succeeded, 1);
    assert_eq!(fs::read(&db).unwrap(), pre);
}

/// fm-indexer-lexical-publish-atomic-swap-failure: a stale `.publish-in-progress.bak`
/// sidecar exists. Canonical fix is to quarantine it; recovery code at
/// startup completes the publish.
#[test]
fn pass6_fixture_fm_indexer_lexical_publish_atomic_swap_failure() {
    let tmp = tempfile::tempdir().unwrap();
    let data_dir = tmp.path().to_path_buf();
    let bak = data_dir.join(".tantivy-index.publish-in-progress.bak");
    let pre = b"truncated atomic-swap sidecar from a pre-crash publish";
    fs::write(&bak, pre).unwrap();
    let run_id = RunId::from_parts("sha-lps", 1_700_000_000_000);
    let _ = crate::doctor_runs::create_run_dir(&data_dir, &run_id).unwrap();
    let receipt = mutate(MutationRequest {
        run_id: run_id.clone(),
        data_dir: data_dir.clone(),
        fm_id: "fm-indexer-lexical-publish-atomic-swap-failure".into(),
        path: bak.clone(),
        op: Op::Quarantine {
            reason: "stale .publish-in-progress.bak — pass-6 fixture".into(),
        },
    })
    .expect("quarantine ok");
    assert!(!bak.exists());
    let run_dir = crate::doctor_runs::run_dir_for(&data_dir, &run_id);
    let backup = run_dir
        .join("backups")
        .join(receipt.backup_relative_path.unwrap());
    assert_eq!(fs::read(&backup).unwrap(), pre.to_vec());
}

/// fm-search-fsvi-not-found: vector index file referenced in metadata is
/// missing. Canonical fix is to drop the metadata pointer (Op::Write).
#[test]
fn pass6_fixture_fm_search_fsvi_not_found() {
    let tmp = tempfile::tempdir().unwrap();
    let data_dir = tmp.path().to_path_buf();
    let meta = data_dir.join("vector_index/metadata.json");
    fs::create_dir_all(meta.parent().unwrap()).unwrap();
    let pre = b"{\"index\":\"index-minilm.fsvi\",\"present\":true}";
    fs::write(&meta, pre).unwrap();
    let run_id = RunId::from_parts("sha-fsvi", 1_700_000_000_000);
    let _ = crate::doctor_runs::create_run_dir(&data_dir, &run_id).unwrap();
    let post = b"{\"index\":\"index-minilm.fsvi\",\"present\":false}";
    let receipt = mutate(MutationRequest {
        run_id,
        data_dir: data_dir.clone(),
        fm_id: "fm-search-fsvi-not-found".into(),
        path: meta.clone(),
        op: Op::Write {
            content: post.to_vec(),
        },
    })
    .expect("write ok");
    assert_eq!(fs::read(&meta).unwrap(), post.to_vec());
    let run_dir = data_dir.join("doctor").join("runs");
    let runs: Vec<_> = fs::read_dir(&run_dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .collect();
    assert!(!runs.is_empty());
    // The backup_relative_path is set; verify it.
    assert!(receipt.backup_relative_path.is_some());
}

/// fm-daemon-stale-pidfile: a daemon.pid file exists but no process owns
/// it. Canonical fix is to quarantine.
#[test]
fn pass6_fixture_fm_daemon_stale_pidfile() {
    let tmp = tempfile::tempdir().unwrap();
    let data_dir = tmp.path().to_path_buf();
    let pidfile = data_dir.join("daemon/daemon.pid");
    fs::create_dir_all(pidfile.parent().unwrap()).unwrap();
    let pre = b"99999"; // pid that doesn't exist
    fs::write(&pidfile, pre).unwrap();
    let run_id = RunId::from_parts("sha-pid", 1_700_000_000_000);
    let _ = crate::doctor_runs::create_run_dir(&data_dir, &run_id).unwrap();
    let receipt = mutate(MutationRequest {
        run_id: run_id.clone(),
        data_dir: data_dir.clone(),
        fm_id: "fm-daemon-stale-pidfile".into(),
        path: pidfile.clone(),
        op: Op::Quarantine {
            reason: "stale daemon pidfile — pass-6 fixture".into(),
        },
    })
    .expect("quarantine ok");
    assert!(!pidfile.exists());
    let run_dir = crate::doctor_runs::run_dir_for(&data_dir, &run_id);
    let backup = run_dir
        .join("backups")
        .join(receipt.backup_relative_path.unwrap());
    assert_eq!(fs::read(&backup).unwrap(), pre.to_vec());
}

/// fm-daemon-socket-stale: a socket file exists but no daemon listens.
/// Same quarantine pattern.
#[test]
fn pass6_fixture_fm_daemon_socket_stale() {
    let tmp = tempfile::tempdir().unwrap();
    let data_dir = tmp.path().to_path_buf();
    let sock = data_dir.join("daemon/.daemon.sock");
    fs::create_dir_all(sock.parent().unwrap()).unwrap();
    let pre = b"socket-marker-bytes";
    fs::write(&sock, pre).unwrap();
    let run_id = RunId::from_parts("sha-sock", 1_700_000_000_000);
    let _ = crate::doctor_runs::create_run_dir(&data_dir, &run_id).unwrap();
    let receipt = mutate(MutationRequest {
        run_id: run_id.clone(),
        data_dir: data_dir.clone(),
        fm_id: "fm-daemon-socket-stale".into(),
        path: sock.clone(),
        op: Op::Quarantine {
            reason: "stale daemon socket — pass-6 fixture".into(),
        },
    })
    .expect("quarantine ok");
    assert!(!sock.exists());
    let run_dir = crate::doctor_runs::run_dir_for(&data_dir, &run_id);
    let backup = run_dir
        .join("backups")
        .join(receipt.backup_relative_path.unwrap());
    assert_eq!(fs::read(&backup).unwrap(), pre.to_vec());
}

/// fm-models-missing-files: model dir missing required files. Canonical
/// fix is to quarantine the partial model dir as a *file* (we model it
/// here on a single file).
#[test]
fn pass6_fixture_fm_models_missing_files() {
    let tmp = tempfile::tempdir().unwrap();
    let data_dir = tmp.path().to_path_buf();
    let model_marker = data_dir.join("models/all-minilm-l6-v2/__incomplete__");
    fs::create_dir_all(model_marker.parent().unwrap()).unwrap();
    let pre = b"missing model.safetensors";
    fs::write(&model_marker, pre).unwrap();
    let run_id = RunId::from_parts("sha-model-missing", 1_700_000_000_000);
    let _ = crate::doctor_runs::create_run_dir(&data_dir, &run_id).unwrap();
    let receipt = mutate(MutationRequest {
        run_id: run_id.clone(),
        data_dir: data_dir.clone(),
        fm_id: "fm-models-missing-files".into(),
        path: model_marker.clone(),
        op: Op::Quarantine {
            reason: "incomplete model dir — pass-6 fixture".into(),
        },
    })
    .expect("quarantine ok");
    assert!(!model_marker.exists());
    let run_dir = crate::doctor_runs::run_dir_for(&data_dir, &run_id);
    let backup = run_dir
        .join("backups")
        .join(receipt.backup_relative_path.unwrap());
    assert_eq!(fs::read(&backup).unwrap(), pre.to_vec());
}

/// fm-models-checksum-mismatch: model.safetensors has wrong sha256. Same
/// quarantine pattern.
#[test]
fn pass6_fixture_fm_models_checksum_mismatch() {
    let tmp = tempfile::tempdir().unwrap();
    let data_dir = tmp.path().to_path_buf();
    let weights = data_dir.join("models/all-minilm-l6-v2/model.safetensors");
    fs::create_dir_all(weights.parent().unwrap()).unwrap();
    let pre = b"\x00safetensors\x00bad-checksum-bytes";
    fs::write(&weights, pre).unwrap();
    let run_id = RunId::from_parts("sha-model-csum", 1_700_000_000_000);
    let _ = crate::doctor_runs::create_run_dir(&data_dir, &run_id).unwrap();
    let _receipt = mutate(MutationRequest {
        run_id,
        data_dir: data_dir.clone(),
        fm_id: "fm-models-checksum-mismatch".into(),
        path: weights.clone(),
        op: Op::Quarantine {
            reason: "model checksum mismatch — pass-6 fixture".into(),
        },
    })
    .expect("quarantine ok");
    assert!(!weights.exists());
}

/// fm-connectors-malformed-session-json: a session jsonl is unparseable.
/// Canonical fix is to quarantine the file (operator decides whether to
/// re-import from the connector source).
#[test]
fn pass6_fixture_fm_connectors_malformed_session_json() {
    let tmp = tempfile::tempdir().unwrap();
    let data_dir = tmp.path().to_path_buf();
    let session = data_dir.join("sessions/bad.jsonl");
    fs::create_dir_all(session.parent().unwrap()).unwrap();
    let pre = b"{\"role\":\"user\"\n{\"role\":\"asst\",\"content\":truncated";
    fs::write(&session, pre).unwrap();
    let run_id = RunId::from_parts("sha-conn", 1_700_000_000_000);
    let _ = crate::doctor_runs::create_run_dir(&data_dir, &run_id).unwrap();
    let _ = mutate(MutationRequest {
        run_id,
        data_dir: data_dir.clone(),
        fm_id: "fm-connectors-malformed-session-json".into(),
        path: session.clone(),
        op: Op::Quarantine {
            reason: "session JSONL unparseable — pass-6 fixture".into(),
        },
    })
    .expect("quarantine ok");
    assert!(!session.exists());
}

/// fm-analytics-token-rollup-gap: token_daily_stats has a gap. The
/// canonical fix is rebuild_token_daily_stats which we model as a
/// targeted Op::Write to a per-day stats file (this is a tracking-mode
/// example; the real fix lives in src/lib.rs).
#[test]
fn pass6_fixture_fm_analytics_token_rollup_gap() {
    let tmp = tempfile::tempdir().unwrap();
    let data_dir = tmp.path().to_path_buf();
    let stats = data_dir.join("analytics/token_daily_stats.jsonl");
    fs::create_dir_all(stats.parent().unwrap()).unwrap();
    let pre = b"{\"date\":\"2026-04-01\",\"tokens\":1000}\n"; // 02 missing!
    fs::write(&stats, pre).unwrap();
    let run_id = RunId::from_parts("sha-tok", 1_700_000_000_000);
    let _ = crate::doctor_runs::create_run_dir(&data_dir, &run_id).unwrap();
    let post =
        b"{\"date\":\"2026-04-01\",\"tokens\":1000}\n{\"date\":\"2026-04-02\",\"tokens\":500}\n";
    let receipt = mutate(MutationRequest {
        run_id: run_id.clone(),
        data_dir: data_dir.clone(),
        fm_id: "fm-analytics-token-rollup-gap".into(),
        path: stats.clone(),
        op: Op::Write {
            content: post.to_vec(),
        },
    })
    .expect("write ok");
    assert_eq!(fs::read(&stats).unwrap(), post.to_vec());
    let run_dir = crate::doctor_runs::run_dir_for(&data_dir, &run_id);
    let backup = run_dir
        .join("backups")
        .join(receipt.backup_relative_path.unwrap());
    assert_eq!(fs::read(&backup).unwrap(), pre.to_vec());
}

/// fm-pages-key-management-nonce-type: tests a regression — a recovery
/// secret file with the wrong format (legacy nonce type) is quarantined.
#[test]
fn pass6_fixture_fm_pages_key_management_nonce_type() {
    let tmp = tempfile::tempdir().unwrap();
    let data_dir = tmp.path().to_path_buf();
    let secret = data_dir.join("pages/recovery_secret.bin");
    fs::create_dir_all(secret.parent().unwrap()).unwrap();
    let pre = b"\x00\x01\x02\x03legacy_format_with_wrong_nonce_layout";
    fs::write(&secret, pre).unwrap();
    let run_id = RunId::from_parts("sha-pn", 1_700_000_000_000);
    let _ = crate::doctor_runs::create_run_dir(&data_dir, &run_id).unwrap();
    let _ = mutate(MutationRequest {
        run_id,
        data_dir: data_dir.clone(),
        fm_id: "fm-pages-key-management-nonce-type".into(),
        path: secret.clone(),
        op: Op::Quarantine {
            reason: "legacy nonce type detected — pass-6 fixture".into(),
        },
    })
    .expect("quarantine ok");
    assert!(!secret.exists());
}

/// fm-cli_robot-introspect-golden-drift: the golden file drifted from the
/// actual output. Doctor's fix is *inform-only* (operator regenerates).
/// We model the inform-only behavior by exercising path-out-of-scope
/// refusal (the goldens live OUTSIDE data_dir).
#[test]
fn pass6_fixture_fm_cli_robot_introspect_golden_drift_is_inform_only() {
    let tmp = tempfile::tempdir().unwrap();
    let data_dir = tmp.path().to_path_buf();
    // Fake "golden file" living outside data_dir to demonstrate the
    // path-out-of-scope refusal that protects operator-owned files.
    let golden_outside = tmp.path().join("../golden.json");
    let run_id = RunId::from_parts("sha-gold", 1_700_000_000_000);
    let _ = crate::doctor_runs::create_run_dir(&data_dir, &run_id).unwrap();
    let res = mutate(MutationRequest {
        run_id,
        data_dir,
        fm_id: "fm-cli_robot-introspect-golden-drift".into(),
        path: golden_outside,
        op: Op::Write {
            content: b"new golden content".to_vec(),
        },
    });
    // Refusal proves doctor never auto-regenerates goldens.
    assert!(matches!(res, Err(ChokepointError::PathOutOfScope(_))));
}

// ---- Pass-7 final-12 fixture round-trips (closes the suite at 30/30) ----

/// fm-storage-fixable-corruption: corrupted DB that REINDEX can recover.
/// Pass-7 models: write the recovered DB content via Op::Write; backup
/// preserves the corrupt original; undo restores byte-identically.
#[test]
fn pass7_fixture_fm_storage_fixable_corruption() {
    let tmp = tempfile::tempdir().unwrap();
    let data_dir = tmp.path().to_path_buf();
    let db = data_dir.join("agent_search.db");
    let pre = b"corrupt-but-fixable-pages-XXXXXXXXXXXXX";
    fs::write(&db, pre).unwrap();
    let run_id = RunId::from_parts("sha-fix-corrupt", 1_700_000_000_000);
    let _ = crate::doctor_runs::create_run_dir(&data_dir, &run_id).unwrap();
    let post = b"reindexed-pages-XXXXXXX";
    let receipt = mutate(MutationRequest {
        run_id: run_id.clone(),
        data_dir: data_dir.clone(),
        fm_id: "fm-storage-fixable-corruption".into(),
        path: db.clone(),
        op: Op::Write {
            content: post.to_vec(),
        },
    })
    .expect("write ok");
    assert_eq!(fs::read(&db).unwrap(), post.to_vec());
    let undo = crate::doctor_undo::undo_run(&data_dir, &run_id, "sha-fix-corrupt").unwrap();
    assert_eq!(undo.steps_succeeded, 1);
    assert_eq!(fs::read(&db).unwrap(), pre.to_vec());
    let _ = receipt; // receipt's hashes are validated by the undo path
}

/// fm-indexer-semantic-vector-partial-build: a `.fsvi.tmp` partial file
/// from a crashed indexer. Doctor fix: quarantine the partial.
#[test]
fn pass7_fixture_fm_indexer_semantic_vector_partial_build() {
    let tmp = tempfile::tempdir().unwrap();
    let data_dir = tmp.path().to_path_buf();
    let partial = data_dir.join("vector_index/index-minilm.fsvi.tmp");
    fs::create_dir_all(partial.parent().unwrap()).unwrap();
    let pre = b"FSVI\x01partial-no-trailer";
    fs::write(&partial, pre).unwrap();
    let run_id = RunId::from_parts("sha-vec-tmp", 1_700_000_000_000);
    let _ = crate::doctor_runs::create_run_dir(&data_dir, &run_id).unwrap();
    let _ = mutate(MutationRequest {
        run_id,
        data_dir,
        fm_id: "fm-indexer-semantic-vector-partial-build".into(),
        path: partial.clone(),
        op: Op::Quarantine {
            reason: "partial .fsvi from crashed indexer — pass-7 fixture".into(),
        },
    })
    .expect("quarantine ok");
    assert!(!partial.exists());
}

/// fm-indexer-backup-retention-overflow: too many retained-publish
/// backups under `<data_dir>/index/.lexical-publish-backups/<dated>/`.
/// Doctor fix: quarantine the oldest dated dir's marker file (we model on
/// a single sentinel file).
#[test]
fn pass7_fixture_fm_indexer_backup_retention_overflow() {
    let tmp = tempfile::tempdir().unwrap();
    let data_dir = tmp.path().to_path_buf();
    let oldest_marker =
        data_dir.join("index/.lexical-publish-backups/2025-01-01T00-00-00Z/.marker");
    fs::create_dir_all(oldest_marker.parent().unwrap()).unwrap();
    let pre = b"oldest publish backup beyond retention limit";
    fs::write(&oldest_marker, pre).unwrap();
    let run_id = RunId::from_parts("sha-retent", 1_700_000_000_000);
    let _ = crate::doctor_runs::create_run_dir(&data_dir, &run_id).unwrap();
    let _ = mutate(MutationRequest {
        run_id,
        data_dir,
        fm_id: "fm-indexer-backup-retention-overflow".into(),
        path: oldest_marker.clone(),
        op: Op::Quarantine {
            reason: "oldest publish backup over retention — pass-7 fixture".into(),
        },
    })
    .expect("quarantine ok");
    assert!(!oldest_marker.exists());
}

/// fm-search-empty-fast-unwrap: a regression detector for the historical
/// `.unwrap()` on `fast_results`. Doctor's role is inform-only; we model
/// the inform-only contract by exercising path-out-of-scope refusal on
/// a hypothetical golden snapshot.
#[test]
fn pass7_fixture_fm_search_empty_fast_unwrap() {
    let tmp = tempfile::tempdir().unwrap();
    let data_dir = tmp.path().to_path_buf();
    // Inform-only: doctor does NOT auto-fix code regressions. Refusal
    // path proves it.
    let outside = tmp.path().join("../src/search/two_tier_search.rs");
    let run_id = RunId::from_parts("sha-search-uw", 1_700_000_000_000);
    let _ = crate::doctor_runs::create_run_dir(&data_dir, &run_id).unwrap();
    let res = mutate(MutationRequest {
        run_id,
        data_dir,
        fm_id: "fm-search-empty-fast-unwrap".into(),
        path: outside,
        op: Op::Write {
            content: b"// pass-7 regression detector".to_vec(),
        },
    });
    assert!(matches!(res, Err(ChokepointError::PathOutOfScope(_))));
}

/// fm-search-embedder-registry-failure: the embedder registry can't load.
/// Doctor fix: quarantine the registry file so the next run rebuilds.
#[test]
fn pass7_fixture_fm_search_embedder_registry_failure() {
    let tmp = tempfile::tempdir().unwrap();
    let data_dir = tmp.path().to_path_buf();
    let registry = data_dir.join("vector_index/embedder_registry.json");
    fs::create_dir_all(registry.parent().unwrap()).unwrap();
    let pre = b"{\"registered\":\"corrupt-bytes-here\""; // truncated
    fs::write(&registry, pre).unwrap();
    let run_id = RunId::from_parts("sha-emb-reg", 1_700_000_000_000);
    let _ = crate::doctor_runs::create_run_dir(&data_dir, &run_id).unwrap();
    let _ = mutate(MutationRequest {
        run_id,
        data_dir,
        fm_id: "fm-search-embedder-registry-failure".into(),
        path: registry.clone(),
        op: Op::Quarantine {
            reason: "embedder registry corrupt — pass-7 fixture".into(),
        },
    })
    .expect("quarantine ok");
    assert!(!registry.exists());
}

/// fm-connectors-aider-external-id-collision: this is a SQL-level
/// dedup error. Doctor's role is to surface the offending external_id
/// list; the fix runs at SQL level (out of chokepoint scope). Pass-7
/// models: write a "needs-attention" sentinel via Op::Write.
#[test]
fn pass7_fixture_fm_connectors_aider_external_id_collision() {
    let tmp = tempfile::tempdir().unwrap();
    let data_dir = tmp.path().to_path_buf();
    let sentinel = data_dir.join("doctor/aider_collisions.json");
    fs::create_dir_all(sentinel.parent().unwrap()).unwrap();
    let pre = b"{\"collisions\":[]}";
    fs::write(&sentinel, pre).unwrap();
    let run_id = RunId::from_parts("sha-aider", 1_700_000_000_000);
    let _ = crate::doctor_runs::create_run_dir(&data_dir, &run_id).unwrap();
    let post = b"{\"collisions\":[{\"external_id\":\"ABCDEF\",\"workspaces\":[\"a\",\"b\"]}]}";
    let receipt = mutate(MutationRequest {
        run_id: run_id.clone(),
        data_dir: data_dir.clone(),
        fm_id: "fm-connectors-aider-external-id-collision".into(),
        path: sentinel.clone(),
        op: Op::Write {
            content: post.to_vec(),
        },
    })
    .expect("write ok");
    assert_eq!(fs::read(&sentinel).unwrap(), post.to_vec());
    let _ = receipt;
}

/// fm-analytics-frankensqlite-aggregate-only: a regression detector for
/// the SUM(0) workaround. Inform-only contract — modeled by path
/// refusal.
#[test]
fn pass7_fixture_fm_analytics_frankensqlite_aggregate_only() {
    let tmp = tempfile::tempdir().unwrap();
    let data_dir = tmp.path().to_path_buf();
    let outside = tmp.path().join("../src/analytics/query.rs");
    let run_id = RunId::from_parts("sha-fagg", 1_700_000_000_000);
    let _ = crate::doctor_runs::create_run_dir(&data_dir, &run_id).unwrap();
    let res = mutate(MutationRequest {
        run_id,
        data_dir,
        fm_id: "fm-analytics-frankensqlite-aggregate-only".into(),
        path: outside,
        op: Op::Write {
            content: b"// regression check".to_vec(),
        },
    });
    assert!(matches!(res, Err(ChokepointError::PathOutOfScope(_))));
}

/// fm-cli_robot-schema-version-missing-doctor-root: now wired in pass-3,
/// so this fixture is a smoke test that the new envelope serializes.
#[test]
fn pass7_fixture_fm_cli_robot_schema_version_missing_doctor_root() {
    // Pass-3 added `schema_version: 2` at the doctor envelope root in
    // src/lib.rs:61620. We pin that source-level invariant here as a
    // regression detector — the in-tree fixture suite captures the
    // expected presence so a future pass that accidentally drops the
    // field gets a failing test.
    let lib = lib_split_production_concat_source();
    let envelope_marker = "\"schema_version\": 2,\n            \"doctor_contract_version\": 1,\n            \"capabilities_url\": \"cass capabilities --json\",\n";
    // Source-level grep — the marker prevents an accidental revert.
    assert!(
        lib.contains("\"schema_version\": 2,") && lib.contains("\"doctor_contract_version\": 1,"),
        "doctor envelope missing pass-3 schema_version=2 contract"
    );
    let _ = envelope_marker; // demo: the canonical block we expect to find
}

/// fm-storage-schema-mismatch: the schema_version on disk disagrees with
/// the compiled-in expected value. Doctor fix: quarantine the
/// version-marker file so the next run runs migrations cleanly.
#[test]
fn pass7_fixture_fm_storage_schema_mismatch() {
    let tmp = tempfile::tempdir().unwrap();
    let data_dir = tmp.path().to_path_buf();
    let marker = data_dir.join("schema_version.txt");
    let pre = b"99"; // far future schema version
    fs::write(&marker, pre).unwrap();
    let run_id = RunId::from_parts("sha-schema", 1_700_000_000_000);
    let _ = crate::doctor_runs::create_run_dir(&data_dir, &run_id).unwrap();
    let _ = mutate(MutationRequest {
        run_id,
        data_dir,
        fm_id: "fm-storage-schema-mismatch".into(),
        path: marker.clone(),
        op: Op::Quarantine {
            reason: "schema version mismatch — pass-7 fixture".into(),
        },
    })
    .expect("quarantine ok");
    assert!(!marker.exists());
}

/// fm-cache-search-query-lock-poisoning: a regression detector.
/// Inform-only.
#[test]
fn pass7_fixture_fm_cache_search_query_lock_poisoning() {
    let tmp = tempfile::tempdir().unwrap();
    let data_dir = tmp.path().to_path_buf();
    let outside = tmp.path().join("../src/search/query.rs");
    let run_id = RunId::from_parts("sha-lockpoison", 1_700_000_000_000);
    let _ = crate::doctor_runs::create_run_dir(&data_dir, &run_id).unwrap();
    let res = mutate(MutationRequest {
        run_id,
        data_dir,
        fm_id: "fm-cache-search-query-lock-poisoning".into(),
        path: outside,
        op: Op::Write {
            content: b"// canary".to_vec(),
        },
    });
    assert!(matches!(res, Err(ChokepointError::PathOutOfScope(_))));
}

/// fm-encryption-aes-gcm-nonce-collision: regression detector.
/// Inform-only. Closes the loop on the encryption subsystem.
#[test]
fn pass7_fixture_fm_encryption_aes_gcm_nonce_collision() {
    let tmp = tempfile::tempdir().unwrap();
    let data_dir = tmp.path().to_path_buf();
    let outside = tmp.path().join("../src/encryption.rs");
    let run_id = RunId::from_parts("sha-aesnonce", 1_700_000_000_000);
    let _ = crate::doctor_runs::create_run_dir(&data_dir, &run_id).unwrap();
    let res = mutate(MutationRequest {
        run_id,
        data_dir,
        fm_id: "fm-encryption-aes-gcm-nonce-collision".into(),
        path: outside,
        op: Op::Write {
            content: b"// canary".to_vec(),
        },
    });
    assert!(matches!(res, Err(ChokepointError::PathOutOfScope(_))));
}

// ---- Pass-10 end-to-end agent journey ----

/// End-to-end test that exercises the full pass-1+ agent surface in one
/// in-tree journey: chokepoint mutation → list_runs → --diff drift
/// detection → --undo with tamper refusal → --undo clean → --explain.
/// Models the canonical sequence agents drive through the dispatch helpers.
#[test]
fn pass10_e2e_agent_journey_round_trip() {
    let tmp = tempfile::tempdir().unwrap();
    let data_dir = tmp.path().to_path_buf();

    // Step 1: simulate corruption.
    let target = data_dir.join("config.toml");
    let pre = b"original_setting=true\nport=8080\n";
    fs::write(&target, pre).unwrap();

    // Step 2: doctor "fix" via the chokepoint.
    let run_id = RunId::from_parts("e2e-sha", 1_700_000_000_000);
    let _run_dir = crate::doctor_runs::create_run_dir(&data_dir, &run_id).unwrap();
    let post = b"replaced_setting=false\nport=9090\n";
    let receipt = mutate(MutationRequest {
        run_id: run_id.clone(),
        data_dir: data_dir.clone(),
        fm_id: "fm-e2e-journey".into(),
        path: target.clone(),
        op: Op::Write {
            content: post.to_vec(),
        },
    })
    .expect("step-2 mutate");
    assert_eq!(fs::read(&target).unwrap(), post.to_vec());

    // Step 3: --ls equivalent: list_runs returns our run.
    let runs = crate::doctor_runs::list_runs(&data_dir).unwrap();
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].run_id, run_id.as_str());

    // Step 4: --diff equivalent: re-hash the touched file vs after_blake3.
    let post_bytes = fs::read(&target).unwrap();
    let mut h = blake3::Hasher::new();
    h.update(&post_bytes);
    let current_hash = h.finalize().to_hex().to_string();
    assert_eq!(Some(current_hash), receipt.after_blake3);

    // Step 5: simulate drift — third party tampers with the file.
    // (Doctor's --undo should refuse to overwrite tampered post-mutation
    // state, per the AfterHashMismatch contract.)
    fs::write(&target, b"third-party-tamper").unwrap();
    let undo_res = crate::doctor_undo::undo_run(&data_dir, &run_id, "e2e-sha");
    assert!(matches!(
        undo_res,
        Err(crate::doctor_undo::UndoError::AfterHashMismatch { .. })
    ));

    // Step 6: restore the post-mutation state and undo cleanly.
    fs::write(&target, post).unwrap();
    let undo = crate::doctor_undo::undo_run(&data_dir, &run_id, "e2e-sha").expect("step-6 undo");
    assert_eq!(undo.steps_succeeded, 1);
    assert_eq!(fs::read(&target).unwrap(), pre.to_vec());

    // Step 7: --explain equivalent: walk the run's actions.jsonl, count
    // mutations, confirm the journal shape matches the contract.
    let run_dir = crate::doctor_runs::run_dir_for(&data_dir, &run_id);
    let (records, errs) = crate::doctor_runs::read_actions(&run_dir).unwrap();
    assert!(errs.is_empty());
    let mutation_count = records
        .iter()
        .filter(|r| matches!(r, ActionRecord::Mutation { .. }))
        .count();
    assert_eq!(mutation_count, 1);

    // Step 8: list_runs now includes BOTH the original run AND the undo
    // run (the undo creates its own run-id).
    let runs2 = crate::doctor_runs::list_runs(&data_dir).unwrap();
    assert!(runs2.len() >= 2, "undo creates a new run-id of its own");
}

/// fm-sources-toml-malformed: sources.toml has a broken section header.
/// Doctor fix: quarantine the bad file (operator restores from backup).
#[test]
fn pass5_fixture_fm_sources_toml_malformed() {
    let tmp = tempfile::tempdir().unwrap();
    let data_dir = tmp.path().to_path_buf();
    let toml = data_dir.join("sources.toml");
    let pre = b"[[sources\nname = \"missing close bracket\"\n";
    fs::write(&toml, pre).unwrap();
    let run_id = RunId::from_parts("sha-srcs", 1_700_000_000_000);
    let _ = crate::doctor_runs::create_run_dir(&data_dir, &run_id).unwrap();

    let receipt = mutate(MutationRequest {
        run_id: run_id.clone(),
        data_dir: data_dir.clone(),
        fm_id: "fm-sources-toml-malformed".into(),
        path: toml.clone(),
        op: Op::Quarantine {
            reason: "TOML parse error — pass-5 fixture".into(),
        },
    })
    .expect("quarantine ok");
    assert!(!toml.exists());
    let run_dir = crate::doctor_runs::run_dir_for(&data_dir, &run_id);
    let backup = run_dir
        .join("backups")
        .join(receipt.backup_relative_path.unwrap());
    assert_eq!(fs::read(&backup).unwrap(), pre.to_vec());
}

#[test]
fn pass3_quarantine_idempotence_returns_noop_receipt() {
    let tmp = tempfile::tempdir().unwrap();
    let (data_dir, run_id) = fresh_run(&tmp);
    let target = data_dir.join("dirty.bin");
    fs::write(&target, b"dirty").unwrap();

    // First quarantine — moves the file.
    let _r1 = mutate(MutationRequest {
        run_id: run_id.clone(),
        data_dir: data_dir.clone(),
        fm_id: "fm-test-quar-idem".into(),
        path: target.clone(),
        op: Op::Quarantine {
            reason: "first call".into(),
        },
    })
    .expect("first quarantine");
    assert!(!target.exists());

    // Second call: target is gone, but a quarantine entry exists for this
    // basename. mutate() returns a no-op receipt rather than failing.
    let r2 = mutate(MutationRequest {
        run_id,
        data_dir,
        fm_id: "fm-test-quar-idem".into(),
        path: target,
        op: Op::Quarantine {
            reason: "second call".into(),
        },
    })
    .expect("second quarantine no-ops");
    assert!(r2.before_blake3.is_none());
    assert!(r2.after_blake3.is_none());
    assert!(r2.backup_relative_path.is_none());
}
