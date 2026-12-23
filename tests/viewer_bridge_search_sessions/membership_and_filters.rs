use super::*;

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

/// Codex writes a continuation rollout `rollout-<ts>-<A>_<B>.jsonl` beside
/// the original `rollout-<ts>-<A>.jsonl`; both verify to the one thread
/// identity `codex:<A>`. When both segments match a query, search must
/// emit that logical session once — folded onto the lowest matched
/// canonical id — never two items carrying the same public id.
#[test]
fn search_sessions_groups_codex_continuation_rollouts_to_one_public_id() -> Result<()> {
    let fixture = vec![
        GoldSession {
            id: 1,
            agent: "codex",
            source_id: "local",
            external_id: "2024/05/06/rollout-2024-05-06T10-00-00-aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee",
            source_path: "/home/u/.codex/sessions/2024/05/06/rollout-2024-05-06T10-00-00-aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee.jsonl",
            workspace: Some("/data/projects/alpha"),
            title: "codex thread",
            started_at: Some(1_000),
            ended_at: Some(2_000),
            origin_host: None,
            metadata: json!({"cass":{"origin":{"kind":"local"}}}),
            messages: vec![(0, MessageRole::User, "fluxcap original turn", None)],
        },
        GoldSession {
            id: 2,
            agent: "codex",
            source_id: "local",
            external_id: "2024/05/06/rollout-2024-05-06T11-00-00-aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee_99999999-8888-7777-6666-555555555555",
            source_path: "/home/u/.codex/sessions/2024/05/06/rollout-2024-05-06T11-00-00-aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee_99999999-8888-7777-6666-555555555555.jsonl",
            workspace: Some("/data/projects/alpha"),
            title: "codex thread continued",
            started_at: Some(2_000),
            ended_at: Some(3_000),
            origin_host: None,
            metadata: json!({"cass":{"origin":{"kind":"local"}}}),
            messages: vec![(0, MessageRole::User, "fluxcap continuation turn", None)],
        },
    ];
    let mut bridge = gold_harness_full(&fixture, &[])?;
    let page = search(&mut bridge, json!({"query":"fluxcap","limit":10}))?;
    ensure!(page["ok"] == true, "search refused: {page}");
    let items = page["result"]["items"].as_array().expect("items array");
    let public: Vec<&str> = items
        .iter()
        .map(|item| item["public_id"].as_str().expect("public_id"))
        .collect();
    let mut unique = public.clone();
    unique.sort_unstable();
    unique.dedup();
    ensure!(
        unique.len() == public.len(),
        "search repeated a public id across the page: {public:?}"
    );
    ensure!(
        public
            .iter()
            .filter(|p| **p == "codex:aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee")
            .count()
            == 1,
        "the codex thread must appear exactly once: {public:?}"
    );
    ensure!(
        ids(&page) == [1],
        "continuation folds onto the lowest matched canonical id: {:?}",
        ids(&page)
    );
    ensure!(
        page["result"]["total_sessions"] == 1,
        "total_sessions counts logical sessions, not rollout rows: {page}"
    );
    bridge.shutdown()
}

#[test]
fn search_sessions_requires_extension_profile() -> Result<()> {
    let mut bridge = BridgeHarness::with_conversations(&[])?;
    let page = search(&mut bridge, json!({"ast":{"type":"term","value":"foo"}}))?;
    ensure!(
        page["ok"] == false,
        "unextended archive must refuse: {page}"
    );
    ensure!(
        page["error"]["kind"] == "viewer_extensions_missing",
        "expected viewer_extensions_missing, got {page}"
    );
    bridge.shutdown()
}

#[test]
fn search_sessions_lexical_membership_and_scopes() -> Result<()> {
    let mut bridge = gold_harness()?;

    // Bare term: any region. S1 (chat) and S2 (chat) hold "foo".
    let page = search(&mut bridge, json!({"ast":{"type":"term","value":"foo"}}))?;
    assert_members(&page, &[1, 2])?;

    // Same-block AND: only S1 carries foo and bar in one block.
    let page = search(
        &mut bridge,
        json!({"ast":{"type":"and","children":[
            {"type":"term","value":"foo"},{"type":"term","value":"bar"}]}}),
    )?;
    assert_members(&page, &[1])?;

    // Equivalent DSL string must parse to the same membership.
    let page = search(&mut bridge, json!({"query":"foo AND bar"}))?;
    assert_members(&page, &[1])?;

    // Title scope.
    let page = search(&mut bridge, json!({"query":"in:title alpha"}))?;
    assert_members(&page, &[1])?;

    // Notes metadata block is chat scope.
    let page = search(&mut bridge, json!({"query":"fluxcap"}))?;
    assert_members(&page, &[1])?;
    let page = search(&mut bridge, json!({"query":"in:chat fluxcap"}))?;
    assert_members(&page, &[1])?;

    // Tag text is a chat-scope metadata block too.
    let page = search(&mut bridge, json!({"query":"mcp-server"}))?;
    assert_members(&page, &[1])?;

    // Thinking scope: zeta exists only inside a thinking block.
    let page = search(&mut bridge, json!({"query":"in:thinking zeta"}))?;
    assert_members(&page, &[4])?;
    let page = search(&mut bridge, json!({"query":"in:chat zeta"}))?;
    assert_members(&page, &[])?;

    // Tools scope: quux inside the recorded Bash input. S5 holds quux
    // only in chat — the tools scope must exclude it.
    let page = search(&mut bridge, json!({"query":"in:tools quux"}))?;
    assert_members(&page, &[3])?;
    let page = search(&mut bridge, json!({"query":"tool:Bash quux"}))?;
    assert_members(&page, &[3])?;

    // Artifacts scope via the recorded attachment path.
    let page = search(&mut bridge, json!({"query":"in:artifacts evidence"}))?;
    assert_members(&page, &[7])?;

    // Subagents scope: S1's child descriptor carries the child title.
    let page = search(&mut bridge, json!({"query":"in:subagents zephyr"}))?;
    assert_members(&page, &[1])?;

    // Exact-error and exit predicates on the correlated call/result region.
    let page = search(&mut bridge, json!({"query":"has:error"}))?;
    assert_members(&page, &[3])?;
    let page = search(&mut bridge, json!({"query":"error:tool"}))?;
    assert_members(&page, &[3])?;
    let page = search(&mut bridge, json!({"query":"exit:2"}))?;
    assert_members(&page, &[3])?;
    let page = search(&mut bridge, json!({"query":"exit:0"}))?;
    assert_members(&page, &[])?;

    // Negation: exclude every session with a Bash tools block. S6 is a
    // subagent — outside the default browse universe like the oracle.
    let page = search(&mut bridge, json!({"query":"NOT tool:Bash"}))?;
    assert_members(&page, &[1, 2, 4, 5, 7])?;
    let page = search(&mut bridge, json!({"query":"NOT (tool:Bash quux)"}))?;
    assert_members(&page, &[1, 2, 4, 5, 7])?;
    // Absence semantics: tool:!=Bash is `NOT exists-Bash-block`.
    let page = search(&mut bridge, json!({"query":"tool:!=Bash"}))?;
    assert_members(&page, &[1, 2, 4, 5, 7])?;

    // is:subagent surfaces the child session once subagents are visible.
    let page = search(
        &mut bridge,
        json!({"query":"is:subagent","filters":{"include_subagents":true}}),
    )?;
    assert_members(&page, &[6])?;

    bridge.shutdown()
}

#[test]
fn search_sessions_controls_and_filters() -> Result<()> {
    let mut bridge = gold_harness()?;

    // Provider control narrows the candidate universe.
    let page = search(
        &mut bridge,
        json!({"ast":{"type":"term","value":"quux"},
               "filters":{"provider":"codex"}}),
    )?;
    assert_members(&page, &[5])?;

    // Tag control.
    let page = search(
        &mut bridge,
        json!({"ast":{"type":"term","value":"foo"},"filters":{"tag":"release-blocker"}}),
    )?;
    assert_members(&page, &[1])?;

    // Category control backed by persisted facts.
    let page = search(
        &mut bridge,
        json!({"ast":{"type":"term","value":"foo"},"filters":{"category":"bugfix"}}),
    )?;
    assert_members(&page, &[1])?;

    // Pinned control (viewer is_bookmarked ≈ viewer_annotations.is_pinned).
    let page = search(
        &mut bridge,
        json!({"ast":{"type":"term","value":"foo"},"filters":{"pinned":true}}),
    )?;
    assert_members(&page, &[1])?;

    // Activity window: S3's last-message activity (~3_002) and S5's
    // (~5_000) both survive [2_000, 8_000); a later lower bound admits
    // nothing.
    let page = search(
        &mut bridge,
        json!({"ast":{"type":"term","value":"quux"},
               "filters":{"activity_from_ms":2_000,"activity_to_ms":8_000}}),
    )?;
    assert_members(&page, &[3, 5])?;
    let page = search(
        &mut bridge,
        json!({"ast":{"type":"term","value":"quux"},
               "filters":{"activity_from_ms":8_000}}),
    )?;
    assert_members(&page, &[])?;

    // Subagent exclusion is the browse default: S6 must not appear.
    let page = search(&mut bridge, json!({"query":"zephyr"}))?;
    assert_members(&page, &[1])?;
    let page = search(
        &mut bridge,
        json!({"query":"zephyr","filters":{"include_subagents":true}}),
    )?;
    assert_members(&page, &[1, 6])?;
    let page = search(
        &mut bridge,
        json!({"query":"zephyr","filters":{"is_subagent":true}}),
    )?;
    assert_members(&page, &[6])?;

    // Project control by workspace display name.
    let page = search(
        &mut bridge,
        json!({"ast":{"type":"term","value":"foo"},"filters":{"project":"alpha"}}),
    )?;
    assert_members(&page, &[1, 2])?;

    bridge.shutdown()
}

#[test]
fn search_sessions_witnesses_pagination_and_receipts() -> Result<()> {
    let mut bridge = gold_harness()?;

    // Deep-link witnesses for the tools match: bounded, message-bound,
    // and carrying a branch id + scope.
    let page = search(&mut bridge, json!({"query":"in:tools quux"}))?;
    ensure!(page["ok"] == true, "search refused: {page}");
    let matches = page["result"]["matches"]
        .as_object()
        .expect("matches object");
    let s3_matches = matches
        .get("3")
        .and_then(Value::as_array)
        .expect("S3 witnesses");
    ensure!(!s3_matches.is_empty(), "S3 must carry witnesses");
    ensure!(
        s3_matches
            .iter()
            .any(|m| m["location"] == "tools" && m["message_idx"].as_i64() == Some(2)),
        "expected a tools witness bound to message idx 2: {s3_matches:?}"
    );
    ensure!(
        s3_matches.iter().all(|m| m["anchor_status"] == "verified"),
        "witnesses must bind canonical message coordinates: {s3_matches:?}"
    );
    ensure!(
        page["result"]["matches"]["3"]
            .as_array()
            .is_some_and(|list| list.len() <= 32),
        "witness list must stay bounded"
    );

    // Generation-bound keyset pagination: no duplicate sessions across
    // pages, identical generation on both pages.
    let page1 = search(
        &mut bridge,
        json!({"query":"quux","limit":1,"sort":"updated_desc"}),
    )?;
    ensure!(page1["ok"] == true, "page1 refused: {page1}");
    let cursor = page1["result"]["next_cursor"]
        .as_str()
        .expect("next cursor")
        .to_owned();
    let gen1 = page1["result"]["generation"].clone();
    let page2 = search(
        &mut bridge,
        json!({"query":"quux","limit":1,"sort":"updated_desc","cursor":cursor}),
    )?;
    ensure!(page2["ok"] == true, "page2 refused: {page2}");
    let first: Vec<i64> = page1["result"]["items"]
        .as_array()
        .expect("items")
        .iter()
        .map(|i| i["conversation_id"].as_i64().unwrap())
        .collect();
    let second: Vec<i64> = page2["result"]["items"]
        .as_array()
        .expect("items")
        .iter()
        .map(|i| i["conversation_id"].as_i64().unwrap())
        .collect();
    ensure!(
        first.len() == 1 && second.len() == 1,
        "expected one row/page"
    );
    ensure!(first != second, "duplicate session across pages");
    ensure!(
        page2["result"]["generation"] == gen1,
        "generation must stay bound across pages"
    );
    ensure!(
        page2["result"]["next_cursor"].is_null(),
        "third page must not exist"
    );

    // Item shape carries summary + public identity + score.
    let item = &page1["result"]["items"][0];
    ensure!(item["public_id"].is_string(), "public_id required: {item}");
    ensure!(item["provider"].is_string(), "provider required: {item}");
    ensure!(
        page1["result"]["ranking_complete"] == true,
        "ranking receipt required"
    );

    bridge.shutdown()
}

#[test]
fn search_sessions_typed_refusals() -> Result<()> {
    let mut bridge = gold_harness()?;

    // Non-lexical modes are separate ungranted capabilities.
    let page = search(
        &mut bridge,
        json!({"ast":{"type":"term","value":"foo"},"mode":"semantic"}),
    )?;
    ensure!(page["ok"] == false, "semantic must refuse: {page}");
    ensure!(
        page["error"]["kind"] == "capability_not_granted",
        "expected capability_not_granted, got {page}"
    );
    let page = search(
        &mut bridge,
        json!({"ast":{"type":"term","value":"foo"},"mode":"hybrid"}),
    )?;
    ensure!(
        page["ok"] == false && page["error"]["kind"] == "capability_not_granted",
        "hybrid must refuse: {page}"
    );

    // In the DSL string grammar an unknown `field:value` degrades to a
    // bare term (oracle grammar fallback — it matches nothing).
    let page = search(&mut bridge, json!({"query":"color:red"}))?;
    ensure!(page["ok"] == true, "term fallback must stay live: {page}");
    ensure!(
        page["result"]["items"]
            .as_array()
            .is_some_and(Vec::is_empty),
        "term fallback matches nothing: {page}"
    );

    // The AST lane is the programmatic contract: unknown field is a typed
    // unsupported_filter.
    let page = search(
        &mut bridge,
        json!({"ast":{"type":"filter","field":"color","op":"EQ","value":"red"}}),
    )?;
    ensure!(
        page["ok"] == false
            && (page["error"]["kind"] == "unsupported_filter"
                || page["error"]["kind"] == "invalid_request"),
        "unknown AST field must refuse: {page}"
    );

    // A bogus cursor is a typed cursor_expired.
    let page = search(&mut bridge, json!({"query":"foo","cursor":"not-a-cursor"}))?;
    ensure!(
        page["ok"] == false && page["error"]["kind"] == "cursor_expired",
        "bogus cursor must refuse cursor_expired: {page}"
    );

    // Malformed request: both a positive limit bound and a sane page size.
    let page = search(&mut bridge, json!({"query":"foo","limit":0}))?;
    ensure!(
        page["ok"] == false && page["error"]["kind"] == "invalid_request",
        "limit 0 must refuse invalid_request: {page}"
    );

    bridge.shutdown()
}

/// Task 14 stress — search during mid-index ingest: a canonical commit
/// landing between two keyset pages moves the bound generation, so the
/// continuation MUST be a typed `cursor_expired` (the viewer refetches)
/// rather than a silently mixed-generation page. The lane then keeps
/// serving fresh first pages.
#[test]
fn search_sessions_mid_index_write_expires_cursor() -> Result<()> {
    let mut bridge = gold_harness()?;
    // Canonical observers make a second connection's commit bump
    // `canonical_revision` — the generation every search cursor binds.
    let writer = Connection::open(bridge.db.to_string_lossy())?;
    revisions::ensure_observers(&writer)?;
    drop(writer);

    let page1 = search(
        &mut bridge,
        json!({"query":"quux","limit":1,"sort":"updated_desc"}),
    )?;
    ensure!(page1["ok"] == true, "page1 refused: {page1}");
    let cursor = page1["result"]["next_cursor"]
        .as_str()
        .expect("quux fixture must paginate at limit=1")
        .to_owned();

    // Mid-index: a stock indexer on a SECOND connection re-ingests session
    // 1 between page 1 and page 2 — a metadata write whose guarded
    // conversations-UPDATE trigger bumps canonical_revision inside that
    // commit. (A bare new-conversation insert without a completed fact
    // pass would honestly refuse `data_unavailable` BEFORE the cursor is
    // even decoded — unknown evidence is never silently admitted.)
    let writer = Connection::open(bridge.db.to_string_lossy())?;
    writer.execute("UPDATE conversations SET title='mid index retitle' WHERE id=1")?;
    drop(writer);

    // The bound generation moved: continuing the old cursor is a typed
    // expiry, never a page mixing two logical generations.
    let page2 = search(
        &mut bridge,
        json!({"query":"quux","limit":1,"sort":"updated_desc","cursor":cursor}),
    )?;
    ensure!(
        page2["ok"] == false && page2["error"]["kind"] == "cursor_expired",
        "a canonical commit between pages must expire the cursor: {page2}"
    );

    // The lane stays live: a fresh first page still serves exact
    // membership (quux lives in sessions 3 and 5).
    let fresh = search(&mut bridge, json!({"query":"quux"}))?;
    assert_members(&fresh, &[3, 5])?;
    bridge.shutdown()
}

#[test]
fn search_sessions_ast_wire_shape_accepted() -> Result<()> {
    let mut bridge = gold_harness()?;
    // The canonical SearchAst wire container ({"root": node}) plus a
    // negated nested filter under OR — exercises the discriminated decode.
    let page = search(
        &mut bridge,
        json!({"ast":{"root":{"type":"or","children":[
            {"type":"and","children":[
                {"type":"filter","field":"tool","op":"EQ","value":"Bash"},
                {"type":"term","value":"quux"}]},
            {"type":"not","expr":{"type":"filter","field":"scope","op":"EQ","value":"chat"}}
        ]}}}),
    )?;
    // (Bash tool region containing quux) OR (NOT any chat region):
    // S3 satisfies the first arm. No session satisfies the second arm
    // (every session has a chat region except... S3's own msgs? S3 msg0 is
    // chat so S3 is out of arm2; arm2 needs a session with NO chat region —
    // none in fixture; membership = {3}).
    assert_members(&page, &[3])?;
    bridge.shutdown()
}

/// Task 5 hydration instrumentation: the indexed path must never re-read
/// the corpus. `foo` lives in exactly two chat regions — the diagnostics
/// pin a bounded hydration count (candidate verification + page snippets),
/// never the session/message universe.
#[test]
fn search_sessions_indexed_hydration_is_bounded() -> Result<()> {
    let mut bridge = gold_harness()?;

    let page = search(&mut bridge, json!({"query":"foo"}))?;
    assert_members(&page, &[1, 2])?;
    let diag = &page["result"]["diagnostics"];
    ensure!(
        diag["candidate_sessions"].as_u64() == Some(6),
        "the SQL-narrowed universe is the browse set (S6 is a subagent): {diag}"
    );
    // Two candidate verifications + at most one snippet re-hydration per
    // emitted witness (S1 + S2). A corpus scan would read all 12 fixture
    // messages; anything past the small bound proves a regression.
    let hydrated = diag["messages_hydrated"]
        .as_u64()
        .expect("messages_hydrated diagnostic");
    ensure!(
        hydrated <= 4,
        "selective query must not hydrate the corpus: {diag}"
    );
    let regions = diag["regions_hydrated"]
        .as_u64()
        .expect("regions_hydrated diagnostic");
    ensure!(regions <= 8, "region hydration stays bounded: {diag}");
    ensure!(
        // 2026-11-11 (B): the page load is gated by foo's raw Quill slots —
        // exactly S1+S2's two chat regions — while hydration counts text
        // loads (verify + snippet per witness: 4), which legitimately
        // exceeds the row count: rows count reads of the persisted
        // inventory, hydration counts text reads over those rows. The
        // corpus-scan regression guards stay the bounds above.
        diag["region_rows_loaded"].as_u64() == Some(2),
        "the gated page load reads exactly foo's two chat regions: {diag}"
    );

    // A meta-only literal never touches `messages` at all: notes ride the
    // persisted `indexed_text` fragment end to end.
    let page = search(&mut bridge, json!({"query":"fluxcap"}))?;
    assert_members(&page, &[1])?;
    ensure!(
        page["result"]["diagnostics"]["messages_hydrated"].as_u64() == Some(0),
        "meta fragments must hydrate zero canonical messages: {page}"
    );
    bridge.shutdown()
}

/// Unicode + deep coordinates + the returned-text byte bound. S8
/// parks a Cyrillic marker at message idx 1100 (deep-link coordinate);
/// S9 holds a >64 KiB chat body whose terms straddle the old hydration
/// bound — in-window terms verify from the bounded preview, and hits
/// past the window verify over the WHOLE body (strict members, never a
/// silent false negative). The 64 KiB cap survives only on text
/// RETURNED to the client; the multibyte 'ж' straddling the bound must
/// never panic the lane.
#[test]
fn search_sessions_unicode_deep_and_byte_budget() -> Result<()> {
    let mut fixture = gold_fixture();
    let mut deep: Vec<(i64, MessageRole, &'static str, Option<Value>)> = (0..1_100_i64)
        .map(|idx| (idx, MessageRole::Agent, "deep filler", None))
        .collect();
    deep.push((
        1_100,
        MessageRole::Agent,
        "глубокий поисковый маркер 🚀 emoji",
        None,
    ));
    fixture.push(GoldSession {
        id: 8,
        agent: "claude_code",
        source_id: "local",
        external_id: "s-8-deep",
        source_path: "/sessions/s-8-deep.jsonl",
        workspace: None,
        title: "deep session",
        started_at: Some(6_000),
        ended_at: Some(9_500),
        origin_host: None,
        metadata: json!({"cass":{"origin":{"kind":"local"}}}),
        messages: deep,
    });
    // 64 KiB boundary: 13 B prefix + 'a' to byte 65535, then 'ж' (2 B)
    // straddling the bound, padding, and a term beyond it.
    let long_body = format!(
        "boundaryterm {}{}{} beyondterm",
        "a".repeat(65_535 - 13),
        "ж",
        "z".repeat(300)
    );
    let long_body: &'static str = Box::leak(long_body.into_boxed_str());
    fixture.push(GoldSession {
        id: 9,
        agent: "claude_code",
        source_id: "local",
        external_id: "s-9-huge",
        source_path: "/sessions/s-9-huge.jsonl",
        workspace: None,
        title: "huge message session",
        started_at: Some(6_100),
        ended_at: Some(9_400),
        origin_host: None,
        metadata: json!({"cass":{"origin":{"kind":"local"}}}),
        messages: vec![(0, MessageRole::User, long_body, None)],
    });
    let mut bridge = gold_harness_full(&fixture, &[])?;

    // Cyrillic literal at message idx 1100 — the deep coordinate survives
    // on the persisted region row, hydrated on demand.
    let page = search(&mut bridge, json!({"query":"маркер"}))?;
    assert_members(&page, &[8])?;
    let matches = page["result"]["matches"]["8"]
        .as_array()
        .expect("S8 witnesses");
    ensure!(
        matches
            .iter()
            .any(|m| m["message_idx"].as_i64() == Some(1_100)),
        "deep witness must carry message idx 1100: {matches:?}"
    );

    // In-window term verifies from the bounded preview.
    let page = search(&mut bridge, json!({"query":"boundaryterm"}))?;
    assert_members(&page, &[9])?;

    // `beyondterm` is indexed in the canonical document and lies past the
    // 64 KiB window: verification escalates to the whole body, finds the
    // hit and answers STRICTLY — an exact member, not the old
    // bounded-prefix honest-unknown refusal.
    let page = search(&mut bridge, json!({"query":"beyondterm"}))?;
    assert_members(&page, &[9])?;

    // The boundary-safe truncation did not panic the lane — the bridge is
    // still serving (the searches above already proved it).
    bridge.shutdown()
}

/// A gated index hit past the 64 KiB window is an EXACT strict member:
/// verification sees the whole canonical body, so the hit reproduces
/// wherever it lives. The 64 KiB cap survives only on text RETURNED to
/// the client (snippets/payload); the bounded window stays the first
/// chance because the common in-window hit costs no escalation. The
/// unreproducible-hit arm (`quill_hit_not_reproduced`) remains in the
/// evaluator for genuine drift — an index hit the archived text cannot
/// reproduce at all — but the past-bound placement that used to reach it
/// is fixed here.
#[test]
fn search_sessions_past_bound_hit_is_a_strict_member() -> Result<()> {
    let mut fixture = gold_fixture();
    // A >64 KiB chat body whose only occurrence of the marker term sits
    // far past the bound (the real archive shape: an indexed long message
    // whose hit lands beyond every hydrated fragment).
    let long_body = format!("{} farbeyondterm", "a".repeat(70_000));
    let long_body: &'static str = Box::leak(long_body.into_boxed_str());
    fixture.push(GoldSession {
        id: 8,
        agent: "claude_code",
        source_id: "local",
        external_id: "s-8-far",
        source_path: "/sessions/s-8-far.jsonl",
        workspace: None,
        title: "far out-of-budget session",
        started_at: Some(6_200),
        ended_at: Some(9_300),
        origin_host: None,
        metadata: json!({"cass":{"origin":{"kind":"local"}}}),
        messages: vec![(0, MessageRole::User, long_body, None)],
    });
    let mut bridge = gold_harness_full(&fixture, &[])?;

    // Strict: the past-bound hit verifies over the whole body — an exact
    // member, answered without allow_partial.
    let page = search(&mut bridge, json!({"query":"farbeyondterm"}))?;
    assert_members(&page, &[8])?;
    // The witness deep-links the canonical message, and the snippet is
    // the bounded RETURNED window: verification saw the whole body, but
    // the payload never carries more than the 64 KiB cap.
    let matches = page["result"]["matches"]["8"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    ensure!(
        matches.len() == 1,
        "the member carries exactly one witness: {page}"
    );
    ensure!(
        matches[0]["message_idx"].as_i64() == Some(0),
        "the witness anchors message idx 0: {page}"
    );
    let snippet = matches[0]["snippet"].as_str().unwrap_or_default();
    ensure!(
        !snippet.contains("farbeyondterm"),
        "the returned snippet is the bounded window, not the whole body: {page}"
    );

    // allow_partial answers identically — the session is now KNOWN, so
    // the page is complete with no membership warning.
    let page = search(
        &mut bridge,
        json!({"query":"farbeyondterm", "allow_partial": true}),
    )?;
    assert_members(&page, &[8])?;
    ensure!(
        page["result"]["complete"] == true,
        "a verified past-bound member leaves the page complete: {page}"
    );
    bridge.shutdown()
}

/// Whole-body verification shapes: every hit the 64 KiB window cannot see
/// still decides EXACTLY. The window's edge cuts the first marker token
/// mid-token (`o` of `omega` at byte 65,535) — the truncated window token
/// must neither satisfy the query nor crash the matcher, while the whole
/// body finds the phrase, the bare term, the ungated non-ASCII term past
/// the window and the term at the very END of the body. An absent term
/// over the same huge body is a DEFINITE non-member (strict, no Unknown)
/// — for a gated literal (the index proves no hit) and for an ungated
/// non-ASCII literal (the whole body was scanned and the term is absent).
#[test]
fn search_sessions_past_bound_shapes_verify_over_the_whole_body() -> Result<()> {
    let mut fixture = gold_fixture();
    // 16,383 * "pad " = 65,532 B, then "xy " lands the separator at byte
    // 65,534 and `omega` starts AT byte 65,535 — inside the 64 KiB
    // window ([0, 65_536)) by exactly one byte, so the window holds the
    // truncated token "o" while the full body holds "omega".
    let mut body = String::with_capacity(70_000);
    for _ in 0..16_383 {
        body.push_str("pad ");
    }
    body.push_str("xy omega zero endpoint past the window");
    body.push_str(" middlefiller");
    // Ungated-lane marker (non-ASCII) past the window.
    body.push_str(" хвостовой");
    // …and a term at the very END of the body.
    body.push_str(" trailingfiller finaltail");
    let body: &'static str = Box::leak(body.into_boxed_str());
    fixture.push(GoldSession {
        id: 8,
        agent: "claude_code",
        source_id: "local",
        external_id: "s-8-shapes",
        source_path: "/sessions/s-8-shapes.jsonl",
        workspace: None,
        title: "past-bound shapes session",
        started_at: Some(6_200),
        ended_at: Some(9_300),
        origin_host: None,
        metadata: json!({"cass":{"origin":{"kind":"local"}}}),
        messages: vec![(0, MessageRole::User, body, None)],
    });
    let mut bridge = gold_harness_full(&fixture, &[])?;

    // Exact phrase past the window, its first token cut mid-token by the
    // window edge — the truncated "o" must not satisfy the phrase.
    let page = search(&mut bridge, json!({"query":"\"omega zero endpoint\""}))?;
    assert_members(&page, &[8])?;

    // Bare term whose token the window cut to "o" — the whole body finds
    // the full token.
    let page = search(&mut bridge, json!({"query":"omega"}))?;
    assert_members(&page, &[8])?;

    // Non-ASCII term past the window — the ungated lane scans the whole
    // body and finds it (an exact member, not honest-unknown).
    let page = search(&mut bridge, json!({"query":"хвостовой"}))?;
    assert_members(&page, &[8])?;

    // A term at the very END of the body — no trailing context at all.
    let page = search(&mut bridge, json!({"query":"finaltail"}))?;
    assert_members(&page, &[8])?;

    // Absent term over the huge body: gated (the index proves no hit) —
    // a DEFINITE non-member, strict page answering OK with no members.
    let page = search(&mut bridge, json!({"query":"absentmarker"}))?;
    assert_members(&page, &[])?;
    ensure!(
        page["result"]["complete"] == true,
        "a proven absence leaves the strict page complete: {page}"
    );

    // Absent non-ASCII term: the whole body was scanned (definite
    // absence), so the page is again an exact empty answer — never an
    // Unknown refusal.
    let page = search(&mut bridge, json!({"query":"отсутствует"}))?;
    assert_members(&page, &[])?;
    ensure!(
        page["result"]["complete"] == true,
        "a scanned-and-absent term is a definite non-member: {page}"
    );
    bridge.shutdown()
}

/// The verifier must read region text with the INDEX ANALYZER's token
/// boundaries, or an index-proven hit cannot reproduce even over the
/// whole body. quill indexes `title`/`content` with the CASS hyphen
/// pipeline (ASCII-alphanumeric runs; `_` and `$` are separators;
/// hyphen-joined runs additionally emit their parts), so `readme` is a
/// real TOKEN of `G5_MODE_SEARCH_README.md` to the index — while the old
/// `\w\-$`-joining verifier saw one `g5_mode_search_readme` token and
/// degraded the session to `quill_hit_not_reproduced`. 27 sessions
/// exactly like this kept strict `README` search refusing on the owner
/// archive even after whole-body hydration landed. The literal tokenizer
/// now splits on every non-alphanumeric scalar, mirroring the analyzer
/// (and its edge-prefix fields, which split the same way), so every
/// gated hit on `_`/`$`-glued or hyphen-joined text reproduces.
#[test]
fn search_sessions_verifier_reads_index_analyzer_token_boundaries() -> Result<()> {
    let mut fixture = gold_fixture();
    // The real-archive shape: a directory-listing message whose marker
    // terms are glued by `_`, `-` and `$`.
    let body: &'static str =
        "listing of G5_MODE_SEARCH_README.md MUJOCO_LOG.TXT then mcp-server hookup cost$total";
    fixture.push(GoldSession {
        id: 8,
        agent: "claude_code",
        source_id: "local",
        external_id: "s-8-analyzer",
        source_path: "/sessions/s-8-analyzer.jsonl",
        workspace: None,
        title: "analyzer boundary session",
        started_at: Some(6_200),
        ended_at: Some(9_300),
        origin_host: None,
        metadata: json!({"cass":{"origin":{"kind":"local"}}}),
        messages: vec![(0, MessageRole::User, body, None)],
    });
    let mut bridge = gold_harness_full(&fixture, &[])?;

    // `_`-glued text: the index tokenizes G5_MODE_SEARCH_README.md into
    // [g5, mode, search, readme, md], so bare `readme` is an
    // index-proven hit the verifier must reproduce.
    let page = search(&mut bridge, json!({"query":"readme"}))?;
    assert_members(&page, &[8])?;

    // Exact phrase across the `_` join: [mode, search] are adjacent
    // analyzer tokens.
    let page = search(&mut bridge, json!({"query":"\"mode search\""}))?;
    assert_members(&page, &[8])?;

    // Hyphen-joined text: the analyzer emits the parts of `mcp-server`,
    // so bare `server` is an index-proven hit — in the glued message AND
    // in S1's `meta:tags` region (the fixture's `mcp-server` tag). The
    // old `\w\-$`-joining verifier saw one `mcp-server` token in both
    // places and degraded BOTH sessions to `quill_hit_not_reproduced`
    // for `server`; the aligned verifier reproduces the index on both.
    let page = search(&mut bridge, json!({"query":"server"}))?;
    assert_members(&page, &[1, 8])?;
    let s1_witness = page["result"]["matches"]["1"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    ensure!(
        s1_witness.iter().any(|m| m["block_key"] == "meta:tags"),
        "S1's `server` witness anchors its mcp-server tag region: {page}"
    );

    // `$`-glued text splits the same way.
    let page = search(&mut bridge, json!({"query":"total"}))?;
    assert_members(&page, &[8])?;

    // A hyphen-bearing QUERY gates on the analyzer's joined token
    // (`g5-mode` — the run the CASS tokenizer keeps), and `_`-glued text
    // carries only the PARTS — so the index proves NO hit anywhere: a
    // definite, complete absence, the same verdict as `absentmarker`.
    // (The verifier's [g5, mode] reading is broader than this gate but
    // never diverges: every doc the gate CAN prove carries the joined
    // run, hence both parts, and verifies as a member.)
    let page = search(&mut bridge, json!({"query":"g5-mode"}))?;
    assert_members(&page, &[])?;
    ensure!(
        page["result"]["complete"] == true,
        "a joiner-bearing query with no joined token anywhere is a proven absence: {page}"
    );

    // The spaced counterpart: two ANDed part terms gate on the indexed
    // parts, so `_`-glued text IS a candidate — and a member.
    let page = search(&mut bridge, json!({"query":"g5 mode"}))?;
    assert_members(&page, &[8])?;

    // A pure-joiner ASCII literal sanitizes to an empty lexical query,
    // and the engine REFUSES the whole op with a typed `invalid_request`
    // — pre-existing gate behavior, unchanged by the alignment: the
    // no-silent-substitution contract, not an empty lie. The verifier's
    // never-matcher serves joiner-only literals that SKIP the gate
    // (non-ASCII — the analyzer emits no tokens for them), pinned next.
    let page = search(&mut bridge, json!({"query":"___"}))?;
    ensure!(
        page["ok"] == false && page["error"]["kind"] == "invalid_request",
        "a pure-joiner ASCII literal refuses with a typed error: {page}"
    );

    // A joiner-only non-ASCII literal skips the gate and evaluates
    // through the never-matcher: a complete, definite absence.
    let page = search(&mut bridge, json!({"query":"。。。"}))?;
    assert_members(&page, &[])?;
    ensure!(
        page["result"]["complete"] == true,
        "a joiner-only non-ASCII literal is a proven absence: {page}"
    );

    // The never-matcher arm above needs no scan to find nothing, and the
    // other arms come from reproduced gated hits: a member witness
    // anchors the glued message.
    let page = search(&mut bridge, json!({"query":"readme"}))?;
    let matches = page["result"]["matches"]["8"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    ensure!(
        matches.len() == 1 && matches[0]["message_idx"].as_i64() == Some(0),
        "the glued-text member carries one witness on message 0: {page}"
    );
    bridge.shutdown()
}

/// The whole-body verification budget refuses with a TYPED reason, never
/// a silent cap. Past the request's byte ceiling the affected sessions
/// degrade to honest uncertainty naming
/// `verification_bytes_budget_exceeded` — gated candidates through
/// `text_inventory:<state>:…` (the index-proven hit stays possible
/// membership), ungated evaluation through `literal:…` — and
/// `allow_partial` still serves the verified membership with the
/// `membership_incomplete` warning.
#[test]
fn search_sessions_verification_budget_refusal_is_typed() -> Result<()> {
    let mut fixture = gold_fixture();
    // A body far past the 64 KiB window whose marker only the whole-body
    // escalation can verify.
    let long_body = format!("{} budgetmarker past the window", "b".repeat(100_000));
    let long_body: &'static str = Box::leak(long_body.into_boxed_str());
    fixture.push(GoldSession {
        id: 8,
        agent: "claude_code",
        source_id: "local",
        external_id: "s-8-budget",
        source_path: "/sessions/s-8-budget.jsonl",
        workspace: None,
        title: "budget ceiling session",
        started_at: Some(6_200),
        ended_at: Some(9_300),
        origin_host: None,
        metadata: json!({"cass":{"origin":{"kind":"local"}}}),
        messages: vec![(0, MessageRole::User, long_body, None)],
    });
    // Budget 1 byte: the first whole-body scan overdrafts by design (the
    // ceiling gates every scan AFTER the running total reaches it), so
    // every later region — session 8's gated escalation included —
    // refuses with the typed reason.
    let mut bridge = gold_harness_full(&fixture, &["--text-verification-budget-bytes", "1"])?;

    // Ungated (non-ASCII) evaluation: budget exhaustion is honest
    // `unseen` — the strict page refuses naming the typed reason.
    let page = search(&mut bridge, json!({"query":"маркер"}))?;
    ensure!(
        page["ok"] == false,
        "budget exhaustion must refuse strict search: {page}"
    );
    ensure!(
        page["error"]["kind"] == "data_unavailable",
        "budget exhaustion is honest-unavailable, never pending: {page}"
    );
    let message = page["error"]["message"].as_str().unwrap_or_default();
    ensure!(
        message.contains("literal:verification_bytes_budget_exceeded"),
        "the ungated refusal must name the typed budget reason: {page}"
    );

    // Gated escalation past the budget: the index-proven hit is possible
    // membership whose whole-body verification the budget refused — the
    // strict page names the inventory-scoped reason.
    let page = search(
        &mut bridge,
        json!({"ast":{"type":"or","children":[
        {"type":"term","value":"кириллица"},
        {"type":"term","value":"budgetmarker"}]}}),
    )?;
    ensure!(
        page["ok"] == false,
        "a gated hit the budget cannot verify must refuse: {page}"
    );
    let message = page["error"]["message"].as_str().unwrap_or_default();
    ensure!(
        message.contains("text_inventory:complete:verification_bytes_budget_exceeded"),
        "the gated refusal must name the inventory-scoped budget reason: {page}"
    );

    // allow_partial serves the verified membership: nothing verified to
    // a member, the page is incomplete with the honest warning.
    let page = search(
        &mut bridge,
        json!({"query":"маркер", "allow_partial": true}),
    )?;
    ensure!(page["ok"] == true, "partial opt-in must serve: {page}");
    ensure!(
        page["result"]["complete"] == false,
        "the budget-refused sessions keep the page incomplete: {page}"
    );
    ensure!(
        ids(&page).is_empty(),
        "no session verifies the marker: {page}"
    );
    let warnings = page["result"]["warnings"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    ensure!(
        warnings.iter().any(|w| w == "membership_incomplete"),
        "the budget-refused sessions must keep their warning: {page}"
    );
    bridge.shutdown()
}

/// Review I-1: fast-lane witness discovery that exhausts the request's
/// whole-body verification budget refuses the whole page with the typed
/// `verification_budget_exceeded` kind (design §7). Budget exhaustion is
/// honest unavailability — never §6.4 analyzer drift, and never a
/// doc-claimed member emitted with `complete:true` under the drift
/// warning.
///
/// 2026-11-11 (B) rebase: the page's witness discovery is gated by the
/// claim's raw Quill slots, and a gated candidate whose bounded window
/// (`bound_region_text`, 64 KiB) reproduces the marker verifies through
/// the window at ZERO verification bytes — the same proof the legacy
/// gated lane has used since Stage 1b. The original fixture put the
/// marker inside the window, so the gated pass never needed the
/// whole-body scan the budget meters and the page honestly completed.
/// This gate keeps gating exactly what it gated — "a discovery that NEEDS
/// whole-body scans it cannot pay for refuses the page" — by moving both
/// gated regions' markers PAST the window: the shortcut cannot fire, the
/// first region's full scan overdrafts the 1-byte budget, and the SECOND
/// region's verify hits BudgetExceeded mid-discovery. The (B) improvement
/// (a window-proven member needs no whole-body budget) is pinned
/// explicitly on session 9 below — the pre-(B) discovery refused that
/// page, the gated pass proves both witnesses through the window.
#[test]
fn search_sessions_fast_lane_budget_exhaustion_is_typed_refusal() -> Result<()> {
    let mut fixture = gold_fixture();
    // ~70 KB of filler: the marker lands past the 64 KiB bounded window,
    // so no bounded read can prove it — only the whole-body scan can.
    let past_window_body: &'static str = Box::leak(
        format!(
            "{} budgetmarker9 past-window body",
            "filler ".repeat(10_000)
        )
        .into_boxed_str(),
    );
    fixture.push(GoldSession {
        id: 8,
        agent: "claude_code",
        source_id: "local",
        external_id: "s-8-fast-budget",
        source_path: "/sessions/s-8-fast-budget.jsonl",
        workspace: None,
        title: "fast-lane budget session",
        started_at: Some(6_400),
        ended_at: Some(9_400),
        origin_host: None,
        metadata: json!({"cass":{"origin":{"kind":"local"}}}),
        // Two canonical chat regions, both gated (both contents carry the
        // marker, so both region documents hit the query) and both
        // window-UNPROVEN (the marker is past `bound_region_text`'s 64
        // KiB): discovery must whole-body-scan the first — overdrafting
        // the budget by design (the ceiling gates every scan AFTER the
        // running total reaches it) — and the SECOND region's verify
        // then hits BudgetExceeded mid-discovery.
        messages: vec![
            (0, MessageRole::User, past_window_body, None),
            (1, MessageRole::Agent, past_window_body, None),
        ],
    });
    fixture.push(GoldSession {
        id: 9,
        agent: "claude_code",
        source_id: "local",
        external_id: "s-9-window-budget",
        source_path: "/sessions/s-9-window-budget.jsonl",
        workspace: None,
        title: "window-proven budget session",
        started_at: Some(10_000),
        ended_at: Some(13_000),
        origin_host: None,
        metadata: json!({"cass":{"origin":{"kind":"local"}}}),
        // Both regions carry the marker INSIDE the bounded window: the
        // gated pass proves both witnesses through the window (0
        // verification bytes). The pre-(B) ungated discovery whole-body
        // scanned the first region (26 bytes over the 1-byte budget) and
        // refused the page on the second — the delta this fixture pins.
        messages: vec![
            (
                0,
                MessageRole::User,
                "windowmarker7 early window body",
                None,
            ),
            (
                1,
                MessageRole::Agent,
                "windowmarker7 second early window body",
                None,
            ),
        ],
    });
    // Budget 1 byte: discovery's first whole-body scan overdrafts by
    // design, so the SECOND region's verify hits BudgetExceeded
    // mid-discovery.
    let mut bridge = gold_harness_full(&fixture, &["--text-verification-budget-bytes", "1"])?;
    let page = search(&mut bridge, json!({"query":"budgetmarker9"}))?;
    ensure!(
        page["ok"] == false,
        "fast-lane budget exhaustion must refuse the page, not emit a member: {page}"
    );
    ensure!(
        page["error"]["kind"] == "verification_budget_exceeded",
        "the refusal must carry the typed §7 kind: {page}"
    );
    let message = page["error"]["message"].as_str().unwrap_or_default();
    ensure!(
        message.contains("verification_bytes_budget_exceeded"),
        "the refusal must name the same typed reason as the legacy lane: {page}"
    );
    // The (B) improvement, pinned on the same 1-byte bridge: a member the
    // bounded window proves needs no whole-body budget.
    let page = search(&mut bridge, json!({"query":"windowmarker7"}))?;
    ensure!(
        page["ok"] == true,
        "the window-proven member must not need the whole-body budget: {page}"
    );
    assert_members(&page, &[9])?;
    ensure!(
        page["result"]["complete"] == true,
        "the window-proven page stays complete: {page}"
    );
    let window_matches = page["result"]["matches"]["9"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    ensure!(
        window_matches.len() == 2
            && window_matches[0]["message_idx"].as_i64() == Some(0)
            && window_matches[1]["message_idx"].as_i64() == Some(1),
        "both regions are window-proven witnesses: {page}"
    );
    ensure!(
        page["result"]["diagnostics"]["verification_bytes_scanned"].as_u64() == Some(0),
        "the bounded-window shortcut spends zero verification bytes: {page}"
    );
    bridge.shutdown()?;

    // Control, default budget: the same query answers with the verified
    // witnesses — proving the refusal above is budget-driven, not a
    // fixture artifact, and that discovery normally reproduces the
    // claim without the drift annotation. Both of S8's regions carry the
    // past-window marker, so the whole-body scans verify BOTH witnesses
    // within the default budget.
    let mut bridge = gold_harness_full(&fixture, &[])?;
    let page = search(&mut bridge, json!({"query":"budgetmarker9"}))?;
    ensure!(page["ok"] == true, "the default budget must answer: {page}");
    assert_members(&page, &[8])?;
    ensure!(
        page["result"]["complete"] == true,
        "within the budget the page stays complete: {page}"
    );
    let matches = page["result"]["matches"]["8"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    ensure!(
        matches.len() == 2
            && matches[0]["message_idx"].as_i64() == Some(0)
            && matches[1]["message_idx"].as_i64() == Some(1),
        "both past-window regions are the whole-body-verified witnesses: {page}"
    );
    let item = page["result"]["items"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .find(|it| it["conversation_id"].as_i64() == Some(8))
        .unwrap_or(Value::Null);
    ensure!(
        item["witness_count"].as_i64() == Some(2),
        "the witness count mirrors the verified matches: {page}"
    );
    let warnings = page["result"]["warnings"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    ensure!(
        !warnings.iter().any(|w| w == "witnesses_not_reproduced"),
        "no drift warning when discovery reproduces the witness: {page}"
    );
    bridge.shutdown()
}

/// Phrase (quoted, contiguous-token), prefix (non-exact), and code
/// punctuation semantics through the persisted regions — the same
/// semantics the query-time lane produced.
#[test]
fn search_sessions_phrase_prefix_and_punctuation() -> Result<()> {
    let mut bridge = gold_harness()?;

    // Contiguous phrase: S1's "foo bar combined request" matches; S2
    // splits foo/bar across messages and must not.
    let page = search(&mut bridge, json!({"query":"\"foo bar\""}))?;
    assert_members(&page, &[1])?;
    let page = search(&mut bridge, json!({"query":"\"bar there\""}))?;
    assert_members(&page, &[2])?;

    // Prefix semantics on the notes meta fragment.
    let page = search(&mut bridge, json!({"query":"flu*"}))?;
    assert_members(&page, &[1])?;
    let page = search(&mut bridge, json!({"query":"comb*"}))?;
    assert_members(&page, &[1])?;

    // Contiguous phrase inside the recorded Bash input, and dotted
    // punctuation in the attachment path — both survive the region doc +
    // matcher round trip.
    let page = search(
        &mut bridge,
        json!({"ast":{"type":"term","value":"quux deploy","exact":true}}),
    )?;
    assert_members(&page, &[3])?;
    let page = search(&mut bridge, json!({"query":"\"evidence.png\""}))?;
    assert_members(&page, &[7])?;
    let page = search(&mut bridge, json!({"query":"file:evidence.png"}))?;
    assert_members(&page, &[7])?;

    bridge.shutdown()
}

/// Tool ordering + reuse: a result arriving BEFORE its call still
/// correlates by `tool_use_id` (the region anchors the result's message
/// coordinates), and a call id reused by a second call still yields its
/// own region — the correlation is claim-once, not shadowed.
#[test]
fn search_sessions_tool_ordering_and_reuse() -> Result<()> {
    let mut fixture = gold_fixture();
    fixture.push(GoldSession {
        id: 8,
        agent: "claude_code",
        source_id: "local",
        external_id: "s-8-toolorder",
        source_path: "/sessions/s-8-toolorder.jsonl",
        workspace: None,
        title: "reordered tools",
        started_at: Some(6_200),
        ended_at: Some(9_300),
        origin_host: None,
        metadata: json!({"cass":{"origin":{"kind":"local"}}}),
        messages: vec![
            // Result arrives BEFORE the call it names (replayed order).
            (
                0,
                MessageRole::Tool,
                "earlyresult",
                Some(json!({"type":"tool_result","tool_use_id":"dup",
                    "is_error":false,"content":"earlyresult"})),
            ),
            (
                1,
                MessageRole::Agent,
                "first call",
                Some(json!({"type":"assistant","message":{"role":"assistant",
                    "content":[{"type":"tool_use","id":"dup","name":"Bash",
                    "input":{"command":"firstdupcommand"}}]}})),
            ),
            // The same call id reused (post-compaction replay) — a second
            // region must still exist with its own text.
            (
                2,
                MessageRole::Agent,
                "second call",
                Some(json!({"type":"assistant","message":{"role":"assistant",
                    "content":[{"type":"tool_use","id":"dup","name":"Bash",
                    "input":{"command":"seconddupcommand"}}]}})),
            ),
        ],
    });
    let mut bridge = gold_harness_full(&fixture, &[])?;

    // Out-of-order correlation: `earlyresult` lives in the FIRST call's
    // region, anchored to the result message (idx 0).
    let page = search(&mut bridge, json!({"query":"in:tools earlyresult"}))?;
    assert_members(&page, &[8])?;
    let matches = page["result"]["matches"]["8"]
        .as_array()
        .expect("S8 witnesses");
    ensure!(
        matches.iter().any(|m| m["message_idx"].as_i64() == Some(0)),
        "result-first correlation anchors the result coordinate: {matches:?}"
    );

    // Reused call id: the second call's region survives with its own text.
    let page = search(&mut bridge, json!({"query":"in:tools seconddupcommand"}))?;
    assert_members(&page, &[8])?;
    let page = search(&mut bridge, json!({"query":"in:tools firstdupcommand"}))?;
    assert_members(&page, &[8])?;

    bridge.shutdown()
}

/// Annotation edit → targeted meta replacement → Quill convergence: only
/// the `meta:*` rows/docs change (notes + tags here), message-region
/// ordinals stay put, and the marks row returns to `published` inside the
/// write op — the very next search sees the converged membership.
#[test]
fn search_sessions_annotation_edit_converges_region_docs() -> Result<()> {
    let mut bridge = gold_harness_full(&gold_fixture(), &["--enable-viewer-writes"])?;

    // Baseline: S1's notes/tag meta regions are live.
    let page = search(&mut bridge, json!({"query":"fluxcap"}))?;
    assert_members(&page, &[1])?;
    let page = search(&mut bridge, json!({"query":"mcp-server"}))?;
    assert_members(&page, &[1])?;

    // CAS patch (fixture revision is 1): replace notes + the whole tag
    // set; title/pin stay. The write op commits the meta replacement and
    // converges the region documents before answering.
    let patch = bridge.exchange(json!({
        "op":"patch_annotations","conversation_id":1,"expected_revision":1,
        "patch":{"notes":"warpdrive maintenance log","tags":["overhauled"]}
    }))?;
    ensure!(patch["ok"] == true, "patch refused: {patch}");
    ensure!(patch["result"]["annotation"]["revision"] == 2);

    // Cleared fragments stop matching; new fragments are immediately live.
    let page = search(&mut bridge, json!({"query":"fluxcap"}))?;
    assert_members(&page, &[])?;
    let page = search(&mut bridge, json!({"query":"mcp-server"}))?;
    assert_members(&page, &[])?;
    let page = search(&mut bridge, json!({"query":"warpdrive"}))?;
    assert_members(&page, &[1])?;
    let page = search(&mut bridge, json!({"query":"overhauled"}))?;
    assert_members(&page, &[1])?;

    // Message regions are untouched — same anchors, same membership.
    let page = search(&mut bridge, json!({"query":"foo"}))?;
    assert_members(&page, &[1, 2])?;
    let matches = page["result"]["matches"]["1"]
        .as_array()
        .expect("S1 witnesses");
    ensure!(
        matches.iter().any(|m| m["message_idx"].as_i64() == Some(0)),
        "chat region ordinal/coordinate must survive the meta edit: {matches:?}"
    );
    bridge.shutdown()
}

/// Universes above 50k stay truthful: 65k+ synthetic sort rows with no
/// region inventory make every candidate `unknown` — the lane refuses
/// with the retryable `facts_pending` instead of truncating or silently
/// answering.
#[test]
fn search_sessions_large_universe_stays_honest() -> Result<()> {
    let mut bridge = gold_harness()?;
    let writer = Connection::open(bridge.db.to_string_lossy())?;
    // Explicit-id batched VALUES inserts — deterministic, no same-table
    // INSERT…SELECT scan. 128 batches × 512 rows = 65_536 synthetic
    // sessions (>50k) on top of the seven gold ones. The canonical
    // observer triggers (installed by bridge startup) mirror every
    // conversations row into `viewer_session_sort` — writing sort rows
    // directly would collide with the trigger-maintained ones.
    const STRESS_ROWS: i64 = 65_536;
    const BATCH: i64 = 512;
    for base in (8..8 + STRESS_ROWS).step_by(BATCH as usize) {
        let mut conv_sql = String::from(
            "INSERT INTO conversations \
             (id,agent_id,workspace_id,source_id,external_id,title,source_path,started_at,ended_at) \
             VALUES ",
        );
        let end = (base + BATCH).min(8 + STRESS_ROWS);
        for id in base..end {
            if id > base {
                conv_sql.push(',');
            }
            conv_sql.push_str(&format!(
                "({id},1,NULL,'local','stress-{id}','stress','/stress/{id}.jsonl',1,2)"
            ));
        }
        writer.execute(&conv_sql)?;
    }
    drop(writer);

    // Every synthetic row has no facts row, no regions and no marks row —
    // a universe of ~65k `unknown`s must refuse honestly, not clip.
    let page = search(&mut bridge, json!({"query":"zzz_absent_literal"}))?;
    ensure!(
        page["ok"] == false,
        "a 65k pending universe must not silently answer: {page}"
    );
    ensure!(
        page["error"]["kind"] == "facts_pending",
        "pending evidence is the retryable refusal: {page}"
    );
    bridge.shutdown()
}

/// `mcp:` binds tool and meta surfaces — the tool name, every region's
/// persisted `indexed_text` fragment and session tags — exactly what the
/// indexed architecture evaluates from persisted rows. The Python
/// oracle's `fts.tool_name OR fts.content` additionally matched block
/// bodies it already had in memory; here a canonical chat body is a
/// `chat` literal's surface, not tool membership (a predicate must
/// never pay one `messages.content` read per region). Pinned
/// divergence: `mcp:quux` sees S3's tool-call fragment but NOT S5's
/// chat body carrying the same token.
#[test]
fn search_sessions_mcp_binds_tool_and_meta_surfaces() -> Result<()> {
    let mut bridge = gold_harness()?;

    // Tag surface: S1 carries the `mcp-server` tag — the session-level
    // heuristic the oracle keeps.
    let page = search(&mut bridge, json!({"query":"mcp:mcp-server"}))?;
    assert_members(&page, &[1])?;
    let page = search(&mut bridge, json!({"query":"mcp:server"}))?;
    assert_members(&page, &[1])?;

    // Tool-name surface: S3 recorded a Bash call.
    let page = search(&mut bridge, json!({"query":"mcp:Bash"}))?;
    assert_members(&page, &[3])?;

    // Persisted fragment surface: S3's call/result regions carry `quux`
    // in their `indexed_text` — a match. S5's identical token lives only
    // in its canonical chat body — invisible to the predicate, and the
    // pinned test proves it is never hydrated for one.
    let page = search(&mut bridge, json!({"query":"mcp:quux"}))?;
    assert_members(&page, &[3])?;
    // ...while the same token IS found by a bare literal through the
    // chat surface — the division of labour this pins.
    let page = search(&mut bridge, json!({"query":"quux"}))?;
    assert_members(&page, &[3, 5])?;

    bridge.shutdown()
}

/// A notes-ONLY annotation edit converges just the meta rows it owns:
/// the old note text stops matching, the replacement matches, and the
/// untouched tag surface keeps answering — targeted meta replacement
/// must not disturb regions it did not own — while the marks row
/// returns to `published` inside the same write op.
#[test]
fn search_sessions_notes_only_edit_converges_meta_regions() -> Result<()> {
    let mut bridge = gold_harness_full(&gold_fixture(), &["--enable-viewer-writes"])?;

    // Baseline surfaces: S1's notes text and both tags are live.
    let page = search(&mut bridge, json!({"query":"fluxcap"}))?;
    assert_members(&page, &[1])?;
    let page = search(&mut bridge, json!({"query":"mcp-server"}))?;
    assert_members(&page, &[1])?;

    // Notes ONLY — no `tags` key, so the tag set is untouched.
    let patch = bridge.exchange(json!({
        "op":"patch_annotations","conversation_id":1,"expected_revision":1,
        "patch":{"notes":"warpdrive maintenance log"}
    }))?;
    ensure!(patch["ok"] == true, "patch refused: {patch}");
    ensure!(patch["result"]["annotation"]["revision"] == 2);

    // Cleared fragment stops matching; the new fragment is live; the
    // untouched tag surfaces keep answering through the same regions.
    let page = search(&mut bridge, json!({"query":"fluxcap"}))?;
    assert_members(&page, &[])?;
    let page = search(&mut bridge, json!({"query":"warpdrive"}))?;
    assert_members(&page, &[1])?;
    let page = search(&mut bridge, json!({"query":"mcp-server"}))?;
    assert_members(&page, &[1])?;
    let page = search(&mut bridge, json!({"query":"release-blocker"}))?;
    assert_members(&page, &[1])?;

    // The marks row converged back to `published` inside the write op.
    let writer = Connection::open(bridge.db.to_string_lossy())?;
    let marks = writer.query(
        "SELECT docs_state, pending_doc_deletes FROM viewer_search_region_marks \
         WHERE conversation_id = 1",
    )?;
    ensure!(marks.len() == 1, "marks row present: {marks:?}");
    ensure!(
        marks[0].get_typed::<String>(0)? == "published",
        "meta replacement must reconverge to published: {marks:?}"
    );
    ensure!(
        marks[0].get_typed::<String>(1)? == "[]",
        "converged marks carry no pending deletes: {marks:?}"
    );
    bridge.shutdown()
}

/// An annotation edit on an archive with NO published lexical index must
/// not fabricate one holding only region docs: convergence skips, the
/// marks row stays `meta_pending`, and `search_sessions` keeps refusing
/// `index_unavailable` — the honest states the reader contract defines.
/// Before the guard, `open_or_create` minted a real index of ONLY region
/// docs whose fingerprint made every later chat literal a silent false
/// negative.
#[test]
fn search_sessions_annotation_edit_without_index_fabricates_nothing() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let data_dir = temp.path().join("data");
    std::fs::create_dir(&data_dir)?;
    let db = data_dir.join("archive.db");
    // Canonical rows + extension profile + persisted regions — but NO
    // index at `expected_index_dir` (the deferred-lexical state).
    let writer = gold_seed(&gold_fixture(), &db)?;
    let index_path = expected_index_dir(&data_dir);
    ensure!(
        coding_agent_search::search::tantivy::searchable_index_fingerprint(&index_path)?.is_none(),
        "fixture must start without a published index"
    );
    let mut bridge = BridgeHarness::spawn_fixture(temp, data_dir, db, &["--enable-viewer-writes"])?;

    let patch = bridge.exchange(json!({
        "op":"patch_annotations","conversation_id":1,"expected_revision":1,
        "patch":{"notes":"replaced without an index"}
    }))?;
    ensure!(patch["ok"] == true, "patch refused: {patch}");

    // No index was fabricated: the fingerprint is still absent and the
    // marks row honestly reports `meta_pending` for the next ingest run.
    ensure!(
        coding_agent_search::search::tantivy::searchable_index_fingerprint(&index_path)?.is_none(),
        "annotation convergence must not fabricate an index"
    );
    let marks = writer
        .query("SELECT docs_state FROM viewer_search_region_marks WHERE conversation_id = 1")?;
    ensure!(marks.len() == 1, "marks row present: {marks:?}");
    ensure!(
        marks[0].get_typed::<String>(0)? == "meta_pending",
        "absent-index convergence must leave marks meta_pending: {marks:?}"
    );

    let page = search(&mut bridge, json!({"query":"fluxcap"}))?;
    ensure!(page["ok"] == false, "no-index search must refuse: {page}");
    ensure!(
        page["error"]["kind"] == "index_unavailable",
        "the reader contract still refuses honestly: {page}"
    );
    bridge.shutdown()
}

/// Ungated (non-ASCII) literal verification is bounded: a session whose
/// chat regions exceed the hydration budget can no longer be verified
/// exactly, so it degrades to `unseen` — the request refuses
/// `data_unavailable` without `allow_partial` (never a silent false
/// negative), while `allow_partial` serves the verified membership with
/// the `membership_incomplete` warning. Before the bound, a non-ASCII
/// literal hydrated EVERY chat region across the universe — one
/// `messages.content` point read each.
#[test]
fn search_sessions_non_ascii_verification_is_bounded() -> Result<()> {
    let mut fixture = gold_fixture();
    // 4_201 chat regions — one past the 4_096 request budget — and the
    // Cyrillic marker lives in the LAST region so the budget provably
    // gates the check.
    let mut messages: Vec<(i64, MessageRole, &'static str, Option<Value>)> = (0..4_200_i64)
        .map(|idx| (idx, MessageRole::Agent, "plain filler text", None))
        .collect();
    messages.push((
        4_200,
        MessageRole::Agent,
        "кириллический уникальный маркер",
        None,
    ));
    fixture.push(GoldSession {
        id: 8,
        agent: "claude_code",
        source_id: "local",
        external_id: "s-8-cyrillic-bulk",
        source_path: "/sessions/s-8-cyrillic-bulk.jsonl",
        workspace: None,
        title: "cyrillic bulk",
        started_at: Some(6_000),
        ended_at: Some(9_000),
        origin_host: None,
        metadata: json!({"cass":{"origin":{"kind":"local"}}}),
        messages,
    });
    let mut bridge = gold_harness_full(&fixture, &[])?;

    // Without allow_partial the unverifiable session refuses honestly —
    // budget exhaustion is `data_unavailable`, not retryable pending.
    let page = search(&mut bridge, json!({"query":"маркер"}))?;
    ensure!(
        page["ok"] == false,
        "an unverifiable ungated evaluation must refuse: {page}"
    );
    ensure!(
        page["error"]["kind"] == "data_unavailable",
        "budget exhaustion is honest-unavailable, never a pending retry: {page}"
    );

    // allow_partial still answers — the budget-exhausted session drops
    // out as honest `unknown` rather than a fabricated negative.
    let page = search(&mut bridge, json!({"query":"маркер","allow_partial":true}))?;
    ensure!(page["ok"] == true, "partial opt-in must serve: {page}");
    ensure!(
        page["result"]["complete"] == false,
        "an unverifiable session keeps the page incomplete: {page}"
    );
    ensure!(
        ids(&page).is_empty(),
        "no session verifies the gated literal: {page}"
    );
    // `search_sessions_unicode_deep_and_byte_budget` pins the other side:
    // a session INSIDE the budget verifies the same non-ASCII literal
    // exactly (deep coordinate and all).
    bridge.shutdown()
}

/// Two-phase region-doc publication is crash-safe: staging never touches
/// the marks row, a dropped writer or a FAILED COMMIT is the crash a
/// pre-commit `published` stamp used to certify, the failed commit
/// clears its queued stamps so a later commit cannot publish marks for
/// lost documents, and the next converge re-materializes the documents
/// and stamps `published` only after the commit seals them.
#[test]
fn region_doc_publication_is_crash_safe() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let data_dir = temp.path().join("data");
    std::fs::create_dir(&data_dir)?;
    let db = data_dir.join("archive.db");
    let writer = gold_seed(&gold_fixture(), &db)?;
    let index_path = expected_index_dir(&data_dir);
    let mark_state = |state_sql: &str| -> Result<String> {
        Ok(writer.query_row(state_sql)?.get_typed::<String>(0)?)
    };
    let pending_sql = "SELECT docs_state FROM viewer_search_region_marks WHERE conversation_id = 1";

    // Phase 1 — stage only: the marks row must still say `pending`
    // (the single statement that used to stamp it early is gone).
    {
        let mut index =
            coding_agent_search::search::tantivy::TantivyIndex::open_or_create(&index_path)?;
        let docs = index.stage_search_region_docs(&writer, 1)?;
        ensure!(docs > 0, "fixture session must produce region docs");
        let state = mark_state(pending_sql)?;
        ensure!(
            state == "pending",
            "staging must not stamp published: {state}"
        );
        // Crash: the writer drops WITHOUT commit — staged docs are lost.
    }
    let state = mark_state(pending_sql)?;
    ensure!(
        state == "pending",
        "a crashed stage must stay pending, never certified: {state}"
    );

    // Phase 2 — a FAILED commit: stage again, temporarily move the index
    // directory aside so publication deterministically fails even under root,
    // and the commit must fail while dropping its queued stamp. Once moved
    // back a plain commit succeeds — and the marks row is STILL pending,
    // proving the failed commit invalidated its stamp queue (otherwise this
    // commit would certify documents the lost commit may have dropped).
    {
        let mut index =
            coding_agent_search::search::tantivy::TantivyIndex::open_or_create(&index_path)?;
        let docs = index.stage_search_region_docs(&writer, 1)?;
        ensure!(docs > 0, "fixture session must produce region docs");
        let parked_index = temp.path().join("index-parked");
        std::fs::rename(&index_path, &parked_index)?;
        let failed = index.commit();
        std::fs::rename(&parked_index, &index_path)?;
        ensure!(failed.is_err(), "missing index dir must refuse commit");
        let state = mark_state(pending_sql)?;
        ensure!(
            state == "pending",
            "a failed commit must leave marks pending: {state}"
        );
        index.commit()?;
        let state = mark_state(pending_sql)?;
        ensure!(
            state == "pending",
            "a later commit must not stamp marks for the lost stage: {state}"
        );
    }

    // Recovery: converge the still-pending session on the same writer —
    // the commit seals the re-materialized documents, THEN stamps.
    {
        let mut index =
            coding_agent_search::search::tantivy::TantivyIndex::open_or_create(&index_path)?;
        index.converge_pending_search_region_docs(&writer, i64::MAX)?;
        index.commit_with_region_doc_stamps(&writer)?;
        let state = mark_state(pending_sql)?;
        ensure!(
            state == "published",
            "post-commit stamp must publish the converged session: {state}"
        );
    }
    Ok(())
}
