use assert_cmd::Command;
use cass_indexer::indexer::acquire_search_maintenance_mutation_lock;
use cass_search::search::asset_state::{SearchMaintenanceJobKind, SearchMaintenanceMode};
use cass_storage::storage::archive_lease::{ArchiveLeaseAttempt, ArchiveWriteLease};
use cass_storage::storage::run_lock::{
    IndexRunLockReentrantScope, acquire_index_run_lock_with_job_kind,
};
use cass_storage::storage::sqlite::doctor_mutation_lock_path_for_archive;
use coding_agent_search::franken_sync::Connection as FrankenConnection;
use coding_agent_search::franken_sync::compat::ConnectionExt;
use fs2::FileExt;
use serde_json::{Value, json};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

mod util;

fn cass_cmd(test_home: &Path) -> Command {
    let mut cmd = Command::new(util::cass_bin());
    cmd.env("CASS_IGNORE_SOURCES_CONFIG", "1")
        .env("XDG_DATA_HOME", test_home)
        .env("XDG_CONFIG_HOME", test_home)
        .env("HOME", test_home)
        .env("CLAUDE_CONFIG_DIR", test_home.join(".claude"))
        .env("CODEX_HOME", test_home.join(".codex"))
        .env("CASS_AUTO_REFRESH", "0")
        .current_dir(test_home);
    cmd
}

fn write_test_sqlite_db(path: &Path, marker: &str) {
    fs::create_dir_all(path.parent().expect("sqlite db parent")).expect("create sqlite db parent");
    let conn = FrankenConnection::open(path.to_string_lossy()).expect("open sqlite fixture db");
    conn.execute_compat(
        "CREATE TABLE restore_probe(marker TEXT NOT NULL)",
        coding_agent_search::franken_sync::params![],
    )
    .expect("create restore probe table");
    conn.execute_compat(
        "INSERT INTO restore_probe(marker) VALUES (?1)",
        coding_agent_search::franken_sync::params![marker],
    )
    .expect("insert restore probe marker");
    let _ = conn.query("PRAGMA wal_checkpoint(TRUNCATE);");
    drop(conn);
}

fn write_valid_cass_archive(path: &Path) {
    fs::create_dir_all(path.parent().expect("archive parent")).expect("create archive parent");
    let storage = cass_storage::storage::sqlite::FrankenStorage::open(path)
        .expect("create valid cass archive");
    storage.close().expect("close valid cass archive");
}

fn file_blake3(path: &Path) -> String {
    blake3::hash(&fs::read(path).expect("read file for blake3"))
        .to_hex()
        .to_string()
}

struct DoctorBackupFixture {
    backup_id: String,
}

fn write_candidate_promotion_backup_fixture(
    data_dir: &Path,
    backup_id: &str,
    marker: &str,
) -> DoctorBackupFixture {
    let backup_dir = data_dir
        .join("doctor")
        .join("candidate-promotions")
        .join(backup_id)
        .join("backup");
    let live_db_path = backup_dir.join("live").join("agent_search.db");
    let candidate_db_path = backup_dir.join("candidate").join("candidate.db");
    write_test_sqlite_db(&live_db_path, marker);
    write_test_sqlite_db(&candidate_db_path, "candidate-promoted-state");
    let live_hash = file_blake3(&live_db_path);
    let candidate_hash = file_blake3(&candidate_db_path);
    let artifacts = vec![
        json!({
            "artifact_kind": "candidate_archive_db_backup",
            "asset_class": "backup_bundle",
            "source_path": candidate_db_path.to_string_lossy(),
            "backup_path": candidate_db_path.to_string_lossy(),
            "target_path": data_dir.join("agent_search.db").to_string_lossy(),
            "size_bytes": fs::metadata(&candidate_db_path).expect("candidate db metadata").len(),
            "checksum_blake3": candidate_hash,
            "copied_to_backup": true,
            "promoted_to_live": false
        }),
        json!({
            "artifact_kind": "prior_live_archive_db_backup",
            "asset_class": "backup_bundle",
            "source_path": data_dir.join("agent_search.db").to_string_lossy(),
            "backup_path": live_db_path.to_string_lossy(),
            "target_path": data_dir.join("agent_search.db").to_string_lossy(),
            "size_bytes": fs::metadata(&live_db_path).expect("live db metadata").len(),
            "checksum_blake3": live_hash,
            "copied_to_backup": true,
            "promoted_to_live": false
        }),
    ];
    let manifest_path = backup_dir.join("manifest.json");
    fs::create_dir_all(manifest_path.parent().expect("backup manifest parent"))
        .expect("create backup manifest parent");
    let manifest = json!({
        "schema_version": 1,
        "manifest_kind": "cass_doctor_candidate_promotion_backup_manifest_v1",
        "promotion_id": backup_id,
        "candidate_id": "candidate-fixture",
        "backup_dir": backup_dir.to_string_lossy(),
        "plan_fingerprint": "fixture-plan",
        "coverage_gate_status": "fixture",
        "coverage_promote_allowed": true,
        "expected_live_inventory": {},
        "live_inventory_before": {},
        "derived_assets_consistency_status": "fixture",
        "derived_lexical_rebuild_required": false,
        "derived_semantic_rebuild_required": false,
        "artifacts": artifacts
    });
    fs::write(
        &manifest_path,
        serde_json::to_vec_pretty(&manifest).expect("backup manifest json"),
    )
    .expect("write backup manifest");
    DoctorBackupFixture {
        backup_id: backup_id.to_string(),
    }
}

fn doctor_db_args(db_path: &Path, canonical: bool) -> Vec<String> {
    if canonical {
        Vec::new()
    } else {
        vec!["--db".to_string(), db_path.display().to_string()]
    }
}

fn seed_archive_shape(data_dir: &Path, canonical: bool) -> PathBuf {
    let db_path = if canonical {
        data_dir.join("agent_search.db")
    } else {
        data_dir.join("custom_name.db")
    };
    write_valid_cass_archive(&db_path);
    db_path
}

#[test]
fn doctor_repair_refuses_active_index_maintenance_on_default_and_custom_archives() {
    for canonical in [true, false] {
        let test_home = tempfile::tempdir().expect("tempdir");
        let data_dir = test_home.path().join("cass-data");
        let db_path = seed_archive_shape(&data_dir, canonical);
        let before = file_blake3(&db_path);
        let _maintenance = acquire_search_maintenance_mutation_lock(
            &data_dir,
            &db_path,
            SearchMaintenanceJobKind::LexicalRefresh,
        )
        .expect("test holds active index/archive maintenance lock");

        let mut args = vec![
            "doctor".to_string(),
            "--json".to_string(),
            "--fix".to_string(),
            "--data-dir".to_string(),
            data_dir.display().to_string(),
        ];
        args.extend(doctor_db_args(&db_path, canonical));
        let out = cass_cmd(test_home.path())
            .args(&args)
            .output()
            .expect("run doctor repair under active maintenance");
        assert_eq!(
            out.status.code(),
            Some(7),
            "doctor repair must cleanly refuse active index/archive maintenance: stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        let payload: Value = serde_json::from_slice(&out.stdout).expect("doctor lock JSON");
        assert_eq!(
            payload["operation_outcome"]["kind"].as_str(),
            Some("repair-blocked"),
            "{payload:#}"
        );
        assert_eq!(
            payload["operation_outcome"]["exit_code_kind"].as_str(),
            Some("lock-busy"),
            "{payload:#}"
        );
        assert_eq!(
            file_blake3(&db_path),
            before,
            "locked doctor repair must not alter the archive"
        );

        let lock_path = doctor_mutation_lock_path_for_archive(&db_path).expect("doctor lock path");
        if canonical {
            assert_eq!(lock_path, data_dir.join("doctor/locks/doctor-repair.lock"));
        } else {
            assert_ne!(
                lock_path,
                data_dir.join("doctor/locks/doctor-repair.lock"),
                "custom archives must not share the canonical doctor lock domain"
            );
            assert!(
                lock_path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with("doctor-repair-custom_name-")),
                "custom lock path must be deterministic and archive-specific: {}",
                lock_path.display()
            );
        }
    }
}

#[test]
fn doctor_restore_refuses_active_index_maintenance_on_default_and_custom_archives() {
    for canonical in [true, false] {
        let test_home = tempfile::tempdir().expect("tempdir");
        let data_dir = test_home.path().join("cass-data");
        let db_path = seed_archive_shape(&data_dir, canonical);
        let before = file_blake3(&db_path);
        let backup_id = format!(
            "wave-e-restore-{}",
            if canonical { "canonical" } else { "custom" }
        );
        let fixture =
            write_candidate_promotion_backup_fixture(&data_dir, &backup_id, "backup-state");
        let mut rehearsal_args = vec![
            "doctor".to_string(),
            "backups".to_string(),
            "restore".to_string(),
            fixture.backup_id.clone(),
            "--json".to_string(),
            "--data-dir".to_string(),
            data_dir.display().to_string(),
        ];
        rehearsal_args.extend(doctor_db_args(&db_path, canonical));
        let rehearsal_out = cass_cmd(test_home.path())
            .args(&rehearsal_args)
            .output()
            .expect("run restore rehearsal");
        assert!(
            rehearsal_out.status.success(),
            "restore rehearsal failed: stdout={} stderr={}",
            String::from_utf8_lossy(&rehearsal_out.stdout),
            String::from_utf8_lossy(&rehearsal_out.stderr)
        );
        let rehearsal: Value =
            serde_json::from_slice(&rehearsal_out.stdout).expect("restore rehearsal JSON");
        assert_eq!(
            rehearsal["restore_rehearsal"]["status"].as_str(),
            Some("passed"),
            "fixture must be restorable before lock contention is tested: {rehearsal:#}"
        );
        let fingerprint = rehearsal["restore_plan"]["plan_fingerprint"]
            .as_str()
            .expect("restore plan fingerprint")
            .to_string();

        let _maintenance = acquire_search_maintenance_mutation_lock(
            &data_dir,
            &db_path,
            SearchMaintenanceJobKind::LexicalRefresh,
        )
        .expect("test holds active index/archive maintenance lock");
        let mut apply_args = vec![
            "doctor".to_string(),
            "backups".to_string(),
            "restore".to_string(),
            fixture.backup_id.clone(),
            "--yes".to_string(),
            "--plan-fingerprint".to_string(),
            fingerprint,
            "--json".to_string(),
            "--data-dir".to_string(),
            data_dir.display().to_string(),
        ];
        apply_args.extend(doctor_db_args(&db_path, canonical));
        let apply_out = cass_cmd(test_home.path())
            .args(&apply_args)
            .output()
            .expect("run restore apply under active maintenance");
        assert!(
            apply_out.status.success(),
            "restore refusal is reported as structured doctor output: stdout={} stderr={}",
            String::from_utf8_lossy(&apply_out.stdout),
            String::from_utf8_lossy(&apply_out.stderr)
        );
        let payload: Value = serde_json::from_slice(&apply_out.stdout).expect("restore apply JSON");
        assert_eq!(
            payload["restore_apply"]["status"].as_str(),
            Some("refused"),
            "{payload:#}"
        );
        assert_eq!(
            payload["restore_apply"]["reason"].as_str(),
            Some("archive_maintenance_lock_unavailable"),
            "{payload:#}"
        );
        assert_eq!(
            file_blake3(&db_path),
            before,
            "locked restore must not replace the live archive"
        );
    }
}

#[test]
fn doctor_repair_and_restore_refuse_live_storage_writer_on_default_and_custom_archives() {
    for canonical in [true, false] {
        let test_home = tempfile::tempdir().expect("tempdir");
        let data_dir = test_home.path().join("cass-data");
        let db_path = seed_archive_shape(&data_dir, canonical);

        let writer = cass_storage::storage::sqlite::FrankenStorage::open_writer(&db_path)
            .expect("open live storage writer");
        let before_repair = file_blake3(&db_path);
        let mut repair_args = vec![
            "doctor".to_string(),
            "--json".to_string(),
            "--fix".to_string(),
            "--data-dir".to_string(),
            data_dir.display().to_string(),
        ];
        repair_args.extend(doctor_db_args(&db_path, canonical));
        let repair_out = cass_cmd(test_home.path())
            .args(&repair_args)
            .output()
            .expect("run doctor repair against live storage writer");
        assert_eq!(
            repair_out.status.code(),
            Some(7),
            "doctor repair must cleanly refuse a live storage writer: stdout={} stderr={}",
            String::from_utf8_lossy(&repair_out.stdout),
            String::from_utf8_lossy(&repair_out.stderr)
        );
        let repair_payload: Value =
            serde_json::from_slice(&repair_out.stdout).expect("doctor repair lock JSON");
        assert_eq!(
            repair_payload["operation_outcome"]["kind"].as_str(),
            Some("repair-blocked"),
            "{repair_payload:#}"
        );
        assert_eq!(
            repair_payload["operation_outcome"]["exit_code_kind"].as_str(),
            Some("lock-busy"),
            "{repair_payload:#}"
        );
        assert_eq!(
            file_blake3(&db_path),
            before_repair,
            "a refused repair must not alter the archive"
        );

        let backup_id = format!(
            "wave-e-writer-restore-{}",
            if canonical { "canonical" } else { "custom" }
        );
        let fixture =
            write_candidate_promotion_backup_fixture(&data_dir, &backup_id, "writer-backup-state");
        let mut rehearsal_args = vec![
            "doctor".to_string(),
            "backups".to_string(),
            "restore".to_string(),
            fixture.backup_id.clone(),
            "--json".to_string(),
            "--data-dir".to_string(),
            data_dir.display().to_string(),
        ];
        rehearsal_args.extend(doctor_db_args(&db_path, canonical));
        let rehearsal_out = cass_cmd(test_home.path())
            .args(&rehearsal_args)
            .output()
            .expect("run restore rehearsal while writer is live");
        assert!(
            rehearsal_out.status.success(),
            "restore rehearsal failed: stdout={} stderr={}",
            String::from_utf8_lossy(&rehearsal_out.stdout),
            String::from_utf8_lossy(&rehearsal_out.stderr)
        );
        let rehearsal: Value =
            serde_json::from_slice(&rehearsal_out.stdout).expect("restore rehearsal JSON");
        assert_eq!(
            rehearsal["restore_rehearsal"]["status"].as_str(),
            Some("passed"),
            "fixture must be restorable before writer contention is tested: {rehearsal:#}"
        );
        let fingerprint = rehearsal["restore_plan"]["plan_fingerprint"]
            .as_str()
            .expect("restore plan fingerprint")
            .to_string();
        let before_restore = file_blake3(&db_path);

        let mut apply_args = vec![
            "doctor".to_string(),
            "backups".to_string(),
            "restore".to_string(),
            fixture.backup_id.clone(),
            "--yes".to_string(),
            "--plan-fingerprint".to_string(),
            fingerprint,
            "--json".to_string(),
            "--data-dir".to_string(),
            data_dir.display().to_string(),
        ];
        apply_args.extend(doctor_db_args(&db_path, canonical));
        let apply_out = cass_cmd(test_home.path())
            .args(&apply_args)
            .output()
            .expect("run restore apply against live storage writer");
        assert!(
            apply_out.status.success(),
            "restore writer refusal is reported as structured doctor output: stdout={} stderr={}",
            String::from_utf8_lossy(&apply_out.stdout),
            String::from_utf8_lossy(&apply_out.stderr)
        );
        let restore_payload: Value =
            serde_json::from_slice(&apply_out.stdout).expect("restore writer refusal JSON");
        assert_eq!(
            restore_payload["restore_apply"]["status"].as_str(),
            Some("refused"),
            "{restore_payload:#}"
        );
        assert_eq!(
            restore_payload["restore_apply"]["reason"].as_str(),
            Some("doctor_mutation_lock_unavailable"),
            "{restore_payload:#}"
        );
        assert_eq!(
            file_blake3(&db_path),
            before_restore,
            "a refused restore must not replace the live archive"
        );
        writer.close().expect("close live storage writer");
    }
}

#[test]
fn live_storage_writer_retains_doctor_admission_until_close_on_default_and_custom_archives() {
    for canonical in [true, false] {
        let test_home = tempfile::tempdir().expect("tempdir");
        let data_dir = test_home.path().join("cass-data");
        let db_path = seed_archive_shape(&data_dir, canonical);
        let writer = cass_storage::storage::sqlite::FrankenStorage::open_writer(&db_path)
            .expect("open live storage writer");
        let lock_path = doctor_mutation_lock_path_for_archive(&db_path).expect("doctor lock path");
        let probe = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&lock_path)
            .expect("open doctor lock probe");
        assert!(
            probe.try_lock_exclusive().is_err(),
            "a live writer must retain shared doctor admission for the whole connection lifetime on {}",
            db_path.display()
        );
        drop(probe);

        writer.close().expect("close live storage writer");
        let successor = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&lock_path)
            .expect("open post-close doctor lock probe");
        successor
            .try_lock_exclusive()
            .expect("closing the writer must release doctor admission");
        successor.unlock().expect("release post-close probe");
    }
}

#[test]
fn active_doctor_lock_blocks_indexer_and_storage_writer_on_default_and_custom_archives() {
    for canonical in [true, false] {
        let test_home = tempfile::tempdir().expect("tempdir");
        let data_dir = test_home.path().join("cass-data");
        let db_path = seed_archive_shape(&data_dir, canonical);
        let before = file_blake3(&db_path);
        let lock_path = doctor_mutation_lock_path_for_archive(&db_path).expect("doctor lock path");
        fs::create_dir_all(lock_path.parent().expect("doctor lock parent"))
            .expect("create doctor lock parent");
        let mut lock_file = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&lock_path)
            .expect("open doctor lock");
        lock_file
            .try_lock_exclusive()
            .expect("hold exclusive doctor mutation lock");
        writeln!(
            lock_file,
            "schema_version=1\npid=1\nstarted_at_ms=1\nupdated_at_ms=1\ndb_path={}\nmode=safe_auto_run\ncommand=cass doctor --fix",
            db_path.display()
        )
        .expect("write foreign doctor lock metadata");
        lock_file.flush().expect("flush doctor lock metadata");

        let storage_result = cass_storage::storage::sqlite::FrankenStorage::open(&db_path);
        assert!(
            storage_result.is_err(),
            "storage writer open must refuse an active doctor mutation lock for {}",
            db_path.display()
        );
        drop(storage_result);

        let mut args = vec![
            "index".to_string(),
            "--json".to_string(),
            "--data-dir".to_string(),
            data_dir.display().to_string(),
        ];
        args.extend(doctor_db_args(&db_path, canonical));
        let out = cass_cmd(test_home.path())
            .args(&args)
            .output()
            .expect("run indexer under active doctor lock");
        assert!(
            !out.status.success(),
            "indexer must not write through an active doctor mutation lock: stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(
            file_blake3(&db_path),
            before,
            "active doctor lock exclusion must leave archive bytes unchanged"
        );
        lock_file.unlock().expect("release doctor mutation lock");
    }
}

#[test]
fn reentrant_maintenance_scope_never_shortens_outer_index_or_archive_lock_lifetime() {
    let temp = tempfile::tempdir().expect("tempdir");
    let data_dir = temp.path().join("cass-data");
    let db_path = data_dir.join("custom_name.db");
    write_valid_cass_archive(&db_path);

    let outer = acquire_index_run_lock_with_job_kind(
        &data_dir,
        &db_path,
        SearchMaintenanceMode::Index,
        SearchMaintenanceJobKind::LexicalRefresh,
    )
    .expect("outer index/archive maintenance owner");
    let index_scope = IndexRunLockReentrantScope::enter(&data_dir);
    let archive_scope =
        cass_storage::storage::archive_lease::ArchiveWriteLeaseReentrantScope::enter(&db_path)
            .expect("archive reentrant scope");

    let nested = acquire_index_run_lock_with_job_kind(
        &data_dir,
        &db_path,
        SearchMaintenanceMode::Index,
        SearchMaintenanceJobKind::LexicalRefresh,
    );
    assert!(
        nested.is_ok(),
        "nested admission on the logical owner's thread must reuse the held maintenance ownership: {nested:?}"
    );
    drop(nested);

    let competitor_during_scope = std::thread::spawn({
        let data_dir = data_dir.clone();
        let db_path = db_path.clone();
        move || {
            acquire_index_run_lock_with_job_kind(
                &data_dir,
                &db_path,
                SearchMaintenanceMode::Index,
                SearchMaintenanceJobKind::LexicalRefresh,
            )
        }
    })
    .join()
    .expect("competitor admission thread must not panic");
    assert!(
        competitor_during_scope.is_err(),
        "an unrelated thread in the same process must not inherit the reentrant admission scope"
    );

    drop(archive_scope);
    drop(index_scope);

    let competitor_after_scope = std::thread::spawn({
        let data_dir = data_dir.clone();
        let db_path = db_path.clone();
        move || {
            acquire_index_run_lock_with_job_kind(
                &data_dir,
                &db_path,
                SearchMaintenanceMode::Index,
                SearchMaintenanceJobKind::LexicalRefresh,
            )
        }
    })
    .join()
    .expect("competitor admission thread must not panic");
    assert!(
        competitor_after_scope.is_err(),
        "nested reentrant admission must not release the outer index-run lock early"
    );

    let archive_probe = std::thread::spawn({
        let db_path = db_path.clone();
        move || ArchiveWriteLease::try_acquire(&db_path)
    })
    .join()
    .expect("archive lease probe thread must not panic")
    .expect("archive lease probe");
    match archive_probe {
        ArchiveLeaseAttempt::Busy(_) => {}
        ArchiveLeaseAttempt::Acquired(_) => {
            panic!("nested reentrant admission must not release the outer archive lease early")
        }
    }

    drop(outer);
    let successor = acquire_index_run_lock_with_job_kind(
        &data_dir,
        &db_path,
        SearchMaintenanceMode::Index,
        SearchMaintenanceJobKind::LexicalRefresh,
    );
    assert!(
        successor.is_ok(),
        "dropping the real outer owner must release the unified maintenance domain: {successor:?}"
    );
}
