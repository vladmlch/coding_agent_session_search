use assert_cmd::Command;
use cass_indexer::indexer::acquire_search_maintenance_mutation_lock;
use cass_search::search::asset_state::{SearchMaintenanceJobKind, SearchMaintenanceMode};
use cass_storage::storage::archive_lease::{ArchiveLeaseAttempt, ArchiveWriteLease};
use cass_storage::storage::run_lock::{
    IndexRunLockReentrantScope, acquire_index_run_lock_with_job_kind,
};
use cass_storage::storage::sqlite::doctor_mutation_lock_path_for_archive;
use coding_agent_search::franken_sync::Connection as FrankenConnection;
use coding_agent_search::franken_sync::compat::{ConnectionExt, RowExt};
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

fn query_i64(
    conn: &FrankenConnection,
    sql: &str,
    params: &[coding_agent_search::franken_sync::compat::ParamValue],
) -> i64 {
    conn.query_row_map(sql, params, |row| row.get_typed(0))
        .expect(sql)
}

/// CASS-002 end-to-end acceptance: `cass dedup --apply` must remove both a
/// `projects/`-prefixed twin and a misattributed remote-mirror twin, then make
/// canonical SQLite, db-resident FTS, published lexical search, and all five
/// rollup tables agree on the surviving archive.
#[test]
fn dedup_apply_reconciles_prefix_and_mirror_duplicates_across_search_and_analytics() {
    use cass_storage::model::types::{Agent, AgentKind, Conversation, Message, MessageRole};
    use cass_storage::sources::provenance::{
        LOCAL_SOURCE_ID, Source, SourceKind, path_to_safe_dirname,
    };

    let test_home = tempfile::tempdir().expect("tempdir");
    let data_dir = test_home.path().join("cass-data");
    fs::create_dir_all(&data_dir).expect("create data dir");
    let db_path = data_dir.join("agent_search.db");
    let storage = cass_storage::storage::sqlite::FrankenStorage::open(&db_path)
        .expect("create dedup acceptance archive");

    let remote_configured_path = "~/.factory/sessions";
    storage
        .upsert_source(&Source {
            id: "laptop".to_string(),
            kind: SourceKind::Ssh,
            host_label: Some("operator@laptop.invalid".to_string()),
            machine_id: None,
            platform: Some("linux".to_string()),
            config_json: Some(json!({ "paths": [remote_configured_path] })),
            created_at: None,
            updated_at: None,
        })
        .expect("register laptop mirror source");
    let mirror_container = data_dir
        .join("remotes")
        .join("laptop")
        .join("mirror")
        .join(path_to_safe_dirname(remote_configured_path));
    let mirror_file = mirror_container.join("sessions/fac.jsonl");
    fs::create_dir_all(mirror_file.parent().expect("mirror file parent"))
        .expect("create mirror container");
    fs::write(&mirror_file, b"archived factory mirror fixture\n").expect("write mirror file");

    let agent_id = |slug: &str| {
        storage
            .ensure_agent(&Agent {
                id: None,
                slug: slug.into(),
                name: slug.into(),
                version: None,
                kind: AgentKind::Cli,
            })
            .expect("ensure agent")
    };
    let claude_agent_id = agent_id("claude_code");
    let factory_agent_id = agent_id("factory");
    let workspace = PathBuf::from("/tmp/dedup-acceptance-workspace");
    let workspace_id = storage
        .ensure_workspace(&workspace, None)
        .expect("ensure workspace");

    let ts_ms = 1_770_551_400_000_i64;
    let usage_json = json!({
        "message": {
            "model": "claude-opus-4-6",
            "usage": {
                "input_tokens": 100,
                "output_tokens": 50,
                "cache_read_input_tokens": 200,
                "cache_creation_input_tokens": 30,
                "service_tier": "standard"
            }
        }
    });
    let messages = |needle: &str, answer: &str| {
        vec![
            Message {
                id: None,
                idx: 0,
                role: MessageRole::User,
                author: Some("user".into()),
                created_at: Some(ts_ms),
                content: format!("{needle} shared user prompt"),
                extra_json: serde_json::Value::Null,
                snippets: Vec::new(),
            },
            Message {
                id: None,
                idx: 1,
                role: MessageRole::Agent,
                author: Some("assistant".into()),
                created_at: Some(ts_ms + 1_000),
                content: answer.to_string(),
                extra_json: usage_json.clone(),
                snippets: Vec::new(),
            },
        ]
    };
    let insert_conversation = |agent_slug: &str,
                               agent_id: i64,
                               source_id: &str,
                               source_path: &Path,
                               external_id: &str,
                               conv_messages: Vec<Message>| {
        let conversation = Conversation {
            id: None,
            agent_slug: agent_slug.into(),
            workspace: Some(workspace.clone()),
            external_id: Some(external_id.into()),
            title: Some(format!("dedup acceptance {external_id}")),
            source_path: source_path.to_path_buf(),
            started_at: Some(ts_ms),
            ended_at: Some(ts_ms + 2_000),
            approx_tokens: None,
            metadata_json: serde_json::Value::Null,
            messages: conv_messages,
            source_id: source_id.into(),
            origin_host: None,
        };
        storage
            .insert_conversations_batched_with_analytics(
                &[(agent_id, Some(workspace_id), &conversation)],
                false,
            )
            .expect("insert duplicate fixture conversation")
            .into_iter()
            .next()
            .expect("batched fixture insert returns one outcome")
            .conversation_id
    };

    let prefix_source = PathBuf::from("/home/u/.claude/projects/-proj/dedup.jsonl");
    let prefix_messages = messages("prefixdedupneedle", "prefix dedup assistant answer");
    let prefix_keep = insert_conversation(
        "claude_code",
        claude_agent_id,
        LOCAL_SOURCE_ID,
        &prefix_source,
        "-proj/dedup.jsonl",
        prefix_messages.clone(),
    );
    let prefix_drop = insert_conversation(
        "claude_code",
        claude_agent_id,
        LOCAL_SOURCE_ID,
        &prefix_source,
        "projects/-proj/dedup.jsonl",
        prefix_messages,
    );

    let mirror_messages = messages("mirrordedupneedle", "mirror dedup assistant answer");
    let mirror_keep = insert_conversation(
        "factory",
        factory_agent_id,
        "laptop",
        &mirror_file,
        "fac",
        mirror_messages.clone(),
    );
    let mirror_drop = insert_conversation(
        "claude_code",
        claude_agent_id,
        "laptop",
        &mirror_file,
        "fac",
        mirror_messages,
    );
    assert_ne!(prefix_keep, prefix_drop);
    assert_ne!(mirror_keep, mirror_drop);

    // Start from a coherent, fully indexed state. The defect being exercised
    // is not insertion; it is whether deletion publishes the same coherent
    // state again across every derived surface.
    storage.rebuild_fts().expect("seed canonical FTS");
    storage.rebuild_analytics().expect("seed analytics rollups");
    storage.rebuild_daily_stats().expect("seed daily stats");
    storage
        .rebuild_token_daily_stats()
        .expect("seed token daily stats");
    storage.close().expect("close seeded archive");
    cass_indexer::indexer::rebuild_tantivy_from_db(&db_path, &data_dir, 4, None)
        .expect("seed published lexical index");

    let out = cass_cmd(test_home.path())
        .args([
            "dedup",
            "--apply",
            "--json",
            "--data-dir",
            &data_dir.display().to_string(),
        ])
        .output()
        .expect("run cass dedup --apply");
    assert!(
        out.status.success(),
        "dedup --apply failed: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let receipt: Value = serde_json::from_slice(&out.stdout).expect("dedup json receipt");
    assert_eq!(
        receipt["conversations_collapsed"].as_u64(),
        Some(1),
        "{receipt:#}"
    );
    assert_eq!(receipt["messages_removed"].as_u64(), Some(2), "{receipt:#}");
    assert_eq!(
        receipt["misattributed_mirror"]["conversations_removed"].as_u64(),
        Some(1),
        "{receipt:#}"
    );
    assert_eq!(
        receipt["misattributed_mirror"]["messages_removed"].as_u64(),
        Some(2),
        "{receipt:#}"
    );
    assert_eq!(receipt["fts_rebuilt"].as_bool(), Some(true), "{receipt:#}");
    assert_eq!(
        receipt["lexical_rebuilt"].as_bool(),
        Some(true),
        "{receipt:#}"
    );
    assert_eq!(
        receipt["analytics_rebuilt"].as_bool(),
        Some(true),
        "{receipt:#}"
    );
    assert_eq!(
        receipt["daily_stats_rebuilt"].as_bool(),
        Some(true),
        "{receipt:#}"
    );
    assert_eq!(
        receipt["token_daily_stats_rebuilt"].as_bool(),
        Some(true),
        "{receipt:#}"
    );
    assert_eq!(
        receipt["lexical_rebuild_pending"].as_bool(),
        Some(false),
        "{receipt:#}"
    );

    let storage = cass_storage::storage::sqlite::FrankenStorage::open_strict_readonly(&db_path)
        .expect("open deduplicated archive read-only");
    let conn = storage.raw();
    assert_eq!(
        query_i64(conn, "SELECT COUNT(*) FROM conversations", &[]),
        2,
        "only the bare prefix row and owning mirror row survive"
    );
    assert_eq!(query_i64(conn, "SELECT COUNT(*) FROM messages", &[]), 4);
    assert_eq!(
        query_i64(
            conn,
            "SELECT COUNT(*) FROM conversations WHERE external_id IN (?1, ?2)",
            coding_agent_search::franken_sync::params!["projects/-proj/dedup.jsonl", "fac"],
        ),
        1,
        "the mirror owner keeps external id fac; the prefixed twin is gone"
    );
    assert_eq!(
        query_i64(
            conn,
            "SELECT COUNT(*) FROM conversations WHERE external_id = 'projects/-proj/dedup.jsonl'",
            &[],
        ),
        0
    );
    assert_eq!(
        query_i64(
            conn,
            "SELECT COUNT(*) FROM conversations c JOIN agents a ON a.id = c.agent_id \
             WHERE c.external_id = 'fac' AND a.slug = 'claude_code'",
            &[],
        ),
        0,
        "the misattributed Claude mirror twin is gone"
    );
    assert_eq!(
        query_i64(
            conn,
            "SELECT COUNT(*) FROM conversations c JOIN agents a ON a.id = c.agent_id \
             WHERE c.external_id = 'fac' AND a.slug = 'factory'",
            &[],
        ),
        1,
        "the owning Factory mirror row survives"
    );

    // Canonical FTS parity: exactly the surviving messages are present, and a
    // needle query resolves to the surviving conversation id rather than either twin.
    assert_eq!(
        query_i64(conn, "SELECT COUNT(*) FROM fts_messages", &[]),
        query_i64(conn, "SELECT COUNT(*) FROM messages", &[]),
        "db-resident FTS rowids must exactly cover surviving canonical messages"
    );
    for (needle, survivor, dropped) in [
        ("prefixdedupneedle", prefix_keep, prefix_drop),
        ("mirrordedupneedle", mirror_keep, mirror_drop),
    ] {
        let hits: Vec<i64> = conn
            .query_map_collect(
                "SELECT m.conversation_id FROM messages m
                 WHERE m.id IN (
                   SELECT rowid FROM fts_messages WHERE fts_messages MATCH ?1
                 )
                 ORDER BY m.conversation_id",
                coding_agent_search::franken_sync::params![needle],
                |row| row.get_typed(0),
            )
            .expect("query canonical FTS needle");
        assert_eq!(
            hits,
            vec![survivor],
            "canonical FTS must retain only the survivor for {needle}; dropped id {dropped}"
        );
    }

    // The three analytics rollups are keyed without all-rows permutations, so
    // summing them is exact: every surviving message has exactly one rollup
    // contribution and every dropped duplicate contribution must be absent.
    for table in ["usage_hourly", "usage_daily", "usage_models_daily"] {
        assert_eq!(
            query_i64(
                conn,
                &format!("SELECT COALESCE(SUM(message_count), 0) FROM {table}"),
                &[],
            ),
            4,
            "{table} must count exactly the four surviving messages"
        );
        assert_eq!(
            query_i64(
                conn,
                &format!(
                    "SELECT COALESCE(SUM(message_count), 0) FROM {table} \
                     WHERE agent_slug = 'claude_code' AND source_id = 'local'"
                ),
                &[],
            ),
            2,
            "{table} must keep the local Claude survivor only once"
        );
        assert_eq!(
            query_i64(
                conn,
                &format!(
                    "SELECT COALESCE(SUM(message_count), 0) FROM {table} \
                     WHERE agent_slug = 'claude_code' AND source_id = 'laptop'"
                ),
                &[],
            ),
            0,
            "{table} must not retain the dropped misattributed Claude mirror row"
        );
        assert_eq!(
            query_i64(
                conn,
                &format!(
                    "SELECT COALESCE(SUM(message_count), 0) FROM {table} \
                     WHERE agent_slug = 'factory' AND source_id = 'laptop'"
                ),
                &[],
            ),
            2,
            "{table} must keep the owning Factory mirror row"
        );
    }

    // daily_stats and token_daily_stats carry explicit global permutation rows.
    // Compare those rows with the post-delete canonical ledgers rather than a
    // hard-coded count alone, including byte, token, session, and cost totals.
    let day_id = cass_storage::storage::sqlite::FrankenStorage::day_id_from_millis(ts_ms);
    let canonical_chars = query_i64(
        conn,
        "SELECT COALESCE(SUM(LENGTH(CAST(content AS BLOB))), 0) FROM messages",
        &[],
    );
    let daily_row: Vec<i64> = conn
        .query_row_map(
            "SELECT session_count, message_count, total_chars FROM daily_stats
             WHERE day_id = ?1 AND agent_slug = 'all' AND source_id = 'all'",
            coding_agent_search::franken_sync::params![day_id],
            |row| {
                Ok(vec![
                    row.get_typed(0)?,
                    row.get_typed(1)?,
                    row.get_typed(2)?,
                ])
            },
        )
        .expect("global daily_stats row");
    assert_eq!(
        daily_row,
        vec![2, 4, canonical_chars],
        "daily_stats global parity"
    );

    let token_expected: Vec<i64> = conn
        .query_row_map(
            "SELECT COUNT(*), COALESCE(SUM(total_tokens), 0)
             FROM token_usage",
            &[],
            |row| Ok(vec![row.get_typed(0)?, row.get_typed(1)?]),
        )
        .expect("canonical token totals");
    let token_actual: Vec<i64> = conn
        .query_row_map(
            "SELECT api_call_count, grand_total_tokens, session_count FROM token_daily_stats
             WHERE day_id = ?1 AND agent_slug = 'all' AND source_id = 'all' AND model_family = 'all'",
            coding_agent_search::franken_sync::params![day_id],
            |row| Ok(vec![row.get_typed(0)?, row.get_typed(1)?, row.get_typed(2)?]),
        )
        .expect("global token_daily_stats row");
    assert_eq!(
        token_actual,
        vec![token_expected[0], token_expected[1], 2],
        "token_daily_stats global count/token/session parity"
    );
    let canonical_cost: f64 = conn
        .query_row_map(
            "SELECT COALESCE(SUM(estimated_cost_usd), 0.0) FROM token_usage",
            &[],
            |row| row.get_typed(0),
        )
        .expect("canonical token cost");
    let rollup_cost: f64 = conn
        .query_row_map(
            "SELECT estimated_cost_usd FROM token_daily_stats
             WHERE day_id = ?1 AND agent_slug = 'all' AND source_id = 'all' AND model_family = 'all'",
            coding_agent_search::franken_sync::params![day_id],
            |row| row.get_typed(0),
        )
        .expect("global token_daily_stats cost");
    assert!(
        (rollup_cost - canonical_cost).abs() < 0.000_001,
        "token cost parity: rollup={rollup_cost} canonical={canonical_cost}"
    );
    assert!(
        canonical_cost > 0.0,
        "fixture must exercise priced token rows"
    );
    storage
        .close_without_checkpoint()
        .expect("close readonly archive");

    // The pre-existing published lexical index must have been replaced too:
    // each needle returns the surviving conversation and neither dropped twin.
    for (needle, survivor, dropped) in [
        ("prefixdedupneedle", prefix_keep, prefix_drop),
        ("mirrordedupneedle", mirror_keep, mirror_drop),
    ] {
        let out = cass_cmd(test_home.path())
            .args([
                "search",
                needle,
                "--json",
                "--mode",
                "lexical",
                "--limit",
                "10",
                "--data-dir",
                &data_dir.display().to_string(),
            ])
            .output()
            .expect("run lexical acceptance search");
        assert!(
            out.status.success(),
            "lexical search for {needle} failed: stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        let payload: Value = serde_json::from_slice(&out.stdout).expect("lexical search json");
        let hit_ids: Vec<i64> = payload["hits"]
            .as_array()
            .expect("search hits array")
            .iter()
            .filter_map(|hit| hit["conversation_id"].as_i64())
            .collect();
        assert_eq!(
            hit_ids,
            vec![survivor],
            "published lexical search for {needle} must retain only survivor {survivor}, not dropped twin {dropped}: {payload:#}"
        );
    }
}

/// CASS-002 retry convergence: a failed on-disk lexical publish must leave the
/// canonical deletion and rollup rebuild committed, retain both durable debt
/// keys, keep stale lexical ghosts filtered out of search, and be completed by
/// rerunning the exact same `cass dedup --apply` command after the blockage is
/// removed. The failure is simulated by moving the real lexical `index/`
/// directory aside and putting a plain file at that path, so no production
/// environment fault-injection hook is needed.
#[test]
fn dedup_apply_lexical_publish_failure_is_retryable_and_retry_converges() {
    use cass_storage::model::types::{Agent, AgentKind, Conversation, Message, MessageRole};
    use cass_storage::sources::provenance::LOCAL_SOURCE_ID;
    use coding_agent_search::search::query::{
        FieldMask, SearchClient, SearchClientOptions, SearchFilters,
    };

    let test_home = tempfile::tempdir().expect("tempdir");
    let data_dir = test_home.path().join("cass-data");
    fs::create_dir_all(&data_dir).expect("create data dir");
    let db_path = data_dir.join("agent_search.db");
    let storage = cass_storage::storage::sqlite::FrankenStorage::open(&db_path)
        .expect("create dedup retry archive");
    let agent_id = storage
        .ensure_agent(&Agent {
            id: None,
            slug: "claude_code".into(),
            name: "claude_code".into(),
            version: None,
            kind: AgentKind::Cli,
        })
        .expect("ensure claude agent");
    let workspace = PathBuf::from("/tmp/dedup-retry-workspace");
    let workspace_id = storage
        .ensure_workspace(&workspace, None)
        .expect("ensure workspace");

    let ts_ms = 1_770_551_400_000_i64;
    let usage_json = json!({
        "message": {
            "model": "claude-opus-4-6",
            "usage": {
                "input_tokens": 100,
                "output_tokens": 50,
                "cache_read_input_tokens": 200,
                "cache_creation_input_tokens": 30,
                "service_tier": "standard"
            }
        }
    });
    let fixture_messages = vec![
        Message {
            id: None,
            idx: 0,
            role: MessageRole::User,
            author: Some("user".into()),
            created_at: Some(ts_ms),
            content: "dedupretrypublishneedle shared user prompt".to_string(),
            extra_json: serde_json::Value::Null,
            snippets: Vec::new(),
        },
        Message {
            id: None,
            idx: 1,
            role: MessageRole::Agent,
            author: Some("assistant".into()),
            created_at: Some(ts_ms + 1_000),
            content: "shared assistant answer".to_string(),
            extra_json: usage_json,
            snippets: Vec::new(),
        },
    ];
    let source_path = PathBuf::from("/home/u/.claude/projects/-proj/retry.jsonl");
    let insert_conversation = |external_id: &str, conv_messages: Vec<Message>| {
        let conversation = Conversation {
            id: None,
            agent_slug: "claude_code".into(),
            workspace: Some(workspace.clone()),
            external_id: Some(external_id.into()),
            title: Some(format!("dedup retry {external_id}")),
            source_path: source_path.clone(),
            started_at: Some(ts_ms),
            ended_at: Some(ts_ms + 2_000),
            approx_tokens: None,
            metadata_json: serde_json::Value::Null,
            messages: conv_messages,
            source_id: LOCAL_SOURCE_ID.into(),
            origin_host: None,
        };
        storage
            .insert_conversations_batched_with_analytics(
                &[(agent_id, Some(workspace_id), &conversation)],
                false,
            )
            .expect("insert retry fixture conversation")
            .into_iter()
            .next()
            .expect("batched retry fixture insert returns one outcome")
            .conversation_id
    };
    let keep = insert_conversation("-proj/retry.jsonl", fixture_messages.clone());
    let drop_id = insert_conversation("projects/-proj/retry.jsonl", fixture_messages);
    assert_ne!(keep, drop_id);

    storage.rebuild_fts().expect("seed canonical FTS");
    storage.rebuild_analytics().expect("seed analytics rollups");
    storage.rebuild_daily_stats().expect("seed daily stats");
    storage
        .rebuild_token_daily_stats()
        .expect("seed token daily stats");
    storage.close().expect("close seeded archive");
    cass_indexer::indexer::rebuild_tantivy_from_db(&db_path, &data_dir, 2, None)
        .expect("seed published lexical index");
    let index_path = cass_search::search::tantivy::expected_index_dir(&data_dir);
    assert!(
        index_path.is_dir(),
        "seeded lexical index missing at {}",
        index_path.display()
    );

    // Make the lexical publish path deterministically unusable without any
    // env-driven production failpoint: the rebuild cannot create or rename
    // through `index/` while that pathname is a plain file. Restore the real
    // directory immediately after the subprocess exits, independent of its
    // status, so the stale pre-dedup generation can be searched below.
    let index_parent = data_dir.join("index");
    let blocked_index_parent = data_dir.join("index.blocked-dedup-partial-failure");
    fs::rename(&index_parent, &blocked_index_parent).expect("move lexical index parent aside");
    fs::write(
        &index_parent,
        b"dedup lexical publish blocked for retry test\n",
    )
    .expect("write lexical publish blocker file");

    let run_dedup = || {
        cass_cmd(test_home.path())
            .args(["dedup", "--apply", "--json", "--data-dir"])
            .arg(&data_dir)
            .output()
            .expect("run cass dedup --apply")
    };
    let failed = run_dedup();
    fs::remove_file(&index_parent).expect("remove lexical publish blocker file");
    fs::rename(&blocked_index_parent, &index_parent).expect("restore lexical index parent");

    assert_eq!(
        failed.status.code(),
        Some(5),
        "blocked lexical publish must be a typed exit-5 failure: stdout={} stderr={}",
        String::from_utf8_lossy(&failed.stdout),
        String::from_utf8_lossy(&failed.stderr)
    );
    let stderr = String::from_utf8_lossy(&failed.stderr);
    let envelope_line = stderr
        .lines()
        .rev()
        .find(|line| line.trim_start().starts_with('{'))
        .expect("structured dedup error envelope on stderr");
    let envelope: Value = serde_json::from_str(envelope_line).expect("parse dedup error envelope");
    assert_eq!(envelope["error"]["code"].as_i64(), Some(5), "{envelope:#}");
    assert_eq!(
        envelope["error"]["kind"].as_str(),
        Some("lexical-rebuild"),
        "{envelope:#}"
    );
    assert_eq!(
        envelope["error"]["retryable"].as_bool(),
        Some(true),
        "{envelope:#}"
    );
    let error_message = envelope["error"]["message"]
        .as_str()
        .expect("error message string");
    assert!(
        error_message.contains("collapsed 1 duplicate conversation(s)"),
        "the failed attempt must prove conversations_removed > 0: {error_message}"
    );
    assert!(
        error_message.contains("failed to rebuild the lexical search index"),
        "error must name the failed surface: {error_message}"
    );
    let hint = envelope["error"]["hint"].as_str().expect("retry hint");
    assert!(
        hint.contains("Retry the same dedup command with --apply"),
        "error must be actionable and name the retry: {hint}"
    );

    let storage = cass_storage::storage::sqlite::FrankenStorage::open_strict_readonly(&db_path)
        .expect("open partially completed archive read-only");
    let conn = storage.raw();
    assert_eq!(
        query_i64(conn, "SELECT COUNT(*) FROM conversations", &[]),
        1,
        "the canonical prefix-twin deletion must remain committed"
    );
    assert_eq!(query_i64(conn, "SELECT COUNT(*) FROM messages", &[]), 2);
    assert_eq!(
        query_i64(
            conn,
            "SELECT COUNT(*) FROM conversations WHERE external_id = 'projects/-proj/retry.jsonl'",
            &[],
        ),
        0
    );
    for key in ["forget_derived_rebuild_pending", "lexical_rebuild_pending"] {
        assert_eq!(
            query_i64(
                conn,
                &format!("SELECT COUNT(*) FROM meta WHERE key = '{key}' AND value = '1'"),
                &[],
            ),
            1,
            "{key} must remain durably set after the lexical failure"
        );
    }
    assert_eq!(
        query_i64(conn, "SELECT COUNT(*) FROM fts_messages", &[]),
        query_i64(conn, "SELECT COUNT(*) FROM messages", &[]),
        "the committed FTS rebuild must already match surviving canonical messages"
    );
    assert_eq!(
        query_i64(
            conn,
            "SELECT COALESCE(SUM(message_count), 0) FROM usage_daily",
            &[],
        ),
        2,
        "analytics rollup rebuild must be committed even though lexical publication failed"
    );
    let day_id = cass_storage::storage::sqlite::FrankenStorage::day_id_from_millis(ts_ms);
    let canonical_chars = query_i64(
        conn,
        "SELECT COALESCE(SUM(LENGTH(CAST(content AS BLOB))), 0) FROM messages",
        &[],
    );
    let daily_row: Vec<i64> = conn
        .query_row_map(
            "SELECT session_count, message_count, total_chars FROM daily_stats
             WHERE day_id = ?1 AND agent_slug = 'all' AND source_id = 'all'",
            coding_agent_search::franken_sync::params![day_id],
            |row| {
                Ok(vec![
                    row.get_typed(0)?,
                    row.get_typed(1)?,
                    row.get_typed(2)?,
                ])
            },
        )
        .expect("global daily_stats row after partial dedup");
    assert_eq!(
        daily_row,
        vec![1, 2, canonical_chars],
        "daily_stats rebuild must be committed after canonical deletion"
    );
    let token_expected: Vec<i64> = conn
        .query_row_map(
            "SELECT COUNT(*), COALESCE(SUM(total_tokens), 0) FROM token_usage",
            &[],
            |row| Ok(vec![row.get_typed(0)?, row.get_typed(1)?]),
        )
        .expect("canonical token totals after partial dedup");
    assert_eq!(
        token_expected[0],
        query_i64(conn, "SELECT COUNT(*) FROM messages", &[]),
        "token_usage keeps one ledger row per surviving canonical message and none for the dropped twin"
    );
    let token_actual: Vec<i64> = conn
        .query_row_map(
            "SELECT api_call_count, grand_total_tokens, session_count FROM token_daily_stats
             WHERE day_id = ?1 AND agent_slug = 'all' AND source_id = 'all' AND model_family = 'all'",
            coding_agent_search::franken_sync::params![day_id],
            |row| Ok(vec![row.get_typed(0)?, row.get_typed(1)?, row.get_typed(2)?]),
        )
        .expect("global token_daily_stats row after partial dedup");
    assert_eq!(
        token_actual,
        vec![token_expected[0], token_expected[1], 1],
        "token_daily_stats rebuild must be committed after canonical deletion"
    );
    storage
        .close_without_checkpoint()
        .expect("close partial archive reader");

    // The restored on-disk generation is still stale, but fail-closed canonical
    // hydration must strip the dropped twin rather than serving it.
    let stale_client = SearchClient::open_with_options(
        &index_path,
        Some(&db_path),
        SearchClientOptions {
            enable_reload: false,
            enable_warm: false,
            strict_read_only: true,
        },
    )
    .expect("open stale lexical client")
    .expect("stale lexical index exists");
    let stale_hits = stale_client
        .search(
            "dedupretrypublishneedle",
            SearchFilters::default(),
            10,
            0,
            FieldMask::FULL,
        )
        .expect("search stale lexical generation through canonical hydration");
    let stale_ids: Vec<i64> = stale_hits
        .iter()
        .filter_map(|hit| hit.conversation_id)
        .collect();
    assert_eq!(
        stale_ids,
        vec![keep],
        "durable rebuild debt must strip dropped twin {drop_id} from the stale lexical generation: {stale_hits:?}"
    );
    drop(stale_client);

    let retried = run_dedup();
    assert!(
        retried.status.success(),
        "dedup retry must converge once the publish blockage is removed: stdout={} stderr={}",
        String::from_utf8_lossy(&retried.stdout),
        String::from_utf8_lossy(&retried.stderr)
    );
    let receipt: Value = serde_json::from_slice(&retried.stdout).expect("dedup retry json receipt");
    assert_eq!(
        receipt["conversations_collapsed"].as_u64(),
        Some(0),
        "the retry must find no new prefix twins because deletion already committed: {receipt:#}"
    );
    assert_eq!(receipt["messages_removed"].as_u64(), Some(0), "{receipt:#}");
    assert_eq!(
        receipt["misattributed_mirror"]["conversations_removed"].as_u64(),
        Some(0),
        "{receipt:#}"
    );
    for key in [
        "lexical_rebuilt",
        "fts_rebuilt",
        "analytics_rebuilt",
        "daily_stats_rebuilt",
        "token_daily_stats_rebuilt",
    ] {
        assert_eq!(
            receipt[key].as_bool(),
            Some(true),
            "retry must service durable derived rebuild debt via {key}: {receipt:#}"
        );
    }
    assert_eq!(
        receipt["lexical_rebuild_pending"].as_bool(),
        Some(false),
        "{receipt:#}"
    );

    let storage = cass_storage::storage::sqlite::FrankenStorage::open_strict_readonly(&db_path)
        .expect("open converged archive read-only");
    let conn = storage.raw();
    for key in ["forget_derived_rebuild_pending", "lexical_rebuild_pending"] {
        assert_eq!(
            query_i64(
                conn,
                &format!("SELECT COUNT(*) FROM meta WHERE key = '{key}'"),
                &[],
            ),
            0,
            "{key} must be cleared after the retry publishes the lexical generation"
        );
    }
    storage
        .close_without_checkpoint()
        .expect("close converged archive reader");

    let rebuilt_client = SearchClient::open_with_options(
        &index_path,
        Some(&db_path),
        SearchClientOptions {
            enable_reload: false,
            enable_warm: false,
            strict_read_only: true,
        },
    )
    .expect("open rebuilt lexical client")
    .expect("rebuilt lexical index exists");
    let rebuilt_hits = rebuilt_client
        .search(
            "dedupretrypublishneedle",
            SearchFilters::default(),
            10,
            0,
            FieldMask::FULL,
        )
        .expect("search rebuilt lexical generation");
    let rebuilt_ids: Vec<i64> = rebuilt_hits
        .iter()
        .filter_map(|hit| hit.conversation_id)
        .collect();
    assert_eq!(
        rebuilt_ids,
        vec![keep],
        "the retried lexical publication must contain only survivor {keep}, not dropped twin {drop_id}: {rebuilt_hits:?}"
    );
}
