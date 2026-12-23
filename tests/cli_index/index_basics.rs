use super::*;

#[test]
fn index_help_prints_usage() {

    let tmp = TempDir::new().unwrap();
    let mut cmd = base_cmd(tmp.path());
    cmd.args(["index", "--help"]);
    cmd.assert()
        .success()
        .stdout(contains("Run indexer"))
        .stdout(contains("--full"))
        .stdout(contains("--watch"))
        .stdout(contains("--semantic"))
        .stdout(contains("--embedder"));
}

/// GH #450: a background run (stale-on-read refresh, scheduled job) must not
/// start the engine's one-time migration repair of a large archive. It exits
/// 7 with kind migration-repair-pending and leaves the archive untouched; once
/// the migration marker is complete it no longer defers. The size guard is
/// lowered for the child process only, so an 8 KiB file counts as large.
#[test]
fn background_index_defers_migration_repair_of_a_large_unmigrated_archive() {
    let tmp = TempDir::new().unwrap();
    let data_dir = tmp.path().join("data");
    fs::create_dir_all(&data_dir).unwrap();
    let db_path = data_dir.join("agent_search.db");
    fs::File::create(&db_path).unwrap().set_len(8192).unwrap();
    let run = || {
        base_cmd(tmp.path())
            .args(["index", "--background", "--json", "--data-dir"])
            .arg(&data_dir)
            .env("CASS_INDEX_INTEGRITY_PREFLIGHT_MAX_BYTES", "4096")
            .env("CASS_AUTO_REFRESH", "0")
            .output()
            .unwrap()
    };
    let error_kind = |output: &std::process::Output| {
        String::from_utf8_lossy(&output.stderr)
            .lines()
            .rev()
            .find_map(|line| serde_json::from_str::<serde_json::Value>(line.trim()).ok())
            .map(|payload| payload["error"].clone())
    };

    let deferred = run();
    assert_eq!(deferred.status.code(), Some(7), "{deferred:?}");
    let error = error_kind(&deferred).expect("a JSON error envelope");
    assert_eq!(error["kind"], "migration-repair-pending", "{error}");
    assert_eq!(error["retryable"], false, "{error}");
    assert!(
        error["hint"]
            .as_str()
            .unwrap()
            .contains("cass index --full"),
        "{error}"
    );
    assert_eq!(fs::metadata(&db_path).unwrap().len(), 8192);
    for suffix in ["-wal", "-shm", "-journal"] {
        let mut sidecar = db_path.clone().into_os_string();
        sidecar.push(suffix);
        assert!(
            !std::path::Path::new(&sidecar).exists(),
            "a deferred run must not open the archive: {suffix} exists"
        );
    }

    // Negative control: a schema-v1 stamped header lets the run proceed
    // (this 8 KiB file is not a valid database body, so it then fails differently).
    let mut stamped = vec![0_u8; 8192];
    stamped[..16].copy_from_slice(b"SQLite format 3\0");
    stamped[60..64].copy_from_slice(&1_i32.to_be_bytes());
    stamped[68..72].copy_from_slice(&0x4341_5353_i32.to_be_bytes());
    fs::write(&db_path, stamped).unwrap();
    let proceeded = run();
    assert_ne!(
        error_kind(&proceeded).map(|error| error["kind"].clone()),
        Some(serde_json::Value::from("migration-repair-pending")),
        "{proceeded:?}"
    );
}

#[test]
fn index_parses_semantic_flags() -> Result<(), String> {
    let cli = parse_cli_ok(
        ["cass", "index", "--semantic", "--embedder", "fastembed"],
        "parse index flags",
    );

    match cli.command {
        Some(Commands::Index {
            semantic, embedder, ..
        }) => {
            assert!(semantic, "semantic flag should be true");
            assert_eq!(embedder.as_deref(), Some("fastembed"));
            Ok(())
        }
        other => Err(format!("expected index command, got {other:?}")),
    }
}

#[test]
fn index_default_embedder_defers_to_semantic_policy() -> Result<(), String> {
    let cli = parse_cli_ok(["cass", "index", "--semantic"], "parse index flags");

    match cli.command {
        Some(Commands::Index { embedder, .. }) => {
            assert!(embedder.is_none());
            Ok(())
        }
        other => Err(format!("expected index command, got {other:?}")),
    }
}

#[test]
fn index_creates_db_and_index() {
    let tmp = TempDir::new().unwrap();
    let data_dir = tmp.path().join("data");
    fs::create_dir_all(&data_dir).unwrap();

    let mut cmd = base_cmd(tmp.path());
    cmd.args(["index", "--data-dir", data_dir.to_str().unwrap(), "--json"]);

    let output = cmd.assert().success().get_output().stdout.clone();
    let payload: serde_json::Value = serde_json::from_slice(&output).unwrap();
    #[cfg(target_os = "linux")]
    assert!(
        payload["indexing_stats"]["bytes_written"]
            .as_u64()
            .is_some(),
        "Linux index summary must report its measured write counter"
    );
    #[cfg(not(target_os = "linux"))]
    assert!(payload["indexing_stats"].get("bytes_written").is_none());

    assert!(data_dir.join("agent_search.db").exists(), "DB created");
    // Index dir should exist
    let index_path = data_dir.join("index");
    assert!(index_path.exists(), "index dir created");
}

#[test]
fn cdzcl_index_idempotency_separates_watch_once_targets() {
    use coding_agent_search::storage::sqlite::FrankenStorage;
    use serde_json::{Value, json};
    use std::io::Write;

    let tmp = TempDir::new().unwrap();
    let home = tmp.path();
    fs::write(home.join(".env"), "").unwrap();
    let data_dir = home.join("data");
    let db_path = data_dir.join("agent_search.db");
    let project = home.join(".claude/projects/-watch-once-cache");
    fs::create_dir_all(&project).unwrap();
    let write_session = |path: &std::path::Path, ordinal: usize| {
        let mut file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(path)
            .unwrap();
        writeln!(
            file,
            "{}",
            json!({
                "type": "user", "sessionId": format!("watch-once-cache-{ordinal}"),
                "uuid": format!("watch-once-cache-{ordinal}-0"),
                "timestamp": "2025-11-12T18:31:18.697Z",
                "cwd": home.to_string_lossy(),
                "message": {"role": "user", "content": format!("watch once cache evidence {ordinal}")}
            })
        )
        .unwrap();
    };
    let first = project.join("first.jsonl");
    let second = project.join("second.jsonl");
    write_session(&first, 1);
    write_session(&second, 2);

    let command = |target: &std::path::Path| {
        let mut cmd = Command::new(assert_cmd::cargo::cargo_bin!("cass"));
        cmd.env_clear();
        for key in ["PATH", "SystemRoot", "WINDIR"] {
            if let Some(value) = std::env::var_os(key) {
                cmd.env(key, value);
            }
        }
        cmd.current_dir(home)
            .env("HOME", home)
            .env("USERPROFILE", home)
            .env("XDG_DATA_HOME", home.join(".local/share"))
            .env("XDG_CONFIG_HOME", home.join(".config"))
            .env("CLAUDE_CONFIG_DIR", home.join(".claude"))
            .env("CODEX_HOME", home.join(".codex"))
            .env("RUST_MIN_STACK", "134217728")
            .args(["--db"])
            .arg(&db_path)
            .args([
                "index",
                "--json",
                "--no-progress-events",
                "--idempotency-key",
                "watch-once-cache-shape",
                "--watch-once",
            ])
            .arg(target)
            .arg("--data-dir")
            .arg(&data_dir);
        cmd
    };

    let first_run = command(&first).output().unwrap();
    assert!(
        first_run.status.success(),
        "{}",
        String::from_utf8_lossy(&first_run.stderr)
    );
    let first_payload: Value = serde_json::from_slice(&first_run.stdout).unwrap();
    assert_eq!(first_payload["success"], true);
    assert_eq!(first_payload["messages"], 1);
    assert_eq!(first_payload["cached"], false);

    let second_run = command(&second).output().unwrap();
    assert_eq!(second_run.status.code(), Some(5));
    assert!(
        String::from_utf8_lossy(&second_run.stderr).contains("different parameters"),
        "{}",
        String::from_utf8_lossy(&second_run.stderr)
    );

    let storage = FrankenStorage::open_readonly(&db_path).unwrap();
    assert_eq!(storage.total_conversation_count().unwrap(), 1);
    assert_eq!(storage.total_message_count().unwrap(), 1);
    storage.close_without_checkpoint().unwrap();
}

#[test]
fn cdzcl_index_idempotency_rejects_invalid_cached_payloads() {
    use coding_agent_search::franken_sync::compat::ConnectionExt;
    use coding_agent_search::franken_sync::compat::RowExt;
    use coding_agent_search::storage::sqlite::FrankenStorage;
    use serde_json::{Value, json};
    use std::io::Write;

    let tmp = TempDir::new().unwrap();
    let home = tmp.path();
    fs::write(home.join(".env"), "").unwrap();
    let data_dir = home.join("data");
    let db_path = data_dir.join("agent_search.db");
    let project = home.join(".claude/projects/-cache-shape");
    fs::create_dir_all(&project).unwrap();
    let session = project.join("cache-shape.jsonl");
    let append_message = |ordinal: usize| {
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&session)
            .unwrap();
        writeln!(
            file,
            "{}",
            json!({
                "type": "user", "sessionId": "cache-shape",
                "uuid": format!("cache-shape-{ordinal}"),
                "timestamp": "2025-11-12T18:31:18.697Z",
                "cwd": home.to_string_lossy(),
                "message": {"role": "user", "content": format!("cache shape evidence {ordinal}")}
            })
        )
        .unwrap();
    };
    let command = |robot: bool, full: bool| {
        let mut cmd = Command::new(assert_cmd::cargo::cargo_bin!("cass"));
        cmd.env_clear();
        for key in ["PATH", "SystemRoot", "WINDIR"] {
            if let Some(value) = std::env::var_os(key) {
                cmd.env(key, value);
            }
        }
        cmd.current_dir(home)
            .env("HOME", home)
            .env("USERPROFILE", home)
            .env("XDG_DATA_HOME", home.join(".local/share"))
            .env("XDG_CONFIG_HOME", home.join(".config"))
            .env("CLAUDE_CONFIG_DIR", home.join(".claude"))
            .env("CODEX_HOME", home.join(".codex"))
            .env("RUST_MIN_STACK", "134217728")
            .args(["--db"])
            .arg(&db_path)
            .args([
                "index",
                "--no-progress-events",
                "--idempotency-key",
                "cache-shape",
            ])
            .arg("--data-dir")
            .arg(&data_dir);
        if robot {
            cmd.arg("--json");
        }
        if full {
            cmd.arg("--full");
        }
        cmd
    };
    let read_cache = || {
        let storage = FrankenStorage::open_readonly(&db_path).unwrap();
        let rows = storage
            .raw()
            .query(
                "SELECT params_hash, result_json FROM idempotency_keys WHERE key = 'cache-shape'",
            )
            .unwrap();
        assert_eq!(rows.len(), 1);
        let result = (
            rows[0].get_typed::<String>(0).unwrap(),
            rows[0].get_typed::<String>(1).unwrap(),
        );
        storage.close_without_checkpoint().unwrap();
        result
    };

    append_message(0);
    let seed = command(true, true).output().unwrap();
    assert!(
        seed.status.success(),
        "{}",
        String::from_utf8_lossy(&seed.stderr)
    );
    let seed_payload: Value = serde_json::from_slice(&seed.stdout).unwrap();
    assert_eq!(seed_payload["success"], true);
    assert_eq!(seed_payload["messages"], 1);
    assert_eq!(seed_payload["cached"], false);
    let (params_hash, seed_json) = read_cache();
    assert_eq!(
        serde_json::from_str::<Value>(&seed_json).unwrap(),
        seed_payload
    );

    let replay = command(true, true).output().unwrap();
    assert!(replay.status.success());
    let mut expected = seed_payload.clone();
    expected["cached"] = json!(true);
    assert_eq!(
        serde_json::from_slice::<Value>(&replay.stdout).unwrap(),
        expected
    );
    let human_replay = command(false, true).output().unwrap();
    assert!(human_replay.status.success());
    assert!(human_replay.stdout.is_empty());
    assert!(String::from_utf8_lossy(&human_replay.stderr).contains("Using cached result"));
    let mismatch = command(true, false).output().unwrap();
    assert_eq!(mismatch.status.code(), Some(5));
    assert!(String::from_utf8_lossy(&mismatch.stderr).contains("different parameters"));
    assert_eq!(read_cache(), (params_hash.clone(), seed_json));

    // Four representative shapes in both output modes; the pure unit test
    // covers the complete shape table. Only nine tiny full indexes run here.
    for (case, invalid) in ["{", "7", "[]", "null"].into_iter().enumerate() {
        append_message(case + 1);

        for robot in [false, true] {
            let storage = FrankenStorage::open(&db_path).unwrap();
            let updated = storage
                .raw()
                .execute_compat(
                    "UPDATE idempotency_keys SET result_json = ?1 WHERE key = ?2",
                    coding_agent_search::franken_sync::params![invalid, "cache-shape"],
                )
                .unwrap();
            assert_eq!(updated, 1);
            storage.close_without_checkpoint().unwrap();
            let output = command(robot, true).output().unwrap();
            assert!(
                output.status.success(),
                "invalid={invalid} robot={robot}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(!String::from_utf8_lossy(&output.stderr).contains("Using cached result"));
            if robot {
                let payload: Value = serde_json::from_slice(&output.stdout).unwrap();
                assert_eq!(payload["success"], true);
                assert_eq!(payload["cached"], false);
                assert_eq!(payload["messages"], case + 2);
                assert_eq!(payload["idempotency_key"], "cache-shape");
            } else {
                assert!(output.stdout.is_empty());
            }
            let storage = FrankenStorage::open_readonly(&db_path).unwrap();
            assert_eq!(storage.total_conversation_count().unwrap(), 1);
            assert_eq!(storage.total_message_count().unwrap(), case + 2);
            storage.close_without_checkpoint().unwrap();

            let (stored_hash, repaired) = read_cache();
            assert_eq!(stored_hash, params_hash);
            let repaired: Value = serde_json::from_str(&repaired).unwrap();
            assert_eq!(repaired["success"], true);
            assert_eq!(repaired["cached"], false);
            assert_eq!(repaired["messages"], case + 2);
            // A human-mode repair must persist just like a robot-mode repair.
            let replay = command(true, true).output().unwrap();
            assert!(replay.status.success());
            let mut expected = repaired;
            expected["cached"] = json!(true);
            assert_eq!(
                serde_json::from_slice::<Value>(&replay.stdout).unwrap(),
                expected
            );
        }
    }
}

/// Requires the GH459 FAD parser revision. A registry-0.2.3 run must fail this
/// acceptance check; an unpublished dependency overlay is not release proof.
#[test]
fn gh459_full_scan_repairs_cursor_workspace_without_reinserting_messages() {
    use coding_agent_search::franken_sync::compat::RowExt;
    use coding_agent_search::model::types::{Agent, AgentKind, Conversation, Message, MessageRole};
    use coding_agent_search::search::model_manager::load_hash_semantic_context_strict;
    use serde_json::{Value, json};
    use std::time::{Duration, UNIX_EPOCH};

    let tmp = TempDir::new().unwrap();
    let home = tmp.path();
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(home.join(".env"))
        .expect("stop dotenv discovery at this isolated fixture home");
    let isolated_cmd = || {
        let mut cmd = Command::new(assert_cmd::cargo::cargo_bin!("cass"));
        cmd.env_clear();
        for key in ["PATH", "SystemRoot", "WINDIR"] {
            if let Some(value) = std::env::var_os(key) {
                cmd.env(key, value);
            }
        }
        cmd.current_dir(home)
            .env("HOME", home)
            .env("USERPROFILE", home)
            .env("XDG_DATA_HOME", home.join(".local/share"))
            .env("XDG_CONFIG_HOME", home.join(".config"))
            .env("CLAUDE_CONFIG_DIR", home.join(".claude"))
            .env("CODEX_HOME", home.join(".codex"))
            // On Windows the default ~/.cursor/projects is the profile known
            // folder, which ignores HOME and USERPROFILE.
            .env("CASS_CURSOR_PROJECTS_ROOT", home.join(".cursor/projects"))
            .env("RUST_MIN_STACK", "134217728");
        cmd
    };
    let data_dir = home.join("cass-data");
    fs::create_dir_all(&data_dir).unwrap();
    let correct = home.join("parent-project/my-app");
    let wrong = home.join("parent/project/my/app");
    // Existence cannot resolve this ambiguity: both candidates exist.
    fs::create_dir_all(&correct).unwrap();
    fs::create_dir_all(&wrong).unwrap();
    let encoded_project = correct
        .to_string_lossy()
        .trim_start_matches(['/', '\\'])
        .replace(['/', '\\', ':'], "-");
    assert_eq!(
        encoded_project,
        wrong
            .to_string_lossy()
            .trim_start_matches(['/', '\\'])
            .replace(['/', '\\', ':'], "-")
    );
    let project = home.join(".cursor/projects").join(&encoded_project);
    let transcript_dir = project.join("agent-transcripts/gh459-session");
    fs::create_dir_all(&transcript_dir).unwrap();
    let transcript = transcript_dir.join("gh459-session.jsonl");
    fs::write(&transcript, "{\"role\":\"user\",\"message\":{\"content\":[{\"type\":\"text\",\"text\":\"gh459needle retained chat\"}]}}\n").unwrap();
    fs::File::options()
        .write(true)
        .open(&transcript)
        .unwrap()
        .set_times(fs::FileTimes::new().set_modified(UNIX_EPOCH + Duration::from_secs(100)))
        .unwrap();
    let source_bytes = fs::read(&transcript).unwrap();
    let source_mtime = fs::metadata(&transcript).unwrap().modified().unwrap();
    let db_path = data_dir.join("agent_search.db");
    let storage = SqliteStorage::open(&db_path).unwrap();
    let agent_id = storage
        .ensure_agent(&Agent {
            id: None,
            slug: "cursor".into(),
            name: "Cursor".into(),
            version: None,
            kind: AgentKind::Cli,
        })
        .unwrap();
    let workspace_id = storage.ensure_workspace(&wrong, None).unwrap();
    let correct_workspace_id = storage.ensure_workspace(&correct, None).unwrap();
    let canonical = Conversation {
        id: None,
        agent_slug: "cursor".into(),
        workspace: Some(wrong.clone()),
        external_id: Some("gh459-session".into()),
        title: Some("retained title".into()),
        source_path: transcript.clone(),
        started_at: Some(100_000),
        ended_at: Some(100_000),
        approx_tokens: None,
        metadata_json: json!({"source":"cursor", "cursor_format":"agent", "retained":{"canonical":true}}),
        messages: vec![Message {
            id: None,
            idx: 0,
            role: MessageRole::User,
            author: None,
            created_at: None,
            content: "gh459needle retained chat".into(),
            extra_json: json!({"retained":true}),
            snippets: vec![],
        }],
        source_id: "local".into(),
        origin_host: None,
    };
    let seeded = storage
        .insert_conversations_batched(&[(agent_id, Some(workspace_id), &canonical)])
        .unwrap();
    assert_eq!(seeded.len(), 1);
    let original = &seeded[0];
    let messages =
        serde_json::to_value(storage.fetch_messages(original.conversation_id).unwrap()).unwrap();
    storage.close().unwrap();

    // Observe stored measurements after the real CLI repair. Comparing every
    // non-workspace column catches accidental re-extraction or token/cost loss.
    let analytics_snapshot = |expected_workspace: Option<i64>| {
        let storage = SqliteStorage::open_readonly(&db_path).unwrap();
        let measurements =
            [("message_metrics", 5), ("token_usage", 4)].map(|(table, workspace_column)| {
                let rows = storage
                    .raw()
                    .query(&format!("SELECT * FROM {table}"))
                    .unwrap();
                assert_eq!(rows.len(), 1, "the seeded {table} row must survive");
                let workspace: Option<i64> = rows[0].get_typed(workspace_column).unwrap();
                assert_eq!(
                    workspace,
                    if table == "message_metrics" {
                        Some(expected_workspace.unwrap_or(0))
                    } else {
                        expected_workspace
                    },
                    "{table} attribution after CLI indexing"
                );
                rows[0]
                    .values()
                    .iter()
                    .enumerate()
                    .filter(|(column, _)| *column != workspace_column)
                    .map(|(_, value)| value.clone())
                    .collect::<Vec<_>>()
            });
        let rollups = ["usage_hourly", "usage_daily", "usage_models_daily"].map(|table| {
            let rows = storage.raw().query(&format!(
                "SELECT workspace_id, message_count, content_tokens_est_total, api_tokens_total FROM {table}"
            )).unwrap();
            let mut total = [0_i64; 3];
            for row in rows {
                let amounts = [1, 2, 3].map(|column| row.get_typed::<i64>(column).unwrap());
                assert!(
                    amounts.iter().all(|amount| *amount >= 0),
                    "{table} must not contain negative measurements"
                );
                if amounts.iter().any(|amount| *amount > 0) {
                    assert_eq!(
                        row.get_typed::<i64>(0).unwrap(),
                        expected_workspace.unwrap_or(0),
                        "{table} must attribute activity to the current workspace"
                    );
                }
                for (sum, amount) in total.iter_mut().zip(amounts) {
                    *sum += amount;
                }
            }
            assert_eq!(total[0], 1, "{table} must preserve the one actual message");
            total
        });
        storage.close().unwrap();
        (measurements, rollups)
    };
    let original_analytics = analytics_snapshot(Some(workspace_id));

    let run_index = |canonical_only: bool, semantic: bool| {
        let mut cmd = isolated_cmd();
        cmd.env("CASS_AUTO_REFRESH", "0")
            .env("CASS_IGNORE_SOURCES_CONFIG", "1")
            .args(["index", "--full", "--json", "--data-dir"])
            .arg(&data_dir)
            .timeout(Duration::from_secs(180));
        if canonical_only {
            cmd.arg("--force-rebuild");
        }
        if semantic {
            cmd.args(["--semantic", "--embedder", "hash"]);
        }
        let output = cmd.output().unwrap();
        assert!(
            output.status.success(),
            "index failed: stdout={} stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    };
    let search_payload = |mode: &str, workspace: Option<&std::path::Path>| {
        let mut cmd = isolated_cmd();
        cmd.env("CASS_AUTO_REFRESH", "0")
            .env("CASS_SEMANTIC_EMBEDDER", "hash")
            .args([
                "search",
                "gh459needle",
                "--agent",
                "cursor",
                "--mode",
                mode,
                "--no-maintenance",
                "--json",
                "--robot-meta",
                "--data-dir",
            ])
            .arg(&data_dir)
            .timeout(Duration::from_secs(30));
        if let Some(workspace) = workspace {
            cmd.arg("--workspace").arg(workspace);
        }
        let output = cmd.output().unwrap();
        assert!(
            output.status.success(),
            "search failed: stdout={} stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice::<Value>(&output.stdout).unwrap()
    };
    let search_count = |workspace: Option<&std::path::Path>| {
        search_payload("lexical", workspace)["hits"]
            .as_array()
            .expect("search hits")
            .len()
    };
    let semantic_debts = || {
        let storage = SqliteStorage::open_readonly(&db_path).unwrap();
        let rows = storage.raw().query("SELECT value FROM meta WHERE key IN ('semantic_fast_identity_rebuild_v1', 'semantic_quality_identity_rebuild_v1') ORDER BY key").unwrap();
        let debts: Vec<String> = rows.iter().map(|row| row.get_typed(0).unwrap()).collect();
        storage.close().unwrap();
        debts
    };
    let assert_hash_ready = || {
        let setup = load_hash_semantic_context_strict(&data_dir, &db_path);
        assert!(
            setup.availability.can_search(),
            "hash vector admission: {:?}",
            setup.availability
        );
        let context = setup.context.expect("actual hash vector context");
        assert_eq!(
            context
                .artifacts
                .iter()
                .map(|artifact| artifact.index().record_count())
                .sum::<usize>(),
            1
        );
    };
    run_index(true, true);
    assert_eq!(analytics_snapshot(Some(workspace_id)), original_analytics);
    assert_hash_ready();
    assert_eq!(
        search_payload("semantic", Some(&wrong))["hits"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        search_count(Some(&wrong)),
        1,
        "legacy association must really be published"
    );
    assert_eq!(search_count(Some(&correct)), 0);
    let sidecar = project.join(".workspace-trusted");
    fs::write(&sidecar, json!({"workspacePath":correct}).to_string()).unwrap();
    fs::File::options()
        .write(true)
        .open(&sidecar)
        .unwrap()
        .set_times(fs::FileTimes::new().set_modified(UNIX_EPOCH + Duration::from_secs(100)))
        .unwrap();
    let mut trusted_debts = Vec::new();
    for replay in 0..2 {
        run_index(false, false);
        let storage = SqliteStorage::open_readonly(&db_path).unwrap();
        let rows = storage.list_conversations(10, 0).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, Some(original.conversation_id));
        assert_eq!(rows[0].workspace.as_ref(), Some(&correct));
        let current_workspace: i64 = storage
            .raw()
            .query("SELECT workspace_id FROM conversations")
            .unwrap()[0]
            .get_typed(0)
            .unwrap();
        assert_eq!(current_workspace, correct_workspace_id);
        assert_eq!(rows[0].metadata_json["retained"]["canonical"], true);
        assert_eq!(
            rows[0].metadata_json["cursor_workspace_attribution"],
            "workspace_trusted"
        );
        assert_eq!(
            serde_json::to_value(storage.fetch_messages(original.conversation_id).unwrap())
                .unwrap(),
            messages
        );
        storage.close().unwrap();
        assert_eq!(
            analytics_snapshot(Some(current_workspace)),
            original_analytics
        );
        assert_eq!(search_count(Some(&correct)), 1);
        assert_eq!(search_count(Some(&wrong)), 0);
        assert_eq!(fs::read(&transcript).unwrap(), source_bytes);
        assert_eq!(
            fs::metadata(&transcript).unwrap().modified().unwrap(),
            source_mtime
        );
        let debts = semantic_debts();
        assert_eq!(debts.len(), 2);
        assert_ne!(debts[0], "complete");
        assert_eq!(debts[0], debts[1]);
        if replay == 0 {
            trusted_debts = debts;
        } else {
            assert_eq!(debts, trusted_debts);
        }
        let setup = load_hash_semantic_context_strict(&data_dir, &db_path);
        assert!(setup.context.is_none());
        assert!(
            setup.availability.is_index_stale(),
            "old workspace vectors must not remain admitted: {:?}",
            setup.availability
        );
        let fallback = search_payload("hybrid", Some(&correct));
        assert_eq!(fallback["hits"].as_array().unwrap().len(), 1);
        assert_eq!(fallback["_meta"]["search_mode"], "lexical");
        assert_eq!(fallback["_meta"]["semantic_refinement"], false);
    }
    run_index(false, true);
    assert_hash_ready();
    assert_eq!(
        analytics_snapshot(Some(correct_workspace_id)),
        original_analytics
    );
    assert_eq!(
        semantic_debts(),
        vec!["complete".to_string(), trusted_debts[1].clone()],
        "fast publication must retain quality-tier debt"
    );
    assert_eq!(
        search_payload("semantic", Some(&correct))["hits"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        search_payload("semantic", Some(&wrong))["hits"]
            .as_array()
            .unwrap()
            .len(),
        0
    );
    fs::write(&sidecar, "{malformed").unwrap();
    fs::File::options()
        .write(true)
        .open(&sidecar)
        .unwrap()
        .set_times(fs::FileTimes::new().set_modified(UNIX_EPOCH + Duration::from_secs(100)))
        .unwrap();
    let mut unresolved_debts = Vec::new();
    for replay in 0..2 {
        run_index(false, false);
        let storage = SqliteStorage::open_readonly(&db_path).unwrap();
        let rows = storage.list_conversations(10, 0).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, Some(original.conversation_id));
        assert_eq!(rows[0].workspace, None);
        assert_eq!(
            rows[0].metadata_json["cursor_workspace_attribution"],
            "unresolved"
        );
        assert_eq!(rows[0].metadata_json["retained"]["canonical"], true);
        assert_eq!(
            serde_json::to_value(storage.fetch_messages(original.conversation_id).unwrap())
                .unwrap(),
            messages
        );
        storage.close().unwrap();
        assert_eq!(analytics_snapshot(None), original_analytics);
        assert_eq!(search_count(Some(&correct)), 0);
        assert_eq!(search_count(Some(&wrong)), 0);
        assert_eq!(search_count(None), 1);
        assert_eq!(fs::read(&transcript).unwrap(), source_bytes);
        assert_eq!(
            fs::metadata(&transcript).unwrap().modified().unwrap(),
            source_mtime
        );
        let debts = semantic_debts();
        assert_eq!(debts.len(), 2);
        assert_eq!(debts[0], debts[1]);
        assert_ne!(debts[0], "complete");
        assert_ne!(debts, trusted_debts);
        if replay == 0 {
            unresolved_debts = debts;
        } else {
            assert_eq!(debts, unresolved_debts);
        }
        let setup = load_hash_semantic_context_strict(&data_dir, &db_path);
        assert!(setup.context.is_none());
        assert!(setup.availability.is_index_stale());
    }
    run_index(false, true);
    assert_hash_ready();
    assert_eq!(
        semantic_debts(),
        vec!["complete".to_string(), unresolved_debts[1].clone()]
    );
    assert_eq!(
        search_payload("semantic", Some(&correct))["hits"]
            .as_array()
            .unwrap()
            .len(),
        0
    );
    assert_eq!(
        search_payload("semantic", Some(&wrong))["hits"]
            .as_array()
            .unwrap()
            .len(),
        0
    );
    assert_eq!(
        search_payload("semantic", None)["hits"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    let storage = SqliteStorage::open_readonly(&db_path).unwrap();
    assert_eq!(
        storage.list_conversations(10, 0).unwrap()[0].id,
        Some(original.conversation_id)
    );
    assert_eq!(
        serde_json::to_value(storage.fetch_messages(original.conversation_id).unwrap()).unwrap(),
        messages
    );
    storage.close().unwrap();
    assert_eq!(analytics_snapshot(None), original_analytics);
    assert_eq!(fs::read(&transcript).unwrap(), source_bytes);
    assert_eq!(
        fs::metadata(&transcript).unwrap().modified().unwrap(),
        source_mtime
    );
}

#[test]
fn full_index_worker_overrides_the_linux_default_stack_for_franken_open()
-> Result<(), Box<dyn std::error::Error>> {
    let tmp = TempDir::new()?;
    let data_dir = tmp.path().join("data");
    fs::create_dir_all(&data_dir)?;

    // The ordinary integration harness uses a 16 MiB RUST_MIN_STACK. Pin the
    // production Linux default here so this child reproduces the debug-build
    // FrankenStorage::open overflow unless cass explicitly sizes its index
    // worker thread.
    let mut cmd = base_cmd(tmp.path());
    cmd.env("RUST_MIN_STACK", (2 * 1024 * 1024).to_string())
        .arg("index")
        .arg("--full")
        .arg("--json")
        .arg("--no-progress-events")
        .arg("--data-dir")
        .arg(&data_dir);
    let output = cmd.output()?;

    if !output.status.success() {
        return Err(std::io::Error::other(format!(
            "full index should survive FrankenStorage::open on its explicitly sized worker: status={} stdout={} stderr={}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        ))
        .into());
    }

    let payload: serde_json::Value = serde_json::from_slice(&output.stdout)?;
    if payload.get("success").and_then(serde_json::Value::as_bool) != Some(true) {
        return Err(
            std::io::Error::other(format!("full index did not report success: {payload}")).into(),
        );
    }
    if !data_dir.join("agent_search.db").is_file() {
        return Err(
            std::io::Error::other("full index did not create the canonical archive").into(),
        );
    }

    Ok(())
}

#[test]
#[serial]
fn index_watch_once_skips_advisory_locked_active_source_without_quarantine() {
    let tmp = TempDir::new().unwrap();
    let data_dir = tmp.path().join("data");
    let source_dir = tmp.path().join(".codex/sessions/2026/04/23");
    fs::create_dir_all(&data_dir).unwrap();
    fs::create_dir_all(&source_dir).unwrap();
    let source_path = source_dir.join("rollout-active-source.jsonl");
    fs::write(
        &source_path,
        concat!(
            r#"{"timestamp":"2026-04-23T00:00:00Z","type":"session_meta","payload":{"id":"rollout-active-source","cwd":"/tmp","cli_version":"0.42.0"}}"#,
            "\n",
            r#"{"timestamp":"2026-04-23T00:00:01Z","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"still being written"}]}}"#,
            "\n"
        ),
    )
    .unwrap();
    let locked_source = OpenOptions::new()
        .read(true)
        .write(true)
        .open(&source_path)
        .unwrap();
    locked_source.lock_exclusive().unwrap();

    let output = base_cmd(tmp.path())
        .args([
            "index",
            "--data-dir",
            data_dir.to_str().unwrap(),
            "--watch-once",
            source_path.to_str().unwrap(),
            "--json",
            "--no-progress-events",
        ])
        .output()
        .expect("run cass index --watch-once");
    assert!(
        output.status.success(),
        "watch-once should skip active source successfully: stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let payload: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("watch-once JSON payload");
    assert_eq!(
        payload.get("conversations").and_then(|v| v.as_i64()),
        Some(0)
    );
    assert!(
        !data_dir
            .join("quarantine/watch_ingest_poison.jsonl")
            .exists(),
        "active source skip must not create watch poison quarantine"
    );

    locked_source.unlock().unwrap();
}

#[test]
#[serial]
fn index_json_warns_for_disabled_sources_agents() -> Result<(), Box<dyn std::error::Error>> {
    let tmp = TempDir::new()?;
    let data_dir = tmp.path().join("data");
    let config_dir = tmp.path().join(".config").join("cass");
    fs::create_dir_all(&data_dir)?;
    fs::create_dir_all(&config_dir)?;
    fs::write(
        config_dir.join("sources.toml"),
        "disabled_agents = [\"claude-code\", \"codex\"]\n",
    )?;

    let mut cmd = base_cmd(tmp.path());
    cmd.arg("index")
        .arg("--data-dir")
        .arg(&data_dir)
        .arg("--json")
        .arg("--no-progress-events");

    let output = cmd.output()?;
    if !output.status.success() {
        return Err(format!(
            "cass index should still succeed when connectors are excluded\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
        .into());
    }

    let stdout: serde_json::Value = serde_json::from_slice(&output.stdout).map_err(|err| {
        format!(
            "index stdout is not JSON: {err}\nstdout: {}",
            String::from_utf8_lossy(&output.stdout)
        )
    })?;
    if stdout.get("success").and_then(serde_json::Value::as_bool) != Some(true) {
        return Err(format!("index stdout should report success=true: {stdout}").into());
    }

    let stderr = String::from_utf8_lossy(&output.stderr);
    let exclusion_event = stderr
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .find(|event| {
            event.get("event").and_then(serde_json::Value::as_str) == Some("indexing_exclusions")
        })
        .ok_or_else(|| format!("missing indexing_exclusions event in stderr:\n{stderr}"))?;

    let expected_disabled_agents = serde_json::json!(["claude", "codex"]);
    if exclusion_event.get("disabled_agents") != Some(&expected_disabled_agents) {
        return Err(format!(
            "disabled_agents should be {expected_disabled_agents}: {exclusion_event}"
        )
        .into());
    }
    let disabled_connectors = exclusion_event
        .get("disabled_connectors")
        .and_then(serde_json::Value::as_array)
        .ok_or_else(|| format!("missing disabled_connectors array: {exclusion_event}"))?;
    if !disabled_connectors
        .iter()
        .any(|value| value.as_str() == Some("claude"))
    {
        return Err(format!(
            "claude-code alias should surface the disabled claude connector factory: {exclusion_event}"
        )
        .into());
    }
    if !disabled_connectors
        .iter()
        .any(|value| value.as_str() == Some("codex"))
    {
        return Err(
            format!("codex connector should be listed as disabled: {exclusion_event}").into(),
        );
    }
    let disabled_index_agents = exclusion_event
        .get("disabled_index_agents")
        .and_then(serde_json::Value::as_array)
        .ok_or_else(|| format!("missing disabled_index_agents array: {exclusion_event}"))?;
    if !disabled_index_agents
        .iter()
        .any(|value| value.as_str() == Some("claude_code"))
    {
        return Err(format!(
            "diagnostic should also surface the indexed claude_code agent slug: {exclusion_event}"
        )
        .into());
    }
    let expected_commands = serde_json::json!([
        "cass sources agents include claude",
        "cass sources agents include codex"
    ]);
    if exclusion_event.get("reenable_commands") != Some(&expected_commands) {
        return Err(
            format!("reenable_commands should be {expected_commands}: {exclusion_event}").into(),
        );
    }

    Ok(())
}

#[test]
fn index_full_rebuilds() {
    let tmp = TempDir::new().unwrap();
    let data_dir = tmp.path().join("data");
    fs::create_dir_all(&data_dir).unwrap();

    // First run
    let mut cmd1 = base_cmd(tmp.path());
    cmd1.args(["index", "--data-dir", data_dir.to_str().unwrap(), "--json"]);
    cmd1.assert().success();

    // Second run with --full
    let mut cmd2 = base_cmd(tmp.path());
    cmd2.args([
        "index",
        "--full",
        "--data-dir",
        data_dir.to_str().unwrap(),
        "--json",
    ]);

    cmd2.assert().success();
}

/// zp0fp (GH #374): `index --full` over an archive whose SQLite header is
/// destroyed refuses as data corruption (exit 5, kind `storage`, not
/// retryable), routes to the doctor recovery that can rebuild from a verified
/// raw mirror instead of an external `sqlite3 '.recover'`, and leaves the
/// archive's bytes untouched. Before: exit 9, kind `index`, retryable, and a
/// suggestion to bypass the guard.
#[test]
fn index_refuses_a_malformed_archive_with_the_doctor_recovery_route() {
    let tmp = TempDir::new().unwrap();
    let data_dir = tmp.path().join("data");
    fs::create_dir_all(&data_dir).unwrap();
    base_cmd(tmp.path())
        .args(["index", "--json", "--data-dir"])
        .arg(&data_dir)
        .assert()
        .success();

    let db_path = data_dir.join("agent_search.db");
    let mut damaged = fs::read(&db_path).unwrap();
    damaged[..100].fill(0);
    fs::write(&db_path, &damaged).unwrap();

    let output = base_cmd(tmp.path())
        .args(["index", "--full", "--json", "--data-dir"])
        .arg(&data_dir)
        .env("CASS_AUTO_REFRESH", "0")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(5), "{output:?}");
    // A failed `index --json` run reports through its own result payload
    // (`success: false` with top-level `kind`/`retryable` and the message in
    // `error`); failures before the run use the `{"error": {...}}` envelope.
    let error = String::from_utf8_lossy(&output.stderr)
        .lines()
        .rev()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line.trim()).ok())
        .find_map(|payload| match &payload["error"] {
            serde_json::Value::Object(_) => Some(payload["error"].clone()),
            serde_json::Value::String(message) if payload["kind"].is_string() => {
                Some(serde_json::json!({
                    "kind": payload["kind"],
                    "retryable": payload["retryable"],
                    "message": message,
                }))
            }
            _ => None,
        })
        .expect("a JSON error report");
    assert_eq!(error["kind"], "storage", "{error}");
    assert_eq!(error["retryable"], false, "{error}");
    let message = error["message"].as_str().unwrap();
    assert!(message.contains("malformed"), "{message}");
    assert!(message.contains("cass doctor --fix --json"), "{message}");
    assert!(
        message.contains("cass doctor repair --dry-run --json"),
        "{message}"
    );
    assert!(!message.contains(".recover'"), "{message}");
    assert_eq!(
        fs::read(&db_path).unwrap(),
        damaged,
        "the refusal must leave the archive untouched"
    );
}

#[test]
fn index_watch_once_triggers() {
    let tmp = TempDir::new().unwrap();
    let data_dir = tmp.path().join("data");
    fs::create_dir_all(&data_dir).unwrap();

    let dummy_path = data_dir.join("dummy.txt");
    fs::write(&dummy_path, "dummy content").unwrap();

    let mut cmd = base_cmd(tmp.path());
    cmd.args([
        "index",
        "--watch-once",
        dummy_path.to_str().unwrap(),
        "--data-dir",
        data_dir.to_str().unwrap(),
        "--json",
    ]);

    cmd.assert().success();
}

#[test]
fn index_refresh_data_dir_scopes_rebuild_semantic_and_watch_once_controls() -> Result<(), String> {
    let cli = parse_cli_ok(
        [
            "cass",
            "index",
            "--data-dir",
            "/cass/custom-data",
            "--full",
            "--force-rebuild",
            "--semantic",
            "--build-hnsw",
            "--watch-once",
            "/sessions/one.jsonl,/sessions/two.jsonl",
            "--json",
        ],
        "parse scoped refresh controls",
    );

    match cli.command {
        Some(Commands::Index {
            data_dir: Some(data_dir),
            full: true,
            force_rebuild: true,
            semantic: true,
            build_hnsw: true,
            watch_once: Some(paths),
            json: true,
            ..
        }) => {
            assert_eq!(data_dir, std::path::PathBuf::from("/cass/custom-data"));
            assert_eq!(
                paths,
                vec![
                    std::path::PathBuf::from("/sessions/one.jsonl"),
                    std::path::PathBuf::from("/sessions/two.jsonl"),
                ]
            );
            Ok(())
        }
        other => Err(format!(
            "expected data-dir scoped index refresh controls, got {other:?}"
        )),
    }
}

#[test]
fn index_refresh_progress_controls_remain_scoped_to_data_dir() -> Result<(), String> {
    let cli = parse_cli_ok(
        [
            "cass",
            "index",
            "--data-dir",
            "/cass/refresh-data",
            "--full",
            "--idempotency-key",
            "refresh-window-42",
            "--progress-interval-ms",
            "125",
            "--no-progress-events",
            "--json",
        ],
        "parse data-dir scoped refresh progress controls",
    );

    match cli.command {
        Some(Commands::Index {
            data_dir: Some(data_dir),
            full: true,
            idempotency_key: Some(idempotency_key),
            progress_interval_ms: 125,
            no_progress_events: true,
            json: true,
            ..
        }) => {
            assert_eq!(data_dir, std::path::PathBuf::from("/cass/refresh-data"));
            assert_eq!(idempotency_key, "refresh-window-42");
            Ok(())
        }
        other => Err(format!(
            "expected data-dir scoped refresh progress controls, got {other:?}"
        )),
    }
}

#[test]
fn index_robot_trace_ingest_flag_parses_for_perf_bisection() -> Result<(), String> {
    let cli = parse_cli_ok(
        ["cass", "index", "--json", "--robot-trace-ingest"],
        "parse ingest trace control",
    );

    match cli.command {
        Some(Commands::Index {
            json: true,
            robot_trace_ingest: true,
            ..
        }) => Ok(()),
        other => Err(format!(
            "expected index --robot-trace-ingest to parse, got {other:?}"
        )),
    }
}

#[test]
#[serial]
fn index_robot_trace_ingest_emits_batch_ndjson_with_lookup_counters()
-> Result<(), Box<dyn std::error::Error>> {
    use std::io::Write as _;

    let tmp = TempDir::new()?;
    let home = tmp.path();
    let codex_home = home.join(".codex");
    let data_dir = home.join("cass_data");
    fs::create_dir_all(&data_dir)?;
    // qu81y: no process-global env mutation — base_cmd(home) passes
    // HOME/XDG/CODEX_HOME (= home/.codex) explicitly to every cass child.

    let session = make_codex_session(
        &codex_home,
        "2026/05/13",
        "rollout-trace-ingest.jsonl",
        "trace_ingest_probe",
    );

    let mut seed = base_cmd(home);
    seed.args([
        "index",
        "--full",
        "--json",
        "--no-progress-events",
        "--data-dir",
    ])
    .arg(&data_dir);
    let seed_output = seed.output()?;
    assert!(
        seed_output.status.success(),
        "seed index should succeed. stdout: {}, stderr: {}",
        String::from_utf8_lossy(&seed_output.stdout),
        String::from_utf8_lossy(&seed_output.stderr)
    );

    let mut traced = base_cmd(home);
    traced
        .args([
            "index",
            "--full",
            "--json",
            "--no-progress-events",
            "--robot-trace-ingest",
            "--data-dir",
        ])
        .arg(&data_dir);
    // The source ledger reuses an unchanged completed file even during a full
    // lexical rebuild. That run must not invent an ingestion trace.
    let unchanged_output = traced.output()?;
    assert!(
        unchanged_output.status.success(),
        "unchanged index should succeed: {}",
        String::from_utf8_lossy(&unchanged_output.stderr)
    );
    let unchanged_payload: serde_json::Value = serde_json::from_slice(&unchanged_output.stdout)?;
    assert_eq!(unchanged_payload["messages"], 2);
    assert!(
        !String::from_utf8_lossy(&unchanged_output.stderr)
            .lines()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .any(|line| line["event"] == "ingest_batch"),
        "unchanged source must not fabricate an ingest batch"
    );
    let mut session_file = OpenOptions::new().append(true).open(&session)?;
    writeln!(
        session_file,
        "{}",
        serde_json::json!({
            "timestamp": (chrono::Utc::now() + chrono::Duration::seconds(3)).to_rfc3339(),
            "type": "response_item",
            "payload": {
                "type": "message",
                "role": "user",
                "content": [{ "type": "input_text", "text": "trace_ingest_appended_message" }]
            }
        })
    )?;
    drop(session_file);
    let traced_output = traced.output()?;
    let stdout = String::from_utf8_lossy(&traced_output.stdout);
    let stderr = String::from_utf8_lossy(&traced_output.stderr);
    assert!(
        traced_output.status.success(),
        "traced index should succeed. stdout: {stdout}, stderr: {stderr}"
    );

    let payload: serde_json::Value = serde_json::from_slice(&traced_output.stdout)?;
    assert_eq!(
        payload.get("success").and_then(|value| value.as_bool()),
        Some(true)
    );
    assert_eq!(payload["messages"], 3);

    let trace = stderr
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .find(|line| line.get("event").and_then(|value| value.as_str()) == Some("ingest_batch"))
        .ok_or_else(|| format!("stderr should contain ingest_batch trace JSON; got: {stderr}"))?;
    assert_eq!(trace["status"], "ok");
    assert_eq!(trace["inserted_messages"], 1);
    assert_eq!(
        trace["lexical_strategy"],
        "deferred_authoritative_db_rebuild"
    );
    assert!(
        trace["batch_n"].as_u64().unwrap_or_default() >= 1,
        "trace must include a stable batch number: {trace}"
    );
    assert!(
        trace["batch_conversations"].as_u64().unwrap_or_default() >= 1,
        "trace must include at least one normalized conversation: {trace}"
    );
    assert!(
        trace["batch_msgs"].as_u64().unwrap_or_default() >= 2,
        "trace must include normalized message count: {trace}"
    );
    assert!(
        trace["wall_ms"].as_u64().is_some(),
        "trace must include elapsed wall time: {trace}"
    );
    assert!(
        trace["lookups_against_global"].as_u64().is_some(),
        "trace must include global lookup work proxy: {trace}"
    );
    let lookup_trace = trace
        .get("lookup_trace")
        .and_then(|value| value.as_object())
        .ok_or_else(|| format!("lookup_trace object missing from trace: {trace}"))?;
    for field in [
        "exact_idx_probes",
        "bounded_lookup_queries",
        "full_scan_queries",
        "rows_materialized",
    ] {
        assert!(
            lookup_trace
                .get(field)
                .and_then(|value| value.as_u64())
                .is_some(),
            "lookup_trace.{field} must be numeric: {trace}"
        );
    }

    Ok(())
}

#[test]
fn index_json_reports_entrypoint_contract_for_incremental_and_watch_once()
-> Result<(), Box<dyn std::error::Error>> {
    let tmp = TempDir::new()?;
    let data_dir = tmp.path().join("data");
    fs::create_dir_all(&data_dir)?;

    let mut incremental = base_cmd(tmp.path());
    incremental.args([
        "index",
        "--data-dir",
        data_dir.to_string_lossy().as_ref(),
        "--json",
    ]);
    let incremental_output = incremental.output()?;
    let incremental_stdout = String::from_utf8_lossy(&incremental_output.stdout);
    let incremental_stderr = String::from_utf8_lossy(&incremental_output.stderr);
    assert!(
        incremental_output.status.success(),
        "incremental index should succeed. stdout: {incremental_stdout}, stderr: {incremental_stderr}"
    );
    let incremental_payload: serde_json::Value =
        serde_json::from_slice(&incremental_output.stdout)?;
    assert_eq!(incremental_payload["entrypoint"]["kind"], "incremental");
    assert_eq!(
        incremental_payload["entrypoint"]["migration_state"],
        "tin8o_entrypoint_observed"
    );
    assert_eq!(
        incremental_payload["entrypoint"]["watch_once_path_count"],
        0
    );

    let dummy_path = data_dir.join("entrypoint-watch-once.txt");
    fs::write(&dummy_path, "watch once entrypoint")?;
    let mut watch_once = base_cmd(tmp.path());
    watch_once.args([
        "index",
        "--watch-once",
        dummy_path.to_string_lossy().as_ref(),
        "--data-dir",
        data_dir.to_string_lossy().as_ref(),
        "--json",
    ]);
    let watch_once_output = watch_once.output()?;
    let watch_stdout = String::from_utf8_lossy(&watch_once_output.stdout);
    let watch_stderr = String::from_utf8_lossy(&watch_once_output.stderr);
    assert!(
        watch_once_output.status.success(),
        "watch-once index should succeed. stdout: {watch_stdout}, stderr: {watch_stderr}"
    );
    let watch_once_payload: serde_json::Value = serde_json::from_slice(&watch_once_output.stdout)?;
    assert_eq!(watch_once_payload["entrypoint"]["kind"], "watch_once");
    assert_eq!(watch_once_payload["entrypoint"]["watch_once_path_count"], 1);
    assert_eq!(watch_once_payload["entrypoint"]["watch"], false);

    Ok(())
}

#[test]
fn index_force_rebuild_flag() {
    let tmp = TempDir::new().unwrap();
    let data_dir = tmp.path().join("data");
    fs::create_dir_all(&data_dir).unwrap();

    let mut cmd = base_cmd(tmp.path());
    cmd.args([
        "index",
        "--force-rebuild",
        "--data-dir",
        data_dir.to_str().unwrap(),
        "--json",
    ]);

    cmd.assert().success();
    assert!(data_dir.join("agent_search.db").exists());
}

#[test]
fn index_handles_existing_schema_13_db() {
    let tmp = TempDir::new().unwrap();
    let data_dir = tmp.path().join("data");
    fs::create_dir_all(&data_dir).unwrap();
    let db_path = data_dir.join("agent_search.db");

    // Seed a current schema-v1 DB and verify `cass index` succeeds when
    // meta.schema_version = '1'.
    let storage = SqliteStorage::open(&db_path).expect("seed sqlite db");
    storage.close().expect("close seeded sqlite db");

    let mut ok_cmd = base_cmd(tmp.path());
    ok_cmd.args(["index", "--data-dir", data_dir.to_str().unwrap(), "--json"]);
    let ok_output = ok_cmd.output().expect("run index on schema v1");
    let ok_stdout = String::from_utf8_lossy(&ok_output.stdout);
    let ok_stderr = String::from_utf8_lossy(&ok_output.stderr);
    assert!(
        ok_output.status.success(),
        "index should succeed for existing schema v1 db. stdout: {ok_stdout}, stderr: {ok_stderr}"
    );
    let payload: serde_json::Value =
        serde_json::from_slice(&ok_output.stdout).expect("index --json should emit valid JSON");
    assert_eq!(payload.get("success").and_then(|v| v.as_bool()), Some(true));

    // Setting meta.schema_version = '13' (> CURRENT_SCHEMA_VERSION=1) must fail
    // closed without replacing the archive.
    let conn = coding_agent_search::franken_sync::Connection::open(db_path.to_string_lossy())
        .expect("open db to set schema_version=13");
    conn.execute("UPDATE meta SET value = '13' WHERE key = 'schema_version'")
        .expect("set schema_version to 13");
    conn.close().expect("close db");

    let mut cmd = base_cmd(tmp.path());
    cmd.args(["index", "--data-dir", data_dir.to_str().unwrap(), "--json"]);

    let output = cmd.output().expect("run index");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !output.status.success(),
        "index must fail closed when meta.schema_version=13 > supported v1. stdout: {stdout}, stderr: {stderr}"
    );
    assert!(
        stderr.contains("schema_version 13 is newer than supported version 1"),
        "stderr should report schema_version 13 rejection. stderr: {stderr}"
    );
}

#[test]
#[serial]
fn watch_once_indexes_real_codex_session_with_deferred_tantivy_open() {
    use std::time::{Duration, UNIX_EPOCH};

    let tmp = TempDir::new().unwrap();
    let home = tmp.path();
    let data_dir = home.join("cass_data");
    fs::create_dir_all(&data_dir).unwrap();
    let session_file = make_codex_session(
        &home.join(".codex"),
        "2026/04",
        "rollout-watch-once-01.jsonl",
        "lazywatchprobe",
    );
    // Pin mtime past the active-writer recent-write window so watch-once
    // ingests the finished session immediately rather than deferring it.
    fs::File::options()
        .write(true)
        .open(&session_file)
        .unwrap()
        .set_times(fs::FileTimes::new().set_modified(UNIX_EPOCH + Duration::from_secs(100)))
        .unwrap();

    let mut index = base_cmd(home);
    index.current_dir(home);
    index
        .args(["index", "--watch-once"])
        .arg(&session_file)
        .args(["--json", "--data-dir"])
        .arg(&data_dir);
    let output = index.output().expect("run watch-once index");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "watch-once index should succeed. stdout: {stdout}, stderr: {stderr}"
    );
    let payload: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("index --json should emit valid JSON");
    assert_eq!(
        payload.get("success").and_then(|value| value.as_bool()),
        Some(true)
    );
    assert!(
        payload
            .get("messages")
            .and_then(|value| value.as_i64())
            .unwrap_or_default()
            >= 2,
        "watch-once should ingest the real session messages; payload: {payload}"
    );
    assert!(
        data_dir.join("index").exists(),
        "lazy Tantivy open should publish an index"
    );

    let mut search = base_cmd(home);
    search.current_dir(home);
    search
        .args(["search", "lazywatchprobe", "--json", "--data-dir"])
        .arg(&data_dir)
        .args(["--limit", "5", "--mode", "lexical", "--color=never"]);
    let output = search.output().expect("run search after watch-once index");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "search should find the watch-once indexed session. stdout: {stdout}, stderr: {stderr}"
    );
    let payload: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("search --json should emit valid JSON");
    let hits = payload["hits"]
        .as_array()
        .expect("search JSON should contain hits array");
    assert!(
        hits.iter().any(|hit| {
            hit.get("content")
                .and_then(|value| value.as_str())
                .is_some_and(|content| content.contains("lazywatchprobe"))
        }),
        "search results should include the watch-once session content; payload: {payload}"
    );
}
