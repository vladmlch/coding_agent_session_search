use super::*;

/// GH #497 follow-up (reporter validation on 2026-09-23): an archive whose
/// corpus is over `CASS_FTS_SHADOW_MAX_MESSAGES` and that still carries the
/// `content=''`-only `fts_messages` registration must settle through
/// `cass doctor --rebuild-canonical-fts`:
///
/// - the apply that retires the residue exits 0 and says so
///   (`repair_kind = retired_not_viable`), instead of the exit 13 storage
///   error that is indistinguishable from a failed repair;
/// - once retired, the dry-run plans nothing and does not claim a mutation,
///   and a repeat apply changes nothing;
/// - the durable marker describes a settled state, not a pending action;
/// - raising the bound recreates the canonical shadow from canonical rows.
#[test]
fn gh497_oversized_residue_retires_successfully_and_settles() {
    use coding_agent_search::franken_sync::compat::ConnectionExt;
    use coding_agent_search::franken_sync::compat::RowExt;

    // The registration the reporter's archive carried (cass before 2026-08-04).
    const CONTENT_ONLY_DDL: &str = "CREATE VIRTUAL TABLE IF NOT EXISTS fts_messages USING fts5(\
        content, title, agent, workspace, source_path, created_at UNINDEXED, \
        content = '', tokenize = 'porter')";

    let tmp = TempDir::new().unwrap();
    let home = tmp.path();
    let data_dir = home.join("cass_data");
    fs::create_dir_all(&data_dir).unwrap();
    seed_fts_liveness_sessions(home);
    let cass = |args: &[&str], bound: &str| {
        base_cmd(home)
            .current_dir(home)
            .args(args)
            .arg("--data-dir")
            .arg(&data_dir)
            .env("CASS_AUTO_REFRESH", "0")
            .env("CASS_FTS_SHADOW_MAX_MESSAGES", bound)
            .output()
            .unwrap()
    };
    let describe = |output: &std::process::Output| {
        format!(
            "exit {:?}\nstdout: {}\nstderr: {}",
            output.status.code(),
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
    };
    let json = |output: &std::process::Output| -> serde_json::Value {
        serde_json::from_slice(&output.stdout).unwrap_or_else(|err| {
            panic!(
                "stdout is not one JSON document ({err}): {}",
                describe(output)
            )
        })
    };

    let seeded = cass(&["index", "--full", "--json", "--no-progress-events"], "0");
    assert!(seeded.status.success(), "seed: {}", describe(&seeded));
    let db_path = data_dir.join("agent_search.db");

    // Replace the canonical shadow with the legacy content=''-only one and
    // populate it through the virtual table, one row per message.
    {
        let storage = SqliteStorage::open(&db_path).unwrap();
        let raw = storage.raw();
        raw.execute("DROP TABLE fts_messages").unwrap();
        raw.execute(CONTENT_ONLY_DDL).unwrap();
        let messages: Vec<(i64, String)> = raw
            .query("SELECT id, content FROM messages ORDER BY id")
            .unwrap()
            .into_iter()
            .map(|row| (row.get_typed(0).unwrap(), row.get_typed(1).unwrap()))
            .collect();
        for (id, content) in &messages {
            raw.execute_compat(
                "INSERT INTO fts_messages(
                    rowid, content, title, agent, workspace, source_path, created_at
                 ) VALUES (?1, ?2, '', '', '', '', 0)",
                coding_agent_search::franken_sync::params![*id, content.as_str()],
            )
            .unwrap_or_else(|err| panic!("legacy shadow row {id}: {err}"));
        }
        storage.close().unwrap();
    }

    // Everything a retirement or a repeat apply could touch.
    let snapshot = || {
        let storage = SqliteStorage::open_readonly(&db_path).unwrap();
        let raw = storage.raw();
        let fts_objects: Vec<String> = raw
            .query("SELECT name FROM sqlite_master WHERE name LIKE 'fts_messages%' ORDER BY name")
            .unwrap()
            .into_iter()
            .map(|row| row.get_typed(0).unwrap())
            .collect();
        let markers: Vec<(String, String)> = raw
            .query(
                "SELECT key, value FROM meta
                 WHERE key IN ('fts_shadow_not_viable', 'fts_fallback_repair_pending')
                 ORDER BY key",
            )
            .unwrap()
            .into_iter()
            .map(|row| (row.get_typed(0).unwrap(), row.get_typed(1).unwrap()))
            .collect();
        let canonical = ["conversations", "messages"].map(|table| {
            raw.query(&format!("SELECT * FROM {table} ORDER BY id"))
                .unwrap()
                .into_iter()
                .map(|row| row.values().to_vec())
                .collect::<Vec<_>>()
        });
        storage.close_without_checkpoint().unwrap();
        (fts_objects, markers, canonical)
    };
    let (objects_before, _, canonical_before) = snapshot();
    assert!(
        objects_before.iter().any(|name| name == "fts_messages"),
        "fixture must carry the legacy registration: {objects_before:?}"
    );
    let message_count = canonical_before[1].len();
    assert!(message_count > 1, "the fixture must have messages");
    // The corpus is over this bound, so the shadow is not viable.
    let bound = "1";

    let dry_run = cass(
        &["doctor", "--rebuild-canonical-fts", "--dry-run", "--json"],
        bound,
    );
    assert!(
        dry_run.status.success(),
        "first dry-run: {}",
        describe(&dry_run)
    );
    let dry_run = json(&dry_run);
    assert_eq!(dry_run["parity"]["status"], "residue", "{dry_run}");
    assert_eq!(
        dry_run["planned_action"], "drop_residue_and_mark_not_viable",
        "{dry_run}"
    );
    assert_eq!(dry_run["would_mutate"], true, "{dry_run}");

    let applied = cass(
        &["doctor", "--rebuild-canonical-fts", "--yes", "--json"],
        bound,
    );
    assert!(
        applied.status.success(),
        "retiring an oversized residue shadow is a completed repair: {}",
        describe(&applied)
    );
    let applied = json(&applied);
    assert_eq!(applied["repair_kind"], "retired_not_viable", "{applied}");
    assert_eq!(applied["shadow_retired"], true, "{applied}");
    assert_eq!(applied["shadow_mutated"], true, "{applied}");
    assert_eq!(applied["canonical_rows_modified"], false, "{applied}");
    assert_eq!(applied["parity_before"]["status"], "residue", "{applied}");
    assert_eq!(applied["parity_after"]["status"], "absent", "{applied}");
    let detail = applied["detail"].as_str().unwrap_or_default();
    assert!(
        detail.contains("fallback FTS shadow not viable on this engine")
            && detail.contains("settled state")
            && !detail.contains("once the corpus fits the bound"),
        "the retirement detail must read as terminal: {detail}"
    );

    let (objects_retired, markers_retired, canonical_retired) = snapshot();
    assert!(
        objects_retired.is_empty(),
        "every derived FTS object must be gone: {objects_retired:?}"
    );
    assert_eq!(
        markers_retired.len(),
        2,
        "both durable markers must be recorded: {markers_retired:?}"
    );
    assert_eq!(
        canonical_retired, canonical_before,
        "canonical rows must not change"
    );

    let settled_dry_run = cass(
        &["doctor", "--rebuild-canonical-fts", "--dry-run", "--json"],
        bound,
    );
    assert!(
        settled_dry_run.status.success(),
        "settled dry-run: {}",
        describe(&settled_dry_run)
    );
    let settled_dry_run = json(&settled_dry_run);
    assert_eq!(
        settled_dry_run["parity"]["status"], "absent",
        "{settled_dry_run}"
    );
    assert_eq!(
        settled_dry_run["planned_action"], "none_shadow_retired_not_viable",
        "{settled_dry_run}"
    );
    assert_eq!(settled_dry_run["would_mutate"], false, "{settled_dry_run}");
    assert_eq!(
        settled_dry_run["apply_command"],
        serde_json::Value::Null,
        "{settled_dry_run}"
    );

    let repeated = cass(
        &["doctor", "--rebuild-canonical-fts", "--yes", "--json"],
        bound,
    );
    assert!(
        repeated.status.success(),
        "repeat apply: {}",
        describe(&repeated)
    );
    let repeated = json(&repeated);
    assert_eq!(repeated["repair_kind"], "retired_not_viable", "{repeated}");
    assert_eq!(repeated["shadow_mutated"], false, "{repeated}");
    let (objects_repeated, markers_repeated, canonical_repeated) = snapshot();
    assert!(objects_repeated.is_empty(), "{objects_repeated:?}");
    assert_eq!(
        markers_repeated, markers_retired,
        "a repeat apply on a settled retirement must not rewrite its markers"
    );
    assert_eq!(canonical_repeated, canonical_before);

    // Retirement is not a dead end: once the bound admits the corpus, the
    // same command recreates the canonical contentless shadow.
    let unbounded = cass(
        &["doctor", "--rebuild-canonical-fts", "--yes", "--json"],
        "0",
    );
    assert!(
        unbounded.status.success(),
        "unbounded apply: {}",
        describe(&unbounded)
    );
    let unbounded = json(&unbounded);
    assert_eq!(
        unbounded["repair_kind"], "failure_atomic_recreate",
        "{unbounded}"
    );
    assert_eq!(
        unbounded["parity_after"]["status"], "healthy",
        "{unbounded}"
    );
    assert_eq!(
        unbounded["repair_pending_marker_cleared"], true,
        "{unbounded}"
    );
    let storage = SqliteStorage::open_readonly(&db_path).unwrap();
    let raw = storage.raw();
    let ddl: String = raw
        .query("SELECT sql FROM sqlite_master WHERE name = 'fts_messages'")
        .unwrap()[0]
        .get_typed(0)
        .unwrap();
    let ddl: String = ddl.split_whitespace().collect();
    assert!(
        ddl.contains("content=''") && ddl.contains("contentless_delete=1"),
        "the recreated shadow must be the canonical one: {ddl}"
    );
    let docsize: i64 = raw
        .query("SELECT COUNT(*) FROM fts_messages_docsize")
        .unwrap()[0]
        .get_typed(0)
        .unwrap();
    assert_eq!(usize::try_from(docsize).unwrap(), message_count);
    let not_viable_markers: i64 = raw
        .query("SELECT COUNT(*) FROM meta WHERE key = 'fts_shadow_not_viable'")
        .unwrap()[0]
        .get_typed(0)
        .unwrap();
    assert_eq!(
        not_viable_markers, 0,
        "a viable rebuild clears the retirement marker"
    );
    // The retirement also recorded the repair-pending marker that `cass
    // status` reports as `index.fallback_fts_repair.pending`; a verified
    // healthy rebuild must clear it too, or status keeps reporting a pending
    // repair for a shadow doctor just rebuilt.
    let pending_markers: i64 = raw
        .query("SELECT COUNT(*) FROM meta WHERE key = 'fts_fallback_repair_pending'")
        .unwrap()[0]
        .get_typed(0)
        .unwrap();
    assert_eq!(
        pending_markers, 0,
        "a verified healthy rebuild clears the repair-pending marker"
    );
    storage.close_without_checkpoint().unwrap();

    let status = cass(&["status", "--json"], "0");
    assert!(status.status.success(), "status: {}", describe(&status));
    let status = json(&status);
    assert!(
        status["index"].get("fallback_fts_repair").is_none(),
        "status must not report a pending FTS repair after doctor rebuilt the shadow: {status}"
    );
}

/// GH #413 follow-up (iify0): once this run's inline `fts_messages` shadow
/// writes exceed their budget the run skips the shadow and still completes:
/// the new sessions are searchable through the Quill index, the run exits 0,
/// and the reason is persisted where `status` (and doctor's snapshot) read
/// it. Plants a 1 s budget and a 1.5 s park inside the first flush, so the
/// first new conversation's flush trips the budget and the second one's is
/// skipped. (`--json` pins the stderr log filter, so the warn line is not an
/// observable here.) The negative control is a fresh archive indexed within
/// budget: no marker.
#[test]
fn gh413_inline_fts_shadow_writes_past_their_budget_suspend_and_the_run_still_completes() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path();
    let data_dir = home.join("cass_data");
    fs::create_dir_all(&data_dir).unwrap();
    seed_fts_liveness_sessions(home);
    let codex_root = home.join(".codex");

    let full = base_cmd(home)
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
        .output()
        .expect("seed the archive with a full index");
    assert!(
        full.status.success(),
        "seed full index failed: {}",
        String::from_utf8_lossy(&full.stderr)
    );

    make_codex_session(
        &codex_root,
        "2026/09/02",
        "rollout-liveness-gamma.jsonl",
        "fts liveness gamma budgetprobe",
    );
    make_codex_session(
        &codex_root,
        "2026/09/02",
        "rollout-liveness-delta.jsonl",
        "fts liveness delta budgetprobe",
    );
    let parked = base_cmd(home)
        .current_dir(home)
        .args(["index", "--json", "--no-progress-events", "--data-dir"])
        .arg(&data_dir)
        .env("CASS_AUTO_REFRESH", "0")
        .env("CASS_TEST_FTS_INLINE_FLUSH_PARK_MS", "1500")
        .env("CASS_FTS_INLINE_BUDGET_SECS", "1")
        .output()
        .expect("run an incremental index whose first shadow flush blows the budget");
    let stderr = String::from_utf8_lossy(&parked.stderr);
    let stdout = String::from_utf8_lossy(&parked.stdout);
    assert!(
        parked.status.success(),
        "a run whose shadow writes blew their budget must still complete; status={:?}\n\
         stdout={stdout}\nstderr={stderr}",
        parked.status
    );

    // Both new conversations landed: Quill (the lexical engine search uses)
    // finds them although the shadow skipped at least one of them.
    let search = base_cmd(home)
        .current_dir(home)
        .args(["search", "budgetprobe", "--json", "--data-dir"])
        .arg(&data_dir)
        .env("CASS_AUTO_REFRESH", "0")
        .output()
        .expect("search the sessions indexed by the suspended run");
    assert!(
        search.status.success(),
        "search failed: {}",
        String::from_utf8_lossy(&search.stderr)
    );
    let json: serde_json::Value =
        serde_json::from_slice(&search.stdout).expect("search --json output is JSON");
    // Each fixture session carries the probe word in two messages, so count
    // sessions (distinct source paths), not hits.
    let hits = json["hits"].as_array().expect("hits array");
    let sessions: std::collections::BTreeSet<&str> = hits
        .iter()
        .filter_map(|hit| hit["source_path"].as_str())
        .collect();
    assert_eq!(
        sessions.len(),
        2,
        "both sessions from the suspended run must be searchable through Quill: {json}"
    );

    // The reason is persisted where status (and doctor's snapshot) read it.
    let status = base_cmd(home)
        .current_dir(home)
        .args(["status", "--json", "--data-dir"])
        .arg(&data_dir)
        .env("CASS_AUTO_REFRESH", "0")
        .output()
        .expect("status after the suspended run");
    let status_json: serde_json::Value =
        serde_json::from_slice(&status.stdout).expect("status --json output is JSON");
    let pending = &status_json["index"]["fallback_fts_repair"];
    assert_eq!(
        pending["pending"],
        serde_json::json!(true),
        "status must carry the suspended-shadow marker: {status_json}"
    );
    assert!(
        pending["detail"].as_str().is_some_and(|detail| {
            detail.contains("shadow writes suspended") && detail.contains("1 s budget")
        }),
        "the persisted detail names the suspension and the budget: {pending}"
    );

    // Negative control: a fresh archive whose incremental run stays inside the
    // same 1 s budget (no park) carries no marker at all.
    let control_tmp = TempDir::new().unwrap();
    let control_home = control_tmp.path();
    let control_data_dir = control_home.join("cass_data");
    fs::create_dir_all(&control_data_dir).unwrap();
    seed_fts_liveness_sessions(control_home);
    let control_full = base_cmd(control_home)
        .current_dir(control_home)
        .args([
            "index",
            "--full",
            "--json",
            "--no-progress-events",
            "--data-dir",
        ])
        .arg(&control_data_dir)
        .env("CASS_AUTO_REFRESH", "0")
        .output()
        .expect("seed the control archive");
    assert!(
        control_full.status.success(),
        "control seed failed: {}",
        String::from_utf8_lossy(&control_full.stderr)
    );
    make_codex_session(
        &control_home.join(".codex"),
        "2026/09/02",
        "rollout-liveness-epsilon.jsonl",
        "fts liveness epsilon controlprobe",
    );
    let control = base_cmd(control_home)
        .current_dir(control_home)
        .args(["index", "--json", "--no-progress-events", "--data-dir"])
        .arg(&control_data_dir)
        .env("CASS_AUTO_REFRESH", "0")
        .env("CASS_FTS_INLINE_BUDGET_SECS", "1")
        .output()
        .expect("run an incremental index within budget");
    assert!(
        control.status.success(),
        "control run failed: {}",
        String::from_utf8_lossy(&control.stderr)
    );
    let control_status = base_cmd(control_home)
        .current_dir(control_home)
        .args(["status", "--json", "--data-dir"])
        .arg(&control_data_dir)
        .env("CASS_AUTO_REFRESH", "0")
        .output()
        .expect("status after the control run");
    let control_json: serde_json::Value =
        serde_json::from_slice(&control_status.stdout).expect("control status is JSON");
    assert!(
        control_json["index"].get("fallback_fts_repair").is_none(),
        "a run inside the budget must leave no marker: {control_json}"
    );
}

/// GH #413 follow-up (iify0): the paged post-publish shadow repair stops at
/// its per-page budget instead of wedging, the `index --full` run still exits
/// 0, and the reason is persisted where `status` reads it. The #439 PAGE_SLEEP
/// hook stands in for a slow engine page (3 s against a 1 s budget), so the
/// repair stops after its first page.
#[test]
fn gh413_paged_fts_shadow_repair_stops_at_its_page_budget_without_failing_the_run() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path();
    let data_dir = home.join("cass_data");
    fs::create_dir_all(&data_dir).unwrap();
    seed_fts_liveness_sessions(home);
    seed_db_without_fts_shadow(&data_dir);

    let started = std::time::Instant::now();
    // Not `fts_repair_liveness_index_cmd`: its 5 s / 20 s stall settings are
    // calibrated for the #439 tests and aborted this run's `preparing` phase
    // (exit 70) on a loaded debug worker before the repair began (verify35).
    // The stall watchdog is not under test here; the page budget is.
    let output = base_cmd(home)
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
        .env("CASS_FTS_REBUILD_BATCH_SIZE", "1")
        .env("CASS_TEST_FTS_REPAIR_PAGE_SLEEP_MS", "3000")
        .env("CASS_FTS_REPAIR_PAGE_BUDGET_SECS", "1")
        .output()
        .expect("run cass index --full with a repair page over its budget");
    let elapsed = started.elapsed();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "a repair page over its budget must not fail the run; status={:?} elapsed={elapsed:?}\n\
         stdout={stdout}\nstderr={stderr}",
        output.status
    );

    let status = base_cmd(home)
        .current_dir(home)
        .args(["status", "--json", "--data-dir"])
        .arg(&data_dir)
        .env("CASS_AUTO_REFRESH", "0")
        .output()
        .expect("status after the budget-stopped repair");
    let status_json: serde_json::Value =
        serde_json::from_slice(&status.stdout).expect("status --json output is JSON");
    let pending = &status_json["index"]["fallback_fts_repair"];
    assert_eq!(
        pending["pending"],
        serde_json::json!(true),
        "status must carry the stopped-repair marker: {status_json}\nstderr={stderr}"
    );
    assert!(
        pending["detail"]
            .as_str()
            .is_some_and(|detail| detail.contains("per-page budget")),
        "the persisted detail names the page budget: {pending}"
    );
}

/// GH #413 follow-up (iify0): with the shadow bound set below this fixture's
/// corpus, `index --full` refuses to (re)create the SQL-fallback shadow, says
/// so where `status` and `doctor` read it, and search still answers through
/// Quill. Raising the bound lets the next full run recreate it and clears the
/// marker.
#[test]
fn gh413_fts_shadow_over_its_corpus_bound_is_dropped_and_recreated_once_it_fits() {
    assert_gh413_fts_shadow_bound(false);
}

#[test]
fn gh413_legacy_readonly_resume_drops_oversized_shadow_before_opening_readers() {
    assert_gh413_fts_shadow_bound(true);
}

#[test]
fn gh439_slow_post_publish_fts_repair_is_not_aborted_while_it_heartbeats() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path();
    let data_dir = home.join("cass_data");
    fs::create_dir_all(&data_dir).unwrap();
    seed_fts_liveness_sessions(home);
    seed_db_without_fts_shadow(&data_dir);

    let started = std::time::Instant::now();
    // Discrimination: four pages at 12 s each = 48 s of repair work under a
    // 40 s abort window. With the per-page heartbeat every silent stretch is
    // 12 s (< 40 s) and the run survives; without it the 48 s stretch would
    // exceed the window and abort. The window is deliberately wider than the
    // parked variant's 20 s so a slow `preparing` phase on a loaded machine
    // (debug build) cannot trip the abort before the repair starts.
    let output = fts_repair_liveness_index_cmd(home, &data_dir)
        .env("CASS_TEST_FTS_REPAIR_PAGE_SLEEP_MS", "12000")
        .env("CASS_INDEX_STALL_DETECT_SECS", "10")
        .env("CASS_INDEX_STALL_ABORT_SECS", "40")
        .env("CASS_INDEX_FINALIZE_ABORT_SECS", "40")
        .output()
        .expect("run cass index --full with a slow FTS repair");
    let elapsed = started.elapsed();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "a slow-but-heartbeating post-publish FTS repair must not be aborted (GH #439); \
         status={:?} elapsed={elapsed:?}\nstdout={stdout}\nstderr={stderr}",
        output.status
    );
    assert!(
        elapsed >= std::time::Duration::from_secs(48),
        "the repair must actually have paged with the injected sleep (four messages, one \
         per page, 12 s each); elapsed={elapsed:?}\nstderr={stderr}"
    );
    // `index --json` interleaves single-line liveness events with the run's
    // pretty-printed summary, so the summary is the last JSON *document* on
    // stdout, not the last line.
    let mut documents =
        serde_json::Deserializer::from_str(&stdout).into_iter::<serde_json::Value>();
    let mut payload = None;
    while let Some(Ok(document)) = documents.next() {
        payload = Some(document);
    }
    let payload = payload.unwrap_or_else(|| {
        panic!("index --json wrote no JSON summary\nstdout={stdout}\nstderr={stderr}")
    });
    assert_eq!(payload["success"].as_bool(), Some(true), "{payload}");
    assert!(
        payload["messages"].as_i64().unwrap_or_default() >= 4,
        "both seeded sessions must be ingested: {payload}"
    );
}

/// GH #382 / #515: final checkpoint timeout must end the process that still
/// owns the writable operation. Returning success used to detach its thread
/// and release maintenance admission while that writer could continue. The
/// same 1 s budget now exits 70 with a checkpoint-timeout diagnostic; durable
/// messages remain intact and a separate unparked index can recover immediately.
/// This deliberately changes the old timeout-success contract. A successful
/// checkpoint still exits 0 and truncates the WAL as before.
#[test]
fn gh382_final_wal_checkpoint_is_bounded_and_leaves_the_wal_for_the_next_run() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path();
    let data_dir = home.join("cass_data");
    fs::create_dir_all(&data_dir).unwrap();
    seed_fts_liveness_sessions(home);
    let db_path = data_dir.join("agent_search.db");
    let wal_path = data_dir.join("agent_search.db-wal");

    let started = std::time::Instant::now();
    let output = base_cmd(home)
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
        .env("CASS_IGNORE_SOURCES_CONFIG", "1")
        // Discrimination by wall clock: a full run of this fixture takes up
        // to ~30 s on a loaded debug-build worker, so the park is 60 s
        // against a 1 s budget — a run that waited for the parked checkpoint
        // cannot finish under 60 s; a bounded one finishes in the base time
        // plus one second.
        .env("CASS_TEST_WAL_CHECKPOINT_PARK_MS", "60000")
        .env("CASS_INDEX_FINAL_WAL_CHECKPOINT_TIMEOUT_SECS", "1")
        .output()
        .expect("run cass index --full with a parked final checkpoint");
    let elapsed = started.elapsed();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        output.status.code(),
        Some(70),
        "a timed-out checkpoint must terminate its writer before releasing admission; \
         status={:?}\nstdout={stdout}\nstderr={stderr}",
        output.status
    );
    let timeout = stderr
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line.trim()).ok())
        .find(|value| value["kind"] == "wal-checkpoint-timeout")
        .unwrap_or_else(|| panic!("no checkpoint-timeout envelope on stderr:\n{stderr}"));
    assert_eq!(timeout["success"], false, "{timeout}");
    assert_eq!(timeout["code"], 70, "{timeout}");
    assert_eq!(timeout["retryable"], true, "{timeout}");
    assert_eq!(timeout["context"], "index run", "{timeout}");
    assert_eq!(timeout["deadline_ms"], 1_000, "{timeout}");
    let status = base_cmd(home)
        .current_dir(home)
        .args(["status", "--json", "--data-dir"])
        .arg(&data_dir)
        .env("CASS_AUTO_REFRESH", "0")
        .env("CASS_IGNORE_SOURCES_CONFIG", "1")
        .output()
        .expect("run cass status after the reaped checkpoint");
    let status: serde_json::Value = serde_json::from_slice(&status.stdout).unwrap_or_else(|err| {
        panic!(
            "status --json must print JSON ({err}); stdout={} stderr={}",
            String::from_utf8_lossy(&status.stdout),
            String::from_utf8_lossy(&status.stderr)
        )
    });
    assert_eq!(
        status["rebuild"]["active"], false,
        "a reaped checkpoint owner must not retain active indexing admission: {status}"
    );
    let archive_contents = || {
        use coding_agent_search::franken_sync::compat::{
            ConnectionExt, OpenFlags, RowExt, open_with_flags,
        };

        let connection =
            open_with_flags(db_path.to_string_lossy(), OpenFlags::SQLITE_OPEN_READ_ONLY)
                .expect("strictly read the durable archive after checkpoint process exit");
        let messages = connection
            .query_map_collect(
                "SELECT content FROM messages ORDER BY content",
                &[],
                |row| row.get_typed::<String>(0),
            )
            .expect("canonical messages");
        for row in connection.query("PRAGMA integrity_check").unwrap() {
            assert_eq!(row.get_typed::<String>(0).unwrap(), "ok");
        }
        assert!(
            connection
                .query("PRAGMA foreign_key_check")
                .unwrap()
                .is_empty()
        );
        connection.close_without_checkpoint().unwrap();
        messages
    };
    let expected_messages = [
        "fts liveness alpha",
        "fts liveness alpha_response",
        "fts liveness beta",
        "fts liveness beta_response",
    ];
    assert_eq!(archive_contents(), expected_messages);
    let parked_elapsed = elapsed;
    // A WAL that still carries frames is larger than its 32-byte header; a
    // truncated one (SQLite keeps the header on TRUNCATE) is exactly 32.
    const WAL_HEADER_BYTES: u64 = 32;
    let wal_bytes_after_parked_run = fs::metadata(&wal_path).map(|meta| meta.len()).unwrap_or(0);
    assert!(
        wal_bytes_after_parked_run > WAL_HEADER_BYTES,
        "the interrupted checkpoint must leave the WAL frames for the next opener; \
         wal_bytes={wal_bytes_after_parked_run}\nstderr={stderr}"
    );

    let started = std::time::Instant::now();
    let output = base_cmd(home)
        .current_dir(home)
        .args(["index", "--json", "--no-progress-events", "--data-dir"])
        .arg(&data_dir)
        .env("CASS_AUTO_REFRESH", "0")
        .env("CASS_IGNORE_SOURCES_CONFIG", "1")
        .output()
        .expect("run a plain cass index without the park");
    let plain_elapsed = started.elapsed();
    assert!(
        output.status.success(),
        "the next plain run must succeed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(archive_contents(), expected_messages);
    assert!(
        fs::read(data_dir.join("index-run.lock"))
            .unwrap()
            .is_empty()
    );
    // The bound, measured against the same worker's load: a run that waited
    // for the 60 s park would take at least the plain run plus 60 s; a
    // bounded one takes the plain run plus about a second (the budget) plus
    // the full run's own base cost, which reached 38 s over the plain
    // incremental run with two parking siblings on a loaded debug worker
    // (verify35). 50 s keeps the discrimination: the parked path is at least
    // 60 s over the base.
    assert!(
        parked_elapsed < plain_elapsed + std::time::Duration::from_secs(50),
        "the parked run must return once the 1 s checkpoint budget passes, not wait for \
         the 60 s park; parked={parked_elapsed:?} plain={plain_elapsed:?}\nstderr={stderr}"
    );
    let wal_bytes_after_plain_run = fs::metadata(&wal_path).map(|meta| meta.len()).unwrap_or(0);
    assert!(
        wal_bytes_after_plain_run <= WAL_HEADER_BYTES
            && wal_bytes_after_plain_run < wal_bytes_after_parked_run,
        "the next unparked run must truncate the WAL the bounded run left behind \
         (header only, at most {WAL_HEADER_BYTES} bytes); before={wal_bytes_after_parked_run} \
         after={wal_bytes_after_plain_run}"
    );
}

#[test]
fn gh439_parked_post_publish_fts_repair_still_aborts_with_the_index_stalled_envelope() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path();
    let data_dir = home.join("cass_data");
    fs::create_dir_all(&data_dir).unwrap();
    seed_fts_liveness_sessions(home);
    seed_db_without_fts_shadow(&data_dir);

    let output = fts_repair_liveness_index_cmd(home, &data_dir)
        .env("CASS_TEST_FTS_REPAIR_PARK_MS", "40000")
        .output()
        .expect("run cass index --full with a parked FTS repair");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        output.status.code(),
        Some(70),
        "a repair that parks without heartbeating is a wedge and must still abort; \
         status={:?}\nstdout={stdout}\nstderr={stderr}",
        output.status
    );
    let envelope = stderr
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line.trim()).ok())
        .find(|value| value["kind"].as_str() == Some("index-stalled"))
        .unwrap_or_else(|| panic!("no index-stalled envelope on stderr:\n{stderr}"));
    assert_eq!(envelope["success"].as_bool(), Some(false));
    assert_eq!(envelope["code"].as_i64(), Some(70));
    assert_eq!(envelope["retryable"].as_bool(), Some(true));
    assert!(
        envelope["stall_elapsed_ms"]
            .as_u64()
            .is_some_and(|ms| ms >= 20_000),
        "{envelope}"
    );
    assert!(envelope["phase"].is_string(), "{envelope}");
    assert!(
        envelope["hint"]
            .as_str()
            .is_some_and(|hint| !hint.is_empty()),
        "{envelope}"
    );
}

/// GH #440 / WS-B.3: a `--force-rebuild` interrupted after a staged engine
/// commit but before the checkpoint write leaves the staging MANIFEST ahead
/// of `.lexical-rebuild-state.json`. v0.7.1 then re-inserted already-live
/// identities on the next plain `cass index`, the engine refused the
/// duplicates, and the run exited 9. The resume path now reconciles the gap
/// through identity-idempotent upserts.
///
/// - Precondition, proven not assumed: the kill hook records the gap it
///   opened (`committed_indexed_docs > checkpoint_indexed_docs`) and the test
///   asserts it before killing, so a green run cannot come from an interrupt
///   that happened to land outside the window.
/// - Positive observable: the next plain `cass index` exits 0 and a lexical
///   search finds every seeded session exactly once (no duplicate identities,
///   nothing lost).
///
/// No-claim: this is a six-session fixture, not the reporter's archive; it
/// proves the resume contract, not its scale.
#[test]
fn gh440_plain_index_resumes_a_force_rebuild_killed_between_commit_and_checkpoint() {
    use std::io::Write;
    use std::process::{Command as StdCommand, Stdio};

    let tmp = TempDir::new().unwrap();
    let home = tmp.path();
    let data_dir = home.join("cass_data");
    fs::create_dir_all(&data_dir).unwrap();
    let codex_root = home.join(".codex");
    let sessions = 6_usize;
    for n in 0..sessions {
        let source = make_codex_session(
            &codex_root,
            "2026/09/02",
            &format!("rollout-resume-{n}.jsonl"),
            &format!("resumeprobe session {n}"),
        );
        // Canonical history also contains acknowledgements omitted from the
        // lexical index. Resume must not substitute indexed-doc counts for
        // these canonical rows (the September 4 GH #440 follow-up).
        let acknowledgement = serde_json::json!({
            "timestamp": "2026-09-02T12:00:00Z",
            "type": "response_item",
            "payload": {"type":"message", "role":"assistant",
                "content":[{"type":"output_text", "text":"OK"}]}
        });
        writeln!(
            OpenOptions::new().append(true).open(source).unwrap(),
            "{acknowledgement}"
        )
        .unwrap();
    }

    // A live generation first, so the force-rebuild builds into staging.
    let initial = base_cmd(home)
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
        .output()
        .expect("initial full index");
    assert!(
        initial.status.success(),
        "initial index failed: stdout={} stderr={}",
        String::from_utf8_lossy(&initial.stdout),
        String::from_utf8_lossy(&initial.stderr)
    );
    let checkpoint_path = coding_agent_search::search::tantivy::expected_index_dir(&data_dir)
        .join(".lexical-rebuild-state.json");
    let initial_checkpoint: serde_json::Value =
        serde_json::from_slice(&fs::read(&checkpoint_path).unwrap()).unwrap();
    let initial_indexed_docs = initial_checkpoint["indexed_docs"].as_u64().unwrap();
    let initial_region_docs = initial_checkpoint["indexed_region_docs"].as_u64().unwrap();
    let initial_live_bound = {
        let storage = SqliteStorage::open_readonly(&data_dir.join("agent_search.db")).unwrap();
        let bound = coding_agent_search::viewer_extensions::search_regions::live_region_doc_bound(
            storage.raw(),
        )
        .unwrap();
        storage.close_without_checkpoint().unwrap();
        bound
    };
    let expected_indexed_messages = (sessions * 2) as u64;
    assert_eq!(
        initial_region_docs, initial_live_bound,
        "checkpoint region docs must match live_region_doc_bound: {initial_checkpoint}"
    );
    assert_eq!(
        initial_indexed_docs.saturating_sub(initial_live_bound),
        expected_indexed_messages,
        "canonical lexical share must match non-noise messages: {initial_checkpoint}"
    );
    assert_eq!(
        initial_indexed_docs,
        expected_indexed_messages + initial_region_docs,
        "indexed_docs must equal indexed messages plus expected region docs: {initial_checkpoint}"
    );
    assert!(
        initial_checkpoint["db"]["total_messages"].as_u64().unwrap()
            > initial_indexed_docs.saturating_sub(initial_live_bound),
        "fixture must contain canonical messages excluded from lexical search: {initial_checkpoint}"
    );

    // Force-rebuild with one commit per conversation and park after the
    // second commit, inside the commit-to-checkpoint window.
    let sentinel = data_dir.join("gh440-kill-sentinel.json");
    let mut child = StdCommand::new(assert_cmd::cargo::cargo_bin!("cass"))
        .current_dir(home)
        .args([
            "index",
            "--full",
            "--force-rebuild",
            "--json",
            "--no-progress-events",
            "--data-dir",
        ])
        .arg(&data_dir)
        .env("CASS_AUTO_REFRESH", "0")
        .env("HOME", home)
        .env("XDG_DATA_HOME", home.join(".local/share"))
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("CODEX_HOME", &codex_root)
        .env(
            "CASS_TEST_LEXICAL_REBUILD_KILL_AFTER_COMMIT_SENTINEL",
            &sentinel,
        )
        .env("CASS_TEST_LEXICAL_REBUILD_KILL_AFTER_COMMITS", "2")
        .env(
            "CASS_TEST_LEXICAL_REBUILD_KILL_AFTER_COMMIT_SLEEP_MS",
            "60000",
        )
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
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn force-rebuild");

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(45);
    let payload: serde_json::Value = loop {
        if let Ok(raw) = fs::read(&sentinel)
            && let Ok(value) = serde_json::from_slice::<serde_json::Value>(&raw)
        {
            break value;
        }
        if let Ok(Some(status)) = child.try_wait() {
            panic!("force-rebuild exited ({status:?}) before reaching the kill window");
        }
        assert!(
            std::time::Instant::now() < deadline,
            "force-rebuild never reached the second staged commit"
        );
        std::thread::sleep(std::time::Duration::from_millis(100));
    };
    let checkpoint_docs = payload["checkpoint_indexed_docs"].as_u64().unwrap_or(0);
    let committed_docs = payload["committed_indexed_docs"].as_u64().unwrap_or(0);
    assert!(
        committed_docs > checkpoint_docs,
        "the kill window must have the authority ahead of the checkpoint: {payload}"
    );
    // 7qirz: mid-rebuild, the lock names the rebuild, not the last preflight
    // step (which is what #483/#497 operators saw for a whole 42-minute pass).
    // Windows refuses reads of a byte range another process holds locked
    // (os error 33), so cass mirrors the lock's metadata into
    // index-run.lock.meta and reads that on a lock conflict
    // (asset_state::index_run_lock_metadata_sidecar_path). Do the same.
    let lock = fs::read_to_string(data_dir.join("index-run.lock"))
        .or_else(|_| fs::read_to_string(data_dir.join("index-run.lock.meta")))
        .expect("index-run.lock (or its metadata sidecar) while the rebuild is parked");
    assert!(
        lock.lines().any(|line| line == "phase=lexical:rebuild"),
        "the lock must name the active rebuild: {lock}"
    );
    child.kill().expect("kill parked force-rebuild");
    let _ = child.wait();

    // The next plain index must resume through the gap, not exit 9.
    let resumed = base_cmd(home)
        .current_dir(home)
        .args(["index", "--json", "--no-progress-events", "--data-dir"])
        .arg(&data_dir)
        .env("CASS_AUTO_REFRESH", "0")
        .output()
        .expect("plain index after kill");
    let stdout = String::from_utf8_lossy(&resumed.stdout);
    let stderr = String::from_utf8_lossy(&resumed.stderr);
    assert_eq!(
        resumed.status.code(),
        Some(0),
        "plain index after an interrupted force-rebuild must exit 0 (GH #440); \
         stdout={stdout}\nstderr={stderr}"
    );

    // Search can heal a stale checkpoint. Check resume and the unchanged
    // incremental pass first, so that repair cannot hide incomplete work.
    for round in 0..2 {
        let checkpoint: serde_json::Value =
            serde_json::from_slice(&fs::read(&checkpoint_path).unwrap()).unwrap();
        assert_eq!(checkpoint["completed"], true, "{checkpoint}");
        assert_eq!(
            checkpoint["db"], initial_checkpoint["db"],
            "resume must replace its pending fingerprint and retain canonical counts: {checkpoint}"
        );
        let status = base_cmd(home)
            .current_dir(home)
            .args([
                "status",
                "--json",
                "--stale-threshold",
                "3600",
                "--data-dir",
            ])
            .arg(&data_dir)
            .output()
            .expect("status after resume");
        let status: serde_json::Value = serde_json::from_slice(&status.stdout).unwrap();
        assert_eq!(status["healthy"], true, "{status}");
        assert_eq!(status["index"]["status"], "ready", "{status}");
        if round == 0 {
            base_cmd(home)
                .current_dir(home)
                .args(["index", "--json", "--no-progress-events", "--data-dir"])
                .arg(&data_dir)
                .env("CASS_AUTO_REFRESH", "0")
                .assert()
                .success();
        }
    }

    let search = base_cmd(home)
        .current_dir(home)
        .args([
            "search",
            "resumeprobe",
            "--json",
            "--limit",
            "50",
            "--mode",
            "lexical",
        ])
        .args(["--color=never", "--data-dir"])
        .arg(&data_dir)
        .env("CASS_AUTO_REFRESH", "0")
        .output()
        .expect("search after resume");
    let search_json: serde_json::Value =
        serde_json::from_slice(&search.stdout).unwrap_or_else(|err| {
            panic!(
                "search json: {err}\nstdout={}\nstderr={}",
                String::from_utf8_lossy(&search.stdout),
                String::from_utf8_lossy(&search.stderr)
            )
        });
    let hits = search_json["hits"].as_array().expect("hits array");
    // Each hit is one message; every session has two messages carrying the
    // probe word. Identity = (source_path, line_number): a duplicate identity
    // surviving the resume shows up as the same pair twice.
    let mut identities: Vec<(String, i64)> = hits
        .iter()
        .map(|hit| {
            (
                hit["source_path"].as_str().unwrap_or_default().to_string(),
                hit["line_number"].as_i64().unwrap_or_default(),
            )
        })
        .collect();
    let total_hits = identities.len();
    identities.sort();
    identities.dedup();
    assert_eq!(
        identities.len(),
        total_hits,
        "no duplicate identities may survive the resume: {search_json}"
    );
    let mut sources: Vec<&str> = identities.iter().map(|(path, _)| path.as_str()).collect();
    sources.dedup();
    assert_eq!(
        sources.len(),
        sessions,
        "every seeded session must be found after resume: {search_json}"
    );
}

/// GH #441 / WS-B.1b: an archive that fragmented under v0.7.1 (one Quill
/// segment per session, hundreds of them) is repaired by an ordinary
/// `cass index`, and the observation surfaces tell the operator before and
/// after. The fragmented state is built deliberately with the
/// `CASS_TEST_SKIP_POST_RUN_LEXICAL_MAINTENANCE` hook (a full rebuild that
/// commits per conversation and skips the final merge), which is exactly the
/// on-disk shape of the reporter's and the owner's archives.
///
/// - Planted state, asserted not assumed: after the fragmenting build,
///   `status --json` reports `index.segment_files` above the pressure bound
///   and `doctor --json` reports `index_segments` as a warning that names
///   the incremental `cass index` remedy (#453: not the full rebuild the
///   fragmented footprint may block).
/// - Positive observable: after one more session is ingested by a plain
///   `cass index` (no flags, no hook), the post-run maintenance folds the
///   generation below the bound, doctor's `index_segments` passes, and a
///   lexical search finds every session.
///
/// No-claim: the query-fuel exhaustion the reporter hit needs an archive far
/// larger than this fixture; this proves consolidation and its reporting.
#[test]
fn gh441_plain_index_consolidates_a_fragmented_generation_and_doctor_reports_it() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path();
    let data_dir = home.join("cass_data");
    fs::create_dir_all(&data_dir).unwrap();
    let codex_root = home.join(".codex");
    let fragmented_sessions = 40_usize;
    for n in 0..fragmented_sessions {
        make_codex_session(
            &codex_root,
            "2026/09/02",
            &format!("rollout-frag-{n}.jsonl"),
            &format!("fragmentprobe session {n}"),
        );
    }

    let status_segment_files = |data_dir: &std::path::Path| -> u64 {
        let out = base_cmd(home)
            .current_dir(home)
            .args(["status", "--json", "--data-dir"])
            .arg(data_dir)
            .env("CASS_AUTO_REFRESH", "0")
            .output()
            .expect("cass status --json");
        let payload: serde_json::Value =
            serde_json::from_slice(&out.stdout).unwrap_or_else(|err| {
                panic!(
                    "status json: {err}\nstdout={}\nstderr={}",
                    String::from_utf8_lossy(&out.stdout),
                    String::from_utf8_lossy(&out.stderr)
                )
            });
        payload["index"]["segment_files"]
            .as_u64()
            .unwrap_or_else(|| panic!("index.segment_files must be an integer: {payload}"))
    };
    let doctor_index_segments = |data_dir: &std::path::Path| -> serde_json::Value {
        let out = base_cmd(home)
            .current_dir(home)
            .args(["doctor", "--json", "--data-dir"])
            .arg(data_dir)
            .env("CASS_AUTO_REFRESH", "0")
            .output()
            .expect("cass doctor --json");
        let payload: serde_json::Value =
            serde_json::from_slice(&out.stdout).unwrap_or_else(|err| {
                panic!(
                    "doctor json: {err}\nstdout={}\nstderr={}",
                    String::from_utf8_lossy(&out.stdout),
                    String::from_utf8_lossy(&out.stderr)
                )
            });
        payload["checks"]
            .as_array()
            .expect("checks")
            .iter()
            .find(|check| check["name"].as_str() == Some("index_segments"))
            .cloned()
            .unwrap_or_else(|| panic!("index_segments check missing: {payload}"))
    };

    // Fragmenting build: one commit per conversation, final merge skipped.
    let fragment = base_cmd(home)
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
    let before = status_segment_files(&data_dir);
    assert!(
        before > 32,
        "the planted fragmentation must exceed the pressure bound (segment_files={before})"
    );
    let warn = doctor_index_segments(&data_dir);
    assert_eq!(warn["status"].as_str(), Some("warn"), "{warn}");
    assert_eq!(warn["fix_available"].as_bool(), Some(true), "{warn}");
    // #453: the remedy is the incremental run this test performs next (its
    // maintenance pass folds the generation), not a full rebuild, which the
    // fragmented index's own disk footprint may block.
    assert!(
        warn["message"]
            .as_str()
            .is_some_and(|m| m.contains("Run `cass index`")),
        "the warning must name the incremental remedy: {warn}"
    );

    // One more session, then an ordinary incremental run: the post-run
    // maintenance must fold the generation.
    make_codex_session(
        &codex_root,
        "2026/09/02",
        "rollout-frag-late.jsonl",
        "fragmentprobe late",
    );
    let consolidate = base_cmd(home)
        .current_dir(home)
        .args(["index", "--json", "--no-progress-events", "--data-dir"])
        .arg(&data_dir)
        .env("CASS_AUTO_REFRESH", "0")
        .output()
        .expect("plain incremental index");
    assert!(
        consolidate.status.success(),
        "plain index failed: stdout={} stderr={}",
        String::from_utf8_lossy(&consolidate.stdout),
        String::from_utf8_lossy(&consolidate.stderr)
    );
    // Files on disk are an upper bound: the engine keeps folded inputs around
    // for a while after a merge (observed: 40 files before, 42 after a fold
    // that left two live segments). The number a query pays for is the live
    // segment count from the engine's reader, so that is what consolidation
    // is judged on; `status.index.segment_files` stays the disk footprint.
    let index_dir = coding_agent_search::search::tantivy::expected_index_dir(&data_dir);
    let live_after = coding_agent_search::search::quill_bridge::live_segment_count(&index_dir)
        .expect("published Quill index after the incremental run");
    assert!(
        live_after <= 32,
        "post-run maintenance must consolidate the generation (files before={before}, live segments after={live_after})"
    );
    let pass = doctor_index_segments(&data_dir);
    assert_eq!(pass["status"].as_str(), Some("pass"), "{pass}");

    let search = base_cmd(home)
        .current_dir(home)
        .args([
            "search",
            "fragmentprobe",
            "--json",
            "--limit",
            "200",
            "--mode",
            "lexical",
        ])
        .args(["--color=never", "--data-dir"])
        .arg(&data_dir)
        .env("CASS_AUTO_REFRESH", "0")
        .output()
        .expect("search after consolidation");
    let search_json: serde_json::Value =
        serde_json::from_slice(&search.stdout).expect("search json");
    let mut sources: Vec<&str> = search_json["hits"]
        .as_array()
        .expect("hits")
        .iter()
        .filter_map(|hit| hit["source_path"].as_str())
        .collect();
    sources.sort_unstable();
    sources.dedup();
    assert_eq!(
        sources.len(),
        fragmented_sessions + 1,
        "every session must survive consolidation: {search_json}"
    );
}

/// GH #453: after the maintenance merge folds a generation, the folded
/// segment files stay on disk until the engine's grace-period sweep has seen
/// them unreferenced by both MANIFEST slots; back-to-back incremental runs
/// therefore leave a growing population of `seg-*.fslx` files behind one or
/// two live segments. cass must (a) size the full-rebuild headroom from the
/// LIVE bytes, not the recursive directory size, (b) report the retired
/// bytes and the path that reclaims them, and (c) offer `cass index --gc` as
/// that path.
///
/// The reclamation itself needs the engine's 300 s grace to elapse and is
/// proven with clock injection in the engine's own suite
/// (`later_publications_do_not_postpone_a_receipted_retirement`,
/// `retired_merge_inputs_are_reclaimed_while_an_older_reader_keeps_working`);
/// `gh453_gc_reclaims_folded_segments_after_the_grace_period` (ignored)
/// waits it out against the real binary.
#[test]
fn gh453_back_to_back_runs_report_retired_segments_and_size_headroom_from_live_bytes() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path();
    let data_dir = home.join("cass_data");
    fs::create_dir_all(&data_dir).unwrap();
    let codex_root = home.join(".codex");

    let snapshot = gh453_run_rounds(home, &data_dir, &codex_root, 3);
    assert!(
        snapshot.segment_files > snapshot.live_segments,
        "folded inputs must still be on disk after back-to-back runs: {snapshot:?}"
    );
    assert!(
        snapshot.retired_segment_bytes > 0,
        "doctor must report the retired bytes: {snapshot:?}"
    );
    assert_eq!(
        snapshot.retired_segment_files,
        snapshot.segment_files - snapshot.live_segments,
        "every unreferenced segment file is retired: {snapshot:?}"
    );
    assert!(
        snapshot.lexical_index_bytes < snapshot.recursive_index_bytes,
        "the live figure must exclude the retired files: {snapshot:?}"
    );
    assert_eq!(
        snapshot.db_growth_allowance_bytes,
        snapshot.db_bundle_bytes / 16,
        "{snapshot:?}"
    );
    assert!(
        snapshot.migration_copy_bytes == 0
            || snapshot.migration_copy_bytes == snapshot.db_bundle_bytes,
        "the db is copied whole or not at all: {snapshot:?}"
    );
    assert_eq!(
        snapshot.lexical_rebuild_basis_bytes, snapshot.lexical_index_bytes,
        "a live index sizes the rebuild: {snapshot:?}"
    );
    assert_eq!(
        snapshot.required_bytes,
        (512_u64 * 1024 * 1024).max(
            snapshot.lexical_rebuild_basis_bytes * 9 / 4
                + snapshot.db_growth_allowance_bytes
                + snapshot.migration_copy_bytes
        ),
        "the requirement charges only live lexical bytes: {snapshot:?}"
    );
    let retired_note = snapshot
        .notes
        .iter()
        .find(|note| note.contains("merge-retired segment file"))
        .unwrap_or_else(|| panic!("readiness must explain the retired bytes: {snapshot:?}"));
    assert!(retired_note.contains("cass index --gc"), "{retired_note}");

    // `cass index --gc` inside the grace period: a truthful no-op report.
    let gc = base_cmd(home)
        .current_dir(home)
        .args(["index", "--gc", "--json", "--data-dir"])
        .arg(&data_dir)
        .env("CASS_AUTO_REFRESH", "0")
        .output()
        .expect("cass index --gc");
    assert!(
        gc.status.success(),
        "gc failed: stdout={} stderr={}",
        String::from_utf8_lossy(&gc.stdout),
        String::from_utf8_lossy(&gc.stderr)
    );
    let gc_json: serde_json::Value = serde_json::from_slice(&gc.stdout).expect("gc json");
    assert_eq!(gc_json["success"], true, "{gc_json}");
    assert_eq!(
        gc_json["live_segments"].as_u64(),
        Some(snapshot.live_segments)
    );
    assert_eq!(
        gc_json["segment_files_before"].as_u64(),
        Some(snapshot.segment_files),
        "{gc_json}"
    );
    assert_eq!(gc_json["reclaimed_files"].as_u64(), Some(0), "{gc_json}");
    assert_eq!(gc_json["grace_secs"].as_u64(), Some(300), "{gc_json}");
    assert_eq!(
        gc_json["retired_bytes_after"].as_u64(),
        Some(snapshot.retired_segment_bytes),
        "{gc_json}"
    );

    // The flag is exclusive with a real run and refuses without an index.
    let conflict = base_cmd(home)
        .current_dir(home)
        .args(["index", "--gc", "--full", "--data-dir"])
        .arg(&data_dir)
        .output()
        .expect("conflicting flags");
    assert!(!conflict.status.success());
    let missing = base_cmd(home)
        .current_dir(home)
        .args(["index", "--gc", "--json", "--data-dir"])
        .arg(home.join("no_such_data_dir"))
        .output()
        .expect("gc without an index");
    assert!(!missing.status.success());
    let missing_stderr = String::from_utf8_lossy(&missing.stderr);
    assert!(
        missing_stderr.contains("missing-index")
            || missing_stderr.contains("no published lexical index"),
        "stderr={missing_stderr}"
    );
    assert!(
        !home.join("no_such_data_dir").join("index").exists(),
        "--gc must never create an index"
    );
}

/// GH #453, the slow half: with the grace period elapsed, `cass index --gc`
/// unlinks every folded input and the live figure equals the directory.
/// Ignored because it sleeps past the engine's 300 s grace; run with
/// `cargo test --test cli_index gh453_gc_reclaims -- --ignored --nocapture`.
#[test]
#[ignore = "sleeps past the engine's 300 s garbage grace period"]
fn gh453_gc_reclaims_folded_segments_after_the_grace_period() {
    gh453_assert_reclamation_after_grace(false);
}

/// Later publications must not restart the grace clock for older retirements.
#[test]
#[ignore = "sleeps past the engine's 300 s garbage grace period"]
fn gh453_gc_reclaims_despite_publication_during_the_grace_period() {
    gh453_assert_reclamation_after_grace(true);
}

/// gi7k7 (#516): The 0.4.10 data-integrity advisory (bd-obwsy)
/// covers inserts inside an explicit transaction that could corrupt a table
/// b-tree, which stock SQLite reports as "Rowid N out of order". Every
/// `cass index` batch writes variable-width rows inside explicit
/// transactions. This drives the real `cass index --full` over 2,000 messages
/// 50 to 3,200 characters wide, then has stock SQLite verify the archive:
/// integrity_check, exact counts, and every message payload.
#[test]
fn index_full_variable_width_corpus_passes_stock_sqlite_verification() {
    let sqlite3_available = std::process::Command::new("sqlite3")
        .arg("-version")
        .output()
        .is_ok_and(|output| output.status.success());
    if !sqlite3_available {
        eprintln!(
            "skipping index_full_variable_width_corpus_passes_stock_sqlite_verification: \
             the stock verification requires the sqlite3 CLI"
        );
        return;
    }
    let tmp = TempDir::new().unwrap();
    let home = tmp.path();
    let sessions = home.join(".codex/sessions/2026/10/17");
    fs::create_dir_all(&sessions).unwrap();
    let data_dir = home.join("cass_data");

    // Deterministic widths and text without a rand dependency (PCG constants).
    let mut state: u64 = 0x0b5e_0b5e;
    let mut next = move || {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        state >> 33
    };
    let mut expected = Vec::new();
    for session in 0..20_u64 {
        let id = format!("00000000-0000-4000-8000-{session:012}");
        let mut lines = vec![
            serde_json::json!({
                "timestamp": "2026-10-17T10:00:00.000Z",
                "type": "session_meta",
                "payload": {
                    "id": id,
                    "timestamp": "2026-10-17T10:00:00.000Z",
                    "cwd": format!("/tmp/obwsy/{session}"),
                    "originator": "codex_cli_rs",
                    "cli_version": "0.1.0"
                }
            })
            .to_string(),
        ];
        for message in 0..100_u64 {
            let width = 50 + usize::try_from(next() % 3_151).unwrap();
            let mut text = format!("obwsy s{session} m{message} ");
            while text.len() < width {
                text.push(char::from(b'a' + u8::try_from(next() % 26).unwrap()));
            }
            let (role, kind) = if message % 2 == 0 {
                ("user", "input_text")
            } else {
                ("assistant", "output_text")
            };
            lines.push(
                serde_json::json!({
                    "timestamp": format!(
                        "2026-10-17T10:{:02}:{:02}.000Z",
                        (message + 1) / 60,
                        (message + 1) % 60
                    ),
                    "type": "response_item",
                    "payload": {
                        "type": "message",
                        "role": role,
                        "content": [{"type": kind, "text": text}]
                    }
                })
                .to_string(),
            );
            expected.push(text);
        }
        fs::write(
            sessions.join(format!("rollout-2026-10-17T10-00-00-{id}.jsonl")),
            lines.join("\n") + "\n",
        )
        .unwrap();
    }

    base_cmd(home)
        .current_dir(home)
        .env("CASS_AUTO_REFRESH", "0")
        .env("CASS_IGNORE_SOURCES_CONFIG", "1")
        .args(["index", "--full", "--json", "--data-dir"])
        .arg(&data_dir)
        .assert()
        .success();

    let db = data_dir.join("agent_search.db");
    assert_eq!(
        stock_sqlite_json(&db, "PRAGMA integrity_check"),
        vec![serde_json::json!({"integrity_check": "ok"})],
        "stock SQLite must find the archive intact"
    );
    assert_eq!(
        stock_sqlite_json(
            &db,
            "SELECT (SELECT count(*) FROM conversations) AS conversations, \
             (SELECT count(*) FROM messages) AS messages",
        ),
        vec![serde_json::json!({"conversations": 20, "messages": 2000})]
    );
    let stored: Vec<String> = stock_sqlite_json(&db, "SELECT content FROM messages")
        .into_iter()
        .map(|row| row["content"].as_str().expect("content is text").to_owned())
        .collect();
    assert_eq!(
        payload_mismatches(&expected, &stored),
        (0, 0),
        "every written message must be stored exactly once, byte for byte"
    );

    // The comparison is not vacuous: one altered text is one missing and one
    // unexpected payload.
    let mut altered = expected.clone();
    altered[1_000].push('!');
    assert_eq!(payload_mismatches(&altered, &stored), (1, 1));
}
