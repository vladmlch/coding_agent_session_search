use super::*;

#[test]
fn search_sessions_devin_archived_invocations_answer_strict_file_predicates() -> Result<()> {
    let mut sessions = gold_fixture();
    sessions.push(devin_archived_invocations_session());
    let mut bridge = gold_harness_full(&sessions, &[])?;

    let writer = Connection::open(bridge.db.to_string_lossy())?;
    let devin = sessions.pop().expect("the devin session");
    let generation = coding_agent_search::viewer_extensions::projection::generation_for_canonical(
        &writer,
        &gold_conversation(&devin),
        devin.id,
    )?;
    drop(writer);
    let facts = generation.facts;
    for field in ["tools", "files"] {
        ensure!(
            facts
                .coverage
                .iter()
                .any(|entry| entry.field == field && entry.state == "complete"),
            "the real manifest must certify {field} complete: {:?}",
            facts.coverage
        );
    }
    set_facts_coverage(
        &bridge,
        devin.id,
        facts.coverage_state.as_str(),
        real_facts_manifest(&facts),
    )?;

    // The file path carried in the invocation arguments: strict `file:`
    // answers with S8 as a member instead of refusing on the files gap.
    let page = search(
        &mut bridge,
        json!({"query": "file:/made/up/devin-target.rs"}),
    )?;
    assert_members(&page, &[8])?;

    // has_mcp rides the same healed tools scope (§5.1's
    // source-absent-aware arm consults `field_blocks_strict`): S8
    // evaluates as a proven False — a member of the negative set —
    // instead of an Unknown that refuses the whole page.
    let page = search(
        &mut bridge,
        json!({"ast":{"type":"filter","field":"has_mcp","op":"EQ","value":false}}),
    )?;
    ensure!(page["ok"] == true, "strict has_mcp must not refuse: {page}");
    ensure!(
        ids(&page).contains(&8),
        "S8 carries no mcp evidence and must evaluate False: {page}"
    );
    bridge.shutdown()
}

#[test]
fn search_sessions_codex_exec_command_without_rendered_status_blocks_strict() -> Result<()> {
    let mut sessions = gold_fixture();
    sessions.push(codex_exec_command_no_rendered_status_session());
    let mut bridge = gold_harness_full(&sessions, &[])?;

    let writer = Connection::open(bridge.db.to_string_lossy())?;
    let codex = sessions.pop().expect("the codex session");
    let generation = coding_agent_search::viewer_extensions::projection::generation_for_canonical(
        &writer,
        &gold_conversation(&codex),
        codex.id,
    )?;
    drop(writer);
    let facts = generation.facts;
    for (field, reason) in [
        ("tool_exit", "tool_exit_not_recorded"),
        ("tool_error", "tool_error_not_recorded"),
    ] {
        let entry = facts
            .coverage
            .iter()
            .find(|entry| entry.field == field)
            .unwrap_or_else(|| panic!("{field}"));
        ensure!(
            entry.reasons.iter().any(|r| r == reason),
            "the real manifest must carry the not-read verdict on {field}: {entry:?}"
        );
        ensure!(
            !entry
                .reasons
                .iter()
                .any(|r| r == "codex_tool_status_absent_at_source"),
            "exec_command renders exit status at the source, so the gap is never source-absent: {entry:?}"
        );
    }
    set_facts_coverage(
        &bridge,
        codex.id,
        facts.coverage_state.as_str(),
        real_facts_manifest(&facts),
    )?;

    // Strict exit:0 — S8's status-less exec_command is a not-read gap, so
    // the strict page refuses instead of evaluating a fabricated False.
    let page = search(&mut bridge, json!({"query": "exit:0"}))?;
    ensure!(
        page["ok"] == false,
        "the not-read exit verdict must block strict: {page}"
    );
    ensure!(
        page["error"]["kind"] == "data_unavailable",
        "the refusal is honest-unavailable: {page}"
    );
    let message = page["error"]["message"].as_str().unwrap_or_default();
    ensure!(
        message.contains("tool_exit"),
        "the refusal must name the tool_exit scope: {page}"
    );

    // allow_partial — S8 stays unknown, so it never appears as a member.
    let page = search(
        &mut bridge,
        json!({"query": "exit:0", "allow_partial": true}),
    )?;
    ensure!(page["ok"] == true, "partial must answer: {page}");
    ensure!(
        !ids(&page).contains(&8),
        "S8's exit verdict is not read, so partial must exclude it: {page}"
    );
    bridge.shutdown()
}

#[test]
fn search_sessions_codex_rendered_exit_trailer_answers_strict_predicates() -> Result<()> {
    let mut sessions = gold_fixture();
    sessions.push(codex_exec_trailer_session(
        8,
        "11111111-2222-3333-4444-555555555555",
        "codex exec_command rendered exit 0",
        "made-up checks passed\nProcess exited with code 0\n",
    ));
    sessions.push(codex_exec_trailer_session(
        9,
        "66666666-7777-8888-9999-aaaaaaaaaaaa",
        "codex exec_command rendered exit 1",
        "made-up checks failed\nProcess exited with code 1\n",
    ));
    sessions.push(codex_wait_agent_session());
    let mut bridge = gold_harness_full(&sessions, &[])?;

    let writer = Connection::open(bridge.db.to_string_lossy())?;
    let wait = sessions.pop().expect("the wait_agent session");
    let failed = sessions.pop().expect("the exit-1 session");
    let ok = sessions.pop().expect("the exit-0 session");
    for session in [&wait, &failed, &ok] {
        let generation =
            coding_agent_search::viewer_extensions::projection::generation_for_canonical(
                &writer,
                &gold_conversation(session),
                session.id,
            )?;
        let facts = generation.facts;
        set_facts_coverage(
            &bridge,
            session.id,
            facts.coverage_state.as_str(),
            real_facts_manifest(&facts),
        )?;
    }
    drop(writer);

    // exit:0 — S8's rendered `Process exited with code 0` is the recorded
    // verdict (True); S9's is 1 (False); S10's wait_agent gap is proven
    // source-absent (False). Strict answers.
    let page = search(&mut bridge, json!({"query": "exit:0"}))?;
    assert_members(&page, &[8])?;

    // has:error — S9's nonzero render is True (with the base S3 error);
    // S8 (exit 0) and S10 (absent) evaluate False.
    let page = search(&mut bridge, json!({"query": "has:error"}))?;
    assert_members(&page, &[3, 9])?;
    bridge.shutdown()
}

/// (ix) Owner follow-up (2026-11-08): the F10 `error` passthrough text is
/// local and readable, so it INDEXES as a search region instead of
/// keeping the `agy_error_field_not_indexed` not-read gap the v3 report
/// quantified. A strict search for a word that appears only in the error
/// text finds the session — the verified hit dominates the session's
/// structural (envelope/identity) marks — and the session's facts carry
/// no text gap from the error field. The facts row below is the REAL
/// extractor manifest (the same generation path ingest runs), not a
/// hand-written one, so the strict lane evaluates exactly what a real
/// ingest would publish.
#[test]
fn search_sessions_agy_error_field_text_answers_strict_search() -> Result<()> {
    let mut sessions = gold_fixture();
    sessions.push(antigravity_error_field_session());
    let mut bridge = gold_harness_full(&sessions, &[])?;

    // Replace the seeded fixture-complete row with the real manifest.
    let writer = Connection::open(bridge.db.to_string_lossy())?;
    let agy = sessions.pop().expect("the antigravity session");
    let generation = coding_agent_search::viewer_extensions::projection::generation_for_canonical(
        &writer,
        &gold_conversation(&agy),
        agy.id,
    )?;
    drop(writer);
    let facts = generation.facts;
    set_facts_coverage(
        &bridge,
        agy.id,
        facts.coverage_state.as_str(),
        real_facts_manifest(&facts),
    )?;

    // A word that appears ONLY in the tool-step error text: the strict
    // page answers exactly [8] — the error region is a verified hit.
    let page = search(&mut bridge, json!({"query": "gyrocopter"}))?;
    assert_members(&page, &[8])?;
    // The tools scope and the recorded error flags address the failure
    // text as tool error text, like every provider's erroring result.
    let page = search(&mut bridge, json!({"query": "in:tools gyrocopter"}))?;
    assert_members(&page, &[8])?;
    let page = search(&mut bridge, json!({"query": "error:tool gyrocopter"}))?;
    assert_members(&page, &[8])?;
    // The system ERROR_MESSAGE's differing error text is chat-scope text.
    let page = search(&mut bridge, json!({"query": "in:chat wobbledrive"}))?;
    assert_members(&page, &[8])?;

    // No source-absent gap is involved: the found session carries no
    // annotation (its residual marks are structural, not text gaps).
    let s8 = result_item(&page, 8)?;
    ensure!(
        s8["source_text_absent"] == json!([]),
        "no source-absent annotation for an indexed-error session: {s8}"
    );
    ensure!(
        page["result"]["source_absent_sessions"] == 0,
        "no source-absent count: {page}"
    );

    // Coverage has no not-read gap from the error field: the real
    // manifest carries no reason for it anywhere.
    ensure!(
        !facts.coverage.iter().any(|entry| entry
            .reasons
            .iter()
            .any(|r| r == "agy_error_field_not_indexed")),
        "the retired mark must be gone from the real manifest: {:?}",
        facts.coverage
    );
    bridge.shutdown()
}

// ---------------------------------------------------------------------------
// Strict search Stage 1: session×scope docs fast path + lazy fragments
// (owner decision 2026-11-10)
// ---------------------------------------------------------------------------
//
// Plans whose every literal is a single ASCII token (exact or prefix)
// answer from the published session×scope documents: one Quill doc per
// (conversation, scope) chunk, derived and published through the same
// region-doc lane, marks-disciplined. Membership is the session-doc
// posting set; NOT/AND/OR keep the three-valued set algebra; witnesses are
// discovered textually for the emitted page only. The ONE deliberate
// relaxation: a session whose doc claims membership but whose regions
// cannot textually reproduce the literal (analyzer prefix-n-gram drift) is
// EMITTED with `witness_count=0`, a page-level warning and the
// `membership_source` receipt — never silently dropped, never a whole-page
// refusal. Pending marks and not-read coverage gaps keep refusing exactly
// as before. Everything else — multi-token literals, exact phrases,
// non-ASCII, same-block ANDs, literal×region-predicate ANDs — stays on the
// legacy per-region lane. Lazy fragments: the universe load is
// structural-only; `indexed_text` hydrates per emitted page.
// ---------------------------------------------------------------------------

/// Stage 1 (i): single-token ASCII plans answer exactly from the
/// session×scope documents and report the lane receipt. Every probe here is
/// a single token in at least one fixture region, so the fast path and the
/// legacy lane must agree on membership — the assertions pin the RECEIPT
/// (`membership_source`), the exact uncapped `total_sessions`, and
/// membership itself, so a fast path that answers wrong never passes.
#[test]
fn search_sessions_fast_path_single_token_membership() -> Result<()> {
    let mut bridge = gold_harness()?;

    // foo lives in S1+S2 chat — the chat-scope session docs carry it.
    let page = search(&mut bridge, json!({"query":"foo"}))?;
    assert_members(&page, &[1, 2])?;
    ensure!(
        page["result"]["membership_source"] == "session_scope_docs",
        "single-token plans must report the session-scope-doc lane: {page}"
    );
    ensure!(
        page["result"]["total_sessions"] == 2,
        "the fast path is exact, never capped: {page}"
    );

    // quux lives in S3 tool fragments and S5 chat — two providers, one
    // posting-set answer.
    let page = search(&mut bridge, json!({"query":"quux"}))?;
    assert_members(&page, &[3, 5])?;
    ensure!(
        page["result"]["membership_source"] == "session_scope_docs",
        "single-token plans must report the session-scope-doc lane: {page}"
    );

    // zeta lives only inside a thinking block: the thinking-scope chunk
    // carries it even though no chat region does.
    let page = search(&mut bridge, json!({"query":"zeta"}))?;
    assert_members(&page, &[4])?;
    ensure!(
        page["result"]["membership_source"] == "session_scope_docs",
        "scope-chunk membership must cover non-chat scopes: {page}"
    );

    // deploy spans S3's chat, tool-call and tool-result regions.
    let page = search(&mut bridge, json!({"query":"deploy"}))?;
    assert_members(&page, &[3])?;

    // Quoted single token: still one literal; exactness is the matcher's
    // job over the session's own regions, not the lane's.
    let page = search(&mut bridge, json!({"query":"\"deploy\""}))?;
    assert_members(&page, &[3])?;
    ensure!(
        page["result"]["membership_source"] == "session_scope_docs",
        "quoted single tokens ride the same lane: {page}"
    );

    // Prefix literal (`flu*` → the non-exact token "flu") rides the lane;
    // the n-gram gate hits S1's notes fragment and the matcher reproduces.
    let page = search(&mut bridge, json!({"query":"flu*"}))?;
    assert_members(&page, &[1])?;
    ensure!(
        page["result"]["membership_source"] == "session_scope_docs",
        "prefix literals ride the session-scope-doc lane: {page}"
    );

    bridge.shutdown()
}

/// The 4 KiB `content_prefix` window must never hide a prefix-shaped token
/// from a bare term: `dockerfile` sitting past the window (≈12 KiB of benign
/// filler before it) is in the message's canonical region document AND in
/// the packed session×scope chunk, and the bare term `docker` must find it
/// on BOTH strict lanes — the Stage 1 session×scope fast lane (whose
/// membership posting set is the aggregated chunk document) and the legacy
/// per-region lane (forced by staling one session's marks row).
///
/// RED on the incumbent engine: a bare term matches only the windowed
/// edge-gram fields, so a deep-window occurrence silently misses. The
/// frankensearch fork's two-arm Exact|Prefix lowering adds a `content`
/// glob arm, which expands against each leaf's own unwindowed term
/// dictionary; the match set is what matters here, both lanes must carry
/// it, and an over-broad prefix refuses typed instead of under-matching
/// (see the raw-lane refusal test in `viewer_bridge::search`).
#[test]
fn search_sessions_bare_term_finds_deep_window_prefix_occurrence() -> Result<()> {
    let mut fixture = gold_fixture();
    // >4 KiB of filler before the probe, comfortably past the window and
    // inside the 64 KiB region/chunk text caps.
    let mut deep_body = "filler ".repeat(2048);
    deep_body.push_str("dockerfile");
    let deep_body: &'static str = Box::leak(deep_body.into_boxed_str());
    fixture.push(GoldSession {
        id: 8,
        agent: "claude_code",
        source_id: "local",
        external_id: "s-8-deep-window",
        source_path: "/sessions/s-8-deep-window.jsonl",
        workspace: Some("/data/projects/gamma"),
        title: "deep window session",
        started_at: Some(6_000),
        ended_at: Some(6_100),
        origin_host: None,
        metadata: json!({"cass":{"origin":{"kind":"local"}}}),
        messages: vec![(0, MessageRole::User, deep_body, None)],
    });
    let mut bridge = gold_harness_full(&fixture, &[])?;

    // Fast lane: the session×scope chunk carries the occurrence deep in its
    // content; the bare term's posting set must include conversation 8.
    let page = search(&mut bridge, json!({"query":"docker"}))?;
    ensure!(
        page["result"]["membership_source"] == "session_scope_docs",
        "a single-token plan must ride the fast lane: {page}"
    );
    assert_members(&page, &[8])?;
    let matches = page["result"]["matches"]["8"]
        .as_array()
        .expect("S8 fast-lane witnesses");
    ensure!(
        matches.len() == 1 && matches[0]["message_idx"].as_i64() == Some(0),
        "the deep-window member carries one witness on message 0: {page}"
    );

    // Legacy lane: stale conversation 8's marks row so the marks gate falls
    // the whole query back to the per-region enumeration, and the same bare
    // term must still find the deep region document.
    let writer = Connection::open(bridge.db.to_string_lossy())?;
    writer.execute_with_params(
        "UPDATE viewer_search_region_marks SET region_version=?1 \
         WHERE conversation_id=8",
        &param_slice_to_values(params![
            coding_agent_search::viewer_extensions::search_regions::REGION_VERSION - 1
        ]),
    )?;
    drop(writer);
    let page = search(&mut bridge, json!({"query":"docker"}))?;
    ensure!(
        page["result"]["membership_source"] == "region_literals",
        "the staled mark must force the legacy region lane: {page}"
    );
    assert_members(&page, &[8])?;
    let matches = page["result"]["matches"]["8"]
        .as_array()
        .expect("S8 legacy-lane witnesses");
    ensure!(
        matches.len() == 1 && matches[0]["message_idx"].as_i64() == Some(0),
        "the legacy lane must witness the deep region too: {page}"
    );
    bridge.shutdown()
}

/// Stage 1 (ii): NOT is the set complement, OR the union, AND NOT the
/// intersection-with-complement — all exact over the posting sets, with
/// source-absent sessions staying exact members under their annotation
/// (owner decision 2026-11-07 preserved on the fast lane).
#[test]
fn search_sessions_fast_path_not_complement_and_source_absent() -> Result<()> {
    let mut bridge = gold_harness()?;

    // NOT over session docs: complement over the browse universe (S6 stays
    // out of it as everywhere else).
    let page = search(&mut bridge, json!({"query":"NOT foo"}))?;
    assert_members(&page, &[3, 4, 5, 7])?;
    ensure!(
        page["result"]["membership_source"] == "session_scope_docs",
        "NOT over a fast literal stays on the fast lane: {page}"
    );
    ensure!(
        page["result"]["total_sessions"] == 4,
        "the complement must be exact: {page}"
    );

    // OR: union of the two posting sets.
    let page = search(&mut bridge, json!({"query":"foo OR zeta"}))?;
    assert_members(&page, &[1, 2, 4])?;
    ensure!(
        page["result"]["membership_source"] == "session_scope_docs",
        "OR over fast literals stays on the fast lane: {page}"
    );

    // AND NOT: intersection with complement, exact count — the
    // `error AND NOT test` shape.
    let page = search(&mut bridge, json!({"query":"quux AND NOT deploy"}))?;
    assert_members(&page, &[5])?;
    ensure!(
        page["result"]["total_sessions"] == 1,
        "the intersection must be exact: {page}"
    );
    ensure!(
        page["result"]["membership_source"] == "session_scope_docs",
        "AND NOT over fast literals stays on the fast lane: {page}"
    );

    // Source-absent gap (provider-encrypted reasoning, allowlisted) keeps
    // the strict answer exact with the annotation on the fast lane too.
    set_facts_coverage(
        &bridge,
        5,
        "unavailable",
        codex_reasoning_encrypted_manifest(),
    )?;
    let page = search(&mut bridge, json!({"query":"quux"}))?;
    assert_members(&page, &[3, 5])?;
    let s5 = result_item(&page, 5)?;
    ensure!(
        s5["source_text_absent"] == json!(["reasoning_encrypted"]),
        "the encrypted-reasoning gap must stay annotated on the fast lane: {s5}"
    );
    ensure!(
        page["result"]["source_absent_sessions"] == 1,
        "the source-absent count survives the fast lane: {page}"
    );
    // A term S5's existing text lacks is still a PROVEN non-member under
    // source absence — negatives keep today's semantics.
    let page = search(&mut bridge, json!({"query":"warpdrive"}))?;
    assert_members(&page, &[])?;
    ensure!(
        page["result"]["source_absent_sessions"] == 1,
        "S5 was evaluated (and excluded) under source absence: {page}"
    );
    bridge.shutdown()
}

/// Stage 1 (iii): the full keyset walk at limit 1 equals the one-shot
/// member set — no duplicates, no losses, one generation throughout, and
/// every page carries the exact `total_sessions`.
#[test]
fn search_sessions_fast_path_cursor_walk_equals_one_shot() -> Result<()> {
    let mut bridge = gold_harness()?;

    let whole = search(&mut bridge, json!({"query":"quux", "sort":"updated_desc"}))?;
    assert_members(&whole, &[3, 5])?;
    ensure!(
        whole["result"]["total_sessions"] == 2,
        "one-shot total must be exact: {whole}"
    );
    let generation = whole["result"]["generation"].clone();

    let mut walked: Vec<i64> = Vec::new();
    let mut cursor: Option<String> = None;
    for _ in 0..10 {
        let mut body = json!({"query":"quux","limit":1,"sort":"updated_desc"});
        if let Some(raw) = &cursor {
            body["cursor"] = json!(raw);
        }
        let page = search(&mut bridge, body)?;
        ensure!(page["ok"] == true, "walk page refused: {page}");
        ensure!(
            page["result"]["generation"] == generation,
            "generation must stay bound across fast-path pages: {page}"
        );
        ensure!(
            page["result"]["total_sessions"] == 2,
            "every fast-path page carries the exact total: {page}"
        );
        for item in page["result"]["items"].as_array().expect("items") {
            let id = item["conversation_id"].as_i64().expect("id");
            ensure!(
                !walked.contains(&id),
                "keyset walk must never repeat a session: {walked:?}"
            );
            walked.push(id);
        }
        cursor = page["result"]["next_cursor"].as_str().map(str::to_owned);
        if cursor.is_none() {
            break;
        }
    }
    walked.sort_unstable();
    ensure!(
        walked == vec![3, 5],
        "the full cursor walk must equal the one-shot member set: {walked:?}"
    );
    bridge.shutdown()
}

/// Stage 1 (iv): marks discipline. The session-scope fast lane engages only
/// when EVERY universe session's marks are converged — `docs_state`
/// published at the current `REGION_VERSION`. One unconverged session
/// (`docs_state` pending, a stale `region_version` from an older binary, or
/// a missing marks row) keeps the whole query on the legacy region lane,
/// refusing and answering exactly as today: the pending gap still degrades
/// an unwitnessed candidate to `facts_pending` under strict and to the
/// incomplete `allow_partial` page, and the lane receipt names what ran.
/// The 65k no-marks universe of the existing
/// `search_sessions_large_universe_stays_honest` stress keeps its cap
/// refusal through the same fallback.
#[test]
fn search_sessions_fast_path_marks_pending_refuses() -> Result<()> {
    let mut bridge = gold_harness()?;
    let writer = Connection::open(bridge.db.to_string_lossy())?;

    // docs_state pending: S1's session documents are not converged. S1 has
    // no quux witness, so its pending inventory gap is the honest Unknown
    // today — and the fast lane must not bypass it by trusting docs.
    writer.execute(
        "UPDATE viewer_search_region_marks SET docs_state='pending' \
         WHERE conversation_id=1",
    )?;
    drop(writer);
    let page = search(&mut bridge, json!({"query":"quux"}))?;
    ensure!(
        page["ok"] == false,
        "pending session docs must keep the strict refusal: {page}"
    );
    ensure!(
        page["error"]["kind"] == "facts_pending",
        "pending session docs are reindexable facts: {page}"
    );

    // allow_partial: S1 drops to unknown, the witnessed members stay, the
    // page is honestly incomplete with the standing warning.
    let page = search(&mut bridge, json!({"query":"quux","allow_partial":true}))?;
    ensure!(page["ok"] == true, "partial opt-in must serve: {page}");
    ensure!(
        page["result"]["complete"] == false,
        "the pending session keeps the page incomplete: {page}"
    );
    ensure!(
        ids(&page) == vec![3, 5],
        "the witnessed members stay under allow_partial: {page}"
    );
    let warnings = page["result"]["warnings"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    ensure!(
        warnings.iter().any(|w| w == "membership_incomplete"),
        "the incomplete page must keep its warning: {page}"
    );

    // A published marks row from an OLDER region version carries no current
    // session docs. The query must not trust them: it falls back to the
    // legacy region lane, answers today's exact member set, and receipts
    // the lane that ran.
    let writer = Connection::open(bridge.db.to_string_lossy())?;
    writer.execute_with_params(
        "UPDATE viewer_search_region_marks SET docs_state='published', region_version=?1 \
         WHERE conversation_id=1",
        &param_slice_to_values(params![
            coding_agent_search::viewer_extensions::search_regions::REGION_VERSION - 1
        ]),
    )?;
    drop(writer);
    let page = search(&mut bridge, json!({"query":"quux"}))?;
    ensure!(
        page["ok"] == true,
        "a stale region_version falls back to the legacy lane, not a refusal: {page}"
    );
    assert_members(&page, &[3, 5])?;
    ensure!(
        page["result"]["membership_source"] == "region_literals",
        "a stale region_version must never feed the fast lane: {page}"
    );
    ensure!(
        page["result"]["complete"] == true,
        "the legacy fallback keeps the exact strict answer: {page}"
    );

    // A missing marks row (never published) is the same pending gap.
    let writer = Connection::open(bridge.db.to_string_lossy())?;
    writer.execute("DELETE FROM viewer_search_region_marks WHERE conversation_id=1")?;
    drop(writer);
    let page = search(&mut bridge, json!({"query":"quux"}))?;
    ensure!(
        page["ok"] == false && page["error"]["kind"] == "facts_pending",
        "a missing marks row must refuse facts_pending: {page}"
    );
    bridge.shutdown()
}

/// Stage 1 (v): witness discovery runs for the emitted page's sessions
/// only — bounded by `max_matches_per_session`, anchored, snippet-bearing,
/// with a per-item `witness_count` receipt — and the one deliberate
/// relaxation: a doc-claimed member the region text cannot reproduce is
/// EMITTED with `witness_count=0` plus a page-level warning, never a
/// whole-page refusal and never a silent member.
#[test]
fn search_sessions_fast_path_witnesses_and_drift_annotation() -> Result<()> {
    let mut bridge = gold_harness()?;

    let page = search(&mut bridge, json!({"query":"quux"}))?;
    assert_members(&page, &[3, 5])?;
    let matches = page["result"]["matches"].as_object().expect("matches");
    let s3 = matches
        .get("3")
        .and_then(Value::as_array)
        .expect("S3 witnesses");
    ensure!(!s3.is_empty(), "S3 must carry witnesses: {page}");
    ensure!(
        s3.iter()
            .any(|m| m["location"] == "tools" && m["message_idx"] == json!(2)),
        "expected a tools witness bound to message idx 2: {s3:?}"
    );
    ensure!(
        s3.iter().all(|m| m["anchor_status"] == "verified"),
        "witnesses must bind canonical message coordinates: {s3:?}"
    );
    let s5 = matches
        .get("5")
        .and_then(Value::as_array)
        .expect("S5 witnesses");
    ensure!(
        s5.iter().any(|m| m["snippet"]
            .as_str()
            .is_some_and(|snippet| snippet.contains("quux"))),
        "S5's chat witness must carry a snippet: {s5:?}"
    );
    let s3_item = result_item(&page, 3)?;
    ensure!(
        s3_item["witness_count"].as_i64() == Some(s3.len() as i64),
        "witness_count must match the delivered witness list: {s3_item}"
    );

    // The bound: max_matches_per_session caps discovery per session.
    let page = search(
        &mut bridge,
        json!({"query":"quux","max_matches_per_session":2}),
    )?;
    assert_members(&page, &[3, 5])?;
    let s3 = page["result"]["matches"]["3"]
        .as_array()
        .expect("S3 witnesses");
    ensure!(
        s3.len() == 2,
        "witness discovery must stop at max_matches_per_session: {s3:?}"
    );
    let s3_item = result_item(&page, 3)?;
    ensure!(
        s3_item["witness_count"] == 2,
        "witness_count must report the delivered bound: {s3_item}"
    );

    // The drift case: the session doc gates a member the regions cannot
    // reproduce textually. Emitted, warned, annotated — never refused. The
    // lexical documents are left intact while S3's canonical rows and
    // persisted fragments lose the committed token, simulating the stale or
    // divergent index state this relaxation exists for.
    let writer = Connection::open(bridge.db.to_string_lossy())?;
    writer.execute(
        "UPDATE messages SET content = replace(content, 'deploy', 'xxxx') \
         WHERE conversation_id = 3",
    )?;
    writer.execute(
        "UPDATE viewer_search_regions \
         SET indexed_text = replace(indexed_text, 'deploy', 'xxxx') \
         WHERE conversation_id = 3 AND indexed_text IS NOT NULL",
    )?;
    drop(writer);
    let page = search(
        &mut bridge,
        json!({"ast":{"type":"term","value":"deploy","exact":true}}),
    )?;
    ensure!(
        page["ok"] == true,
        "an n-gram drift hit must not refuse the strict page: {page}"
    );
    ensure!(
        ids(&page) == vec![3],
        "the doc-claimed member is emitted exactly: {page}"
    );
    ensure!(
        page["result"]["membership_source"] == "session_scope_docs",
        "the drift annotation rides the fast-lane receipt: {page}"
    );
    let s3_item = result_item(&page, 3)?;
    ensure!(
        s3_item["witness_count"] == 0,
        "no textual witness reproduces the n-gram hit: {s3_item}"
    );
    let warnings = page["result"]["warnings"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    ensure!(
        warnings.iter().any(|w| w == "witnesses_not_reproduced"),
        "the drift must carry a page-level warning, never silence: {page}"
    );
    ensure!(
        page["result"]["matches"]
            .as_object()
            .is_some_and(|m| m.get("3").is_none()),
        "a session with no reproduced witness carries no witness list: {page}"
    );
    bridge.shutdown()
}

/// Stage 1 (vi): the composition boundary. Same-block ANDs, multi-token
/// literals, exact phrases, non-ASCII literals, literal×region-predicate
/// ANDs and literal-free plans keep the per-region semantics on the legacy
/// lane (`membership_source` = `region_literals`) — the fast path must
/// never silently change what `foo AND bar` means. An OR over a fast
/// literal and a region predicate stays fast: OR truth is per-arm.
#[test]
fn search_sessions_fast_path_boundary_stays_legacy() -> Result<()> {
    let mut bridge = gold_harness()?;

    // Two positive literals under AND carry same-block semantics the
    // session docs cannot express.
    let page = search(&mut bridge, json!({"query":"foo AND bar"}))?;
    assert_members(&page, &[1])?;
    ensure!(
        page["result"]["membership_source"] == "region_literals",
        "two-positive-literal ANDs keep same-block semantics on the legacy lane: {page}"
    );

    // Multi-token non-exact literal (mcp-server → tokens mcp+server).
    let page = search(&mut bridge, json!({"query":"mcp-server"}))?;
    assert_members(&page, &[1])?;
    ensure!(
        page["result"]["membership_source"] == "region_literals",
        "multi-token literals stay on the legacy lane: {page}"
    );

    // Exact phrase: legacy.
    let page = search(&mut bridge, json!({"query":"\"foo bar\""}))?;
    assert_members(&page, &[1])?;
    ensure!(
        page["result"]["membership_source"] == "region_literals",
        "exact phrases stay on the legacy lane: {page}"
    );

    // Non-ASCII literal: invisible to the analyzer, ungated evaluation.
    let page = search(&mut bridge, json!({"query":"кириллица"}))?;
    assert_members(&page, &[])?;
    ensure!(
        page["result"]["membership_source"] == "region_literals",
        "non-ASCII literals stay on the legacy lane: {page}"
    );

    // A literal ANDed with a region-level predicate keeps region truth.
    let page = search(&mut bridge, json!({"query":"in:tools quux"}))?;
    assert_members(&page, &[3])?;
    ensure!(
        page["result"]["membership_source"] == "region_literals",
        "literal×scope ANDs stay on the legacy lane: {page}"
    );
    let page = search(&mut bridge, json!({"query":"tool:Bash quux"}))?;
    assert_members(&page, &[3])?;
    ensure!(
        page["result"]["membership_source"] == "region_literals",
        "literal×tool ANDs stay on the legacy lane: {page}"
    );

    // A literal-free plan has no session-doc work: legacy.
    let page = search(&mut bridge, json!({"query":"NOT tool:Bash"}))?;
    assert_members(&page, &[1, 2, 4, 5, 7])?;
    ensure!(
        page["result"]["membership_source"] == "region_literals",
        "literal-free plans stay on the legacy lane: {page}"
    );

    // OR over a fast literal and a region predicate: per-arm truth, fast.
    let page = search(&mut bridge, json!({"query":"foo OR has:error"}))?;
    assert_members(&page, &[1, 2, 3])?;
    ensure!(
        page["result"]["membership_source"] == "session_scope_docs",
        "OR over a fast literal and a region predicate stays fast: {page}"
    );
    bridge.shutdown()
}

/// Stage 1 (vii): the fast path inherits the generation-bound cursor. A
/// canonical commit between two pages moves the bound generation — the
/// continuation is a typed `cursor_expired`, never a mixed-generation page,
/// and fresh first pages stay exact.
#[test]
fn search_sessions_fast_path_stale_generation_cursor_refused() -> Result<()> {
    let mut bridge = gold_harness()?;
    // Canonical observers make a second connection's commit bump
    // `canonical_revision` (the same mechanics as the legacy mid-index
    // test).
    let writer = Connection::open(bridge.db.to_string_lossy())?;
    revisions::ensure_observers(&writer)?;
    drop(writer);

    let page1 = search(
        &mut bridge,
        json!({"query":"quux","limit":1,"sort":"updated_desc"}),
    )?;
    ensure!(page1["ok"] == true, "page1 refused: {page1}");
    ensure!(
        page1["result"]["membership_source"] == "session_scope_docs",
        "the paginated fast plan must report its lane: {page1}"
    );
    let cursor = page1["result"]["next_cursor"]
        .as_str()
        .expect("quux fixture must paginate at limit=1")
        .to_owned();

    // Mid-index: a guarded conversations-UPDATE on a SECOND connection
    // bumps canonical_revision inside its commit.
    let writer = Connection::open(bridge.db.to_string_lossy())?;
    writer.execute("UPDATE conversations SET title='fast path retitle' WHERE id=1")?;
    drop(writer);

    let page2 = search(
        &mut bridge,
        json!({"query":"quux","limit":1,"sort":"updated_desc","cursor":cursor}),
    )?;
    ensure!(
        page2["ok"] == false && page2["error"]["kind"] == "cursor_expired",
        "a moved generation must expire the fast-path cursor: {page2}"
    );

    // The lane stays live: a fresh first page still serves exact membership.
    let fresh = search(&mut bridge, json!({"query":"quux"}))?;
    assert_members(&fresh, &[3, 5])?;
    bridge.shutdown()
}

/// Stage 1 (viii): lazy fragments. The universe load is structural-only —
/// `indexed_text` never rides it — and every derived/meta snippet stays
/// byte-identical to the eager loader's answer on this same fixture (the
/// golden snippets were captured from the incumbent loader before the
/// change). `fragments_loaded` receipts the lazy reads. Stage 1b extends
/// the receipts: `region_rows_loaded` counts only what the request read
/// (page sessions on the fast lane, gated seeks on the legacy lane), and
/// `region_load_mode`/`region_load_reason` name the strategy and, for the
/// structural fallback, its cause.
#[test]
fn search_sessions_lazy_fragments_equivalence() -> Result<()> {
    let mut bridge = gold_harness()?;

    // Fast lane + meta fragment: the notes snippet hydrates lazily.
    let page = search(&mut bridge, json!({"query":"fluxcap"}))?;
    assert_members(&page, &[1])?;
    ensure!(
        page["result"]["diagnostics"]["fragments_loaded"]
            .as_u64()
            .is_some(),
        "the lazy-fragment lane must receipt its fragment reads: {page}"
    );
    let witnesses = page["result"]["matches"]["1"]
        .as_array()
        .expect("S1 witnesses");
    ensure!(
        witnesses
            .iter()
            .any(|m| m["snippet"] == json!("the fluxcap release note")),
        "fluxcap snippet must stay byte-identical: {witnesses:?}"
    );
    let s1_item = result_item(&page, 1)?;
    ensure!(
        s1_item["witness_count"].as_i64() == Some(witnesses.len() as i64),
        "witness_count must match the delivered list: {s1_item}"
    );

    // Legacy lane + derived fragment: the thinking snippet is unchanged.
    let page = search(&mut bridge, json!({"query":"in:thinking zeta"}))?;
    assert_members(&page, &[4])?;
    let witnesses = page["result"]["matches"]["4"]
        .as_array()
        .expect("S4 witnesses");
    ensure!(
        witnesses
            .iter()
            .any(|m| m["snippet"] == json!("pondering zeta")),
        "zeta snippet must stay byte-identical: {witnesses:?}"
    );

    // Legacy lane + derived fragment: the artifacts attachment path.
    let page = search(&mut bridge, json!({"query":"in:artifacts evidence"}))?;
    assert_members(&page, &[7])?;
    let witnesses = page["result"]["matches"]["7"]
        .as_array()
        .expect("S7 witnesses");
    ensure!(
        witnesses
            .iter()
            .any(|m| m["snippet"] == json!("/tmp/evidence.png")),
        "evidence snippet must stay byte-identical: {witnesses:?}"
    );

    // Legacy lane + meta fragment: the subagents descriptor.
    let page = search(&mut bridge, json!({"query":"in:subagents zephyr"}))?;
    assert_members(&page, &[1])?;
    let witnesses = page["result"]["matches"]["1"]
        .as_array()
        .expect("S1 witnesses");
    ensure!(
        witnesses.iter().any(|m| m["snippet"]
            == json!("subagent worker zephyr\ns-1-chat/subagents/agent-worker.jsonl")),
        "zephyr snippet must stay byte-identical: {witnesses:?}"
    );

    // Stage 1b receipts. "foo" rides the fast lane, so its region read is
    // the EMITTED page's sessions only (S1 + S2) — and since 2026-11-11
    // (B), gated further by foo's raw Quill slots: exactly the two chat
    // regions carrying foo, a strict subset of the emitted sessions'
    // structural rows (the COUNT(*) below). `region_rows_loaded` reflects
    // exactly what was read, and `region_load_mode` names the strategy.
    // A zero-hit or deeper page never pays for sessions it did not emit.
    let structural_rows: i64 = {
        let writer = Connection::open(bridge.db.to_string_lossy())?;
        writer
            .query_row("SELECT COUNT(*) FROM viewer_search_regions WHERE conversation_id IN (1,2)")?
            .get_typed(0)?
    };
    let page = search(&mut bridge, json!({"query":"foo"}))?;
    let gated_rows = page["result"]["diagnostics"]["region_rows_loaded"].as_u64();
    ensure!(
        gated_rows == Some(2) && gated_rows <= Some(structural_rows as u64),
        "the gated page load reads foo's two chat regions, never the full \
         structural set ({structural_rows}): {page}"
    );
    ensure!(
        page["result"]["diagnostics"]["region_load_mode"] == json!("emitted_page_sessions"),
        "the fast lane must receipt its page-time region load: {page}"
    );
    // A structural-fallback plan (a block-domain predicate — `scope` here)
    // keeps today's eager load: every persisted universe row is counted
    // (S6 is outside the default browse universe), the mode names the
    // fallback and the reason names its cause.
    let expected_rows: i64 = {
        let writer = Connection::open(bridge.db.to_string_lossy())?;
        writer
            .query_row("SELECT COUNT(*) FROM viewer_search_regions WHERE conversation_id != 6")?
            .get_typed(0)?
    };
    let page = search(&mut bridge, json!({"query":"in:thinking zeta"}))?;
    ensure!(
        page["result"]["diagnostics"]["region_rows_loaded"].as_u64() == Some(expected_rows as u64),
        "the structural fallback must still count every row: {page}"
    );
    ensure!(
        page["result"]["diagnostics"]["region_load_mode"] == json!("universe_structural")
            && page["result"]["diagnostics"]["region_load_reason"]
                == json!("region_domain_predicate"),
        "the structural fallback must receipt its mode and reason: {page}"
    );
    // A legacy gated plan (two single-token conjuncts are not
    // fast-lane-composable) reads ONLY the gated rows: strictly fewer than
    // the universe unless every region is gated.
    let page = search(&mut bridge, json!({"query":"foo bar"}))?;
    ensure!(
        page["result"]["diagnostics"]["region_load_mode"] == json!("gated_quill_seeks"),
        "the legacy gated lane must receipt its seek strategy: {page}"
    );
    let gated_rows = page["result"]["diagnostics"]["region_rows_loaded"]
        .as_u64()
        .unwrap_or(0);
    ensure!(
        gated_rows <= expected_rows as u64,
        "gated seeks must never read more than the universe: {page}"
    );
    bridge.shutdown()
}

/// Stage 1b: on-demand region loading — A/B equivalence against the Stage 1
/// eager universe loader (commit 87822ef2), pinned on this gold fixture.
///
/// The pinned digests ARE the Stage 1 answers for this corpus: the same
/// corpus ran against the 87822ef2 tree before the Stage 1b change and the
/// full responses were captured (receipt:
/// `.scratch/glm/2026-11-10-session-scope-docs/` — stage1 capture
/// `stage1_true_answers.json`, Stage 1b capture `stage1b_run_r1.json`; the
/// digests below are the Stage 1 values, and the two captures agree
/// byte-for-byte). Each digest covers the WHOLE response minus per-run
/// fields only (`result.diagnostics`, `result.archive_stamp` — the harness
/// tempdir path + inode, `result.catalog_revision` — a hash over that path,
/// `result.index_epoch` + `result.next_cursor` — fresh per harness index),
/// so members, witnesses, snippets, scores, verdicts, warnings and cursor
/// resumption all ride the pin.
///
/// The pinned DIGESTS are the unchanging contract: members, witnesses,
/// snippets, scores, verdicts, warnings and cursor resumption must be
/// byte-identical across every region-read strategy change. The counters
/// (`region_rows_loaded`, `regions_hydrated`, `messages_hydrated`,
/// `fragments_loaded`, `verification_bytes_scanned`) are per-strategy
/// RECEIPTS — only what was actually read. 2026-11-11 (B) gates the fast
/// lane's page-time witness discovery by the claims' raw Quill slots: a
/// fast-lane pin reads only its claim-gated rows (structural rows ->
/// gated rows; verification bytes -> 0 where the bounded-window shortcut
/// proves the member), while every legacy-lane pin keeps its receipts
/// unchanged. `region_load_mode`/`
/// `region_load_reason` name the strategy (fast lane:
/// `emitted_page_sessions`; legacy lane: `gated_quill_seeks`; seek lane:
/// `block_predicate_seeks`; fallback plans: `universe_structural` +
/// reason).
///
/// 2026-11-11, fork rev bb7d899a (literal-drop, pinned by the committed
/// `[patch.crates-io]` table): the fork still lowers every non-CJK bare-term
/// literal to `Term(searchable) OR Glob(content, term*)`, but the glob arm
/// now drops its own literal from the expansion AFTER the cap — a doc whose
/// only glob match is the literal itself keeps its stock-quill score. On
/// this fixture corpus no term has a true prefix extension beyond the
/// 4-KiB prefix window, so ALL eight bare-term pins (`foo`, `fluxcap`,
/// `quux` limit-1, `foo bar`, `in:thinking zeta`, the tool=Bash∧quux AST
/// pin, `foo`+tag and the page-2 cursor walk) reverted byte-for-byte to the
/// stock-quill Stage 1 digests, verified by a collector re-capture whose
/// receipts — membership verdicts, hit sets, load mode/reason/rows,
/// hydration counters — were identical for every pin; only the score lines
/// had moved under the earlier rev (ce5f1bd6), which scored the self-literal
/// glob match +1.0. The `search score` golden reverted to main's exact
/// value in the same motion. Fixtures whose terms DO own prefix extensions
/// beyond the window will pin genuinely new digests — that is the fork's
/// recall gain, not drift — so a future pin change must first prove the
/// hit-set delta is exactly the extension matches.
#[test]
fn search_sessions_on_demand_regions_equivalence() -> Result<()> {
    struct CorpusPin {
        request: Value,
        digest: &'static str,
        mode: Option<&'static str>,
        reason: Option<&'static str>,
        rows: Option<u64>,
        regions_hydrated: Option<u64>,
        messages_hydrated: Option<u64>,
        fragments_loaded: Option<u64>,
        verification_bytes: Option<u64>,
    }
    let corpus = vec![
        CorpusPin {
            // 2026-11-11 (B): the page load is gated by foo's raw Quill
            // slots — S1+S2's two chat regions alone (was 9 structural
            // rows). Both witnesses verify through the bounded-window
            // shortcut (0 verification bytes) and the snippets re-hydrate
            // the same two canonical regions (verify + snippet = 2
            // regions x 2 sessions). The answer digest is the pre-(B)
            // capture, byte-identical.
            request: json!({"query":"foo"}),
            digest: "3ce288711dc3cbb63dcd8c53fecb5a1c6e54c967aa5c1224b6f0428f4aa5e5af",
            mode: Some("emitted_page_sessions"),
            reason: None,
            rows: Some(2),
            regions_hydrated: Some(4),
            messages_hydrated: Some(4),
            fragments_loaded: Some(0),
            verification_bytes: Some(0),
        },
        CorpusPin {
            // 2026-11-11 (B): claims-empty (a pure NOT carries no positive
            // literal claim) — the page loads NOTHING (was 16 structural
            // rows). The digest is unchanged: matches, witnesses and
            // verdicts never depended on the load.
            request: json!({"query":"NOT quux"}),
            digest: "bf524b0ce5c324a9900b4aadba5408d6e993ec2452ceaef0a63e6ed35b798c80",
            mode: Some("emitted_page_sessions"),
            reason: None,
            rows: Some(0),
            regions_hydrated: Some(0),
            messages_hydrated: Some(0),
            fragments_loaded: Some(0),
            verification_bytes: Some(0),
        },
        CorpusPin {
            // 2026-11-11 (B): fluxcap's slot is S1's notes region alone
            // (was 6 structural rows); it is fragment-backed, so it is
            // verified and snippet-hydrated through the fragment read
            // (no bounded-window shortcut for non-canonical regions, but
            // fragment-backed regions never pay verification bytes).
            request: json!({"query":"fluxcap"}),
            digest: "0f66a3d8ddac7edf445db0f8fdece67029bc918d9cfff2dfcd581bcbaa2fe687",
            mode: Some("emitted_page_sessions"),
            reason: None,
            rows: Some(1),
            regions_hydrated: Some(2),
            messages_hydrated: Some(0),
            fragments_loaded: Some(1),
            verification_bytes: Some(0),
        },
        CorpusPin {
            // Refused before evaluation: the typed error envelope is the
            // pinned answer; no diagnostics object exists to pin.
            request: json!({"query":"foo","limit":0}),
            digest: "0245e06d26c32690ebb232b6328e30b64824cda5df17b0f9f3f178699ea19297",
            mode: None,
            reason: None,
            rows: None,
            regions_hydrated: None,
            messages_hydrated: None,
            fragments_loaded: None,
            verification_bytes: None,
        },
        CorpusPin {
            // 2026-11-11 (B): the emitted page-1 session's quux slot is its
            // chat region alone (was 2 structural rows); the bounded-window
            // shortcut proves the member without full-text bytes, and the
            // snippet re-hydrates the same canonical region (verify +
            // snippet = 2 region reads, 2 message reads).
            request: json!({"query":"quux","limit":1,"sort":"updated_desc"}),
            digest: "e976e9d59d4547635f9aede4a954d96bf75183d4b744cb1db843ce12032897f9",
            mode: Some("emitted_page_sessions"),
            reason: None,
            rows: Some(1),
            regions_hydrated: Some(2),
            messages_hydrated: Some(2),
            fragments_loaded: Some(0),
            verification_bytes: Some(0),
        },
        CorpusPin {
            // Two single-token conjuncts are not fast-lane composable:
            // the legacy lane reads ONLY the gated rows.
            request: json!({"query":"foo bar"}),
            digest: "2d8b49f14d0c9defc2273d76b214e9926dcf108be7a47c547c2bf57e395bfdca",
            mode: Some("gated_quill_seeks"),
            reason: None,
            rows: Some(3),
            regions_hydrated: Some(6),
            messages_hydrated: Some(6),
            fragments_loaded: Some(0),
            verification_bytes: Some(0),
        },
        CorpusPin {
            request: json!({"query":"\"combined request\""}),
            digest: "38efbed035f58a43d4bf4b801ded4417e381a6536b48d76bb9cb5a1f1e13d86d",
            mode: Some("gated_quill_seeks"),
            reason: None,
            rows: Some(1),
            regions_hydrated: Some(2),
            messages_hydrated: Some(2),
            fragments_loaded: Some(0),
            verification_bytes: Some(0),
        },
        CorpusPin {
            request: json!({"query":"in:thinking zeta"}),
            digest: "9051564078f5bb9d4cc9b284d255d31122ba8c004916aa382e4f8c6913502b68",
            mode: Some("universe_structural"),
            reason: Some("region_domain_predicate"),
            rows: Some(23),
            regions_hydrated: Some(2),
            messages_hydrated: Some(0),
            fragments_loaded: Some(1),
            verification_bytes: Some(0),
        },
        CorpusPin {
            // 2026-11-11 (A): `tool:Bash ∧ quux` seeks — the quux gates load
            // their resident rows (3: S3's m2:chat + S3's tool region + S5's
            // chat region) and the tool predicate's seek re-reads S3's Bash
            // row (1) — `region_rows_loaded` counts reads, not distinct
            // rows. The answer (digest) is the Stage 1 capture,
            // byte-identical.
            request: json!({"ast":{"type":"and","children":[
                {"type":"filter","field":"tool","op":"EQ","value":"Bash"},
                {"type":"term","value":"quux"}]}}),
            digest: "dd111cb9e74ccc47dff15c09fb06a486f889aab3d5a6e86303bdff05bcf918db",
            mode: Some("block_predicate_seeks"),
            reason: None,
            rows: Some(4),
            regions_hydrated: Some(3),
            messages_hydrated: Some(1),
            fragments_loaded: Some(1),
            verification_bytes: Some(0),
        },
        CorpusPin {
            // 2026-11-11 (A): exit:2 — one filtered read over the
            // unindexed exit_code column (the seek's SQL applies the
            // comparison) returning S3's single exit row.
            request: json!({"ast":{"type":"filter","field":"exit","op":"EQ","value":2}}),
            digest: "a8e7f6fde3072ce81662cc2ab23330a268e4833b07ea8b43b53c57185afddb93",
            mode: Some("block_predicate_seeks"),
            reason: None,
            rows: Some(1),
            regions_hydrated: Some(0),
            messages_hydrated: Some(0),
            fragments_loaded: Some(0),
            verification_bytes: Some(0),
        },
        CorpusPin {
            // 2026-11-11 (A): has_mcp — the mcp-named vocabulary seek over
            // tool_name returns zero rows on this fixture (no mcp/`/`
            // tool name; S1's membership rides its `mcp-server` tag, so
            // named-reads are zero and NO probe exists for has_mcp).
            request: json!({"ast":{"type":"filter","field":"has_mcp","op":"EQ","value":true}}),
            digest: "4817f5d0dcc866e43c5acc2e9ebe8cb998d384d15eef81374dcd218b52125eb2",
            mode: Some("block_predicate_seeks"),
            reason: None,
            rows: Some(0),
            regions_hydrated: Some(0),
            messages_hydrated: Some(0),
            fragments_loaded: Some(0),
            verification_bytes: Some(0),
        },
        CorpusPin {
            // A non-ASCII literal cannot be index-gated: the whole region
            // inventory stays honest evidence (ungated structural path).
            request: json!({"query":"жжж"}),
            digest: "9798dfd5f20aea62b1ffb2f2e846b70a4b0fafc216e4e0b7b77ca6816b3736b6",
            mode: Some("universe_structural"),
            reason: Some("ungated_literal"),
            rows: Some(23),
            regions_hydrated: Some(13),
            messages_hydrated: Some(0),
            fragments_loaded: Some(6),
            verification_bytes: Some(159),
        },
        CorpusPin {
            // Zero hits: NO region row is read at all — the request's
            // region cost is zero, not the universe size.
            request: json!({"query":"wumpus"}),
            digest: "f00b3478e8790d67250cfd0a88e93acf7d59548a48ae44915c097a4622e75963",
            mode: Some("emitted_page_sessions"),
            reason: None,
            rows: Some(0),
            regions_hydrated: Some(0),
            messages_hydrated: Some(0),
            fragments_loaded: Some(0),
            verification_bytes: Some(0),
        },
        CorpusPin {
            // No literals at all: nothing is gated, nothing is read.
            request: json!({"query":null}),
            digest: "209414278977ba923879c4054d3797f887eca11d0583c5aa9abf58c5c488d230",
            mode: Some("gated_quill_seeks"),
            reason: None,
            rows: Some(0),
            regions_hydrated: Some(0),
            messages_hydrated: Some(0),
            fragments_loaded: Some(0),
            verification_bytes: Some(0),
        },
        CorpusPin {
            // 2026-11-11 (B): the tag filter narrows the page to S1, whose
            // foo slot is its chat region alone (was 6 structural rows);
            // shortcut-verified (0 bytes) + snippet re-hydration.
            request: json!({"query":"foo","filters":{"tag":"release-blocker"}}),
            digest: "33735262963a99f8a4bc7714827218241499748aca3eec5b5bb09fde87bd32e2",
            mode: Some("emitted_page_sessions"),
            reason: None,
            rows: Some(1),
            regions_hydrated: Some(2),
            messages_hydrated: Some(2),
            fragments_loaded: Some(0),
            verification_bytes: Some(0),
        },
        // -----------------------------------------------------------------
        // 2026-11-11 strict-search-seeks (A): block-domain predicates seek
        // instead of scanning. Every pin below keeps its Stage 1 ANSWER
        // byte-for-byte (the digest is the pre-change capture); only the
        // region-read strategy moves: `region_load_mode` becomes
        // `block_predicate_seeks` and `region_rows_loaded` drops from the
        // whole universe (23 rows) to the rows the predicates' SQL seeks
        // returned — the RED assertion that failed before the change.
        // -----------------------------------------------------------------
        CorpusPin {
            // Session-domain tool predicate, no literals: no gates, no
            // probes (no session blocks tools coverage on this fixture) —
            // the only rows read are the tool_name-seek's Bash rows (S3's
            // one tool region).
            request: json!({"query":"tool:Bash"}),
            digest: "a8e7f6fde3072ce81662cc2ab23330a268e4833b07ea8b43b53c57185afddb93",
            mode: Some("block_predicate_seeks"),
            reason: None,
            rows: Some(1),
            regions_hydrated: Some(0),
            messages_hydrated: Some(0),
            fragments_loaded: Some(0),
            verification_bytes: Some(0),
        },
        CorpusPin {
            // file: — vocabulary-distinct paths matched by the unchanged
            // like_match, then one file_path seek: S7's attachment region.
            request: json!({"query":"file:evidence.png"}),
            digest: "8f076b0d07c16c6cda6855c898e6d1d7cc0b8734c9de2e048a9e780f3e275e88",
            mode: Some("block_predicate_seeks"),
            reason: None,
            rows: Some(1),
            regions_hydrated: Some(0),
            messages_hydrated: Some(0),
            fragments_loaded: Some(0),
            verification_bytes: Some(0),
        },
        CorpusPin {
            request: json!({"query":"has:error"}),
            digest: "a8e7f6fde3072ce81662cc2ab23330a268e4833b07ea8b43b53c57185afddb93",
            mode: Some("block_predicate_seeks"),
            reason: None,
            rows: Some(1),
            regions_hydrated: Some(0),
            messages_hydrated: Some(0),
            fragments_loaded: Some(0),
            verification_bytes: Some(0),
        },
        CorpusPin {
            request: json!({"query":"error:tool"}),
            digest: "a8e7f6fde3072ce81662cc2ab23330a268e4833b07ea8b43b53c57185afddb93",
            mode: Some("block_predicate_seeks"),
            reason: None,
            rows: Some(1),
            regions_hydrated: Some(0),
            messages_hydrated: Some(0),
            fragments_loaded: Some(0),
            verification_bytes: Some(0),
        },
        CorpusPin {
            // Negated tool predicate: the inner predicate's seek is the
            // whole region read; the Not collapses the sets, so the answer
            // is the complement verdict byte-for-byte.
            request: json!({"query":"NOT tool:Bash"}),
            digest: "7c0e00134812ec8a4a06d4b6ef41922ec99a0fa9ce92dc7431e69c91308c693b",
            mode: Some("block_predicate_seeks"),
            reason: None,
            rows: Some(1),
            regions_hydrated: Some(0),
            messages_hydrated: Some(0),
            fragments_loaded: Some(0),
            verification_bytes: Some(0),
        },
        CorpusPin {
            // OR mix: two distinct predicates, two seeks, both hitting the
            // same S3 region — the receipt counts the rows each seek
            // returned (2 reads of 1 physical row).
            request: json!({"query":"tool:Bash OR has:error"}),
            digest: "a8e7f6fde3072ce81662cc2ab23330a268e4833b07ea8b43b53c57185afddb93",
            mode: Some("block_predicate_seeks"),
            reason: None,
            rows: Some(2),
            regions_hydrated: Some(0),
            messages_hydrated: Some(0),
            fragments_loaded: Some(0),
            verification_bytes: Some(0),
        },
        CorpusPin {
            // Same-block AND of TWO positive seekable predicates stays on
            // the eager structural lane: the narrowed sets are exact under
            // AND only for at most one predicate atom per AND node (the
            // UP∩K cross terms of a second predicate cannot be proven by
            // value seeks), so the shape falls back and receipts why.
            request: json!({"query":"tool:Bash AND error:tool"}),
            digest: "a8e7f6fde3072ce81662cc2ab23330a268e4833b07ea8b43b53c57185afddb93",
            mode: Some("universe_structural"),
            reason: Some("block_predicate_same_block_and"),
            rows: Some(23),
            regions_hydrated: Some(0),
            messages_hydrated: Some(0),
            fragments_loaded: Some(0),
            verification_bytes: Some(0),
        },
        CorpusPin {
            // has_mcp joined with a literal rides the FAST lane: the
            // seek lane replaces the eager universe load underneath it
            // (has_mcp's `named` evidence comes from the mcp-named seek;
            // no probe — its Unknown is coverage-conditional), so the
            // region rows read are the emitted page's structural load
            // alone, and the fast-lane receipt stays
            // `emitted_page_sessions`.
            request: json!({"query":"has:mcp foo"}),
            // 2026-11-11 (B): same shape as the foo+tag pin — the page
            // narrows to S1 and foo's slot is its chat region (was 6
            // structural rows); shortcut-verified + snippet re-hydrated.
            digest: "aeb909b67b2f7b270b328b5984d373975f0dc705c6170d2f4a7c632b5d3fe989",
            mode: Some("emitted_page_sessions"),
            reason: None,
            rows: Some(1),
            regions_hydrated: Some(2),
            messages_hydrated: Some(2),
            fragments_loaded: Some(0),
            verification_bytes: Some(0),
        },
    ];
    let mut bridge = gold_harness()?;
    let digest_of = |page: &Value| -> Result<String> {
        let mut stripped = page.clone();
        // The top-level `id` is the harness's sequential request counter —
        // transport plumbing, not answer content. Covering it made every
        // digest depend on its POSITION in the corpus: adding the
        // block-predicate pins shifted the quux page-2 walk's id 116 -> 124
        // and broke the committed page-2 pin on a byte-identical answer
        // (reproduced on the pre-change tree: both computed
        // 78e0d8a0ac9d9d5bb0d14e01db4859da0ba0a099e3550c1cf1d030fa9cf0f2a4).
        // A reply-id echo divergence cannot hide here: `search` matches
        // replies by id, so a broken echo fails the test by timeout long
        // before any digest is compared.
        if let Some(object) = stripped.as_object_mut() {
            object.remove("id");
        }
        if let Some(result) = stripped.get_mut("result").and_then(|r| r.as_object_mut()) {
            result.remove("diagnostics");
            result.remove("archive_stamp");
            result.remove("catalog_revision");
            result.remove("index_epoch");
            result.remove("next_cursor");
            // 2026-11-13: every item now carries the bounded-preview facts
            // (`title_truncated`/`title_bytes`). No corpus title exceeds
            // the preview budget, so each item must report the
            // not-truncated pair; it is checked here and then removed,
            // which keeps every Stage 1 digest pinned byte-for-byte over
            // the rest of the answer.
            if let Some(items) = result.get_mut("items").and_then(|i| i.as_array_mut()) {
                for item in items {
                    let item = item.as_object_mut().expect("search item object");
                    ensure!(
                        // shift_remove keeps the remaining key order (the
                        // map preserves insertion order; remove() swaps).
                        item.shift_remove("title_truncated") == Some(json!(false))
                            && item.shift_remove("title_bytes") == Some(Value::Null),
                        "corpus item must report an untruncated title preview: {item:?}"
                    );
                }
            }
        }
        Ok(blake3::hash(&serde_json::to_vec(&stripped)?)
            .to_hex()
            .to_string())
    };
    for pin in &corpus {
        let page = search(&mut bridge, pin.request.clone())?;
        let digest = digest_of(&page)?;
        ensure!(
            digest == pin.digest,
            "Stage 1b diverged from the Stage 1 answer for {:?} (computed {digest}): {page}",
            pin.request
        );
        let diag = &page["result"]["diagnostics"];
        if let Some(mode) = pin.mode {
            ensure!(
                diag["region_load_mode"] == json!(mode),
                "region_load_mode receipt for {:?}: {page}",
                pin.request
            );
            ensure!(
                match pin.reason {
                    Some(reason) => diag["region_load_reason"] == json!(reason),
                    None => diag["region_load_reason"].is_null(),
                },
                "region_load_reason receipt for {:?}: {page}",
                pin.request
            );
            ensure!(
                diag["region_rows_loaded"].as_u64() == pin.rows,
                "region_rows_loaded receipt for {:?}: {page}",
                pin.request
            );
            ensure!(
                diag["regions_hydrated"].as_u64() == pin.regions_hydrated
                    && diag["messages_hydrated"].as_u64() == pin.messages_hydrated
                    && diag["fragments_loaded"].as_u64() == pin.fragments_loaded
                    && diag["verification_bytes_scanned"].as_u64() == pin.verification_bytes,
                "hydration counters must stay identical to Stage 1 for {:?}: {page}",
                pin.request
            );
        } else {
            ensure!(
                page["ok"] == false && diag.is_null(),
                "the refused shape must carry no diagnostics: {page}"
            );
        }
    }
    // Cursor page 2 of the quux walk: the page-2 session's regions load at
    // ITS page time — resumption answers are byte-identical too.
    let page1 = search(
        &mut bridge,
        json!({"query":"quux","limit":1,"sort":"updated_desc"}),
    )?;
    let cursor = page1["result"]["next_cursor"]
        .as_str()
        .map(str::to_owned)
        .expect("page 1 cursor");
    let page2 = search(
        &mut bridge,
        json!({"query":"quux","limit":1,"sort":"updated_desc","cursor":cursor}),
    )?;
    let digest2 = digest_of(&page2)?;
    ensure!(
        // 2026-11-11 (A): re-pinned id-free (the digest_of change above) —
        // the answer content is the committed Stage 1 page-2 capture.
        digest2 == "3f80b5399d339e17a0def38e5b578edac23ff30d579065d7e02ea7273b597aeb",
        "Stage 1b diverged from the Stage 1 page-2 answer (computed {digest2}): {page2}"
    );
    ensure!(
        page2["result"]["diagnostics"]["region_load_mode"] == json!("emitted_page_sessions")
            // 2026-11-11 (B): page 2's emitted session reads only its
            // quux-gated rows — the chat region + the tool region (was 5
            // structural rows). The resumption answer (digest2) is
            // unchanged.
            && page2["result"]["diagnostics"]["region_rows_loaded"].as_u64() == Some(2),
        "page 2 must load only its own session's gated regions: {page2}"
    );
    bridge.shutdown()
}

// ---------------------------------------------------------------------------
// Cooperative deadline: typed, retryable refusal — never exit(70)
// ---------------------------------------------------------------------------

/// An expired request deadline must answer THAT request with the typed
/// `deadline_exceeded` refusal — `retryable: true`, honest about the
/// incomplete enumeration, naming the phase it died in — and the same
/// bridge process must keep serving the next requests normally. The
/// refusal is a per-request answer; the process-killing watchdog stays
/// only as the last-resort backstop (see
/// `hard_backstop_still_kills_a_genuinely_stuck_request` in
/// viewer_bridge_extensions.rs). `budget.deadline_ms: 0` is the
/// wire-native way to force expiry: it refuses at the first cooperative
/// boundary, deterministically.
#[test]
fn search_sessions_deadline_refusal_is_typed_retryable_and_process_survives() -> Result<()> {
    let mut bridge = gold_harness()?;
    let refused = search(
        &mut bridge,
        json!({"query":"foo","budget":{"deadline_ms":0}}),
    )?;
    ensure!(
        refused["ok"] == false,
        "an expired deadline must refuse, never answer partially: {refused}"
    );
    ensure!(
        refused["error"]["kind"] == "deadline_exceeded",
        "expected the typed deadline_exceeded refusal, got {refused}"
    );
    ensure!(
        refused["error"]["retryable"] == true,
        "a deadline refusal is load-proportional and must be retryable: {refused}"
    );
    ensure!(
        refused["error"]["enumeration_complete"] == false,
        "a deadline refusal must never claim a complete enumeration: {refused}"
    );
    let message = refused["error"]["message"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    ensure!(
        message.contains("phase"),
        "the refusal must name the phase and completed work: {refused}"
    );
    // Process survival: the very next requests on the SAME stdio session
    // must succeed — one slow search must not take down catalog polling,
    // session reads or the other search lane (the exit-70 behavior this
    // replaces killed every lane until the supervisor restarted the bridge).
    let hello = bridge.exchange(json!({"op":"hello"}))?;
    ensure!(
        hello["ok"] == true,
        "hello must serve after a refusal: {hello}"
    );
    let catalog = bridge.exchange(json!({"op":"catalog_page","limit":10}))?;
    ensure!(
        catalog["ok"] == true,
        "catalog polling must serve after a refusal: {catalog}"
    );
    let session = bridge.exchange(json!({"op":"session","conversation_id":1}))?;
    ensure!(
        session["ok"] == true,
        "session reads must serve after a refusal: {session}"
    );
    let page = search(&mut bridge, json!({"query":"foo"}))?;
    assert_members(&page, &[1, 2])?;
    let rank = bridge.exchange(json!({"op":"rank_begin","query":"foo"}))?;
    ensure!(
        rank["ok"] == true,
        "rank must serve after a refusal: {rank}"
    );
    // The handshake documents the deadline contract: the backstop margin
    // and the retryable refusal kinds are client-visible.
    let limits = &hello["result"]["limits"];
    ensure!(
        limits["hard_backstop_grace_ms"].as_u64().is_some(),
        "hello limits must document the backstop margin: {hello}"
    );
    ensure!(
        limits["retryable_refusal_kinds"]
            .as_array()
            .is_some_and(|kinds| kinds.iter().any(|kind| kind == "deadline_exceeded")),
        "hello limits must document the retryable refusal kinds: {hello}"
    );
    bridge.shutdown()
}

/// The `search_sessions` deadline budget may only LOWER the profile limit:
/// a budget above `TIMEOUT_MS` is refused as `invalid_request`, while the
/// full `TIMEOUT_MS` budget answers normally. `0` (first-boundary refusal)
/// is legal — see the survival test above.
#[test]
fn search_sessions_deadline_budget_only_lowers_the_profile_limit() -> Result<()> {
    let mut bridge = gold_harness()?;
    let too_big = search(
        &mut bridge,
        json!({"query":"foo","budget":{"deadline_ms":10_001}}),
    )?;
    ensure!(
        too_big["ok"] == false,
        "an over-profile deadline budget must refuse: {too_big}"
    );
    ensure!(
        too_big["error"]["kind"] == "invalid_request",
        "over-profile budget must refuse as invalid_request, got {too_big}"
    );
    let full = search(
        &mut bridge,
        json!({"query":"foo","budget":{"deadline_ms":10_000}}),
    )?;
    assert_members(&full, &[1, 2])?;
    bridge.shutdown()
}

#[test]
fn search_sessions_oversized_title_lists_with_bounded_preview() -> Result<()> {
    let mut bridge = gold_harness()?;
    // One session whose title is >1 MiB must not stall or refuse the page.
    let huge_len = 1_200_006_i64;
    let writer = Connection::open(bridge.db.to_string_lossy())?;
    writer.execute_with_params(
        "UPDATE conversations SET title=?1 WHERE id=1",
        &param_slice_to_values(params![format!("{} alpha", "t".repeat(1_200_000))]),
    )?;
    drop(writer);
    let page = search(&mut bridge, json!({"query":"foo"}))?;
    ensure!(
        page["ok"] == true,
        "oversized title must not refuse/stall: {page}"
    );
    let items = page["result"]["items"].as_array().expect("items");
    let s1 = items
        .iter()
        .find(|i| i["conversation_id"] == json!(1))
        .expect("S1 must survive the page");
    let title = s1["title"].as_str().expect("title");
    ensure!(
        title.len() <= 16 * 1024,
        "bounded title, got {}",
        title.len()
    );
    ensure!(
        s1["title_truncated"] == json!(true),
        "truncation fact: {s1}"
    );
    ensure!(
        s1["title_bytes"] == json!(huge_len),
        "original length: {s1}"
    );
    bridge.shutdown()
}
