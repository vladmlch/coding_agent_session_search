#[allow(unused_imports)]
use super::*;
#[allow(unused_imports)]
use crate::lib_doctor::*;
#[allow(unused_imports)]
use std::path::{Path, PathBuf};

fn interrupted_journal_item(
    suffix: &str,
    source_path: &Path,
    target_path: &Path,
    candidate_backup_path: &Path,
    live_backup_path: &Path,
    candidate_bytes: Option<&[u8]>,
    live_bytes: Option<&[u8]>,
) -> serde_json::Value {
    serde_json::json!({
        "suffix": suffix,
        "source_path": source_path.display().to_string(),
        "target_path": target_path.display().to_string(),
        "candidate_backup_path": candidate_backup_path.display().to_string(),
        "live_backup_path": live_backup_path.display().to_string(),
        "candidate_exists": candidate_bytes.is_some(),
        "live_exists": live_bytes.is_some(),
        "expected_candidate_blake3": candidate_bytes.map(|bytes| blake3::hash(bytes).to_hex().to_string()),
        "candidate_blake3": candidate_bytes.map(|bytes| blake3::hash(bytes).to_hex().to_string()),
        "candidate_bytes": candidate_bytes.map_or(0, |bytes| bytes.len() as u64),
        "expected_live_blake3": live_bytes.map(|bytes| blake3::hash(bytes).to_hex().to_string()),
        "live_backup_blake3": live_bytes.map(|bytes| blake3::hash(bytes).to_hex().to_string()),
    })
}

fn seed_interrupted_promotion_journal(
    data_dir: &Path,
    promotion_id: &str,
    target_bytes: &[u8],
    candidate_bytes: &[u8],
    prior_live_bytes: &[u8],
    include_stale_shm: bool,
) -> (PathBuf, PathBuf) {
    std::fs::create_dir_all(data_dir).expect("create data dir");
    let db_path = data_dir.join("agent_search.db");
    std::fs::write(&db_path, target_bytes).expect("write interrupted target db");
    let shm_path = data_dir.join("agent_search.db-shm");
    if include_stale_shm {
        std::fs::write(&shm_path, b"stale prior shm").expect("write stale shm");
    }

    let promotion_dir = doctor_candidate_promotion_root(data_dir).join(promotion_id);
    let backup_dir = promotion_dir.join("backup");
    let live_backup_dir = backup_dir.join("live");
    let candidate_backup_dir = backup_dir.join("candidate");
    std::fs::create_dir_all(&live_backup_dir).expect("create live backup dir");
    std::fs::create_dir_all(&candidate_backup_dir).expect("create candidate backup dir");
    let live_backup = live_backup_dir.join("agent_search.db");
    std::fs::write(&live_backup, prior_live_bytes).expect("write live backup");
    let candidate_backup = candidate_backup_dir.join("candidate.db");
    std::fs::write(&candidate_backup, candidate_bytes).expect("write candidate backup");
    let candidate_source = promotion_dir.join("moved-candidate.db");

    let mut items = vec![interrupted_journal_item(
        "",
        &candidate_source,
        &db_path,
        &candidate_backup,
        &live_backup,
        Some(candidate_bytes),
        Some(prior_live_bytes),
    )];
    if include_stale_shm {
        let shm_live_backup = live_backup_dir.join("agent_search.db-shm");
        std::fs::write(&shm_live_backup, b"prior shm").expect("write shm backup");
        let shm_candidate_backup = candidate_backup_dir.join("candidate.db-shm");
        items.push(interrupted_journal_item(
            "-shm",
            &promotion_dir.join("missing-candidate.db-shm"),
            &shm_path,
            &shm_candidate_backup,
            &shm_live_backup,
            None,
            Some(b"prior shm"),
        ));
    }

    let intent = serde_json::json!({
        "schema_version": 1,
        "event": "intent",
        "phase": "prepared",
        "promotion_id": promotion_id,
        "candidate_id": "startup-test-candidate",
        "backup_dir": backup_dir.display().to_string(),
        "items": items,
    });
    std::fs::create_dir_all(&promotion_dir).expect("create promotion dir");
    std::fs::write(
        promotion_dir.join("phase-journal.jsonl"),
        format!(
            "{}\n",
            serde_json::to_string(&intent).expect("encode intent")
        ),
    )
    .expect("write interrupted phase journal");
    (db_path, promotion_dir)
}

#[test]
fn recovered_applied_completion_syncs_promoted_targets_before_terminal_marker() {
    let temp = tempfile::tempdir().expect("tempdir");
    let data_dir = temp.path().join("cass-data");
    let (_db_path, promotion_dir) = seed_interrupted_promotion_journal(
        &data_dir,
        "recovered-applied-sync",
        b"candidate bytes already live",
        b"candidate bytes already live",
        b"prior live bytes",
        false,
    );

    doctor_test_inject_next_file_sync_failure();
    let error = doctor_candidate_promotion_recover_interrupted_journals(&data_dir)
        .expect_err("an injected target sync failure must block the terminal marker");
    assert!(
        error.contains("injected test failure syncing recovered promoted target"),
        "unexpected recovery error: {error}"
    );
    let journal = std::fs::read_to_string(promotion_dir.join("phase-journal.jsonl"))
        .expect("read phase journal");
    assert!(
        !journal.contains("\"phase\":\"recovered_applied\""),
        "terminal marker was stamped before target durability completed: {journal}"
    );
    assert!(
        journal.contains("\"phase\":\"recovery_failed\""),
        "sync failure must be journaled truthfully: {journal}"
    );

    let recovered = doctor_candidate_promotion_recover_interrupted_journals(&data_dir)
        .expect("recovery completes once target sync succeeds");
    assert_eq!(recovered.len(), 1);
    let journal = std::fs::read_to_string(promotion_dir.join("phase-journal.jsonl"))
        .expect("read completed phase journal");
    assert!(journal.contains("\"phase\":\"recovered_applied\""));
}

#[test]
fn recovered_applied_completion_removes_stale_live_shm() {
    let temp = tempfile::tempdir().expect("tempdir");
    let data_dir = temp.path().join("cass-data");
    let (_db_path, promotion_dir) = seed_interrupted_promotion_journal(
        &data_dir,
        "recovered-applied-stale-shm",
        b"candidate bytes already live",
        b"candidate bytes already live",
        b"prior live bytes",
        true,
    );

    let recovered = doctor_candidate_promotion_recover_interrupted_journals(&data_dir)
        .expect("complete a fully promoted bundle with a stale shm");
    assert_eq!(recovered.len(), 1);
    assert!(
        !data_dir.join("agent_search.db-shm").exists(),
        "stale shm from the replaced DB generation must not survive"
    );
    let journal = std::fs::read_to_string(promotion_dir.join("phase-journal.jsonl"))
        .expect("read completed phase journal");
    assert!(journal.contains("\"phase\":\"recovered_applied\""));
}

#[test]
fn read_only_startup_detection_reports_unfinished_journal_without_mutating_it() {
    let temp = tempfile::tempdir().expect("tempdir");
    let data_dir = temp.path().join("cass-data");
    let (db_path, promotion_dir) = seed_interrupted_promotion_journal(
        &data_dir,
        "read-only-unfinished",
        b"half promoted bytes",
        b"complete candidate bytes",
        b"prior live bytes",
        false,
    );
    let journal_before = std::fs::read(promotion_dir.join("phase-journal.jsonl"))
        .expect("read journal before detection");

    let reconciliation = doctor_candidate_promotion_reconcile_at_run_start(&data_dir, false);

    assert!(!reconciliation.recovery_attempted);
    assert_eq!(reconciliation.error, None);
    assert_eq!(reconciliation.unfinished_journals.len(), 1);
    assert_eq!(
        reconciliation.unfinished_journals[0].promotion_id,
        "read-only-unfinished"
    );
    assert_eq!(
        std::fs::read(&db_path).expect("target remains untouched"),
        b"half promoted bytes"
    );
    assert_eq!(
        std::fs::read(promotion_dir.join("phase-journal.jsonl"))
            .expect("journal remains untouched"),
        journal_before
    );
}

#[test]
fn mutating_startup_reconciliation_rolls_back_interrupted_journal() {
    let temp = tempfile::tempdir().expect("tempdir");
    let data_dir = temp.path().join("cass-data");
    let (db_path, promotion_dir) = seed_interrupted_promotion_journal(
        &data_dir,
        "mutating-startup-rollback",
        b"half promoted bytes",
        b"complete candidate bytes",
        b"prior live bytes",
        false,
    );

    let reconciliation = doctor_candidate_promotion_reconcile_at_run_start(&data_dir, true);

    assert!(reconciliation.recovery_attempted);
    assert_eq!(reconciliation.error, None);
    assert_eq!(reconciliation.recovered.len(), 1);
    assert_eq!(
        std::fs::read(&db_path).expect("read rolled-back target"),
        b"prior live bytes"
    );
    let journal = std::fs::read_to_string(promotion_dir.join("phase-journal.jsonl"))
        .expect("read recovered phase journal");
    assert!(journal.contains("\"phase\":\"recovered\""));
}

#[test]
fn mutating_startup_reconciliation_fails_closed_when_journal_root_cannot_be_scanned() {
    let temp = tempfile::tempdir().expect("tempdir");
    let data_dir = temp.path().join("cass-data");
    std::fs::create_dir_all(data_dir.join("doctor")).expect("create doctor dir");
    std::fs::write(
        data_dir.join("doctor").join("candidate-promotions"),
        b"not a directory",
    )
    .expect("replace journal root with a regular file");

    let reconciliation = doctor_candidate_promotion_reconcile_at_run_start(&data_dir, true);

    assert!(reconciliation.recovery_attempted);
    assert!(
        reconciliation
            .error
            .as_deref()
            .is_some_and(|error| error.contains("failed to scan candidate promotion journal root")),
        "scan failure must be explicit so mutating repair fails closed: {reconciliation:?}"
    );
    assert!(reconciliation.recovered.is_empty());
}
