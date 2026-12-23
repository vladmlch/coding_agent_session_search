use assert_cmd::Command;

use clap::Parser;

use coding_agent_search::storage::sqlite::SqliteStorage;

use coding_agent_search::{Cli, Commands};

use fs2::FileExt;

use predicates::str::contains;

use serial_test::serial;

use std::fs;

use std::fs::OpenOptions;

use tempfile::TempDir;

mod util;

fn run_on_large_stack<T, F>(f: F) -> T
where
    F: FnOnce() -> T + Send + 'static,
    T: Send + 'static,
{
    let handle = std::thread::Builder::new()
        .name("cass-cli-index-parse-test".to_string())
        .stack_size(16 * 1024 * 1024)
        .spawn(f)
        .expect("spawn large-stack test thread");
    match handle.join() {
        Ok(value) => value,
        Err(panic) => std::panic::resume_unwind(panic),
    }
}

fn parse_cli_ok<const N: usize>(args: [&'static str; N], context: &'static str) -> Cli {
    run_on_large_stack(move || <Cli as Parser>::try_parse_from(args).expect(context))
}

fn base_cmd(temp_home: &std::path::Path) -> Command {
    let mut cmd = Command::new(assert_cmd::cargo::cargo_bin!("cass"));
    // Isolate connectors by pointing HOME and XDG vars to temp dir
    cmd.env("HOME", temp_home);
    cmd.env("XDG_DATA_HOME", temp_home.join(".local/share"));
    cmd.env("XDG_CONFIG_HOME", temp_home.join(".config"));
    // Specific overrides if needed (some might fallback to other paths, but HOME usually covers it)
    cmd.env("CODEX_HOME", temp_home.join(".codex"));
    // HOME does not isolate Claude Code on Windows (its home comes from the
    // profile known folder) or under an inherited CLAUDE_CONFIG_DIR; either
    // way the host's real sessions would be indexed into the test archive.
    cmd.env("CLAUDE_CONFIG_DIR", temp_home.join(".claude"));
    // Once the data dir holds agent_search.db, the Aider connector's default
    // roots are the working directory (depth 5) and HOME. Inheriting the test
    // runner's cwd, the checkout root, indexed its Aider histories
    // (tests/fixtures/aider, plus a git-ignored one a checkout may hold) into
    // every archive here, so exact conversation counts failed. A test that
    // needs a different working directory still sets its own.
    cmd.current_dir(temp_home);
    cmd
}

/// Creates a Codex session file with the modern envelope format.
fn codex_iso_timestamp(ts_ms: u64) -> String {
    let ts_ms_i64 = i64::try_from(ts_ms).unwrap_or(i64::MAX);
    chrono::DateTime::from_timestamp_millis(ts_ms_i64)
        .unwrap_or_else(chrono::Utc::now)
        .to_rfc3339()
}

fn make_codex_session(
    root: &std::path::Path,
    date_path: &str,
    filename: &str,
    content: &str,
) -> std::path::PathBuf {
    let sessions = root.join(format!("sessions/{date_path}"));
    fs::create_dir_all(&sessions).unwrap();
    let file = sessions.join(filename);
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    let workspace = root.to_string_lossy();
    let lines = [
        serde_json::json!({
            "timestamp": codex_iso_timestamp(ts),
            "type": "session_meta",
            "payload": {
                "id": filename,
                "cwd": workspace,
                "cli_version": "0.42.0"
            }
        }),
        serde_json::json!({
            "timestamp": codex_iso_timestamp(ts + 1_000),
            "type": "response_item",
            "payload": {
                "type": "message",
                "role": "user",
                "content": [{ "type": "input_text", "text": content }]
            }
        }),
        serde_json::json!({
            "timestamp": codex_iso_timestamp(ts + 2_000),
            "type": "response_item",
            "payload": {
                "type": "message",
                "role": "assistant",
                "content": [{ "type": "text", "text": format!("{content}_response") }]
            }
        }),
    ];
    let mut sample = String::new();
    for line in lines {
        sample.push_str(&serde_json::to_string(&line).unwrap());
        sample.push('\n');
    }
    fs::write(&file, sample).unwrap();
    file
}

/// GH #439 / WS-B.2c: the post-publish fallback-FTS repair runs after the
/// lexical generation is published, in phase 0, and used to emit no liveness
/// signal — so the stall watchdog killed healthy `cass index --full` runs on
/// large archives with exit 70. The repair now ticks the indexer heartbeat per
/// page. This test pins the contract on both sides with the watchdog cranked
/// down to seconds:
///
/// - Positive observable: with `CASS_FTS_REBUILD_BATCH_SIZE=1` and a 4 s sleep
///   per page, a four-message archive spends about 20 s inside the repair
///   (five pages) under a 20 s abort threshold, and still exits 0, because
///   every page
///   ticks the heartbeat. The elapsed-time floor proves the repair actually
///   paged (a skipped repair would finish in well under 8 s and fail here).
/// - Planted negative: a repair that parks for 40 s before its first page
///   without ticking is the shape of a genuine wedge; the watchdog aborts it
///   with exit 70 and the `index-stalled` error envelope on stderr.
///
/// No-claim: this does not measure the reporter's 5,256-conversation corpus;
/// it proves the liveness mechanism, not its scale.
fn fts_repair_liveness_index_cmd(home: &std::path::Path, data_dir: &std::path::Path) -> Command {
    let mut cmd = base_cmd(home);
    cmd.current_dir(home);
    cmd.args([
        "index",
        "--full",
        "--json",
        "--no-progress-events",
        "--progress-interval-ms",
        "250",
        "--data-dir",
    ])
    .arg(data_dir)
    .env("CASS_AUTO_REFRESH", "0")
    .env("CASS_FTS_REBUILD_BATCH_SIZE", "1")
    // Loose enough for the pre-index phases on a loaded worker machine (the
    // first attempt used 2 s / 6 s and was aborted during connector scanning),
    // tight enough that the repair's 20 s of injected work exceeds it.
    .env("CASS_INDEX_STALL_DETECT_SECS", "5")
    .env("CASS_INDEX_STALL_ABORT_SECS", "20")
    .env("CASS_INDEX_FINALIZE_ABORT_SECS", "20");
    cmd
}

fn seed_fts_liveness_sessions(home: &std::path::Path) {
    let codex_root = home.join(".codex");
    make_codex_session(
        &codex_root,
        "2026/09/01",
        "rollout-liveness-a.jsonl",
        "fts liveness alpha",
    );
    make_codex_session(
        &codex_root,
        "2026/09/01",
        "rollout-liveness-b.jsonl",
        "fts liveness beta",
    );
}

fn seed_db_without_fts_shadow(data_dir: &std::path::Path) {
    use coding_agent_search::franken_sync::compat::{ConnectionExt, RowExt};
    use coding_agent_search::storage::sqlite::FrankenStorage;

    let db_path = data_dir.join("agent_search.db");
    let storage = FrankenStorage::open(&db_path).expect("precreate archive without FTS shadow");
    storage
        .raw()
        .execute("DROP TABLE IF EXISTS fts_messages;")
        .expect("drop schema-v1 fts_messages before full index");
    let fts_count: i64 = storage
        .raw()
        .query_row_map(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'fts_messages'",
            &[],
            |row| row.get_typed(0),
        )
        .expect("verify fts_messages absence");
    assert_eq!(
        fts_count, 0,
        "fts_messages must be absent in sqlite_master before index --full"
    );
    storage.close().expect("close precreated archive");
}

fn assert_gh413_fts_shadow_bound(legacy_checkpoint: bool) {
    use coding_agent_search::franken_sync::compat::RowExt;

    let tmp = TempDir::new().unwrap();
    let home = tmp.path();
    let data_dir = home.join("cass_data");
    fs::create_dir_all(&data_dir).unwrap();
    seed_fts_liveness_sessions(home);

    // Seed with an unbounded shadow first, so the bounded run below exercises
    // the preflight drop of an existing, populated shadow.
    let seed = base_cmd(home)
        .current_dir(home)
        .args([
            "index",
            "--full",
            "--json",
            "--no-progress-events",
            "--data-dir",
        ])
        .arg(&data_dir)
        .env("CASS_AUTO_REFRESH", "0")
        .env("CASS_FTS_SHADOW_MAX_MESSAGES", "0")
        .output()
        .expect("seed the archive with a shadow");
    assert!(
        seed.status.success(),
        "seed failed: {}",
        String::from_utf8_lossy(&seed.stderr)
    );

    let db_path = data_dir.join("agent_search.db");
    let canonical_rows = || {
        let storage = SqliteStorage::open_readonly(&db_path).unwrap();
        let rows = ["conversations", "messages"].map(|table| {
            storage
                .raw()
                .query(&format!("SELECT * FROM {table} ORDER BY id"))
                .unwrap()
                .into_iter()
                .map(|row| row.values().to_vec())
                .collect::<Vec<_>>()
        });
        storage.close_without_checkpoint().unwrap();
        rows
    };
    let canonical_before = canonical_rows();
    assert_eq!(canonical_before[0].len(), 2);
    assert!(canonical_before[1].len() > 1);
    {
        let storage = SqliteStorage::open_readonly(&db_path).unwrap();
        let shadow_rows = storage
            .raw()
            .query("SELECT COUNT(*) FROM fts_messages")
            .unwrap();
        assert!(
            shadow_rows[0].get_typed::<i64>(0).unwrap() > 1,
            "the bounded run must start with a populated oversized shadow"
        );
        storage.close_without_checkpoint().unwrap();
    }

    let checkpoint_path = coding_agent_search::search::tantivy::expected_index_dir(&data_dir)
        .join(".lexical-rebuild-state.json");
    let initial_checkpoint: serde_json::Value =
        serde_json::from_slice(&fs::read(&checkpoint_path).unwrap()).unwrap();
    assert_eq!(initial_checkpoint["completed"], true);
    if legacy_checkpoint {
        // The original GH #413 archive had a matching-path checkpoint of the
        // current version without execution_mode. A copied checkpoint with
        // the old path takes the ordinary writable route and cannot exercise
        // this regression.
        let mut legacy = initial_checkpoint.clone();
        assert_eq!(legacy["version"], 3);
        assert_eq!(
            legacy["db"]["db_path"].as_str().unwrap(),
            fs::canonicalize(&db_path).unwrap().to_str().unwrap()
        );
        legacy["completed"] = false.into();
        legacy["committed_offset"] = 0.into();
        legacy["processed_conversations"] = 0.into();
        legacy["indexed_docs"] = 0.into();
        legacy["committed_conversation_id"] = serde_json::Value::Null;
        legacy["committed_meta_fingerprint"] = serde_json::Value::Null;
        legacy["pending"] = serde_json::Value::Null;
        legacy.as_object_mut().unwrap().remove("execution_mode");
        fs::write(&checkpoint_path, serde_json::to_vec(&legacy).unwrap()).unwrap();
    }

    let bounded = base_cmd(home)
        .current_dir(home)
        .args(["index", "--json", "--no-progress-events", "--data-dir"])
        .arg(&data_dir)
        .env("CASS_AUTO_REFRESH", "0")
        .env("CASS_FTS_SHADOW_MAX_MESSAGES", "1")
        .output()
        .expect("run an incremental index under a one-message shadow bound");
    assert!(
        bounded.status.success(),
        "dropping an oversized shadow must not fail the run: {}",
        String::from_utf8_lossy(&bounded.stderr)
    );

    let bounded_json: serde_json::Value =
        serde_json::from_slice(&bounded.stdout).expect("bounded index output is JSON");
    let strategy_reason = &bounded_json["indexing_stats"]["lexical_strategy_reason"];
    if legacy_checkpoint {
        assert_eq!(
            strategy_reason, "readonly_fast_resume_incomplete_nonresumable_lexical_rebuild",
            "the legacy fixture must exercise the readonly restart: {bounded_json}"
        );
    } else {
        assert_ne!(
            strategy_reason, "readonly_fast_resume_incomplete_nonresumable_lexical_rebuild",
            "the original test must retain ordinary-path coverage: {bounded_json}"
        );
    }
    // Inspect completion before search, which can repair a stale generation.
    let checkpoint: serde_json::Value =
        serde_json::from_slice(&fs::read(&checkpoint_path).unwrap()).unwrap();
    assert_eq!(checkpoint["completed"], true, "{checkpoint}");
    assert_eq!(
        checkpoint["execution_mode"], "shared_writer",
        "{checkpoint}"
    );
    for field in ["db_path", "total_conversations", "storage_fingerprint"] {
        assert_eq!(
            checkpoint["db"][field], initial_checkpoint["db"][field],
            "the completed checkpoint must preserve canonical {field}: {checkpoint}"
        );
    }
    assert_eq!(
        checkpoint["db"]["total_messages"].as_u64().unwrap(),
        canonical_before[1].len() as u64,
        "the completed checkpoint must retain the exact canonical message count"
    );
    assert_eq!(
        checkpoint["indexed_docs"],
        initial_checkpoint["indexed_docs"]
    );
    assert_eq!(
        canonical_rows(),
        canonical_before,
        "shadow preflight and lexical rebuild must preserve every canonical row and field"
    );

    let status = base_cmd(home)
        .current_dir(home)
        .args(["status", "--json", "--data-dir"])
        .arg(&data_dir)
        .env("CASS_AUTO_REFRESH", "0")
        .output()
        .expect("status after the drop");
    let status_json: serde_json::Value =
        serde_json::from_slice(&status.stdout).expect("status --json output is JSON");
    // GH #495: the drop over the bound is a settled retirement. Status keeps
    // the reason but does not report it as a pending repair.
    let pending = &status_json["index"]["fallback_fts_repair"];
    assert_eq!(
        pending["pending"],
        serde_json::json!(false),
        "a retired shadow is not a pending repair: {status_json}"
    );
    assert_eq!(
        pending["retired_not_viable"],
        serde_json::json!(true),
        "status must carry the dropped-shadow marker: {status_json}"
    );
    assert!(
        pending["detail"]
            .as_str()
            .is_some_and(|detail| detail.contains("not viable on this engine")),
        "the persisted detail names the bound: {pending}"
    );

    let doctor = base_cmd(home)
        .current_dir(home)
        .args(["doctor", "--json", "--data-dir"])
        .arg(&data_dir)
        .env("CASS_AUTO_REFRESH", "0")
        .output()
        .expect("doctor after the drop");
    let doctor_json: serde_json::Value =
        serde_json::from_slice(&doctor.stdout).expect("doctor --json output is JSON");
    let fts_check = doctor_json["checks"]
        .as_array()
        .and_then(|checks| checks.iter().find(|check| check["name"] == "fts_table"))
        .cloned()
        .unwrap_or_else(|| panic!("doctor must report an fts_table check: {doctor_json}"));
    assert_eq!(fts_check["status"], "pass", "{fts_check}");
    assert!(
        fts_check["message"]
            .as_str()
            .is_some_and(|message| message.contains("dropped on purpose")),
        "doctor says the drop was deliberate: {fts_check}"
    );

    let search = base_cmd(home)
        .current_dir(home)
        .args(["search", "liveness", "--json", "--data-dir"])
        .arg(&data_dir)
        .env("CASS_AUTO_REFRESH", "0")
        .output()
        .expect("search without a shadow");
    assert!(
        search.status.success(),
        "search failed without the shadow: {}",
        String::from_utf8_lossy(&search.stderr)
    );
    let search_json: serde_json::Value =
        serde_json::from_slice(&search.stdout).expect("search --json output is JSON");
    let sessions: std::collections::BTreeSet<&str> = search_json["hits"]
        .as_array()
        .map(|hits| {
            hits.iter()
                .filter_map(|hit| hit["source_path"].as_str())
                .collect()
        })
        .unwrap_or_default();
    assert_eq!(
        sessions.len(),
        2,
        "Quill answers the search for both seeded sessions with the shadow gone: {search_json}"
    );

    // The corpus fits again (bound lifted): the next full run recreates the
    // shadow and clears the marker.
    let recreate = base_cmd(home)
        .current_dir(home)
        .args([
            "index",
            "--full",
            "--json",
            "--no-progress-events",
            "--data-dir",
        ])
        .arg(&data_dir)
        .env("CASS_AUTO_REFRESH", "0")
        .env("CASS_FTS_SHADOW_MAX_MESSAGES", "0")
        .output()
        .expect("full index with the bound lifted");
    assert!(
        recreate.status.success(),
        "recreate run failed: {}",
        String::from_utf8_lossy(&recreate.stderr)
    );
    let status = base_cmd(home)
        .current_dir(home)
        .args(["status", "--json", "--data-dir"])
        .arg(&data_dir)
        .env("CASS_AUTO_REFRESH", "0")
        .output()
        .expect("status after the recreate");
    let status_json: serde_json::Value =
        serde_json::from_slice(&status.stdout).expect("status --json output is JSON");
    assert!(
        status_json["index"].get("fallback_fts_repair").is_none(),
        "a recreated shadow leaves no marker: {status_json}"
    );
}

fn gh453_assert_reclamation_after_grace(publish_during_grace: bool) {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path();
    let data_dir = home.join("cass_data");
    fs::create_dir_all(&data_dir).unwrap();
    let codex_root = home.join(".codex");

    // Two rounds have retired the original fold and leave room for one new
    // segment below the four-segment merge threshold. The quiet control keeps
    // its original three-round fixture.
    let rounds = if publish_during_grace { 2 } else { 3 };
    let before = gh453_run_rounds(home, &data_dir, &codex_root, rounds);
    assert!(before.retired_segment_files > 0, "{before:?}");
    eprintln!("gh453: before grace: {before:?}");
    let grace_start = std::time::Instant::now();
    let recent_publication_start = if publish_during_grace {
        let index_dir = coding_agent_search::search::tantivy::expected_index_dir(&data_dir);
        let manifest_before = fs::read(index_dir.join("MANIFEST")).expect("published manifest");
        std::thread::sleep(std::time::Duration::from_secs(150));
        make_codex_session(
            &codex_root,
            "2026/09/07",
            "rollout-453-during-grace.jsonl",
            "reclaimprobe publication during grace",
        );
        let publication_start = std::time::Instant::now();
        let run = base_cmd(home)
            .current_dir(home)
            .args(["index", "--json", "--no-progress-events", "--data-dir"])
            .arg(&data_dir)
            .env("CASS_AUTO_REFRESH", "0")
            .output()
            .expect("publish during the retirement grace period");
        assert!(
            run.status.success(),
            "publication failed: stdout={} stderr={}",
            String::from_utf8_lossy(&run.stdout),
            String::from_utf8_lossy(&run.stderr)
        );
        assert_ne!(
            fs::read(index_dir.join("MANIFEST")).expect("successor manifest"),
            manifest_before,
            "the intervening index must publish a successor generation"
        );
        assert!(
            grace_start.elapsed() < std::time::Duration::from_secs(300),
            "the intervening publication must finish before the original grace expires"
        );
        let during = gh453_snapshot(home, &data_dir);
        assert_eq!(
            during.retired_segment_files, before.retired_segment_files,
            "this fixture must preserve the original retired population: {during:?}"
        );
        Some(publication_start)
    } else {
        None
    };
    std::thread::sleep(std::time::Duration::from_secs(305).saturating_sub(grace_start.elapsed()));

    let gc = base_cmd(home)
        .current_dir(home)
        .args(["index", "--gc", "--json", "--data-dir"])
        .arg(&data_dir)
        .env("CASS_AUTO_REFRESH", "0")
        .output()
        .expect("cass index --gc");
    if let Some(publication_start) = recent_publication_start {
        assert!(
            publication_start.elapsed() < std::time::Duration::from_secs(300),
            "GC must finish while the intervening publication is younger than the grace period"
        );
    }
    assert!(
        gc.status.success(),
        "{}",
        String::from_utf8_lossy(&gc.stderr)
    );
    let gc_json: serde_json::Value = serde_json::from_slice(&gc.stdout).expect("gc json");
    eprintln!("gh453: gc report: {gc_json}");
    let after = gh453_snapshot(home, &data_dir);
    eprintln!("gh453: after gc: {after:?}");
    assert_eq!(after.retired_segment_files, 0, "{after:?}");
    assert_eq!(after.segment_files, after.live_segments, "{after:?}");
    assert!(
        gc_json["reclaimed_files"].as_u64().unwrap_or(0) >= before.retired_segment_files,
        "{gc_json}"
    );

    // Search still answers over the consolidated generation.
    let search = base_cmd(home)
        .current_dir(home)
        .args([
            "search",
            "reclaimprobe",
            "--json",
            "--limit",
            "200",
            "--mode",
            "lexical",
        ])
        .args(["--color=never", "--data-dir"])
        .arg(&data_dir)
        .output()
        .expect("search after gc");
    assert!(search.status.success());
    let hits: serde_json::Value = serde_json::from_slice(&search.stdout).expect("search json");
    assert!(
        hits["hits"].as_array().is_some_and(|hits| hits.len() >= 3),
        "{hits}"
    );
    if publish_during_grace {
        assert!(
            hits["hits"]
                .as_array()
                .is_some_and(|hits| hits.iter().any(|hit| {
                    hit["source_path"]
                        .as_str()
                        .is_some_and(|path| path.ends_with("rollout-453-during-grace.jsonl"))
                })),
            "the intervening publication must remain searchable after GC: {hits}"
        );
    }
}

#[derive(Debug)]
struct Gh453Snapshot {
    segment_files: u64,
    live_segments: u64,
    retired_segment_files: u64,
    retired_segment_bytes: u64,
    lexical_index_bytes: u64,
    lexical_rebuild_basis_bytes: u64,
    recursive_index_bytes: u64,
    db_bundle_bytes: u64,
    db_growth_allowance_bytes: u64,
    migration_copy_bytes: u64,
    required_bytes: u64,
    notes: Vec<String>,
}

/// A fragmenting full build (one segment per conversation, final merge
/// skipped -- the gh441 fixture), then `rounds` incremental `cass index`
/// runs with one new session each and no pause between them. The first
/// incremental's maintenance pass folds the fragmented run; the next run's
/// publication drops the folded inputs from `MANIFEST.prev` and stamps
/// their retirement receipts; every run after that finds them inside the
/// engine's grace period.
fn gh453_run_rounds(
    home: &std::path::Path,
    data_dir: &std::path::Path,
    codex_root: &std::path::Path,
    rounds: usize,
) -> Gh453Snapshot {
    for n in 0..8 {
        make_codex_session(
            codex_root,
            "2026/09/05",
            &format!("rollout-453-seed-{n}.jsonl"),
            &format!("reclaimprobe seed {n}"),
        );
    }
    let fragment = base_cmd(home)
        .current_dir(home)
        .args([
            "index",
            "--full",
            "--json",
            "--no-progress-events",
            "--data-dir",
        ])
        .arg(data_dir)
        .env("CASS_AUTO_REFRESH", "0")
        .env("CASS_TEST_SKIP_POST_RUN_LEXICAL_MAINTENANCE", "1")
        .env("CASS_TANTIVY_REBUILD_BATCH_FETCH_CONVERSATIONS", "1")
        .env(
            "CASS_TANTIVY_REBUILD_INITIAL_BATCH_FETCH_CONVERSATIONS",
            "1",
        )
        .env("CASS_TANTIVY_REBUILD_COMMIT_EVERY_CONVERSATIONS", "1")
        .env(
            "CASS_TANTIVY_REBUILD_INITIAL_COMMIT_EVERY_CONVERSATIONS",
            "1",
        )
        .output()
        .expect("fragmenting full index");
    assert!(
        fragment.status.success(),
        "fragmenting build failed: stdout={} stderr={}",
        String::from_utf8_lossy(&fragment.stdout),
        String::from_utf8_lossy(&fragment.stderr)
    );
    let fragmented = gh453_snapshot(home, data_dir);
    assert!(
        fragmented.live_segments >= 8,
        "the planted build must be fragmented: {fragmented:?}"
    );

    for round in 0..rounds {
        make_codex_session(
            codex_root,
            "2026/09/06",
            &format!("rollout-453-round-{round}.jsonl"),
            &format!("reclaimprobe round {round}"),
        );
        let run = base_cmd(home)
            .current_dir(home)
            .args(["index", "--json", "--no-progress-events", "--data-dir"])
            .arg(data_dir)
            .env("CASS_AUTO_REFRESH", "0")
            .output()
            .expect("incremental index");
        assert!(
            run.status.success(),
            "round {round} failed: stdout={} stderr={}",
            String::from_utf8_lossy(&run.stdout),
            String::from_utf8_lossy(&run.stderr)
        );
        let snapshot = gh453_snapshot(home, data_dir);
        eprintln!("gh453: after incremental round {round}: {snapshot:?}");
    }
    gh453_snapshot(home, data_dir)
}

fn gh453_snapshot(home: &std::path::Path, data_dir: &std::path::Path) -> Gh453Snapshot {
    let index_dir = coding_agent_search::search::tantivy::expected_index_dir(data_dir);
    let segment_files = coding_agent_search::search::quill_bridge::segment_file_count(&index_dir)
        .expect("published Quill index") as u64;
    let live_segments = coding_agent_search::search::quill_bridge::live_segment_count(&index_dir)
        .expect("published Quill index") as u64;
    let recursive_index_bytes = walkdir::WalkDir::new(data_dir.join("index"))
        .into_iter()
        .filter_map(Result::ok)
        .filter(|entry| entry.file_type().is_file())
        .filter_map(|entry| entry.metadata().ok())
        .map(|metadata| metadata.len())
        .sum();

    let out = base_cmd(home)
        .current_dir(home)
        .args(["doctor", "--check", "--json", "--data-dir"])
        .arg(data_dir)
        .env("CASS_AUTO_REFRESH", "0")
        .output()
        .expect("cass doctor --check --json");
    let payload: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|err| {
        panic!(
            "doctor json: {err}\nstdout={}\nstderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        )
    });
    let readiness = &payload["storage_pressure"]["full_rebuild_readiness"];
    let field = |name: &str| -> u64 {
        readiness[name].as_u64().unwrap_or_else(|| {
            panic!("full_rebuild_readiness.{name} must be an integer: {readiness}")
        })
    };
    Gh453Snapshot {
        segment_files,
        live_segments,
        retired_segment_files: field("retired_segment_files"),
        retired_segment_bytes: field("retired_segment_bytes"),
        lexical_index_bytes: field("lexical_index_bytes"),
        lexical_rebuild_basis_bytes: field("lexical_rebuild_basis_bytes"),
        recursive_index_bytes,
        db_bundle_bytes: field("db_bundle_bytes"),
        db_growth_allowance_bytes: field("db_growth_allowance_bytes"),
        migration_copy_bytes: field("migration_copy_bytes"),
        required_bytes: field("required_bytes"),
        notes: readiness["notes"]
            .as_array()
            .map(|notes| {
                notes
                    .iter()
                    .filter_map(|note| note.as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default(),
    }
}

/// Rows of `sql` as stock SQLite's CLI reads them, strictly read-only.
fn stock_sqlite_json(db: &std::path::Path, sql: &str) -> Vec<serde_json::Value> {
    let output = std::process::Command::new("sqlite3")
        .args(["-readonly", "-json"])
        .arg(db)
        .arg(sql)
        .output()
        .expect("run the stock sqlite3 CLI");
    assert!(
        output.status.success(),
        "sqlite3 {sql:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout).expect("sqlite3 output is UTF-8");
    if stdout.trim().is_empty() {
        return Vec::new();
    }
    serde_json::from_str(&stdout).expect("sqlite3 -json output parses")
}

/// Texts in `expected` with no stored copy, and stored texts nobody wrote.
fn payload_mismatches(expected: &[String], stored: &[String]) -> (usize, usize) {
    let mut remaining = std::collections::HashMap::<&str, usize>::new();
    for text in expected {
        *remaining.entry(text.as_str()).or_default() += 1;
    }
    let mut unexpected = 0;
    for text in stored {
        match remaining.get_mut(text.as_str()) {
            Some(count) if *count > 0 => *count -= 1,
            _ => unexpected += 1,
        }
    }
    (remaining.values().sum(), unexpected)
}

// ---------------------------------------------------------------------------
// Stale extension-version re-projection on plain incremental runs
// (region reproject): converge from the PERSISTED archive, no source re-scan
// ---------------------------------------------------------------------------

/// Pin a fixture file's mtime 60 s into the past. FAD's
/// `file_modified_since` grants a 1-second grace (`since_ts - 1_000`), and
/// the child `cass` process's startup (~0.8 s from fixture write to the
/// scan's start) races that grace: depending on machine load a freshly
/// written fixture can land inside the window and be re-discovered by a
/// later run's mtime cutoff, flipping the unchanged-source assertions.
/// 60 s clears every grace with margin while staying "recent" for every
/// other consumer.
fn rvt_pin_mtime_past(path: &std::path::Path) {
    let past = std::time::SystemTime::now() - std::time::Duration::from_secs(60);
    std::fs::File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(past)
        .unwrap();
}

/// One Claude Code session file — the boundary-connector fixture (its
/// unchanged sources are cut by the source-ingest ledger, not the mtime
/// watermark). The session carries a user turn, a tool_use call and a
/// failing tool_result, so the re-projected facts/structure/regions rows
/// exercise the tool-bearing columns (tool_calls, step links, exit-code
/// regions) the byte-equality dump compares.
fn rvt_claude_session(
    home: &std::path::Path,
    session_id: &str,
    needle: &str,
) -> std::path::PathBuf {
    let project = home.join(".claude/projects/rvt-probe");
    fs::create_dir_all(&project).unwrap();
    let file = project.join(format!("session-{session_id}.jsonl"));
    let cwd = home.to_string_lossy().into_owned();
    let lines = [
        serde_json::json!({
            "type": "user", "sessionId": session_id,
            "uuid": format!("{session_id}-u0"),
            "timestamp": "2026-11-10T10:00:00.000Z",
            "cwd": cwd,
            "message": {"role": "user", "content": format!("{needle} question")}
        }),
        serde_json::json!({
            "type": "assistant", "sessionId": session_id,
            "uuid": format!("{session_id}-a0"),
            "timestamp": "2026-11-10T10:00:01.000Z",
            "cwd": cwd,
            "message": {"role": "assistant", "content": [
                {"type": "tool_use", "id": format!("{session_id}-tu0"),
                 "name": "Bash", "input": {"command": format!("grep {needle} /tmp/rvt.txt")}}
            ]}
        }),
        serde_json::json!({
            "type": "user", "sessionId": session_id,
            "uuid": format!("{session_id}-u1"),
            "timestamp": "2026-11-10T10:00:02.000Z",
            "cwd": cwd,
            "message": {"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": format!("{session_id}-tu0"),
                 "content": "rvt tool boom: exit code 1", "is_error": true}
            ]}
        }),
    ];
    let mut payload = String::new();
    for line in &lines {
        payload.push_str(&serde_json::to_string(line).unwrap());
        payload.push('\n');
    }
    fs::write(&file, payload).unwrap();
    rvt_pin_mtime_past(&file);
    file
}

/// One OpenCode JSON session — the non-boundary-connector fixture (its
/// unchanged sources are cut by the mtime watermark).
fn rvt_opencode_session(
    home: &std::path::Path,
    session_id: &str,
    needle: &str,
) -> std::path::PathBuf {
    let storage = home.join(".local/share/opencode/storage");
    let session_dir = storage.join("session/rvt-proj");
    let message_dir = storage.join(format!("message/{session_id}"));
    let part_user_dir = storage.join(format!("part/{session_id}-m1"));
    let part_assistant_dir = storage.join(format!("part/{session_id}-m2"));
    for dir in [
        &session_dir,
        &message_dir,
        &part_user_dir,
        &part_assistant_dir,
    ] {
        fs::create_dir_all(dir).unwrap();
    }
    let session_file = session_dir.join(format!("{session_id}.json"));
    let msg1 = message_dir.join(format!("{session_id}-m1.json"));
    let part1 = part_user_dir.join("part-1.json");
    let msg2 = message_dir.join(format!("{session_id}-m2.json"));
    let part2 = part_assistant_dir.join("part-2.json");
    fs::write(
        &session_file,
        serde_json::to_string(&serde_json::json!({
            "id": session_id,
            "projectID": "rvt-proj",
            "directory": "/workspace/rvt-opencode",
            "time": {"created": 1_762_643_950_000_i64, "updated": 1_762_643_951_000_i64}
        }))
        .unwrap(),
    )
    .unwrap();
    fs::write(
        &msg1,
        serde_json::to_string(&serde_json::json!({
            "id": format!("{session_id}-m1"),
            "sessionID": session_id,
            "role": "user",
            "time": {"created": 1_762_643_950_000_i64}
        }))
        .unwrap(),
    )
    .unwrap();
    fs::write(
        &part1,
        serde_json::to_string(&serde_json::json!({
            "id": "part-1",
            "messageID": format!("{session_id}-m1"),
            "type": "text",
            "text": format!("{needle} question")
        }))
        .unwrap(),
    )
    .unwrap();
    fs::write(
        &msg2,
        serde_json::to_string(&serde_json::json!({
            "id": format!("{session_id}-m2"),
            "sessionID": session_id,
            "role": "assistant",
            "time": {"created": 1_762_643_951_000_i64}
        }))
        .unwrap(),
    )
    .unwrap();
    fs::write(
        &part2,
        serde_json::to_string(&serde_json::json!({
            "id": "part-2",
            "messageID": format!("{session_id}-m2"),
            "type": "text",
            "text": format!("{needle} response")
        }))
        .unwrap(),
    )
    .unwrap();
    for path in [&session_file, &msg1, &part1, &msg2, &part2] {
        rvt_pin_mtime_past(path);
    }
    session_file
}

/// One Qwen Code session — the non-boundary control connector whose marks
/// stay at the current REGION_VERSION, proving unchanged-current sessions
/// are never re-visited by the re-projection plan.
fn rvt_qwen_session(home: &std::path::Path, needle: &str) -> std::path::PathBuf {
    let project = home.join(".qwen/tmp/rvt-hash/chats");
    fs::create_dir_all(&project).unwrap();
    let config = home.join(".qwen/tmp/rvt-hash/config.json");
    fs::write(&config, r#"{"workspace":"/workspace/rvt-qwen"}"#).unwrap();
    rvt_pin_mtime_past(&config);
    let file = project.join("session-1762643950138-rvt.json");
    let session = serde_json::json!({
        "sessionId": "qwen-rvt-control",
        "projectHash": "rvt-hash",
        "startTime": "2026-11-10T09:00:00.000Z",
        "lastUpdated": "2026-11-10T09:00:01.000Z",
        "messages": [
            {"id": "m1", "timestamp": "2026-11-10T09:00:00.000Z",
             "type": "user", "content": format!("{needle} question")}
        ]
    });
    fs::write(&file, serde_json::to_string(&session).unwrap()).unwrap();
    rvt_pin_mtime_past(&file);
    file
}

/// Read `(conversation_id, source_path)` rows from the archive.
fn rvt_conversations(db_path: &std::path::Path) -> Vec<(i64, String)> {
    use coding_agent_search::franken_sync::compat::RowExt;
    use coding_agent_search::storage::sqlite::FrankenStorage;
    let storage = FrankenStorage::open_readonly(db_path).unwrap();
    let rows = storage
        .raw()
        .query("SELECT id, source_path FROM conversations")
        .unwrap()
        .into_iter()
        .map(|row| {
            (
                row.get_typed::<i64>(0).unwrap(),
                row.get_typed::<Option<String>>(1)
                    .unwrap()
                    .unwrap_or_default(),
            )
        })
        .collect::<Vec<_>>();
    storage.close_without_checkpoint().unwrap();
    rows
}

/// Read the region-marks rows as `(conversation_id -> (region_version,
/// docs_state))`.
fn rvt_region_marks(db_path: &std::path::Path) -> std::collections::HashMap<i64, (i64, String)> {
    use coding_agent_search::franken_sync::compat::RowExt;
    use coding_agent_search::storage::sqlite::FrankenStorage;
    let storage = FrankenStorage::open_readonly(db_path).unwrap();
    let rows = storage
        .raw()
        .query(
            "SELECT conversation_id, region_version, docs_state \
             FROM viewer_search_region_marks",
        )
        .unwrap()
        .into_iter()
        .map(|row| {
            (
                row.get_typed::<i64>(0).unwrap(),
                (
                    row.get_typed::<i64>(1).unwrap(),
                    row.get_typed::<String>(2).unwrap(),
                ),
            )
        })
        .collect::<std::collections::HashMap<_, _>>();
    storage.close_without_checkpoint().unwrap();
    rows
}

/// The shared `cass index` runner: fixed scratch env, optional extra args
/// (e.g. `--full`) and extra env.
fn rvt_run_index(
    home: &std::path::Path,
    data_dir: &std::path::Path,
    extra_args: &[&str],
    extra_env: &[(&str, &str)],
) -> serde_json::Value {
    let mut cmd = base_cmd(home);
    cmd.env("CASS_AUTO_REFRESH", "0");
    cmd.env("CASS_RAW_MIRROR", "0");
    for (key, value) in extra_env {
        cmd.env(key, value);
    }
    cmd.args(["index", "--json"])
        .args(extra_args)
        .arg("--data-dir")
        .arg(data_dir);
    let output = cmd.output().expect("run cass index");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "cass index should succeed. stdout: {stdout} stderr: {stderr}"
    );
    serde_json::from_slice(&output.stdout).expect("index --json emits valid JSON")
}

/// Run `cass index --json` (a plain incremental — never `--full`) and return
/// the parsed payload.
fn rvt_run_incremental(home: &std::path::Path, data_dir: &std::path::Path) -> serde_json::Value {
    rvt_run_index(home, data_dir, &[], &[])
}

/// Run `cass index --full --json` — the incumbent remedy for stale
/// extension versions — and return the parsed payload.
fn rvt_run_full(home: &std::path::Path, data_dir: &std::path::Path) -> serde_json::Value {
    rvt_run_index(home, data_dir, &["--full"], &[])
}

/// Per-connector conversation counter from an index payload.
fn rvt_connector_conversations(payload: &serde_json::Value, name: &str) -> i64 {
    payload["indexing_stats"]["connectors"]
        .as_array()
        .and_then(|connectors| {
            connectors
                .iter()
                .find(|connector| connector["name"] == name)
                .and_then(|connector| connector["conversations"].as_i64())
        })
        .unwrap_or(0)
}

/// The global `last_scan_ts` marker is persisted best-effort (bead zz8ni):
/// `persist_final_index_run_metadata` swallows a final write that exhausts
/// its writer retries, so a lost writer race never fails a completed run. When the marker is absent, the next run's cutoff
/// machinery (`connector_local_scan_since_ts_from_state`) loses every
/// connector cutoff and rescans the whole universe. That pre-existing
/// behavior would make the unchanged-source assertions below flake for
/// reasons outside the re-projection lane, so repair the marker exactly as
/// the next successful run would: seed the global row from the
/// per-connector watermark this run did persist (the wall clock if even
/// that was lost).
fn rvt_repair_global_scan_watermark(db_path: &std::path::Path) {
    use coding_agent_search::franken_sync::compat::ConnectionExt;
    use coding_agent_search::franken_sync::compat::RowExt;
    use coding_agent_search::storage::sqlite::FrankenStorage;
    let storage = FrankenStorage::open_readonly(db_path).unwrap();
    let rows = storage
        .raw()
        .query(
            "SELECT key, value FROM meta \
             WHERE key IN ('last_scan_ts', 'last_scan_ts:connector:qwen')",
        )
        .unwrap();
    let mut meta = std::collections::HashMap::new();
    for row in &rows {
        meta.insert(
            row.get_typed::<String>(0).unwrap(),
            row.get_typed::<String>(1).unwrap(),
        );
    }
    storage.close_without_checkpoint().unwrap();
    if meta
        .get("last_scan_ts")
        .is_some_and(|value| value.parse::<i64>().is_ok())
    {
        return;
    }
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    let seed = meta
        .get("last_scan_ts:connector:qwen")
        .cloned()
        .unwrap_or_else(|| now_ms.to_string());
    let conn =
        coding_agent_search::franken_sync::Connection::open(db_path.to_string_lossy()).unwrap();
    conn.execute_compat(
        "INSERT OR REPLACE INTO meta(key, value) VALUES('last_scan_ts', ?1)",
        coding_agent_search::franken_sync::params![seed],
    )
    .unwrap();
}

/// Demote the persisted extension state of the given conversations to the
/// PREVIOUS extractor/projection/region versions — exactly the durable
/// state an archive indexed by the previous binary carries after a version
/// bump: the rows and the `complete` ingest receipts age together (the old
/// binary's receipts name the old versions), and the marks keep their
/// `published` docs_state.
fn rvt_demote_extension_versions(db_path: &std::path::Path, conversation_ids: &[i64]) {
    rvt_demote_marks_only(db_path, conversation_ids);
    rvt_demote_extractor_versions(db_path, conversation_ids);
}

/// Demote ONLY the region marks — the state a bare REGION_VERSION bump
/// leaves behind when the extractor/projection versions did not move.
fn rvt_demote_marks_only(db_path: &std::path::Path, conversation_ids: &[i64]) {
    use coding_agent_search::franken_sync::Connection as FrankenConnection;
    use coding_agent_search::franken_sync::compat::ConnectionExt;
    use coding_agent_search::viewer_extensions::search_regions::REGION_VERSION;
    let conn = FrankenConnection::open(db_path.to_string_lossy()).unwrap();
    for &id in conversation_ids {
        conn.execute_compat(
            "UPDATE viewer_search_region_marks SET region_version = ?1 \
             WHERE conversation_id = ?2",
            coding_agent_search::franken_sync::params![REGION_VERSION - 1, id],
        )
        .unwrap();
    }
}

/// Demote the facts/projection rows AND the durable ingest receipts — the
/// state a FACTS_EXTRACTOR_VERSION (or PROJECTION_VERSION) bump leaves
/// behind. The marks stay at the current region version.
fn rvt_demote_extractor_versions(db_path: &std::path::Path, conversation_ids: &[i64]) {
    use coding_agent_search::franken_sync::Connection as FrankenConnection;
    use coding_agent_search::franken_sync::compat::ConnectionExt;
    use coding_agent_search::viewer_extensions::facts::{self, FACTS_EXTRACTOR_VERSION};
    use coding_agent_search::viewer_extensions::projection::PROJECTION_VERSION;
    let conn = FrankenConnection::open(db_path.to_string_lossy()).unwrap();
    for &id in conversation_ids {
        conn.execute_compat(
            "UPDATE viewer_session_facts SET extractor_version = ?1 \
             WHERE conversation_id = ?2",
            coding_agent_search::franken_sync::params![FACTS_EXTRACTOR_VERSION - 1, id],
        )
        .unwrap();
        conn.execute_compat(
            "UPDATE viewer_session_projection SET projection_version = ?1, \
             extractor_version = ?2 WHERE conversation_id = ?3",
            coding_agent_search::franken_sync::params![
                PROJECTION_VERSION - 1,
                FACTS_EXTRACTOR_VERSION - 1,
                id
            ],
        )
        .unwrap();
        let mut receipt = facts::ingest_receipt_for(&conn, id)
            .unwrap()
            .unwrap_or_else(|| panic!("session {id} must carry an ingest receipt"));
        receipt.extractor_version = FACTS_EXTRACTOR_VERSION - 1;
        receipt.projection_version = PROJECTION_VERSION - 1;
        facts::write_ingest_receipt(&conn, &receipt).unwrap();
    }
}

/// Recursively copy a closed data dir (archive plus sidecars) — the clone
/// the `--full` comparison run needs, taken while the fixture sources
/// still exist.
fn rvt_copy_data_dir(from: &std::path::Path, to: &std::path::Path) {
    fs::create_dir_all(to).unwrap();
    for entry in fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let path = entry.path();
        if path.is_dir() {
            rvt_copy_data_dir(&path, &to.join(entry.file_name()));
        } else {
            fs::copy(&path, to.join(entry.file_name())).unwrap();
        }
    }
}

/// One `SqliteValue` as comparable JSON: blobs by length (msgpack
/// message-extras carry map iteration order that need not be stable
/// between serializations), everything else exactly as stored.
fn rvt_sqlite_value_to_json(
    value: &coding_agent_search::franken_sync::SqliteValue,
) -> serde_json::Value {
    use coding_agent_search::franken_sync::SqliteValue;
    match value {
        SqliteValue::Null => serde_json::Value::Null,
        SqliteValue::Integer(integer) => serde_json::json!(integer),
        SqliteValue::Float(float) => serde_json::json!(float),
        SqliteValue::Text(text) => serde_json::json!(text.as_str()),
        SqliteValue::Blob(bytes) => serde_json::json!(format!("blob:{}", bytes.len())),
    }
}

/// Dump every persisted viewer-extension row of the given conversations as
/// comparable JSON: one key per table, one map per conversation, one map
/// per row (column name → value), rows in table order. The only dropped
/// columns are the write timestamps (`extracted_at_ms`,
/// `projected_at_ms`, `published_at_ms`), which move on every write and
/// prove nothing — every other byte of the re-projected state is compared.
fn rvt_extension_rows(db_path: &std::path::Path, conversation_ids: &[i64]) -> serde_json::Value {
    use coding_agent_search::storage::sqlite::FrankenStorage;
    use coding_agent_search::viewer_extensions::facts::FactsDb;
    // (table, the schema's columns minus the trailing write timestamp,
    // row SQL). `Row::values()` follows the SELECT order, so the column
    // lists below must stay aligned with their SELECT.
    let facts_columns: &[&str] = &[
        "conversation_id",
        "extractor_version",
        "source_revision",
        "coverage_state",
        "coverage_detail_json",
        "is_subagent",
        "parent_conversation_id",
        "parent_external_id",
        "parent_lookup_key",
        "task_category",
        "turn_count",
        "step_count",
        "thinking_block_count",
        "artifact_count",
        "subagent_count",
        "tool_error_count",
        "tool_calls_with_exit_status",
        "file_fact_count",
        "compaction_count",
        "model_set_json",
        "first_prompt",
    ];
    let projection_columns: &[&str] = &[
        "conversation_id",
        "projection_version",
        "extractor_version",
        "source_revision",
        "step_count",
        "turn_count",
        "tool_call_count",
    ];
    let step_links_columns: &[&str] = &[
        "conversation_id",
        "step_index",
        "turn_index",
        "step_kind",
        "link_index",
        "scope",
        "block_index",
        "call_id",
        "source_idx",
        "source_key",
        "message_id",
        "part_key",
    ];
    let turn_links_columns: &[&str] = &[
        "conversation_id",
        "turn_index",
        "turn_kind",
        "first_step_index",
        "step_count",
        "source_idx",
        "message_id",
        "source_key",
    ];
    let tool_calls_columns: &[&str] = &[
        "conversation_id",
        "call_id",
        "raw_call_id",
        "name",
        "step_index",
        "turn_index",
        "has_result",
        "is_error",
        "exit_code",
        "file_path",
        "call_idx",
        "call_message_id",
        "result_idx",
        "result_message_id",
        "result_block_index",
        "ordinal",
    ];
    let regions_columns: &[&str] = &[
        "conversation_id",
        "region_ordinal",
        "region_key",
        "scope",
        "scope_known",
        "quill_idx",
        "message_idx",
        "message_id",
        "step_index",
        "turn_index",
        "tool_name",
        "file_path",
        "exit_code",
        "has_error",
        "error_type",
        "text_source",
        "indexed_text",
        "source_revision",
    ];
    let marks_columns: &[&str] = &[
        "conversation_id",
        "region_version",
        "source_revision",
        "region_count",
        "docs_state",
        "pending_doc_deletes",
    ];
    let columns = |names: &[&str]| names.join(", ");
    let tables: &[(&str, &[&str], String)] = &[
        (
            "facts",
            facts_columns,
            format!(
                "SELECT {} FROM viewer_session_facts \
                 WHERE conversation_id = ?1",
                columns(facts_columns)
            ),
        ),
        (
            "projection",
            projection_columns,
            format!(
                "SELECT {} FROM viewer_session_projection \
                 WHERE conversation_id = ?1",
                columns(projection_columns)
            ),
        ),
        (
            "step_links",
            step_links_columns,
            format!(
                "SELECT {} FROM viewer_step_links \
                 WHERE conversation_id = ?1 ORDER BY step_index, link_index",
                columns(step_links_columns)
            ),
        ),
        (
            "turn_links",
            turn_links_columns,
            format!(
                "SELECT {} FROM viewer_turn_links \
                 WHERE conversation_id = ?1 ORDER BY turn_index",
                columns(turn_links_columns)
            ),
        ),
        (
            "tool_calls",
            tool_calls_columns,
            format!(
                "SELECT {} FROM viewer_tool_calls \
                 WHERE conversation_id = ?1 ORDER BY call_idx",
                columns(tool_calls_columns)
            ),
        ),
        (
            "regions",
            regions_columns,
            format!(
                "SELECT {} FROM viewer_search_regions \
                 WHERE conversation_id = ?1 ORDER BY region_ordinal",
                columns(regions_columns)
            ),
        ),
        (
            "marks",
            marks_columns,
            format!(
                "SELECT {} FROM viewer_search_region_marks \
                 WHERE conversation_id = ?1",
                columns(marks_columns)
            ),
        ),
    ];
    let storage = FrankenStorage::open_readonly(db_path).unwrap();
    let mut dump = serde_json::Map::new();
    for (table, table_columns, sql) in tables {
        let mut per_conversation = serde_json::Map::new();
        for &id in conversation_ids {
            let rows: Vec<serde_json::Value> = storage
                .raw()
                .facts_query_map(sql, coding_agent_search::franken_sync::params![id], |row| {
                    let values = row.values();
                    assert_eq!(
                        values.len(),
                        table_columns.len(),
                        "table {table}: SELECT column count mismatch"
                    );
                    let mut record = serde_json::Map::new();
                    for (name, value) in table_columns.iter().zip(values.iter()) {
                        record.insert((*name).to_string(), rvt_sqlite_value_to_json(value));
                    }
                    Ok(serde_json::Value::Object(record))
                })
                .unwrap_or_else(|error| panic!("dump {table} for {id}: {error:?}"));
            per_conversation.insert(id.to_string(), serde_json::json!(rows));
        }
        dump.insert(
            (*table).to_string(),
            serde_json::Value::Object(per_conversation),
        );
    }
    storage.close_without_checkpoint().unwrap();
    serde_json::Value::Object(dump)
}

/// `(facts.extractor_version, projection.projection_version,
/// projection.extractor_version)` for one conversation.
fn rvt_extension_versions(db_path: &std::path::Path, conversation_id: i64) -> (i64, i64, i64) {
    use coding_agent_search::franken_sync::compat::RowExt;
    use coding_agent_search::storage::sqlite::FrankenStorage;
    use coding_agent_search::viewer_extensions::facts::FactsDb;
    let storage = FrankenStorage::open_readonly(db_path).unwrap();
    let facts_version = storage
        .raw()
        .facts_query_map(
            "SELECT extractor_version FROM viewer_session_facts \
             WHERE conversation_id = ?1",
            coding_agent_search::franken_sync::params![conversation_id],
            |row| row.get_typed::<i64>(0),
        )
        .unwrap()
        .into_iter()
        .next()
        .expect("facts row");
    let projection = storage
        .raw()
        .facts_query_map(
            "SELECT projection_version, extractor_version \
             FROM viewer_session_projection WHERE conversation_id = ?1",
            coding_agent_search::franken_sync::params![conversation_id],
            |row| Ok((row.get_typed::<i64>(0)?, row.get_typed::<i64>(1)?)),
        )
        .unwrap()
        .into_iter()
        .next()
        .expect("projection row");
    storage.close_without_checkpoint().unwrap();
    (facts_version, projection.0, projection.1)
}

#[path = "cli_index/fts_repair_and_rebuild.rs"]
mod fts_repair_and_rebuild;
#[path = "cli_index/index_basics.rs"]
mod index_basics;
#[path = "cli_index/region_versions.rs"]
mod region_versions;
#[path = "cli_index/watch_once_and_lexical.rs"]
mod watch_once_and_lexical;
