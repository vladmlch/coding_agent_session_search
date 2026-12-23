use super::*;

/// The owner's core contract for the re-projection lane. `--full` has no
/// archive-replay path: it converges stale extension versions by re-scanning
/// live sources through the ingest hooks. So the comparison the lane must
/// win is: index a fixture, age its rows and receipts to the previous
/// versions (what the previous binary left behind its bump), then
/// - clone B: keep every source, run `--full` — the incumbent remedy;
/// - archive A: delete the claude/opencode sources, run a PLAIN incremental —
///   the only possible convergence path is re-projection from the persisted
///   archive.
///
/// Every persisted extension row (facts, projection, step/turn links, tool
/// calls, regions, marks — every column but the write timestamps) must be
/// byte-equal between the two runs, and a settled steady-state run must
/// plan nothing.
#[test]
fn incremental_reprojects_stale_extension_state_from_the_persisted_archive() {
    use coding_agent_search::viewer_extensions::search_regions::REGION_VERSION;

    let tmp = TempDir::new().unwrap();
    let home = tmp.path();
    fs::write(home.join(".env"), "").unwrap();
    let data_dir = home.join("data");
    fs::create_dir_all(&data_dir).unwrap();
    let db_path = data_dir.join("agent_search.db");

    let claude_a = rvt_claude_session(home, "rvt-claude-a", "rvt claude archive probe");
    let opencode_a = rvt_opencode_session(home, "rvt-opencode-a", "rvt opencode archive probe");
    let qwen = rvt_qwen_session(home, "rvt qwen control probe");
    for source in [&claude_a, &opencode_a, &qwen] {
        assert!(source.exists(), "fixture {} must exist", source.display());
    }

    // Run 1: a plain incremental on a fresh archive indexes everything and
    // publishes every extension row at the current versions.
    let run1 = rvt_run_incremental(home, &data_dir);
    assert_eq!(run1["success"], true, "run 1 payload: {run1}");
    assert_eq!(
        run1["conversations"], 3,
        "run 1 must index all three fixture sessions: {run1}"
    );
    let conversations = rvt_conversations(&db_path);
    let find = |needle: &str| {
        let (id, _) = conversations
            .iter()
            .find(|(_, path)| path.contains(needle))
            .unwrap_or_else(|| panic!("no conversation for {needle}: {conversations:?}"));
        *id
    };
    let claude_id = find("rvt-claude-a");
    let qwen_id = find("rvt-hash");
    let opencode_id = find("rvt-opencode-a");
    let mut ids = [claude_id, opencode_id, qwen_id];
    ids.sort_unstable();

    let marks = rvt_region_marks(&db_path);
    assert_eq!(marks.len(), 3, "every session must carry a marks row");
    for &id in &ids {
        assert_eq!(
            marks.get(&id),
            Some(&(REGION_VERSION, "published".to_string())),
            "run 1 must publish session {id} at the current version: {marks:?}"
        );
    }

    // Age every session to the previous versions — the durable state the
    // previous binary left behind its version bump.
    rvt_demote_extension_versions(&db_path, &ids);
    let marks = rvt_region_marks(&db_path);
    for &id in &ids {
        assert_eq!(
            marks.get(&id),
            Some(&(REGION_VERSION - 1, "published".to_string())),
            "the demotion must age session {id}'s marks: {marks:?}"
        );
    }

    // Clone the closed archive for the `--full` comparison BEFORE any
    // source is culled.
    let data_dir_full = home.join("data-full");
    rvt_copy_data_dir(&data_dir, &data_dir_full);
    let db_path_full = data_dir_full.join("agent_search.db");

    // Run B: `--full` on the clone whose sources all still exist — the
    // incumbent remedy, converging through a full source re-scan.
    let run_full = rvt_run_full(home, &data_dir_full);
    assert_eq!(run_full["success"], true, "--full payload: {run_full}");
    let marks_full = rvt_region_marks(&db_path_full);
    for &id in &ids {
        assert_eq!(
            marks_full.get(&id),
            Some(&(REGION_VERSION, "published".to_string())),
            "--full must converge clone B's session {id}: {marks_full:?}"
        );
    }

    // Claude Code culled the claude/opencode probe sources; the qwen control
    // stays live and unchanged.
    fs::remove_file(&claude_a).unwrap();
    fs::remove_file(&opencode_a).unwrap();
    rvt_repair_global_scan_watermark(&db_path);

    // Run A: a plain incremental — never `--full` — on the archive whose
    // claude/opencode sources are gone. The only possible convergence path is
    // re-projection from the persisted archive.
    let run2 = rvt_run_incremental(home, &data_dir);
    let marks = rvt_region_marks(&db_path);
    for &id in &ids {
        assert_eq!(
            marks.get(&id),
            Some(&(REGION_VERSION, "published".to_string())),
            "run A must converge session {id} from the archive: {marks:?}"
        );
    }

    // No source re-scan happened: the deleted sessions cannot converge
    // through the scan, and the unchanged control connector stays skipped.
    assert_eq!(
        rvt_connector_conversations(&run2, "claude"),
        0,
        "run A must not re-parse claude sources: {run2}"
    );
    assert_eq!(
        rvt_connector_conversations(&run2, "opencode"),
        0,
        "run A must not re-parse opencode sources: {run2}"
    );
    assert_eq!(
        rvt_connector_conversations(&run2, "qwen"),
        0,
        "the unchanged control connector must stay skipped: {run2}"
    );

    // The run reports exactly what it re-projected.
    let report = &run2["indexing_stats"]["region_reproject"];
    assert!(
        !report.is_null(),
        "run A must report region_reproject stats: {run2}"
    );
    assert_eq!(report["stale_sessions"], 3, "run A report: {report}");
    assert_eq!(report["reprojected"], 3, "run A report: {report}");
    assert_eq!(report["skipped_unchanged"], 0, "run A report: {report}");
    assert_eq!(report["failed"], 0, "run A report: {report}");

    // BYTE-EQUALITY: archive re-projection (A) == source re-scan (--full, B).
    let dump_a = rvt_extension_rows(&db_path, &ids);
    let dump_b = rvt_extension_rows(&db_path_full, &ids);
    for table in [
        "facts",
        "projection",
        "step_links",
        "turn_links",
        "tool_calls",
        "regions",
        "marks",
    ] {
        assert_eq!(
            dump_a[table], dump_b[table],
            "table {table} must be byte-equal between the archive re-projection \
             and the --full re-scan"
        );
    }

    // Steady state: the settled archive plans nothing on the next run.
    rvt_repair_global_scan_watermark(&db_path);
    let run3 = rvt_run_incremental(home, &data_dir);
    let report = &run3["indexing_stats"]["region_reproject"];
    assert!(
        !report.is_null(),
        "the steady run must still report region_reproject stats: {run3}"
    );
    assert_eq!(
        report["stale_sessions"], 0,
        "the steady plan must be empty: {report}"
    );
    assert_eq!(
        report["reprojected"], 0,
        "the steady plan must be empty: {report}"
    );
}

/// `CASS_REGION_REPROJECT=0` must leave the stale state in place — the
/// off-switch is an honest no-convergence, not a silent success — and must
/// not fabricate region_reproject stats.
#[test]
fn region_reproject_env_disable_leaves_stale_state_honest() {
    use coding_agent_search::viewer_extensions::search_regions::REGION_VERSION;

    let tmp = TempDir::new().unwrap();
    let home = tmp.path();
    fs::write(home.join(".env"), "").unwrap();
    let data_dir = home.join("data");
    fs::create_dir_all(&data_dir).unwrap();
    let db_path = data_dir.join("agent_search.db");

    let claude_a = rvt_claude_session(home, "rvt-claude-off", "rvt claude disable probe");
    let qwen = rvt_qwen_session(home, "rvt qwen disable probe");
    for source in [&claude_a, &qwen] {
        assert!(source.exists(), "fixture {} must exist", source.display());
    }
    let run1 = rvt_run_incremental(home, &data_dir);
    assert_eq!(run1["conversations"], 2, "run 1 payload: {run1}");
    let conversations = rvt_conversations(&db_path);
    let find = |needle: &str| {
        let (id, _) = conversations
            .iter()
            .find(|(_, path)| path.contains(needle))
            .unwrap_or_else(|| panic!("no conversation for {needle}: {conversations:?}"));
        *id
    };
    let claude_id = find("rvt-claude-off");
    let qwen_id = find("rvt-hash");
    let mut ids = [claude_id, qwen_id];
    ids.sort_unstable();
    rvt_demote_extension_versions(&db_path, &ids);
    fs::remove_file(&claude_a).unwrap();
    rvt_repair_global_scan_watermark(&db_path);

    let run2 = rvt_run_index(home, &data_dir, &[], &[("CASS_REGION_REPROJECT", "0")]);
    assert_eq!(run2["success"], true, "run 2 payload: {run2}");
    let marks = rvt_region_marks(&db_path);
    for &id in &ids {
        assert_eq!(
            marks.get(&id),
            Some(&(REGION_VERSION - 1, "published".to_string())),
            "the disabled lane must leave session {id} honestly stale: {marks:?}"
        );
    }
    assert!(
        run2["indexing_stats"]["region_reproject"].is_null(),
        "the disabled lane must not report region_reproject stats: {run2}"
    );
}

/// A bare REGION_VERSION bump (extractor/projection versions unmoved) must
/// converge through the same lane: the detection query's marks arm and the
/// publish skip-key's marks arm (`generation_markers_visible` requires
/// marks at the CURRENT region version) are exactly what re-opens the
/// generation. The claude session's source is deleted, so its convergence
/// can only come from the persisted archive — the live qwen control
/// converges through the same lane without being re-scanned.
#[test]
fn incremental_converges_a_bare_region_version_bump() {
    use coding_agent_search::viewer_extensions::search_regions::REGION_VERSION;

    let tmp = TempDir::new().unwrap();
    let home = tmp.path();
    fs::write(home.join(".env"), "").unwrap();
    let data_dir = home.join("data");
    fs::create_dir_all(&data_dir).unwrap();
    let db_path = data_dir.join("agent_search.db");

    let claude_a = rvt_claude_session(home, "rvt-claude-rv", "rvt claude region probe");
    let qwen = rvt_qwen_session(home, "rvt qwen region probe");
    for source in [&claude_a, &qwen] {
        assert!(source.exists(), "fixture {} must exist", source.display());
    }
    let run1 = rvt_run_incremental(home, &data_dir);
    assert_eq!(run1["conversations"], 2, "run 1 payload: {run1}");
    let conversations = rvt_conversations(&db_path);
    let find = |needle: &str| {
        let (id, _) = conversations
            .iter()
            .find(|(_, path)| path.contains(needle))
            .unwrap_or_else(|| panic!("no conversation for {needle}: {conversations:?}"));
        *id
    };
    let claude_id = find("rvt-claude-rv");
    let qwen_id = find("rvt-hash");
    let mut ids = [claude_id, qwen_id];
    ids.sort_unstable();

    rvt_demote_marks_only(&db_path, &ids);
    fs::remove_file(&claude_a).unwrap();
    rvt_repair_global_scan_watermark(&db_path);

    let run2 = rvt_run_incremental(home, &data_dir);
    let marks = rvt_region_marks(&db_path);
    for &id in &ids {
        assert_eq!(
            marks.get(&id),
            Some(&(REGION_VERSION, "published".to_string())),
            "the bare region bump must converge session {id}: {marks:?}"
        );
    }
    assert_eq!(
        rvt_connector_conversations(&run2, "claude"),
        0,
        "no source re-scan may happen: {run2}"
    );
    assert_eq!(
        rvt_connector_conversations(&run2, "qwen"),
        0,
        "the live control must not be re-scanned: {run2}"
    );
    let report = &run2["indexing_stats"]["region_reproject"];
    assert!(
        !report.is_null(),
        "run 2 must report region_reproject: {run2}"
    );
    assert_eq!(report["stale_sessions"], 2, "run 2 report: {report}");
    assert_eq!(report["reprojected"], 2, "run 2 report: {report}");
    assert_eq!(report["skipped_unchanged"], 0, "run 2 report: {report}");
    assert_eq!(report["failed"], 0, "run 2 report: {report}");
}

/// A FACTS_EXTRACTOR_VERSION (or PROJECTION_VERSION) bump leaves the marks
/// at the current region version while the facts/projection rows and the
/// ingest receipts age together. The same lane must converge it — again
/// with the claude source deleted, so convergence can only come from the
/// archive.
#[test]
fn incremental_converges_an_extractor_version_bump() {
    use coding_agent_search::viewer_extensions::facts::FACTS_EXTRACTOR_VERSION;
    use coding_agent_search::viewer_extensions::projection::PROJECTION_VERSION;
    use coding_agent_search::viewer_extensions::search_regions::REGION_VERSION;

    let tmp = TempDir::new().unwrap();
    let home = tmp.path();
    fs::write(home.join(".env"), "").unwrap();
    let data_dir = home.join("data");
    fs::create_dir_all(&data_dir).unwrap();
    let db_path = data_dir.join("agent_search.db");

    let claude_a = rvt_claude_session(home, "rvt-claude-fx", "rvt claude facts probe");
    let qwen = rvt_qwen_session(home, "rvt qwen facts probe");
    for source in [&claude_a, &qwen] {
        assert!(source.exists(), "fixture {} must exist", source.display());
    }
    let run1 = rvt_run_incremental(home, &data_dir);
    assert_eq!(run1["conversations"], 2, "run 1 payload: {run1}");
    let conversations = rvt_conversations(&db_path);
    let find = |needle: &str| {
        let (id, _) = conversations
            .iter()
            .find(|(_, path)| path.contains(needle))
            .unwrap_or_else(|| panic!("no conversation for {needle}: {conversations:?}"));
        *id
    };
    let claude_id = find("rvt-claude-fx");
    let qwen_id = find("rvt-hash");
    let mut ids = [claude_id, qwen_id];
    ids.sort_unstable();

    rvt_demote_extractor_versions(&db_path, &ids);
    fs::remove_file(&claude_a).unwrap();
    rvt_repair_global_scan_watermark(&db_path);

    let run2 = rvt_run_incremental(home, &data_dir);
    let marks = rvt_region_marks(&db_path);
    for &id in &ids {
        assert_eq!(
            marks.get(&id),
            Some(&(REGION_VERSION, "published".to_string())),
            "the marks must stay converged for session {id}: {marks:?}"
        );
        let (facts_version, projection_version, projection_extractor) =
            rvt_extension_versions(&db_path, id);
        assert_eq!(
            (facts_version, projection_version, projection_extractor),
            (
                FACTS_EXTRACTOR_VERSION,
                PROJECTION_VERSION,
                FACTS_EXTRACTOR_VERSION
            ),
            "the extractor bump must converge session {id}'s facts/projection rows"
        );
    }
    assert_eq!(
        rvt_connector_conversations(&run2, "claude"),
        0,
        "no source re-scan may happen: {run2}"
    );
    assert_eq!(
        rvt_connector_conversations(&run2, "qwen"),
        0,
        "the live control must not be re-scanned: {run2}"
    );
    let report = &run2["indexing_stats"]["region_reproject"];
    assert!(
        !report.is_null(),
        "run 2 must report region_reproject: {run2}"
    );
    assert_eq!(report["stale_sessions"], 2, "run 2 report: {report}");
    assert_eq!(report["reprojected"], 2, "run 2 report: {report}");
    assert_eq!(report["skipped_unchanged"], 0, "run 2 report: {report}");
    assert_eq!(report["failed"], 0, "run 2 report: {report}");
}
