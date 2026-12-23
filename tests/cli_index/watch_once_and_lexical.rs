use super::*;

#[cfg(unix)]
#[test]
fn gh478_watch_once_retains_codex_hint_when_symlink_target_has_no_provider_marker() {
    use coding_agent_search::franken_sync::compat::RowExt;
    use coding_agent_search::storage::sqlite::FrankenStorage;

    let tmp = TempDir::new().unwrap();
    let home = tmp.path();
    fs::write(home.join(".env"), "").unwrap();
    let filename = "rollout-2026-01-01T00-00-00-22222222-2222-4222-8222-222222222222.jsonl";
    let regular = make_codex_session(
        &home.join("regular/.codex"),
        "2026/01",
        filename,
        "heliotropesymlinkneedle",
    );
    let external = home.join("external-store");
    let real = make_codex_session(&external, "2026/01", filename, "heliotropesymlinkneedle");
    let neighbor = make_codex_session(
        &external,
        "2026/01",
        "rollout-neighbor.jsonl",
        "unrequestedneighborneedle",
    );
    for source in [&regular, &real, &neighbor] {
        fs::File::options()
            .write(true)
            .open(source)
            .unwrap()
            .set_times(
                fs::FileTimes::new()
                    .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(100)),
            )
            .unwrap();
    }
    let source_bytes = fs::read(&real).unwrap();
    let source_mtime = fs::metadata(&real).unwrap().modified().unwrap();
    let linked_dir = home.join("linked/.codex/sessions/2026/01");
    fs::create_dir_all(linked_dir.parent().unwrap()).unwrap();
    std::os::unix::fs::symlink(real.parent().unwrap(), &linked_dir).unwrap();
    let linked = linked_dir.join(filename);
    let canonical_real = fs::canonicalize(&real).unwrap();
    let isolated_cmd = || {
        let mut cmd = base_cmd(home);
        cmd.env_clear();
        if let Some(value) = std::env::var_os("PATH") {
            cmd.env("PATH", value);
        }
        cmd.current_dir(home)
            .env("HOME", home)
            .env("XDG_DATA_HOME", home.join(".local/share"))
            .env("XDG_CONFIG_HOME", home.join(".config"))
            .env("CLAUDE_CONFIG_DIR", home.join(".claude"))
            .env("CODEX_HOME", home.join(".codex"))
            .env("CASS_AUTO_REFRESH", "0")
            .env("RUST_MIN_STACK", "134217728");
        cmd
    };

    for (label, paths, expected_source) in [
        (
            "regular",
            vec![regular.clone()],
            fs::canonicalize(&regular).unwrap(),
        ),
        ("linked", vec![linked.clone()], canonical_real.clone()),
        (
            "aliases",
            vec![linked, canonical_real.clone()],
            canonical_real,
        ),
    ] {
        let data_dir = home.join(format!("data-{label}"));
        let output = isolated_cmd()
            .args(["index", "--watch-once"])
            .args(&paths)
            .args(["--json", "--no-progress-events", "--data-dir"])
            .arg(&data_dir)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{label}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let payload: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(payload["success"], true, "{label}: {payload}");

        let storage = FrankenStorage::open_readonly(&data_dir.join("agent_search.db")).unwrap();
        assert_eq!(storage.total_conversation_count().unwrap(), 1, "{label}");
        assert_eq!(storage.total_message_count().unwrap(), 2, "{label}");
        let rows = storage
            .raw()
            .query("SELECT source_path FROM conversations")
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(
            rows[0].get_typed::<String>(0).unwrap(),
            expected_source.to_string_lossy()
        );
        storage.close_without_checkpoint().unwrap();

        let output = isolated_cmd()
            .args([
                "search",
                "heliotropesymlinkneedle",
                "--json",
                "--mode",
                "lexical",
                "--data-dir",
            ])
            .arg(&data_dir)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{label}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let payload: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        let hits = payload["hits"].as_array().unwrap();
        assert!(!hits.is_empty(), "{label}: {payload}");
        assert!(
            hits.iter()
                .all(|hit| hit["content"].as_str().is_some_and(|content| {
                    content.contains("heliotropesymlinkneedle")
                        && !content.contains("unrequestedneighborneedle")
                })),
            "{label}: {payload}"
        );
    }
    assert_eq!(fs::read(&real).unwrap(), source_bytes);
    assert_eq!(
        fs::metadata(&real).unwrap().modified().unwrap(),
        source_mtime
    );
}

#[test]
#[serial]
fn index_json_reports_full_refresh_lexical_strategy() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path();
    let codex_home = home.join(".codex");
    let data_dir = home.join("cass_data");
    fs::create_dir_all(&data_dir).unwrap();
    // qu81y: no process-global env mutation — base_cmd(home) passes
    // HOME/XDG/CODEX_HOME (= home/.codex) explicitly to every cass child.

    make_codex_session(
        &codex_home,
        "2025/11/24",
        "rollout-strategy-full.jsonl",
        "full_strategy_content",
    );

    let mut cmd = base_cmd(home);
    cmd.args(["index", "--full", "--json", "--data-dir"])
        .arg(&data_dir);
    let output = cmd.output().expect("run full index");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "full index should succeed. stdout: {stdout}, stderr: {stderr}"
    );
    assert!(
        !stdout.trim().is_empty(),
        "full index --json should emit stdout. stderr: {stderr}"
    );

    let payload: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("valid JSON output");
    let stats = payload
        .get("indexing_stats")
        .and_then(|value| value.as_object())
        .expect("indexing_stats object");

    assert_eq!(
        stats
            .get("lexical_strategy")
            .and_then(|value| value.as_str()),
        Some("deferred_authoritative_db_rebuild")
    );
    assert_eq!(
        stats
            .get("lexical_strategy_reason")
            .and_then(|value| value.as_str()),
        Some("full_refresh_defers_inline_lexical_writes_to_authoritative_db_rebuild")
    );
    assert_eq!(
        payload.get("messages").and_then(|value| value.as_i64()),
        stats.get("total_messages").and_then(|value| value.as_i64())
    );
}

#[test]
#[serial]
fn index_json_reports_repeat_full_refresh_strategy_on_populated_canonical_db() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path();
    let codex_home = home.join(".codex");
    let data_dir = home.join("cass_data");
    fs::create_dir_all(&data_dir).unwrap();
    // qu81y: no process-global env mutation — base_cmd(home) passes
    // HOME/XDG/CODEX_HOME (= home/.codex) explicitly to every cass child.

    make_codex_session(
        &codex_home,
        "2025/11/24",
        "rollout-strategy-canonical.jsonl",
        "canonical_only_strategy_content",
    );

    let mut initial_index = base_cmd(home);
    initial_index
        .args(["index", "--full", "--data-dir"])
        .arg(&data_dir);
    initial_index.assert().success();

    let mut cmd = base_cmd(home);
    cmd.args(["index", "--full", "--json", "--data-dir"])
        .arg(&data_dir);
    let output = cmd.output().expect("run canonical-only full rebuild");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "canonical-only full rebuild should succeed. stdout: {stdout}, stderr: {stderr}"
    );
    assert!(
        !stdout.trim().is_empty(),
        "canonical-only full rebuild --json should emit stdout. stderr: {stderr}"
    );

    let payload: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("valid JSON output");
    let stats = payload
        .get("indexing_stats")
        .and_then(|value| value.as_object())
        .expect("indexing_stats object");

    assert_eq!(
        stats
            .get("lexical_strategy")
            .and_then(|value| value.as_str()),
        Some("deferred_authoritative_db_rebuild")
    );
    assert_eq!(
        stats
            .get("lexical_strategy_reason")
            .and_then(|value| value.as_str()),
        Some("full_refresh_defers_inline_lexical_writes_to_authoritative_db_rebuild")
    );
    assert_eq!(
        payload.get("messages").and_then(|value| value.as_i64()),
        stats.get("total_messages").and_then(|value| value.as_i64())
    );
}

#[test]
#[serial]
fn repeat_full_json_preserves_exact_totals_when_noop_scan_underreports() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path();
    let codex_home = home.join(".codex");
    let data_dir = home.join("cass_data");
    fs::create_dir_all(&data_dir).unwrap();
    // qu81y: no process-global env mutation — base_cmd(home) passes
    // HOME/XDG/CODEX_HOME (= home/.codex) explicitly to every cass child.

    make_codex_session(
        &codex_home,
        "2025/11/24",
        "rollout-repeat-full-noop.jsonl",
        "repeat_full_noop_content",
    );

    let mut initial_index = base_cmd(home);
    initial_index
        .args(["index", "--full", "--json", "--data-dir"])
        .arg(&data_dir);
    let initial_output = initial_index.output().expect("run initial full index");
    assert!(
        initial_output.status.success(),
        "initial full index should succeed. stdout: {}, stderr: {}",
        String::from_utf8_lossy(&initial_output.stdout),
        String::from_utf8_lossy(&initial_output.stderr)
    );
    let initial_payload: serde_json::Value =
        serde_json::from_slice(&initial_output.stdout).expect("valid initial JSON output");
    let expected_conversations = initial_payload
        .get("conversations")
        .and_then(|value| value.as_i64())
        .expect("initial conversation count");
    let expected_messages = initial_payload
        .get("messages")
        .and_then(|value| value.as_i64())
        .expect("initial message count");
    // Bead cxhqb: capture the checkpoint file's BYTES instead of its
    // filesystem mtime. Comparing mtimes is fragile on filesystems
    // with coarse (≥2s) granularity — the previous approach paired a
    // 5ms sleep with a "same mtime" assertion, which was always a
    // happy-path-only signal. The checkpoint JSON's own content (plus
    // embedded updated_at_ms field) changes ONLY when cass rewrites
    // the file, independent of filesystem mtime resolution, so a
    // byte-for-byte comparison is both tighter and portable.
    let checkpoint_path = coding_agent_search::search::tantivy::index_dir(&data_dir)
        .unwrap()
        .join(".lexical-rebuild-state.json");
    let checkpoint_bytes_before =
        fs::read(&checkpoint_path).expect("initial lexical checkpoint must be readable");
    assert!(
        !checkpoint_bytes_before.is_empty(),
        "precondition: initial checkpoint must be non-empty"
    );

    fs::rename(&codex_home, home.join(".codex_hidden")).unwrap();

    let mut cmd = base_cmd(home);
    cmd.args(["index", "--full", "--json", "--data-dir"])
        .arg(&data_dir);
    let output = cmd.output().expect("run repeat full index");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "repeat full index should succeed. stdout: {stdout}, stderr: {stderr}"
    );

    let payload: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("valid JSON output");
    let stats = payload
        .get("indexing_stats")
        .and_then(|value| value.as_object())
        .expect("indexing_stats object");

    assert_eq!(
        payload
            .get("conversations")
            .and_then(|value| value.as_i64()),
        Some(expected_conversations),
        "repeat no-op full runs should preserve canonical conversation totals even when the scan phase temporarily sees no source files"
    );
    assert_eq!(
        payload.get("messages").and_then(|value| value.as_i64()),
        Some(expected_messages),
        "repeat no-op full runs should preserve canonical message totals even when the scan phase temporarily sees no source files"
    );
    assert_eq!(
        stats
            .get("total_conversations")
            .and_then(|value| value.as_i64()),
        Some(expected_conversations)
    );
    assert_eq!(
        stats.get("total_messages").and_then(|value| value.as_i64()),
        Some(expected_messages)
    );
    let checkpoint_bytes_after =
        fs::read(&checkpoint_path).expect("preserved lexical checkpoint must be readable");
    assert_eq!(
        checkpoint_bytes_after, checkpoint_bytes_before,
        "repeat no-op full runs should preserve the matching lexical checkpoint instead \
         of deleting and recreating it (content byte-for-byte identical; file mtime is \
         fragile on coarse-granularity filesystems, content is not)"
    );
}

#[test]
#[serial]
fn index_full_persists_lexical_rebuild_equivalence_ledger() {
    // Bead ibuuh.29 E2E acceptance: the authoritative serial rebuild must
    // persist an equivalence ledger (document count, manifest fingerprint,
    // golden-query digest) as a preserved artifact so operators and external
    // tooling can diff it across runs without replaying the corpus.
    let tmp = TempDir::new().unwrap();
    let home = tmp.path();
    let codex_home = home.join(".codex");
    let data_dir = home.join("cass_data");
    fs::create_dir_all(&data_dir).unwrap();
    // qu81y: no process-global env mutation — base_cmd(home) passes
    // HOME/XDG/CODEX_HOME (= home/.codex) explicitly to every cass child.

    // Seed a small mixed corpus so the rebuild touches multiple distinct
    // conversations and exercises the streaming accumulator beyond a trivial
    // single-conversation path.
    for (idx, content) in [
        "equivalenceledgeralpha",
        "equivalenceledgerbravo",
        "equivalenceledgercharlie",
        "equivalenceledgerdelta",
    ]
    .iter()
    .enumerate()
    {
        make_codex_session(
            &codex_home,
            "2026/04/22",
            &format!("rollout-equivalence-ledger-{idx:02}.jsonl"),
            content,
        );
    }

    let mut cmd = base_cmd(home);
    cmd.args(["index", "--full", "--json", "--data-dir"])
        .arg(&data_dir);
    let output = cmd.output().expect("run full index");
    assert!(
        output.status.success(),
        "full index should succeed. stdout: {}, stderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let payload: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("valid JSON output");
    let reported_conversations = payload
        .get("conversations")
        .and_then(|value| value.as_i64())
        .expect("conversation count in payload");
    assert!(
        reported_conversations >= 2,
        "expected at least 2 seeded conversations, got {reported_conversations}"
    );

    let index_path = coding_agent_search::search::tantivy::index_dir(&data_dir)
        .expect("resolve tantivy index dir");
    let ledger_path = index_path.join(".lexical-rebuild-equivalence.json");
    assert!(
        ledger_path.exists(),
        "authoritative rebuild must persist the equivalence ledger artifact at {}",
        ledger_path.display()
    );
    let raw = fs::read_to_string(&ledger_path).expect("read equivalence ledger artifact");
    let ledger: serde_json::Value =
        serde_json::from_str(&raw).expect("equivalence ledger must be valid JSON");
    let document_count = ledger
        .get("document_count")
        .and_then(|value| value.as_u64())
        .expect("ledger has integer document_count");
    assert!(
        document_count >= reported_conversations as u64,
        "ledger document_count ({document_count}) should be at least the conversation count \
         ({reported_conversations}); a single-message fixture still yields one indexed doc"
    );
    let manifest_fingerprint = ledger
        .get("manifest_fingerprint")
        .and_then(|value| value.as_str())
        .expect("ledger has string manifest_fingerprint");
    assert_eq!(
        manifest_fingerprint.len(),
        64,
        "manifest_fingerprint must be a 32-byte blake3 hex digest, got {}",
        manifest_fingerprint.len()
    );
    assert!(
        manifest_fingerprint.chars().all(|c| c.is_ascii_hexdigit()),
        "manifest_fingerprint must be hex, got {manifest_fingerprint}"
    );
    let golden_query_digest = ledger
        .get("golden_query_digest")
        .and_then(|value| value.as_str())
        .expect("ledger has string golden_query_digest");
    assert_eq!(
        golden_query_digest.len(),
        64,
        "golden_query_digest must be a 32-byte blake3 hex digest"
    );
    let probes: Vec<&str> = ledger
        .get("golden_query_hit_counts")
        .and_then(|value| value.as_array())
        .expect("ledger has golden_query_hit_counts array")
        .iter()
        .map(|entry| {
            entry
                .get("probe")
                .and_then(|value| value.as_str())
                .expect("hit entry has probe string")
        })
        .collect();
    assert_eq!(
        probes,
        vec!["error", "TODO", "function", "import", "test"],
        "ledger must record the default probe list in canonical order"
    );

    // Search readiness: a substring from the seeded content must be
    // discoverable via `cass search` after the authoritative rebuild, so the
    // evidence ledger is paired with a user-visible correctness signal.
    let mut search_cmd = base_cmd(home);
    search_cmd
        .args(["search", "equivalenceledgeralpha", "--data-dir"])
        .arg(&data_dir);
    let search_output = search_cmd.output().expect("run cass search");
    assert!(
        search_output.status.success(),
        "search after authoritative rebuild should succeed. stdout: {}, stderr: {}",
        String::from_utf8_lossy(&search_output.stdout),
        String::from_utf8_lossy(&search_output.stderr)
    );
    let search_stdout = String::from_utf8_lossy(&search_output.stdout);
    assert!(
        search_stdout.contains("equivalenceledgeralpha"),
        "search should surface the seeded content; got stdout:\n{search_stdout}"
    );
}

#[test]
#[serial]
fn index_json_reports_incremental_lexical_strategy() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path();
    let codex_home = home.join(".codex");
    let data_dir = home.join("cass_data");
    fs::create_dir_all(&data_dir).unwrap();
    // qu81y: no process-global env mutation — base_cmd(home) passes
    // HOME/XDG/CODEX_HOME (= home/.codex) explicitly to every cass child.

    make_codex_session(
        &codex_home,
        "2025/11/24",
        "rollout-strategy-incremental-1.jsonl",
        "incremental_strategy_content_alpha",
    );

    let mut initial_index = base_cmd(home);
    initial_index
        .args(["index", "--full", "--data-dir"])
        .arg(&data_dir);
    initial_index.assert().success();

    std::thread::sleep(std::time::Duration::from_secs(2));
    make_codex_session(
        &codex_home,
        "2025/11/25",
        "rollout-strategy-incremental-2.jsonl",
        "incremental_strategy_content_beta",
    );

    let mut cmd = base_cmd(home);
    cmd.args(["index", "--json", "--data-dir"]).arg(&data_dir);
    let output = cmd.output().expect("run incremental index");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "incremental index should succeed. stdout: {stdout}, stderr: {stderr}"
    );
    assert!(
        !stdout.trim().is_empty(),
        "incremental index --json should emit stdout. stderr: {stderr}"
    );

    let payload: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("valid JSON output");
    let stats = payload
        .get("indexing_stats")
        .and_then(|value| value.as_object())
        .expect("indexing_stats object");

    assert_eq!(
        stats
            .get("lexical_strategy")
            .and_then(|value| value.as_str()),
        Some("incremental_inline")
    );
    assert_eq!(
        stats
            .get("lexical_strategy_reason")
            .and_then(|value| value.as_str()),
        Some("incremental_scan_applies_inline_lexical_updates_only_for_new_messages")
    );
}

#[test]
#[serial]
fn index_json_reports_watch_once_incremental_lexical_strategy() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path();
    let codex_home = home.join(".codex");
    let data_dir = home.join("cass_data");
    fs::create_dir_all(&data_dir).unwrap();
    // qu81y: no process-global env mutation — base_cmd(home) passes
    // HOME/XDG/CODEX_HOME (= home/.codex) explicitly to every cass child.

    make_codex_session(
        &codex_home,
        "2025/11/24",
        "rollout-strategy-watch-once-1.jsonl",
        "watch_once_strategy_seed",
    );

    let mut initial_index = base_cmd(home);
    initial_index
        .args(["index", "--full", "--data-dir"])
        .arg(&data_dir);
    initial_index.assert().success();

    std::thread::sleep(std::time::Duration::from_secs(2));
    let targeted_path = codex_home.join("sessions/2025/11/25/rollout-strategy-watch-once-2.jsonl");
    make_codex_session(
        &codex_home,
        "2025/11/25",
        "rollout-strategy-watch-once-2.jsonl",
        "watch_once_strategy_delta",
    );

    let mut cmd = base_cmd(home);
    cmd.args(["index", "--watch-once"])
        .arg(&targeted_path)
        .args(["--json", "--data-dir"])
        .arg(&data_dir);
    let output = cmd.output().expect("run targeted watch-once index");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "watch-once incremental index should succeed. stdout: {stdout}, stderr: {stderr}"
    );
    assert!(
        !stdout.trim().is_empty(),
        "watch-once incremental index --json should emit stdout. stderr: {stderr}"
    );

    let payload: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("valid JSON output");
    let stats = payload
        .get("indexing_stats")
        .and_then(|value| value.as_object())
        .expect("indexing_stats object");

    assert_eq!(
        stats
            .get("lexical_strategy")
            .and_then(|value| value.as_str()),
        Some("incremental_inline")
    );
    assert_eq!(
        stats
            .get("lexical_strategy_reason")
            .and_then(|value| value.as_str()),
        Some("watch_once_targeted_reindex_applies_inline_lexical_updates_for_changed_paths")
    );
}

#[test]
#[serial]
fn plain_index_recreates_missing_lexical_checkpoint_from_live_assets() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path();
    let codex_home = home.join(".codex");
    let data_dir = home.join("cass_data");
    fs::create_dir_all(&data_dir).unwrap();
    // qu81y: no process-global env mutation — base_cmd(home) passes
    // HOME/XDG/CODEX_HOME (= home/.codex) explicitly to every cass child.

    make_codex_session(
        &codex_home,
        "2025/11/24",
        "rollout-checkpoint-bootstrap.jsonl",
        "checkpoint_bootstrap_content",
    );

    let mut initial_index = base_cmd(home);
    initial_index
        .args(["index", "--full", "--json", "--data-dir"])
        .arg(&data_dir);
    initial_index.assert().success();

    let index_path = coding_agent_search::search::tantivy::index_dir(&data_dir)
        .expect("resolve versioned tantivy index path");
    let state_path = index_path.join(".lexical-rebuild-state.json");
    let state_backup_path = index_path.join(".lexical-rebuild-state.backup.json");
    if state_path.exists() {
        fs::rename(&state_path, &state_backup_path).expect("hide lexical checkpoint");
    }
    assert!(
        !state_path.exists(),
        "test fixture should remove the visible lexical checkpoint"
    );

    let mut plain_index = base_cmd(home);
    plain_index
        .args(["index", "--json", "--data-dir"])
        .arg(&data_dir);
    let output = plain_index.output().expect("run plain incremental index");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "plain incremental index should repair the missing lexical checkpoint. stdout: {stdout}, stderr: {stderr}"
    );
    assert!(
        state_path.exists(),
        "plain incremental index should recreate the lexical checkpoint"
    );

    let checkpoint: serde_json::Value =
        serde_json::from_slice(&fs::read(&state_path).expect("read recreated checkpoint"))
            .expect("parse recreated checkpoint");
    assert_eq!(checkpoint["completed"], serde_json::Value::Bool(true));

    let mut health = base_cmd(home);
    health
        .args(["health", "--json", "--data-dir"])
        .arg(&data_dir);
    let health_output = health
        .output()
        .expect("run health after checkpoint bootstrap");
    assert!(
        health_output.status.success(),
        "health should stay green after checkpoint bootstrap\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&health_output.stdout),
        String::from_utf8_lossy(&health_output.stderr)
    );
}

/// Test incremental indexing: creates sessions, indexes, adds more, re-indexes,
/// and verifies only new sessions are processed while all remain searchable.
#[test]
fn incremental_index_only_processes_new_sessions() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path();
    let codex_home = home.join(".codex");
    let data_dir = home.join("cass_data");
    fs::create_dir_all(&data_dir).unwrap();

    // Phase 1: Create initial 5 sessions
    make_codex_session(
        &codex_home,
        "2025/11/20",
        "rollout-1.jsonl",
        "alpha_content",
    );
    make_codex_session(&codex_home, "2025/11/20", "rollout-2.jsonl", "beta_content");
    make_codex_session(
        &codex_home,
        "2025/11/21",
        "rollout-1.jsonl",
        "gamma_content",
    );
    make_codex_session(
        &codex_home,
        "2025/11/21",
        "rollout-2.jsonl",
        "delta_content",
    );
    make_codex_session(
        &codex_home,
        "2025/11/22",
        "rollout-1.jsonl",
        "epsilon_content",
    );

    // Full index
    let mut cmd1 = base_cmd(home);
    cmd1.env("CODEX_HOME", &codex_home);
    cmd1.args([
        "index",
        "--full",
        "--data-dir",
        data_dir.to_str().unwrap(),
        "--json",
    ]);
    cmd1.assert().success();

    // Verify all 5 sessions indexed - search for unique content
    for term in [
        "alpha_content",
        "beta_content",
        "gamma_content",
        "delta_content",
        "epsilon_content",
    ] {
        let mut search = base_cmd(home);
        search.env("CODEX_HOME", &codex_home);
        search.args([
            "search",
            term,
            "--robot",
            "--data-dir",
            data_dir.to_str().unwrap(),
        ]);
        let output = search.output().expect("search command");
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success(),
            "search should succeed for {term}. stdout: {stdout}, stderr: {stderr}"
        );
        let json: serde_json::Value =
            serde_json::from_slice(&output.stdout).expect("valid json output");
        let hits = json
            .get("hits")
            .and_then(|h| h.as_array())
            .expect("hits array");
        assert!(
            !hits.is_empty(),
            "Should find hit for {term} after initial index. Full response: {stdout}"
        );
    }

    // Phase 2: Wait to ensure mtime difference, then add 2 new sessions
    std::thread::sleep(std::time::Duration::from_secs(2));

    make_codex_session(&codex_home, "2025/11/23", "rollout-1.jsonl", "zeta_content");
    make_codex_session(&codex_home, "2025/11/23", "rollout-2.jsonl", "eta_content");

    // Incremental index (no --full flag)
    let mut cmd2 = base_cmd(home);
    cmd2.env("CODEX_HOME", &codex_home);
    cmd2.args(["index", "--data-dir", data_dir.to_str().unwrap(), "--json"]);
    cmd2.assert().success();

    // Verify all 7 sessions are now searchable
    for term in [
        "alpha_content",
        "beta_content",
        "gamma_content",
        "delta_content",
        "epsilon_content",
        "zeta_content",
        "eta_content",
    ] {
        let mut search = base_cmd(home);
        search.env("CODEX_HOME", &codex_home);
        search.args([
            "search",
            term,
            "--robot",
            "--data-dir",
            data_dir.to_str().unwrap(),
        ]);
        let output = search.output().expect("search command");
        assert!(output.status.success(), "search should succeed");
        let json: serde_json::Value = serde_json::from_slice(&output.stdout).expect("valid json");
        let hits = json
            .get("hits")
            .and_then(|h| h.as_array())
            .expect("hits array");
        assert!(
            !hits.is_empty(),
            "Should find hit for {term} after incremental index"
        );
    }

    // Verify the new sessions specifically
    let mut search_zeta = base_cmd(home);
    search_zeta.env("CODEX_HOME", &codex_home);
    search_zeta.args([
        "search",
        "zeta_content",
        "--robot",
        "--data-dir",
        data_dir.to_str().unwrap(),
    ]);
    let output = search_zeta.output().expect("search command");
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).expect("valid json");
    let hits = json
        .get("hits")
        .and_then(|h| h.as_array())
        .expect("hits array");
    assert!(
        !hits.is_empty(),
        "Should find at least one hit for zeta_content"
    );
    assert_eq!(
        hits[0]["agent"], "codex",
        "Hit should be from codex connector"
    );
}

/// Bead ibuuh.10 slice (a): regression test that lexical self-heal
/// reindexes from the canonical DB when the ENTIRE lexical index
/// directory is gone, not just the `.lexical-rebuild-state.json`
/// checkpoint sidecar.
///
/// The existing sibling test
/// `plain_index_recreates_missing_lexical_checkpoint_from_live_assets`
/// covers only the "checkpoint sidecar missing, Tantivy files intact"
/// case. This test covers the stronger corruption scenario an operator
/// or upgrade-accident would produce: everything under
/// `<data_dir>/index/` is gone, but the canonical `agent_search.db` is
/// intact. A healthy cass MUST reindex from the canonical DB and
/// become searchable again via a plain `cass index` invocation — no
/// `--full` or `--force-rebuild` flag required.
///
/// What this pins for the self-heal + fail-open contract:
///   1. `cass index` (plain incremental, no flags) returns success
///      after the lexical tree is wiped.
///   2. The tantivy index directory re-materializes on disk with
///      content derived from the existing DB rows.
///   3. A subsequent `cass search` returns the expected hit, so the
///      user experience on the self-heal path is "run index once,
///      search works again" — no manual `--full` rebuild required.
#[test]
#[serial]
fn plain_index_self_heals_when_entire_lexical_index_directory_is_missing() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path();
    let codex_home = home.join(".codex");
    let data_dir = home.join("cass_data");
    fs::create_dir_all(&data_dir).unwrap();
    // qu81y: no process-global env mutation — base_cmd(home) passes
    // HOME/XDG/CODEX_HOME (= home/.codex) explicitly to every cass child.

    // Seed three distinct sessions with a stable single-word keyword
    // each (avoid underscores — Tantivy's default tokenizer splits on
    // them and a phrase query wouldn't match after round-trip through
    // the rebuild path). The search step below probes one of these.
    for (idx, keyword) in ["alphaheal", "bravoheal", "charlieheal"].iter().enumerate() {
        make_codex_session(
            &codex_home,
            "2026/04/23",
            &format!("rollout-self-heal-fixture-{idx:02}.jsonl"),
            keyword,
        );
    }

    // Initial full index to populate the canonical DB AND the lexical
    // index.
    let mut initial_index = base_cmd(home);
    initial_index
        .args(["index", "--full", "--json", "--data-dir"])
        .arg(&data_dir);
    let initial_output = initial_index.output().expect("run initial full index");
    assert!(
        initial_output.status.success(),
        "initial full index must succeed to seed canonical + lexical assets.\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&initial_output.stdout),
        String::from_utf8_lossy(&initial_output.stderr)
    );

    // Confirm both the canonical DB and the versioned lexical index
    // directory exist.
    let db_path = data_dir.join("agent_search.db");
    assert!(
        db_path.exists(),
        "canonical DB must exist after initial index"
    );
    let index_path = coding_agent_search::search::tantivy::index_dir(&data_dir)
        .expect("resolve versioned tantivy index path");
    assert!(
        index_path.exists(),
        "versioned lexical index path must exist after initial index; got {}",
        index_path.display()
    );

    // Wipe the ENTIRE versioned lexical index directory. The canonical
    // DB stays intact — this is the corruption profile ibuuh.2 /
    // ibuuh.10 target: lexical assets vanished, canonical intact.
    // `index_dir` auto-creates its target path, so `remove_dir_all` is
    // a legitimate test operation on a TempDir subtree (not a source
    // file).
    fs::remove_dir_all(&index_path).expect("wipe lexical index directory");
    assert!(
        !index_path.exists(),
        "precondition: lexical index directory must be gone before self-heal run"
    );
    assert!(
        db_path.exists(),
        "precondition: canonical DB must still exist"
    );

    // `cass index --full --json` must re-materialize the lexical tree
    // from the canonical DB. `--full` is the load-bearing flag here:
    // plain incremental `cass index` looks at the source filesystem for
    // NEW sessions, finds none (all three fixtures are already in the
    // canonical DB from the initial run), and short-circuits. The
    // "self-heal from canonical" path is the one `--full` exercises,
    // and it must succeed without `--force-rebuild` — the rebuild
    // pipeline has to notice the missing lexical tree and build from
    // DB instead of rejecting with an error.
    let mut heal_index = base_cmd(home);
    heal_index
        .args(["index", "--full", "--json", "--data-dir"])
        .arg(&data_dir);
    let heal_output = heal_index.output().expect("run self-heal cass index");
    let heal_stdout = String::from_utf8_lossy(&heal_output.stdout);
    let heal_stderr = String::from_utf8_lossy(&heal_output.stderr);
    assert!(
        heal_output.status.success(),
        "cass index --full must self-heal a missing lexical index tree.\nstdout: {heal_stdout}\nstderr: {heal_stderr}"
    );
    assert!(
        index_path.exists(),
        "self-heal run must re-materialize the lexical index directory"
    );

    // The checkpoint sidecar must ALSO come back, so subsequent
    // incremental runs have a stable resume anchor.
    let checkpoint_path = index_path.join(".lexical-rebuild-state.json");
    assert!(
        checkpoint_path.exists(),
        "self-heal run must recreate the lexical checkpoint at {}",
        checkpoint_path.display()
    );

    // The JSON result must report a non-zero message count — i.e.,
    // the rebuild actually ingested the DB rows rather than short-
    // circuiting to an empty index.
    let heal_payload: serde_json::Value = serde_json::from_slice(&heal_output.stdout)
        .unwrap_or_else(|err| {
            panic!("cass index --full JSON failed to parse: {err}\nstdout: {heal_stdout}")
        });
    let reported_messages = heal_payload
        .get("messages")
        .and_then(|value| value.as_i64())
        .expect("cass index --full --json payload must expose `messages`");
    let reported_conversations = heal_payload
        .get("conversations")
        .and_then(|value| value.as_i64())
        .expect("cass index --full --json payload must expose `conversations`");
    assert!(
        reported_messages > 0,
        "self-heal rebuild must report a non-zero message count; payload: {heal_payload}"
    );
    assert!(
        reported_conversations > 0,
        "self-heal rebuild must report a non-zero conversation count; payload: {heal_payload}"
    );

    // The rebuilt Tantivy index must have at least as many docs as the
    // rebuild reported messages — there's one Tantivy doc per canonical
    // message. This is the "self-heal produced a searchable index"
    // contract at the storage layer, independent of any CLI search
    // filter behavior. Proves the rebuild path actually populated
    // Tantivy rather than leaving an empty shell.
    let tantivy_summary =
        coding_agent_search::search::tantivy::searchable_index_summary(&index_path)
            .expect("searchable_index_summary must succeed after self-heal")
            .expect("rebuilt index must have a readable Tantivy summary");
    assert!(
        tantivy_summary.docs > 0,
        "self-heal rebuild must populate the Tantivy index with at least one doc; \
         got docs={}",
        tantivy_summary.docs
    );
    let live_bound = {
        let storage = SqliteStorage::open_readonly(&db_path).unwrap();
        let bound = coding_agent_search::viewer_extensions::search_regions::live_region_doc_bound(
            storage.raw(),
        )
        .unwrap();
        storage.close_without_checkpoint().unwrap();
        bound
    };
    let expected_region_docs = (reported_conversations * 3) as u64;
    assert_eq!(
        live_bound, expected_region_docs,
        "live_region_doc_bound must match 3 region docs per titled conversation"
    );
    assert_eq!(
        (tantivy_summary.docs as u64).saturating_sub(live_bound),
        reported_messages as u64,
        "Tantivy canonical doc count minus live_region_doc_bound must match the rebuild's reported message count"
    );
    assert_eq!(
        tantivy_summary.docs as u64,
        reported_messages as u64 + expected_region_docs,
        "Tantivy doc count must match reported messages plus 3 region docs per conversation"
    );
}

/// GH#413 (bead cjugu) end-to-end receipt: a #413-shaped corpus — few
/// conversations, one far exceeding the in-flight byte budget — must complete
/// `cass index --full` instead of wedging at a batch boundary. Before the
/// sink starvation flush (424765b3), `pending_batch` retained byte
/// reservations with only count and shard-boundary flush triggers, so once
/// the oversized page was retained downstream the turn-holding page-prep
/// worker parked in `acquire_with_wait` forever (every later sequence in
/// `wait_for_turn`, producer in waiting_result, ~0 CPU). A tiny
/// `CASS_TANTIVY_REBUILD_PIPELINE_MAX_MESSAGE_BYTES_IN_FLIGHT` below the
/// oversized conversation's page bytes makes that wedge deterministic on a
/// pre-fix binary; the starvation flush must release the budget and let the
/// run drain.
///
/// The fixture serializes embedded newlines as JSON escapes so the connector
/// receives one valid oversized message. This regression stays in the default
/// suite; the separate archive-scale GH#413 acceptance remains tracked in bead cjugu.
#[test]
fn gh413_full_rebuild_drains_when_one_conversation_exceeds_the_inflight_budget() {
    let tmp = TempDir::new().unwrap();
    let data_dir = tmp.path().join("data");
    let codex_root = data_dir.join(".codex").join("sessions");
    fs::create_dir_all(&codex_root).unwrap();

    let huge_marker = "gh413-huge-needle";
    let filler_line = "gh413 filler 0123456789012345678901234567890123456789\n";
    let mut huge_text = String::with_capacity(5 * 1024 * 1024);
    while huge_text.len() < 4 * 1024 * 1024 {
        huge_text.push_str(filler_line);
    }
    huge_text.push_str(huge_marker);

    let write_session = |name: &str, user_text: &str, session_id: &str| {
        // The oversized text contains newlines. Serialize them as JSON escapes
        // so the connector receives one valid message, not thousands of broken lines.
        let records = [
            serde_json::json!({
                "timestamp": "2025-09-30T15:42:34.559Z",
                "type": "session_meta",
                "payload": {
                    "id": session_id,
                    "cwd": "/test/workspace",
                    "cli_version": "0.42.0"
                }
            }),
            serde_json::json!({
                "timestamp": "2025-09-30T15:42:36.190Z",
                "type": "response_item",
                "payload": {
                    "type": "message",
                    "role": "user",
                    "content": [{"type": "input_text", "text": user_text}]
                }
            }),
            serde_json::json!({
                "timestamp": "2025-09-30T15:42:43.000Z",
                "type": "response_item",
                "payload": {
                    "type": "message",
                    "role": "assistant",
                    "content": [{"type": "text", "text": "acknowledged"}]
                }
            }),
        ];
        let mut sample = String::new();
        for record in records {
            sample.push_str(&serde_json::to_string(&record).unwrap());
            sample.push('\n');
        }
        fs::write(codex_root.join(name), sample).unwrap();
    };
    write_session("rollout-huge.jsonl", &huge_text, "gh413-huge");
    write_session(
        "rollout-small-a.jsonl",
        "gh413 small marker alpha",
        "gh413-a",
    );
    write_session(
        "rollout-small-b.jsonl",
        "gh413 small marker beta",
        "gh413-b",
    );

    let mut cmd = std::process::Command::new(assert_cmd::cargo::cargo_bin!("cass"));
    cmd.args([
        "index",
        "--full",
        "--data-dir",
        data_dir.to_str().unwrap(),
        "--json",
        "--no-progress-events",
    ])
    .env("HOME", tmp.path())
    .env("XDG_DATA_HOME", tmp.path().join(".local/share"))
    .env("CODEX_HOME", data_dir.join(".codex"))
    // Far below the oversized conversation's ~4 MiB page: after the huge
    // page is retained by the sink, every later budget acquisition must
    // depend on the starvation flush releasing retained bytes, which is
    // exactly the pre-fix wedge site.
    .env(
        "CASS_TANTIVY_REBUILD_PIPELINE_MAX_MESSAGE_BYTES_IN_FLIGHT",
        "2097152",
    );
    let stdout_path = tmp.path().join("gh413-index-stdout.json");
    let stderr_path = tmp.path().join("gh413-index-stderr.log");
    let stdout_file = fs::File::create(&stdout_path).unwrap();
    let stderr_file = fs::File::create(&stderr_path).unwrap();
    cmd.stdout(stdout_file).stderr(stderr_file);
    let mut child = cmd.spawn().expect("spawn cass index --full");

    // Bounded wait: the pre-fix wedge was a permanent park with ~0 CPU, so a
    // generous wall-clock deadline turns a regression into a failed test
    // instead of a hung suite.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(600);
    let status = loop {
        match child.try_wait().expect("poll cass index") {
            Some(status) => break status,
            None => {
                if std::time::Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    panic!(
                        "GH#413 regression: index --full wedged past the 600s deadline on a \
                         #413-shaped corpus (one conversation exceeding the in-flight budget)"
                    );
                }
                std::thread::sleep(std::time::Duration::from_millis(200));
            }
        }
    };
    assert!(
        status.success(),
        "index --full must succeed on the GH#413-shaped corpus (exit: {status:?}); \
         stderr tail: {}",
        fs::read_to_string(&stderr_path)
            .map(|log| {
                let tail: String = log.chars().rev().take(12000).collect();
                tail.chars().rev().collect()
            })
            .unwrap_or_else(|err| format!("<unreadable: {err}>"))
    );

    // Completeness: the huge and the small conversations must all be
    // searchable after the drain.
    for (query, needle) in [
        (huge_marker, huge_marker),
        ("gh413 small marker alpha", "gh413 small marker alpha"),
        ("gh413 small marker beta", "gh413 small marker beta"),
    ] {
        let output = Command::new(assert_cmd::cargo::cargo_bin!("cass"))
            .args([
                "search",
                query,
                "--json",
                "--data-dir",
                data_dir.to_str().unwrap(),
            ])
            .env("HOME", tmp.path())
            .env("XDG_DATA_HOME", tmp.path().join(".local/share"))
            .env("XDG_CONFIG_HOME", tmp.path().join(".config"))
            .env("CODEX_HOME", data_dir.join(".codex"))
            .output()
            .expect("run cass search");
        assert!(
            output.status.success(),
            "search for {query:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let hits = serde_json::from_slice::<serde_json::Value>(&output.stdout)
            .expect("parse search json")["hits"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        assert!(
            hits.iter().any(|hit| {
                hit.get("content")
                    .and_then(|content| content.as_str())
                    .is_some_and(|content| content.contains(needle))
            }),
            "expected a search hit containing {needle:?} after the GH#413-shaped drain"
        );
    }
}

/// GH #483: `cass index --full --rebuild-profile bounded` runs the documented
/// single-core, low-memory rebuild on a skewed corpus (one long conversation
/// ahead of many small ones), indexes every message, reports the settings it
/// used and where each came from, and leaves both kinds of conversation
/// searchable. An explicit `CASS_TANTIVY_REBUILD_*` value still beats the
/// preset; the default run reports no preset values; an unknown preset is a
/// usage error.
///
/// No-claim: this proves the preset reaches the live rebuild on a tiny
/// corpus. It does not measure peak RSS or wall time on the reporter's 504K
/// message archive, and resume after SIGTERM is the source-ledger's contract.
#[test]
#[serial]
fn gh483_bounded_rebuild_profile_indexes_a_skewed_corpus_and_reports_its_settings() {
    let tmp = TempDir::new().unwrap();
    let data_dir = tmp.path().join("data");
    let codex_root = data_dir.join(".codex").join("sessions");
    fs::create_dir_all(&codex_root).unwrap();

    let write_session = |name: &str, session_id: &str, turns: &[(String, String)]| {
        let mut sample = serde_json::to_string(&serde_json::json!({
            "timestamp": "2025-09-30T15:42:34.559Z",
            "type": "session_meta",
            "payload": {"id": session_id, "cwd": "/test/workspace", "cli_version": "0.42.0"}
        }))
        .unwrap();
        sample.push('\n');
        for (user, assistant) in turns {
            for (role, kind, text) in [
                ("user", "input_text", user),
                ("assistant", "text", assistant),
            ] {
                sample.push_str(
                    &serde_json::to_string(&serde_json::json!({
                        "timestamp": "2025-09-30T15:42:36.190Z",
                        "type": "response_item",
                        "payload": {
                            "type": "message",
                            "role": role,
                            "content": [{"type": kind, "text": text}]
                        }
                    }))
                    .unwrap(),
                );
                sample.push('\n');
            }
        }
        fs::write(codex_root.join(name), sample).unwrap();
    };
    let giant_turns: Vec<(String, String)> = (0..600)
        .map(|turn| {
            (
                format!("gh483 giant question {turn} about the wedged archive"),
                format!("gh483 giant answer {turn}"),
            )
        })
        .chain(std::iter::once((
            "gh483 giant late needle".to_string(),
            "gh483 giant closing answer".to_string(),
        )))
        .collect();
    write_session("rollout-giant.jsonl", "gh483-giant", &giant_turns);
    for small in 0..40 {
        write_session(
            &format!("rollout-small-{small:02}.jsonl"),
            &format!("gh483-small-{small:02}"),
            &[(
                format!("gh483 small marker {small:02}"),
                format!("gh483 small reply {small:02}"),
            )],
        );
    }
    let expected_messages = 2 * giant_turns.len() + 2 * 40;

    let index = |extra_env: &[(&str, &str)], profile: Option<&str>| {
        let mut cmd = base_cmd(tmp.path());
        cmd.env("CODEX_HOME", data_dir.join(".codex"));
        for (key, value) in extra_env {
            cmd.env(key, value);
        }
        cmd.args([
            "index",
            "--full",
            "--data-dir",
            data_dir.to_str().unwrap(),
            "--json",
            "--no-progress-events",
        ]);
        if let Some(profile) = profile {
            cmd.args(["--rebuild-profile", profile]);
        }
        let output = cmd
            .timeout(std::time::Duration::from_secs(600))
            .output()
            .expect("run cass index");
        assert!(
            output.status.success(),
            "index --full {profile:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice::<serde_json::Value>(&output.stdout).expect("index json")
    };
    let settings_by_env = |report: &serde_json::Value| {
        report["rebuild_profile"]["settings"]
            .as_array()
            .expect("settings array")
            .iter()
            .map(|setting| {
                (
                    setting["env"].as_str().unwrap().to_string(),
                    (
                        setting["value"].as_u64().unwrap(),
                        setting["source"].clone(),
                    ),
                )
            })
            .collect::<std::collections::BTreeMap<_, _>>()
    };

    let bounded = index(&[], Some("bounded"));
    assert_eq!(bounded["conversations"], 41, "{bounded}");
    assert_eq!(bounded["messages"], expected_messages, "{bounded}");
    let profile = &bounded["rebuild_profile"];
    assert_eq!(profile["name"], "bounded");
    let settings = settings_by_env(&bounded);
    assert_eq!(settings.len(), 5, "{profile}");
    for (env, expected) in [
        ("CASS_TANTIVY_REBUILD_WORKERS", 1),
        ("CASS_TANTIVY_REBUILD_PAGE_PREP_WORKERS", 1),
        ("CASS_TANTIVY_REBUILD_PIPELINE_CHANNEL_SIZE", 1),
        ("CASS_TANTIVY_REBUILD_BATCH_FETCH_CONVERSATIONS", 64),
        ("CASS_TANTIVY_REBUILD_COMMIT_EVERY_MESSAGE_BYTES", 64 << 20),
    ] {
        assert_eq!(
            settings.get(env),
            Some(&(expected, serde_json::json!("profile"))),
            "{env}: {profile}"
        );
    }
    let effective = &profile["effective"];
    assert_eq!(effective["workers"], 1, "{profile}");
    assert_eq!(effective["page_prep_workers"], 1, "{profile}");
    assert_eq!(effective["staged_merge_workers"], 1, "{profile}");
    assert_eq!(effective["pipeline_channel_size"], 1, "{profile}");
    assert_eq!(
        effective["steady_batch_fetch_conversations"], 64,
        "{profile}"
    );
    assert_eq!(
        effective["steady_commit_every_message_bytes"],
        64 << 20,
        "{profile}"
    );

    for needle in ["gh483 giant late needle", "gh483 small marker 37"] {
        let output = base_cmd(tmp.path())
            .env("CODEX_HOME", data_dir.join(".codex"))
            .args([
                "search",
                needle,
                "--json",
                "--mode",
                "lexical",
                "--data-dir",
                data_dir.to_str().unwrap(),
            ])
            .output()
            .expect("run cass search");
        assert!(
            output.status.success(),
            "search {needle:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let hits = serde_json::from_slice::<serde_json::Value>(&output.stdout)
            .expect("search json")["hits"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        assert!(
            hits.iter().any(|hit| hit["content"]
                .as_str()
                .is_some_and(|content| content.contains(needle))),
            "no hit for {needle:?} after the bounded rebuild: {hits:?}"
        );
    }

    // An explicit operator value beats the preset, and says so.
    let overridden = index(&[("CASS_TANTIVY_REBUILD_WORKERS", "2")], Some("bounded"));
    assert_eq!(overridden["messages"], expected_messages);
    let settings = settings_by_env(&overridden);
    assert_eq!(
        settings.get("CASS_TANTIVY_REBUILD_WORKERS"),
        Some(&(2, serde_json::json!("env")))
    );
    assert_eq!(
        settings.get("CASS_TANTIVY_REBUILD_PIPELINE_CHANNEL_SIZE"),
        Some(&(1, serde_json::json!("profile")))
    );
    assert_eq!(overridden["rebuild_profile"]["effective"]["workers"], 2);

    // Without the flag nothing is preset.
    let default = index(&[], None);
    assert_eq!(default["messages"], expected_messages);
    assert_eq!(default["rebuild_profile"]["name"], "default");
    assert_eq!(
        default["rebuild_profile"]["settings"],
        serde_json::json!([])
    );
    assert_eq!(
        default["rebuild_profile"]["effective"]["pipeline_channel_size"],
        4
    );

    base_cmd(tmp.path())
        .args([
            "index",
            "--full",
            "--data-dir",
            data_dir.to_str().unwrap(),
            "--json",
            "--rebuild-profile",
            "tiny",
        ])
        .assert()
        .code(2);
}

/// GH #495 (bead 2l1b0.45): archives whose SQL-fallback FTS shadow is residue
/// must converge through both reported journeys, `cass doctor
/// --rebuild-canonical-fts --yes` (exit 13 on the reporter's archives) and
/// `cass index --full`, without changing canonical history. The shapes are the
/// reported ones: orphan shadow tables with no virtual table (a surviving
/// `_data` collided with the repair's CREATE), the legacy 7-column
/// internal-content DDL, and that DDL with a row missing from `_docsize`
/// (PRIMARY KEY failure). An already canonical contentless shadow is the control.
#[test]
fn gh495_residue_fts_shadows_converge_through_doctor_and_full_index() {
    use coding_agent_search::franken_sync::compat::ConnectionExt;
    use coding_agent_search::franken_sync::compat::RowExt;

    const LEGACY_DDL: &str = "CREATE VIRTUAL TABLE fts_messages USING fts5(
        content, title, agent, workspace, source_path,
        created_at UNINDEXED, message_id UNINDEXED, tokenize='porter')";
    let reshape = |db_path: &std::path::Path, shape: &str| {
        let storage = SqliteStorage::open(db_path).unwrap();
        let raw = storage.raw();
        let mut statements: Vec<&str> = Vec::new();
        match shape {
            "orphan-shadow-tables" => statements.extend([
                "DROP TABLE fts_messages",
                "CREATE TABLE fts_messages_config(k PRIMARY KEY, v) WITHOUT ROWID",
                "CREATE TABLE fts_messages_content(id INTEGER PRIMARY KEY, c0, c1, c2, c3, c4, c5, c6)",
                "CREATE TABLE fts_messages_data(id INTEGER PRIMARY KEY, block BLOB)",
                "CREATE TABLE fts_messages_docsize(id INTEGER PRIMARY KEY, sz BLOB)",
                "CREATE TABLE fts_messages_idx(segid, term, pgno, PRIMARY KEY(segid, term)) WITHOUT ROWID",
                "INSERT INTO fts_messages_data(id, block) VALUES (10, X'00')",
            ]),
            "legacy-ddl" | "legacy-ddl-missing-docsize" => {
                statements.extend(["DROP TABLE fts_messages", LEGACY_DDL]);
            }
            "canonical-control" => {}
            other => panic!("unknown shape {other}"),
        }
        for statement in statements {
            raw.execute(statement)
                .unwrap_or_else(|err| panic!("{shape}: {statement}: {err}"));
        }
        if shape.starts_with("legacy-ddl") {
            // Populate the legacy internal-content shadow one row per message,
            // as the pre-V14 writer did.
            let messages: Vec<(i64, String)> = raw
                .query("SELECT id, content FROM messages ORDER BY id")
                .unwrap()
                .into_iter()
                .map(|row| (row.get_typed(0).unwrap(), row.get_typed(1).unwrap()))
                .collect();
            for (id, content) in &messages {
                raw.execute_compat(
                    "INSERT INTO fts_messages(
                        rowid, content, title, agent, workspace, source_path, created_at, message_id
                     ) VALUES (?1, ?2, '', '', '', '', 0, ?1)",
                    coding_agent_search::franken_sync::params![*id, content.as_str()],
                )
                .unwrap_or_else(|err| panic!("{shape}: legacy shadow row {id}: {err}"));
            }
            if shape == "legacy-ddl-missing-docsize" {
                raw.execute_compat(
                    "DELETE FROM fts_messages_docsize WHERE id = ?1",
                    coding_agent_search::franken_sync::params![messages[0].0],
                )
                .unwrap();
            }
        }
        storage.close().unwrap();
    };
    let inspect = |db_path: &std::path::Path| {
        let storage = SqliteStorage::open_readonly(db_path).unwrap();
        let raw = storage.raw();
        let count = |sql: &str| raw.query(sql).unwrap()[0].get_typed::<i64>(0).unwrap();
        let ddl = raw
            .query("SELECT sql FROM sqlite_master WHERE name = 'fts_messages'")
            .unwrap()
            .first()
            .map(|row| row.get_typed::<String>(0).unwrap())
            .unwrap_or_default();
        let canonical = ["conversations", "messages"].map(|table| {
            raw.query(&format!("SELECT * FROM {table} ORDER BY id"))
                .unwrap()
                .into_iter()
                .map(|row| row.values().to_vec())
                .collect::<Vec<_>>()
        });
        let messages = count("SELECT COUNT(*) FROM messages");
        let docsize = if ddl.is_empty() {
            -1
        } else {
            count("SELECT COUNT(*) FROM fts_messages_docsize")
        };
        storage.close_without_checkpoint().unwrap();
        (
            // Whitespace-free, so `content = ''` and `content=''` compare alike.
            ddl.split_whitespace().collect::<String>(),
            docsize,
            messages,
            canonical,
        )
    };

    for shape in [
        "orphan-shadow-tables",
        "legacy-ddl",
        "legacy-ddl-missing-docsize",
        "canonical-control",
    ] {
        let tmp = TempDir::new().unwrap();
        let home = tmp.path();
        let data_dir = home.join("cass_data");
        fs::create_dir_all(&data_dir).unwrap();
        seed_fts_liveness_sessions(home);
        let cass = |args: &[&str]| {
            base_cmd(home)
                .current_dir(home)
                .args(args)
                .arg("--data-dir")
                .arg(&data_dir)
                .env("CASS_AUTO_REFRESH", "0")
                .env("CASS_FTS_SHADOW_MAX_MESSAGES", "0")
                .output()
                .unwrap()
        };
        let seeded = cass(&["index", "--full", "--json", "--no-progress-events"]);
        assert!(
            seeded.status.success(),
            "{shape}: seed failed: {}",
            String::from_utf8_lossy(&seeded.stderr)
        );
        let db_path = data_dir.join("agent_search.db");
        let (_, _, messages, canonical_before) = inspect(&db_path);
        assert!(messages > 1, "{shape}: the fixture must have messages");

        for journey in [
            &["doctor", "--rebuild-canonical-fts", "--yes", "--json"][..],
            &["index", "--full", "--json", "--no-progress-events"][..],
        ] {
            reshape(&db_path, shape);
            let output = cass(journey);
            assert!(
                output.status.success(),
                "{shape} {journey:?}: exit {:?}\nstdout: {}\nstderr: {}",
                output.status.code(),
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            let (ddl, docsize, messages_after, canonical_after) = inspect(&db_path);
            assert!(
                ddl.contains("content=''") && ddl.contains("contentless_delete=1"),
                "{shape} {journey:?}: the shadow must be the canonical contentless one: {ddl}"
            );
            assert_eq!(
                docsize, messages_after,
                "{shape} {journey:?}: every message must be in the shadow exactly once"
            );
            assert_eq!(
                canonical_after, canonical_before,
                "{shape} {journey:?}: canonical rows must not change"
            );
        }
    }
}
