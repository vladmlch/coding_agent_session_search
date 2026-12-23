use super::*;

/// The post-commit marks stamp replays the stage-time snapshot as a
/// compare-and-swap: a republish or meta edit between stage and stamp is
/// refused — the newer pending state (and its queued delete list) is
/// never overwritten by a stamp that never saw it.
#[test]
fn region_doc_stamp_is_freshness_guarded() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let data_dir = temp.path().join("data");
    std::fs::create_dir(&data_dir)?;
    let db = data_dir.join("archive.db");
    let writer = gold_seed(&gold_fixture(), &db)?;
    let index_path = expected_index_dir(&data_dir);

    let mut index = QuillCassIndex::open_or_create(&index_path)?;
    let (_docs, stamp) = coding_agent_search::viewer_extensions::search_regions::stage_region_docs(
        &mut index, &writer, 1,
    )?;
    index.commit()?;

    // A concurrent republish/meta-edit lands between stage and stamp:
    // new revision, meta_pending, a queued stale identity.
    writer.execute(
        "UPDATE viewer_search_region_marks SET source_revision = source_revision + 1, \
         docs_state = 'meta_pending', pending_doc_deletes = '[\"stale-doc-id\"]' \
         WHERE conversation_id = 1",
    )?;
    let stamped =
        coding_agent_search::viewer_extensions::search_regions::stamp_region_docs_published(
            &writer,
            &[stamp.expect("a marks row must yield a stamp")],
        )?;
    ensure!(
        stamped == 0,
        "a stale stamp must be refused, not clobber the newer state"
    );
    let row = writer.query_row(
        "SELECT docs_state, pending_doc_deletes FROM viewer_search_region_marks \
         WHERE conversation_id = 1",
    )?;
    ensure!(
        row.get_typed::<String>(0)? == "meta_pending"
            && row.get_typed::<String>(1)? == "[\"stale-doc-id\"]",
        "the newer pending state survives the refused stamp: {row:?}"
    );

    // A fresh stage sees the new snapshot — it deletes the queued
    // identity and its stamp applies cleanly.
    let (_docs, stamp) = coding_agent_search::viewer_extensions::search_regions::stage_region_docs(
        &mut index, &writer, 1,
    )?;
    index.commit()?;
    let stamped =
        coding_agent_search::viewer_extensions::search_regions::stamp_region_docs_published(
            &writer,
            &[stamp.expect("a marks row must yield a stamp")],
        )?;
    ensure!(stamped == 1, "a current stamp applies: {stamped}");
    let row = writer.query_row(
        "SELECT docs_state, pending_doc_deletes FROM viewer_search_region_marks \
         WHERE conversation_id = 1",
    )?;
    ensure!(
        row.get_typed::<String>(0)? == "published" && row.get_typed::<String>(1)? == "[]",
        "the current stamp publishes and clears the queue: {row:?}"
    );
    Ok(())
}

/// Review I-3(b): the conservative stale queue RETIRES a session's old
/// chunks when the session shrinks. Three 30k-char messages pack two chat
/// chunks (messages 0+1, then 2 alone, marker at message 2's start so
/// chunk 1's prefix window claims it); a reindex that drops two messages
/// leaves ONE chat chunk. The republish must queue the retired chunk's
/// document identity — plus the phantom slot the old per-scope region
/// count conservatively covers — the commit must actually delete the
/// retired chunk from the engine, and the post-stamp fast lane must stop
/// claiming the retired marker while claiming the new body's term.
#[test]
fn search_regions_stale_queue_retires_shrunk_session_chunks() -> Result<()> {
    use coding_agent_search::viewer_extensions::search_regions::{
        REGION_DOC_BASE, SESSION_DOC_BASE, SESSION_DOC_SCOPE_SHIFT, session_scope_docs,
        session_scope_ordinal, stage_region_docs, stamp_region_docs_published,
    };
    // The archive outlives both bridges: each harness owns only a
    // throwaway tempdir, the real data dir rides in `archive`.
    let archive = tempfile::tempdir()?;
    let data_dir = archive.path().join("data");
    std::fs::create_dir(&data_dir)?;
    let db = data_dir.join("archive.db");

    let long_a: &'static str = Box::leak("a".repeat(30_000).into_boxed_str());
    let long_b: &'static str = Box::leak("b".repeat(30_000).into_boxed_str());
    let long_c: &'static str =
        Box::leak(format!("retiredchunkmarker {}", "c".repeat(30_000)).into_boxed_str());
    let mut fixture = gold_fixture();
    fixture.push(GoldSession {
        id: 8,
        agent: "claude_code",
        source_id: "local",
        external_id: "s-8-shrink",
        source_path: "/sessions/s-8-shrink.jsonl",
        workspace: None,
        title: "chunk shrink session",
        started_at: Some(6_500),
        ended_at: Some(9_500),
        origin_host: None,
        metadata: json!({"cass":{"origin":{"kind":"local"}}}),
        messages: vec![
            (0, MessageRole::User, long_a, None),
            (1, MessageRole::User, long_b, None),
            (2, MessageRole::User, long_c, None),
        ],
    });
    let writer = gold_seed(&fixture, &db)?;

    // Generation 1 — gold_harness_full's phased body: canonical docs,
    // every session's region docs staged, committed, stamped.
    let index_path = expected_index_dir(&data_dir);
    {
        let mut docs = Vec::new();
        for session in &fixture {
            for (idx, _role, content, _extra) in &session.messages {
                docs.push(CassDocument {
                    agent: session.agent.to_owned(),
                    workspace: session.workspace.map(str::to_owned),
                    workspace_original: session.workspace.map(str::to_owned),
                    source_path: session.source_path.to_owned(),
                    msg_idx: *idx as u64,
                    created_at: session.started_at.map(|base| base + idx),
                    title: Some(session.title.to_owned()),
                    content: (*content).to_owned(),
                    source_id: session.source_id.to_owned(),
                    origin_kind: "local".to_owned(),
                    origin_host: session.origin_host.map(str::to_owned),
                    conversation_id: Some(session.id),
                });
            }
        }
        let mut index = QuillCassIndex::open_or_create(&index_path)?;
        index.add_cass_documents(&docs)?;
        let mut stamps = Vec::new();
        for session in &fixture {
            let (_docs, stamp) = stage_region_docs(&mut index, &writer, session.id)?;
            if let Some(stamp) = stamp {
                stamps.push(stamp);
            }
        }
        index.commit()?;
        stamp_region_docs_published(&writer, &stamps)?;
        std::fs::write(
            index_path.join("schema_hash.json"),
            serde_json::to_vec(&json!({
                "schema_hash": coding_agent_search::search::tantivy::SCHEMA_HASH,
            }))?,
        )?;
    }

    // Gen-1 shape: the chat scope packs TWO chunks — messages 0+1 then
    // message 2 alone — and the marker rides chunk 1's prefix window.
    let chat_ordinal = session_scope_ordinal("chat");
    let chat_slot = |seq: u64| SESSION_DOC_BASE + (chat_ordinal << SESSION_DOC_SCOPE_SHIFT) + seq;
    let docs = session_scope_docs(&writer, 8)?.expect("session 8 owns session docs");
    let doc_slots = || -> Vec<u64> {
        let mut slots: Vec<u64> = docs.iter().map(|doc| doc.slot).collect();
        slots.sort_unstable();
        slots
    };
    // The title scope owns its own single chunk (SESSION_DOC_BASE + 0)
    // alongside the chat scope's two.
    ensure!(
        doc_slots() == vec![SESSION_DOC_BASE, chat_slot(0), chat_slot(1)],
        "90k chat chars pack two chat chunks plus the title doc: {:?}",
        doc_slots()
    );
    let chat_chunk1 = docs
        .iter()
        .find(|doc| doc.slot == chat_slot(1))
        .expect("chat chunk 1");
    ensure!(
        chat_chunk1.text.starts_with("retiredchunkmarker"),
        "the marker rides chunk 1: {:?}",
        chat_chunk1.text.chars().take(40).collect::<String>()
    );

    // Bridge #1: the fast lane claims the marker through chunk 1.
    drop(writer);
    let mut bridge =
        BridgeHarness::spawn_fixture(tempfile::tempdir()?, data_dir.clone(), db.clone(), &[])?;
    let page = search(&mut bridge, json!({"query":"retiredchunkmarker"}))?;
    assert_members(&page, &[8])?;
    bridge.shutdown()?;

    // The shrink: two messages dropped, the survivor's body replaced —
    // the shape a reindex of a truncated session file produces.
    let writer = Connection::open(db.to_string_lossy())?;
    writer.execute("DELETE FROM messages WHERE conversation_id = 8 AND idx > 0")?;
    writer.execute_with_params(
        "UPDATE messages SET content = ?1 WHERE conversation_id = 8 AND idx = 0",
        &param_slice_to_values(params!("newbodyterm shrunk single-chunk body")),
    )?;
    let shrunk = GoldSession {
        id: 8,
        agent: "claude_code",
        source_id: "local",
        external_id: "s-8-shrink",
        source_path: "/sessions/s-8-shrink.jsonl",
        workspace: None,
        title: "chunk shrink session",
        started_at: Some(6_500),
        ended_at: Some(9_500),
        origin_host: None,
        metadata: json!({"cass":{"origin":{"kind":"local"}}}),
        messages: vec![(
            0,
            MessageRole::User,
            "newbodyterm shrunk single-chunk body",
            None,
        )],
    };
    let conv = gold_conversation(&shrunk);
    let generation = coding_agent_search::viewer_extensions::projection::generation_for_canonical(
        &writer, &conv, 8,
    )?;
    coding_agent_search::viewer_extensions::search_regions::publish_search_regions(
        &writer,
        8,
        &generation.packet,
        &generation.structure,
    )?;

    // The queue pins the whole retire set:
    // - chat seq 1: the RETIRED chunk-1 document (the old live chunk),
    // - chat seq 2: the phantom slot the old 3-region chat count
    //   conservatively covers (a third chunk never existed),
    // - REGION_DOC_BASE+3: the old meta region row's document — the old
    //   inventory numbered it at ordinal 3 (after three chat regions);
    //   the shrunk inventory renumbers it to ordinal 1, so the pre-Stage-1
    //   region-doc diff queues the old slot.
    // The surviving chat chunk 0 is reclaimed, never queued.
    let row = writer.query_row(
        "SELECT docs_state, pending_doc_deletes FROM viewer_search_region_marks \
         WHERE conversation_id = 8",
    )?;
    let state = row.get_typed::<String>(0)?;
    let pending_raw = row.get_typed::<String>(1)?;
    ensure!(
        state == "pending",
        "the republish re-pends the marks row: {state}"
    );
    let doc_identity = |slot: u64| {
        frankensearch::quill::cass::cass_document_identity(
            "local",
            frankensearch::quill::cass::CassConversationKey {
                source_path: "/sessions/s-8-shrink.jsonl",
                id: Some(8),
            },
            slot,
        )
    };
    let mut queued: Vec<String> = serde_json::from_str(&pending_raw)?;
    let mut expected = vec![
        doc_identity(chat_slot(1)),
        doc_identity(chat_slot(2)),
        doc_identity(REGION_DOC_BASE + 3),
    ];
    queued.sort();
    expected.sort();
    ensure!(
        queued == expected,
        "exactly the retired chunk, its phantom sibling and the renumbered \
         meta region doc are queued: {pending_raw}"
    );

    // The shrunk session packs ONE chat chunk now (plus its title doc).
    let docs = session_scope_docs(&writer, 8)?.expect("session 8 still owns session docs");
    let mut shrunk_slots: Vec<u64> = docs.iter().map(|doc| doc.slot).collect();
    shrunk_slots.sort_unstable();
    ensure!(
        shrunk_slots == vec![SESSION_DOC_BASE, chat_slot(0)],
        "the shrunk session packs one chat chunk plus the title doc: {shrunk_slots:?}"
    );

    // Retire — the production lane from viewer_bridge::Writer::
    // converge_search_region_docs: one converge pass stages every
    // pending session, then the stamped commit executes the queued
    // stale deletes BEFORE flipping the marks row published. Plain
    // commit() seals the replacements but never executes the queue —
    // the retired chunk's posting would stay live while the marks row
    // claimed an empty queue.
    let mut index =
        coding_agent_search::search::tantivy::TantivyIndex::open_or_create(&index_path)?;
    let converged = index.converge_pending_search_region_docs(&writer, i64::MAX)?;
    ensure!(
        converged == 1,
        "only the re-pended session 8 converges: {converged}"
    );
    index.commit_with_region_doc_stamps(&writer)?;
    let row = writer.query_row(
        "SELECT docs_state, pending_doc_deletes FROM viewer_search_region_marks \
         WHERE conversation_id = 8",
    )?;
    ensure!(
        row.get_typed::<String>(0)? == "published" && row.get_typed::<String>(1)? == "[]",
        "the stamp publishes and clears the queue: {row:?}"
    );

    // Bridge #2: the retired chunk no longer claims — the marker's
    // posting set is empty — while the new body's term claims through
    // the repacked single chunk.
    drop(writer);
    let mut bridge =
        BridgeHarness::spawn_fixture(tempfile::tempdir()?, data_dir.clone(), db.clone(), &[])?;
    let page = search(&mut bridge, json!({"query":"retiredchunkmarker"}))?;
    ensure!(
        page["ok"] == true,
        "the retired-marker query must answer: {page}"
    );
    ensure!(
        ids(&page).is_empty(),
        "the retired chunk's document is gone from the posting set: {page}"
    );
    let page = search(&mut bridge, json!({"query":"newbodyterm"}))?;
    assert_members(&page, &[8])?;
    let item = page["result"]["items"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .find(|it| it["conversation_id"].as_i64() == Some(8))
        .unwrap_or(Value::Null);
    ensure!(
        item["witness_count"].as_i64() == Some(1),
        "the new body's witness is discovered on the repacked chunk: {page}"
    );
    bridge.shutdown()
}

/// GH #457 (full-rebuild doc-count refusal), minimized to the queue
/// contract that causes it. The marks queue rides forward across a
/// republish, and the ride-forward filter used to protect only
/// REGION-doc identities: a queued session×scope identity the CURRENT
/// derivation keeps — stale when an earlier epoch queued it, LIVE after
/// the conversation grew — survived the filter, the staged commit
/// executed it against the fresh candidate, and the fresh reader then
/// counted fewer documents than the run had staged (the owner's real
/// archive: 1,085,152 counted, 1,085,145 live, exit 9). The republish
/// must reclaim every live keep identity while still riding genuinely
/// stale entries forward — the ride-forward is the only path a queued
/// delete survives, so over-filtering would strand stale documents.
#[test]
fn pending_queue_riding_forward_never_deletes_a_live_session_doc() -> Result<()> {
    use coding_agent_search::viewer_extensions::search_regions::{
        SESSION_DOC_BASE, SESSION_DOC_SCOPE_SHIFT, session_scope_docs, session_scope_ordinal,
        stage_region_docs, stamp_region_docs_published,
    };

    // Session 8's chat packs TWO chunks; the first carries the probe
    // token. The pre-run archive state is injected verbatim: a pending
    // queue holding a LIVE keep identity plus a phantom beyond the keep.
    let long_z: &'static str =
        Box::leak(format!("ridemarkercero {}", "z".repeat(40_000)).into_boxed_str());
    let long_w: &'static str = Box::leak("w".repeat(40_000).into_boxed_str());
    let mut fixture = gold_fixture();
    fixture.push(GoldSession {
        id: 8,
        agent: "claude_code",
        source_id: "local",
        external_id: "s-8-ride",
        source_path: "/sessions/s-8-ride.jsonl",
        workspace: None,
        title: "gh457 ride forward session",
        started_at: Some(6_500),
        ended_at: Some(9_500),
        origin_host: None,
        metadata: json!({"cass":{"origin":{"kind":"local"}}}),
        messages: vec![
            (0, MessageRole::User, long_z, None),
            (1, MessageRole::User, long_w, None),
        ],
    });

    let archive = tempfile::tempdir()?;
    let data_dir = archive.path().join("data");
    std::fs::create_dir(&data_dir)?;
    let db = data_dir.join("archive.db");
    let writer = gold_seed(&fixture, &db)?;
    let index_path = expected_index_dir(&data_dir);

    // Generation 1 — the real lane's stage → commit → stamp order.
    {
        let mut docs = Vec::new();
        for session in &fixture {
            for (idx, _role, content, _extra) in &session.messages {
                docs.push(CassDocument {
                    agent: session.agent.to_owned(),
                    workspace: session.workspace.map(str::to_owned),
                    workspace_original: session.workspace.map(str::to_owned),
                    source_path: session.source_path.to_owned(),
                    msg_idx: *idx as u64,
                    created_at: session.started_at.map(|base| base + idx),
                    title: Some(session.title.to_owned()),
                    content: (*content).to_owned(),
                    source_id: session.source_id.to_owned(),
                    origin_kind: "local".to_owned(),
                    origin_host: session.origin_host.map(str::to_owned),
                    conversation_id: Some(session.id),
                });
            }
        }
        let mut index = QuillCassIndex::open_or_create(&index_path)?;
        index.add_cass_documents(&docs)?;
        let mut stamps = Vec::new();
        for session in &fixture {
            let (_docs, stamp) = stage_region_docs(&mut index, &writer, session.id)?;
            if let Some(stamp) = stamp {
                stamps.push(stamp);
            }
        }
        index.commit()?;
        stamp_region_docs_published(&writer, &stamps)?;
        std::fs::write(
            index_path.join("schema_hash.json"),
            serde_json::to_vec(&json!({
                "schema_hash": coding_agent_search::search::tantivy::SCHEMA_HASH,
            }))?,
        )?;
    }

    let chat_ordinal = session_scope_ordinal("chat");
    let chat_slot = |seq: u64| SESSION_DOC_BASE + (chat_ordinal << SESSION_DOC_SCOPE_SHIFT) + seq;
    let doc_identity = |slot: u64| {
        frankensearch::quill::cass::cass_document_identity(
            "local",
            frankensearch::quill::cass::CassConversationKey {
                source_path: "/sessions/s-8-ride.jsonl",
                id: Some(8),
            },
            slot,
        )
    };
    let docs = session_scope_docs(&writer, 8)?.expect("session 8 owns session docs");
    let mut live_slots: Vec<u64> = docs.iter().map(|doc| doc.slot).collect();
    live_slots.sort_unstable();
    ensure!(
        live_slots == vec![SESSION_DOC_BASE, chat_slot(0), chat_slot(1)],
        "80k chat chars pack two chat chunks plus the title doc: {live_slots:?}"
    );

    // The pre-run state: an earlier epoch's queue left pending — its
    // chat seq 0 entry was stale against THAT epoch's smaller keep and
    // is LIVE against the current one; chat seq 9 is a phantom.
    let pre_run_queue = serde_json::to_string(&vec![
        doc_identity(chat_slot(0)),
        doc_identity(chat_slot(9)),
    ])?;
    writer.execute_with_params(
        "UPDATE viewer_search_region_marks SET docs_state = 'pending', \
         pending_doc_deletes = ?1 WHERE conversation_id = 8",
        &param_slice_to_values(params![pre_run_queue]),
    )?;

    // The full rebuild's republish: same conversation, same content —
    // exactly what `cass index --full` does for every session.
    let spec = fixture.iter().find(|s| s.id == 8).expect("session 8 spec");
    let conv = gold_conversation(spec);
    let generation = coding_agent_search::viewer_extensions::projection::generation_for_canonical(
        &writer, &conv, 8,
    )?;
    coding_agent_search::viewer_extensions::search_regions::publish_search_regions(
        &writer,
        8,
        &generation.packet,
        &generation.structure,
    )?;

    // The queue contract: no LIVE keep identity may stay queued (the
    // stamped commit would delete it from the fresh candidate — the
    // GH #457 deficit), and the phantom must ride forward untouched.
    let row = writer.query_row(
        "SELECT docs_state, pending_doc_deletes FROM viewer_search_region_marks \
         WHERE conversation_id = 8",
    )?;
    ensure!(
        row.get_typed::<String>(0)? == "pending",
        "the republish re-pends the marks row"
    );
    let pending_raw = row.get_typed::<String>(1)?;
    let mut queued: Vec<String> = serde_json::from_str(&pending_raw)?;
    let keep: Vec<String> = docs.iter().map(|doc| doc_identity(doc.slot)).collect();
    let live_queued: Vec<&String> = queued.iter().filter(|id| keep.contains(id)).collect();
    ensure!(
        live_queued.is_empty(),
        "GH #457: the republish queued {live_queued:?} — identities the \
         current derivation KEEPS; the stamped commit would delete live \
         documents the run already counted: {pending_raw}"
    );
    let mut want = vec![doc_identity(chat_slot(9))];
    queued.sort();
    want.sort();
    ensure!(
        queued == want,
        "only the phantom stale entry may ride forward: {pending_raw}"
    );

    // The production converge lane: one pass stages the re-pended
    // session, then the stamped commit executes the queue against the
    // live archive.
    let mut index =
        coding_agent_search::search::tantivy::TantivyIndex::open_or_create(&index_path)?;
    let converged = index.converge_pending_search_region_docs(&writer, i64::MAX)?;
    ensure!(
        converged == 1,
        "only the re-pended session 8 converges: {converged}"
    );
    index.commit_with_region_doc_stamps(&writer)?;
    let row = writer.query_row(
        "SELECT docs_state, pending_doc_deletes FROM viewer_search_region_marks \
         WHERE conversation_id = 8",
    )?;
    ensure!(
        row.get_typed::<String>(0)? == "published" && row.get_typed::<String>(1)? == "[]",
        "the stamp publishes and clears the queue"
    );

    // The user-visible consequence (GH #457's fresh-reader deficit): the
    // live chunk's posting set must answer after the stamped commit.
    drop(writer);
    let mut bridge =
        BridgeHarness::spawn_fixture(tempfile::tempdir()?, data_dir.clone(), db.clone(), &[])?;
    let page = search(&mut bridge, json!({"query":"ridemarkercero"}))?;
    assert_members(&page, &[8])?;
    ensure!(
        page["result"]["membership_source"] == "session_scope_docs",
        "the live chunk answers on the session-scope-doc lane: {page}"
    );
    bridge.shutdown()
}

/// The meta-replacement lane rides the same marks queue forward
/// (`replace_meta_regions`) and must respect the same contract: a queued
/// LIVE session×scope identity is reclaimed, phantom stale entries ride
/// on. The meta lane rewrites only `meta:*` rows, so the session keep it
/// must honor is the one derived from the surviving rows.
#[test]
fn meta_replacement_riding_forward_never_deletes_a_live_session_doc() -> Result<()> {
    use coding_agent_search::viewer_extensions::search_regions::{
        SESSION_DOC_BASE, SESSION_DOC_SCOPE_SHIFT, replace_meta_regions, session_scope_docs,
        session_scope_ordinal,
    };

    let temp = tempfile::tempdir()?;
    let data_dir = temp.path().join("data");
    std::fs::create_dir(&data_dir)?;
    let db = data_dir.join("archive.db");
    let writer = gold_seed(&gold_fixture(), &db)?;

    let chat_ordinal = session_scope_ordinal("chat");
    let chat_slot = |seq: u64| SESSION_DOC_BASE + (chat_ordinal << SESSION_DOC_SCOPE_SHIFT) + seq;
    let doc_identity = |slot: u64| {
        frankensearch::quill::cass::cass_document_identity(
            "local",
            frankensearch::quill::cass::CassConversationKey {
                source_path: "/sessions/s-1-chat.jsonl",
                id: Some(1),
            },
            slot,
        )
    };

    // S1's chat scope keeps exactly one chunk; the pre-run queue wants
    // that LIVE chunk dead plus a phantom.
    let pre_run_queue = serde_json::to_string(&vec![
        doc_identity(chat_slot(0)),
        doc_identity(chat_slot(9)),
    ])?;
    writer.execute_with_params(
        "UPDATE viewer_search_region_marks SET docs_state = 'pending', \
         pending_doc_deletes = ?1 WHERE conversation_id = 1",
        &param_slice_to_values(params![pre_run_queue]),
    )?;

    replace_meta_regions(&writer, 1)?;

    let row = writer.query_row(
        "SELECT docs_state, pending_doc_deletes FROM viewer_search_region_marks \
         WHERE conversation_id = 1",
    )?;
    ensure!(
        row.get_typed::<String>(0)? == "meta_pending",
        "the meta replacement re-pends the marks row: {:?}",
        row.get_typed::<String>(0)?
    );
    let pending_raw = row.get_typed::<String>(1)?;
    let queued: Vec<String> = serde_json::from_str(&pending_raw)?;
    let keep: Vec<String> = session_scope_docs(&writer, 1)?
        .expect("S1 owns session docs")
        .iter()
        .map(|doc| doc_identity(doc.slot))
        .collect();
    let live_queued: Vec<&String> = queued.iter().filter(|id| keep.contains(id)).collect();
    ensure!(
        live_queued.is_empty(),
        "GH #457 (meta lane): the replacement queued {live_queued:?} — \
         identities the current derivation KEEPS: {pending_raw}"
    );
    ensure!(
        queued.contains(&doc_identity(chat_slot(9))),
        "the phantom stale entry must ride forward: {pending_raw}"
    );
    Ok(())
}

/// GH #457, Layer 2: a crash-left pending queue — or one left by a
/// conversation the receipt-guarded full scan skipped — is replayed by
/// the terminal converge WITHOUT any republish ever re-filtering it: the
/// rebuild stages the current docs, commits, and the stamp replay
/// executes the queue verbatim against the fresh candidate. An identity
/// the staged generation KEEPS is live in the just-committed candidate by
/// construction, so deleting it makes the fresh reader count fewer
/// documents than the run staged (the owner's real archive: 1,085,152
/// counted, 1,085,145 live, exit 9). The stamp's keep set — the exact
/// identities the stage upserted — is the only filter this path has, so
/// the replay must never delete a keep identity while still retiring
/// every genuinely stale one.
#[test]
fn pending_queue_without_republish_never_deletes_a_live_session_doc() -> Result<()> {
    use coding_agent_search::viewer_extensions::search_regions::{
        SESSION_DOC_BASE, SESSION_DOC_SCOPE_SHIFT, session_scope_ordinal, stage_region_docs,
        stamp_region_docs_published,
    };

    // Session 8's chat packs TWO chunks; the first carries the probe
    // token — the LIVE chunk a stale epoch's queue wants dead.
    let long_z: &'static str =
        Box::leak(format!("ridemarkercero {}", "z".repeat(40_000)).into_boxed_str());
    let long_w: &'static str = Box::leak("w".repeat(40_000).into_boxed_str());
    let mut fixture = gold_fixture();
    fixture.push(GoldSession {
        id: 8,
        agent: "claude_code",
        source_id: "local",
        external_id: "s-8-crash",
        source_path: "/sessions/s-8-crash.jsonl",
        workspace: None,
        title: "gh457 crash-left queue session",
        started_at: Some(6_500),
        ended_at: Some(9_500),
        origin_host: None,
        metadata: json!({"cass":{"origin":{"kind":"local"}}}),
        messages: vec![
            (0, MessageRole::User, long_z, None),
            (1, MessageRole::User, long_w, None),
        ],
    });

    let archive = tempfile::tempdir()?;
    let data_dir = archive.path().join("data");
    std::fs::create_dir(&data_dir)?;
    let db = data_dir.join("archive.db");
    let writer = gold_seed(&fixture, &db)?;
    let index_path = expected_index_dir(&data_dir);

    // Generation 1 — the real lane's stage → commit → stamp order.
    {
        let mut docs = Vec::new();
        for session in &fixture {
            for (idx, _role, content, _extra) in &session.messages {
                docs.push(CassDocument {
                    agent: session.agent.to_owned(),
                    workspace: session.workspace.map(str::to_owned),
                    workspace_original: session.workspace.map(str::to_owned),
                    source_path: session.source_path.to_owned(),
                    msg_idx: *idx as u64,
                    created_at: session.started_at.map(|base| base + idx),
                    title: Some(session.title.to_owned()),
                    content: (*content).to_owned(),
                    source_id: session.source_id.to_owned(),
                    origin_kind: "local".to_owned(),
                    origin_host: session.origin_host.map(str::to_owned),
                    conversation_id: Some(session.id),
                });
            }
        }
        let mut index = QuillCassIndex::open_or_create(&index_path)?;
        index.add_cass_documents(&docs)?;
        let mut stamps = Vec::new();
        for session in &fixture {
            let (_docs, stamp) = stage_region_docs(&mut index, &writer, session.id)?;
            if let Some(stamp) = stamp {
                stamps.push(stamp);
            }
        }
        index.commit()?;
        stamp_region_docs_published(&writer, &stamps)?;
        std::fs::write(
            index_path.join("schema_hash.json"),
            serde_json::to_vec(&json!({
                "schema_hash": coding_agent_search::search::tantivy::SCHEMA_HASH,
            }))?,
        )?;
    }

    let chat_ordinal = session_scope_ordinal("chat");
    let chat_slot = |seq: u64| SESSION_DOC_BASE + (chat_ordinal << SESSION_DOC_SCOPE_SHIFT) + seq;
    let doc_identity = |slot: u64| {
        frankensearch::quill::cass::cass_document_identity(
            "local",
            frankensearch::quill::cass::CassConversationKey {
                source_path: "/sessions/s-8-crash.jsonl",
                id: Some(8),
            },
            slot,
        )
    };

    // The crash-left state: an earlier epoch's queue holds a LIVE keep
    // identity (chat chunk 0 — stale when that epoch wrote it, live now)
    // plus a phantom, and NO republish runs to re-filter it — exactly the
    // receipt-skipped conversation of a full rebuild whose terminal
    // converge still replays the pending queue.
    let stale_queue = serde_json::to_string(&vec![
        doc_identity(chat_slot(0)),
        doc_identity(chat_slot(9)),
    ])?;
    writer.execute_with_params(
        "UPDATE viewer_search_region_marks SET docs_state = 'pending', \
         pending_doc_deletes = ?1 WHERE conversation_id = 8",
        &param_slice_to_values(params![stale_queue]),
    )?;

    // The terminal converge stages the CURRENT docs and commits; the
    // stamp replay then executes the queue against the fresh candidate.
    let mut index =
        coding_agent_search::search::tantivy::TantivyIndex::open_or_create(&index_path)?;
    let converged = index.converge_pending_search_region_docs(&writer, i64::MAX)?;
    ensure!(
        converged == 1,
        "only the re-pended session 8 converges: {converged}"
    );
    index.commit_with_region_doc_stamps(&writer)?;
    let row = writer.query_row(
        "SELECT docs_state, pending_doc_deletes FROM viewer_search_region_marks \
         WHERE conversation_id = 8",
    )?;
    ensure!(
        row.get_typed::<String>(0)? == "published" && row.get_typed::<String>(1)? == "[]",
        "the stamp publishes and clears the queue"
    );

    // The user-visible consequence (GH #457's fresh-reader deficit): the
    // LIVE chunk's posting set must still answer after the stamped commit
    // executed the stale queue.
    drop(writer);
    let mut bridge =
        BridgeHarness::spawn_fixture(tempfile::tempdir()?, data_dir.clone(), db.clone(), &[])?;
    let page = search(&mut bridge, json!({"query":"ridemarkercero"}))?;
    assert_members(&page, &[8])?;
    ensure!(
        page["result"]["membership_source"] == "session_scope_docs",
        "the live chunk answers on the session-scope-doc lane: {page}"
    );
    bridge.shutdown()
}

/// The live region-doc bound counts ONLY doc-backed rows — chat regions
/// (canonical `quill_idx`, `indexed_text` NULL) own no document — plus,
/// since Stage 1, the session×scope chunks every marked conversation
/// stages into the same archive (one per (scope, chunk) the packer
/// emits). The earlier `marks.region_count` bound charged every persisted
/// row for a doc it never had, under-counted the observed message share,
/// and broke the watch checkpoint's refresh/early-exit equality.
#[test]
fn live_region_doc_bound_counts_only_doc_backed_rows() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let data_dir = temp.path().join("data");
    std::fs::create_dir(&data_dir)?;
    let db = data_dir.join("archive.db");
    let writer = gold_seed(&gold_fixture(), &db)?;

    let doc_backed: i64 = writer
        .query_row(
            "SELECT COUNT(*) FROM viewer_search_regions \
             WHERE quill_idx >= 1099511627776 AND indexed_text IS NOT NULL",
        )?
        .get_typed(0)?;
    let total_rows: i64 = writer
        .query_row("SELECT COUNT(*) FROM viewer_search_regions")?
        .get_typed(0)?;
    ensure!(
        total_rows > doc_backed,
        "fixture must contain non-doc-backed chat rows: {total_rows} vs {doc_backed}"
    );
    // The Stage 1 session-doc term: one chunk per (scope, chunk) the
    // packer derives per MARKED conversation — the same public derivation
    // the staging lane runs, so the bound stays exact at convergence.
    let marked: Vec<i64> = {
        let rows = writer.query("SELECT conversation_id FROM viewer_search_region_marks")?;
        let mut ids = Vec::new();
        for row in &rows {
            ids.push(row.get_typed::<i64>(0)?);
        }
        ids
    };
    let mut session_chunks = 0_u64;
    for cid in &marked {
        session_chunks +=
            coding_agent_search::viewer_extensions::search_regions::session_scope_docs(
                &writer, *cid,
            )?
            .map_or(0, |docs| docs.len() as u64);
    }
    ensure!(
        session_chunks > 0,
        "the fixture must stage session×scope chunks: {session_chunks}"
    );
    let bound =
        coding_agent_search::viewer_extensions::search_regions::live_region_doc_bound(&writer)?;
    ensure!(
        bound == doc_backed as u64 + session_chunks,
        "bound must count doc-backed rows plus session×scope chunks: {bound} != {}",
        doc_backed as u64 + session_chunks
    );
    let marks_total: i64 = writer
        .query_row("SELECT COALESCE(SUM(region_count),0) FROM viewer_search_region_marks")?
        .get_typed(0)?;
    ensure!(
        (doc_backed as u64) < marks_total as u64,
        "the old region_count bound ({marks_total}) over-counted doc-backed rows ({doc_backed})"
    );

    // A queued stale identity raises the bound by exactly its length.
    writer.execute(
        "UPDATE viewer_search_region_marks SET pending_doc_deletes = '[\"a\",\"b\"]' \
         WHERE conversation_id = 1",
    )?;
    let bound =
        coding_agent_search::viewer_extensions::search_regions::live_region_doc_bound(&writer)?;
    ensure!(
        bound == doc_backed as u64 + session_chunks + 2,
        "pending deletes bound stale identities: {bound}"
    );
    Ok(())
}

/// Anchoring is linear in the session size: deriving regions used to
/// scan `structure.steps` per message and `structure.tool_calls` per
/// call (O(M·S + C·T) inside the generation transaction). Deriving at
/// 16k vs 32k messages proves the scaling is ~2× (linear), never ~4×
/// (quadratic), while every tool region still resolves its step/turn
/// anchor through the maps.
#[test]
fn region_derivation_anchors_large_session_in_linear_time() -> Result<()> {
    // Two bulk sessions, 16k and 32k messages, a tool call on every
    // second message — enough structure for the quadratic term to
    // dominate utterly if it still existed.
    let bulk = |id: i64,
                count: i64,
                external_id: &'static str,
                source_path: &'static str|
     -> GoldSession {
        let messages: Vec<(i64, MessageRole, &'static str, Option<Value>)> = (0..count)
            .map(|idx| {
                if idx % 2 == 0 {
                    (
                        idx,
                        MessageRole::Agent,
                        "working",
                        Some(json!({"type":"assistant","message":{"role":"assistant",
                            "content":[{"type":"tool_use","id":format!("call-{id}-{idx}"),
                                "name":"Bash","input":{"command":format!("cmd-{idx}")}}]}})),
                    )
                } else {
                    (idx, MessageRole::Agent, "progress", None)
                }
            })
            .collect();
        GoldSession {
            id,
            agent: "claude_code",
            source_id: "local",
            external_id,
            source_path,
            workspace: None,
            title: "bulk anchors",
            started_at: Some(1_000),
            ended_at: Some(9_000),
            origin_host: None,
            metadata: json!({"cass":{"origin":{"kind":"local"}}}),
            messages,
        }
    };
    let fixture = vec![
        bulk(
            1,
            16_000,
            "s-bulk-anchors-a",
            "/sessions/s-bulk-anchors-a.jsonl",
        ),
        bulk(
            2,
            32_000,
            "s-bulk-anchors-b",
            "/sessions/s-bulk-anchors-b.jsonl",
        ),
    ];

    let temp = tempfile::tempdir()?;
    let data_dir = temp.path().join("data");
    std::fs::create_dir(&data_dir)?;
    let db = data_dir.join("archive.db");
    {
        let storage = FrankenStorage::open(&db)?;
        let agent_id = storage.ensure_agent(&Agent {
            id: None,
            slug: "claude_code".to_owned(),
            name: "claude_code".to_owned(),
            version: None,
            kind: AgentKind::Cli,
        })?;
        for session in &fixture {
            let outcome =
                storage.insert_conversation_tree(agent_id, None, &gold_conversation(session))?;
            ensure!(
                outcome.conversation_id == session.id,
                "bulk fixture insertion order pins conversation ids"
            );
        }
    }
    let writer = Connection::open(db.to_string_lossy())?;

    let mut durations = Vec::new();
    for session in &fixture {
        let conv = gold_conversation(session);
        let generation =
            coding_agent_search::viewer_extensions::projection::generation_for_canonical(
                &writer, &conv, session.id,
            )?;
        let started = Instant::now();
        let regions =
            coding_agent_search::viewer_extensions::search_regions::derive_message_regions(
                session.id,
                &generation.packet,
                &generation.structure,
            );
        let elapsed = started.elapsed();
        let tool_regions = regions.iter().filter(|r| r.scope == "tools").count();
        ensure!(
            tool_regions == session.messages.len() / 2,
            "one tool region per call: {tool_regions}"
        );
        ensure!(
            regions
                .iter()
                .filter(|r| r.scope == "tools")
                .all(|r| r.step_index.is_some() && r.message_idx.is_some()),
            "every tool region keeps its anchors through the maps"
        );
        durations.push(elapsed);
    }
    let (small, large) = (durations[0], durations[1]);
    // Linear doubling ≈ 2×, quadratic ≈ 4×. Generous margin against
    // allocator noise while still excluding the old scan's ratio.
    ensure!(
        large < small * 3 && large < Duration::from_secs(30),
        "region derivation must stay linear — 16k={small:?} 32k={large:?}"
    );
    Ok(())
}

/// A `canonical_read_failed` (the replaced-inode signal) must also rebind
/// the deferred converge lane: without it the worker's `OwnedWriter` keeps
/// probing/draining/certifying the DEAD inode — reporting success — while
/// the live file's marks stay `meta_pending` for the rest of the session.
/// The marks row on the live archive is the durable proof: only a converge
/// committed through the REBOUND writer can publish it.
#[cfg(unix)]
#[test]
fn search_sessions_replaced_archive_inode_rebinds_converge_lane() -> Result<()> {
    let mut bridge = gold_harness_full(&gold_fixture(), &["--enable-viewer-writes"])?;

    // One healthy deferred converge first: the worker is spawned and its
    // writer is bound to the ORIGINAL archive inode.
    let patch = bridge.exchange(json!({
        "op":"patch_annotations","conversation_id":1,"expected_revision":1,
        "patch":{"notes":"prebind note"}
    }))?;
    ensure!(patch["ok"] == true, "patch refused: {patch}");
    let page = search(&mut bridge, json!({"query":"prebind"}))?;
    assert_members(&page, &[1])?;

    // Capture one consistent committed snapshot before the path swap. A raw
    // byte copy of a live main/WAL/SHM bundle can tear the transient SHM or
    // split a WAL commit; `VACUUM INTO` is SQLite's consistent online copy.
    let next = bridge.data_dir.join("archive.db.next");
    {
        let snapshot = Connection::open(bridge.db.to_string_lossy())?;
        snapshot.backup_exact_to(&next)?;
    }

    // Swap the archive path for a symlink — the strict reader refuses a
    // non-regular archive as `canonical_read_failed`; that arm drops the
    // writable handles and must queue the lane rebind too. The original
    // family sidecars stay path-bound to `archive.db`, so unlink them rather
    // than letting the replacement inherit another database's WAL state.
    let original = bridge.data_dir.join("archive.db.original");
    std::fs::rename(&bridge.db, &original)?;
    for suffix in ["-wal", "-shm", "-journal"] {
        let sidecar = bridge.data_dir.join(format!("archive.db{suffix}"));
        if sidecar.exists() {
            std::fs::remove_file(sidecar)?;
        }
    }
    std::os::unix::fs::symlink(&original, &bridge.db)?;
    let refused = bridge.exchange(json!({"op":"session","conversation_id":1}))?;
    ensure!(
        refused["ok"] == false,
        "symlinked archive must refuse: {refused}"
    );
    ensure!(
        refused["error"]["kind"] == "canonical_read_failed",
        "expected canonical_read_failed, got {refused}"
    );

    // Restore the consistent snapshot on a NEW inode — the live file the
    // rebound lane must write.
    std::fs::remove_file(&bridge.db)?;
    std::fs::rename(&next, &bridge.db)?;

    // The next patch converges through the REBOUND lane: the queued
    // `Rebind` drops the worker's dead-inode writer before its `Converge`
    // reopens on the replacement. `get_annotations` joins the lane without
    // running an index read, so `published` marks here can only come from
    // the worker's own converge — never the inline fold a search pays.
    let patch = bridge.exchange(json!({
        "op":"patch_annotations","conversation_id":1,"expected_revision":2,
        "patch":{"notes":"postbind note"}
    }))?;
    ensure!(patch["ok"] == true, "patch refused: {patch}");
    let annotations = bridge.exchange(json!({"op":"get_annotations","conversation_id":1}))?;
    ensure!(annotations["ok"] == true, "{annotations}");

    let writer = Connection::open(bridge.db.to_string_lossy())?;
    let marks = writer
        .query("SELECT docs_state FROM viewer_search_region_marks WHERE conversation_id = 1")?;
    ensure!(marks.len() == 1, "marks row present: {marks:?}");
    ensure!(
        marks[0].get_typed::<String>(0)? == "published",
        "rebound lane must converge the live inode, not the dead one: {marks:?}"
    );
    drop(writer);

    let page = search(&mut bridge, json!({"query":"postbind"}))?;
    assert_members(&page, &[1])?;
    bridge.shutdown()
}

/// The deferred-converge debt latch is PERSISTENT, not a per-flush window:
/// a failed `Converge` followed by TWO flush joins must leave
/// `converge_needed` set until a real drain. The earlier latch reset on
/// the first flush, so the second reported success, cleared the flag and
/// stranded `meta_pending` marks — and every later index read — forever.
#[cfg(unix)]
#[test]
fn search_sessions_failed_converge_debt_survives_repeated_flushes() -> Result<()> {
    let mut bridge = gold_harness_full(&gold_fixture(), &["--enable-viewer-writes"])?;
    let index_dir = expected_index_dir(&bridge.data_dir);

    // Force the worker's converge pass to fail even under euid == 0: the
    // published Quill index stays readable (the fingerprint probe still reads
    // MANIFEST and reports it live), while holding the exclusive Quill writer
    // LOCK in this test process makes the child bridge's writer open fail
    // immediately with WriterBusy.
    let held_writer = QuillCassIndex::open_or_create(&index_dir)?;

    let patch = bridge.exchange(json!({
        "op":"patch_annotations","conversation_id":1,"expected_revision":1,
        "patch":{"notes":"debtfragment owed"}
    }))?;
    ensure!(patch["ok"] == true, "patch refused: {patch}");

    // Flush join #1: the queued Converge runs before the ack — while LOCK is
    // held it fails, latching the debt. This op folds nothing.
    let annotations = bridge.exchange(json!({"op":"get_annotations","conversation_id":1}))?;
    ensure!(annotations["ok"] == true, "{annotations}");
    let writer = Connection::open(bridge.db.to_string_lossy())?;
    let marks = writer
        .query("SELECT docs_state FROM viewer_search_region_marks WHERE conversation_id = 1")?;
    ensure!(
        marks.len() == 1 && marks[0].get_typed::<String>(0)? == "meta_pending",
        "the injected converge failure must leave marks pending: {marks:?}"
    );

    // Release the writer LOCK, then flush join #2 with NO intervening command:
    // the persistent latch must still report the owed work — the old
    // per-flush window reported success here and cleared the flag.
    drop(held_writer);
    let annotations = bridge.exchange(json!({"op":"get_annotations","conversation_id":1}))?;
    ensure!(annotations["ok"] == true, "{annotations}");

    // The index read then folds the owed converge inline: the new meta
    // fragment matches and the durable marks row publishes.
    let page = search(&mut bridge, json!({"query":"debtfragment"}))?;
    assert_members(&page, &[1])?;
    let marks = writer
        .query("SELECT docs_state FROM viewer_search_region_marks WHERE conversation_id = 1")?;
    ensure!(
        marks.len() == 1 && marks[0].get_typed::<String>(0)? == "published",
        "the retried converge must publish the owed marks: {marks:?}"
    );
    drop(writer);
    bridge.shutdown()
}

/// (i) A session whose ONLY inventory gap is `agent_message_encrypted`
/// (text provably absent at the source) must ANSWER strict search — no
/// `allow_partial` — because membership over the existing text is exact.
/// The result item carries the `source_text_absent` annotation, clean
/// sessions carry an empty one, and the response counts how many of the
/// evaluated sessions had such a gap.
#[test]
fn search_sessions_source_absent_gap_answers_strict_with_annotation() -> Result<()> {
    let mut bridge = gold_harness()?;
    set_facts_coverage(&bridge, 5, "unavailable", codex_encrypted_manifest())?;

    // S5's chat text ("codex remote quux") still exists and matches: the
    // strict page answers S3+S5 exactly as if the facts were complete.
    let page = search(&mut bridge, json!({"query":"quux"}))?;
    assert_members(&page, &[3, 5])?;
    let s5 = result_item(&page, 5)?;
    ensure!(
        s5["source_text_absent"] == json!(["agent_message_encrypted"]),
        "the source-absent session must be annotated with its reason: {s5}"
    );
    let s3 = result_item(&page, 3)?;
    ensure!(
        s3["source_text_absent"] == json!([]),
        "a session without gaps keeps an empty annotation: {s3}"
    );
    ensure!(
        page["result"]["source_absent_sessions"] == 1,
        "one evaluated session had a source-absent gap: {page}"
    );

    // A term S5's existing text lacks is a PROVEN non-member: S5 drops out
    // of the result set and the strict answer stays complete — but S5 was
    // still evaluated under source-absence, so the response keeps counting
    // it even though it is not a result item.
    let page = search(&mut bridge, json!({"query":"foo"}))?;
    assert_members(&page, &[1, 2])?;
    ensure!(
        page["result"]["source_absent_sessions"] == 1,
        "the count covers the evaluated universe, not just result items: {page}"
    );
    bridge.shutdown()
}

/// (ii) A source-absent session does not unlock strict search for the
/// rest of the universe: one additional NOT-READ gap (`tool_output_not_
/// recorded` — text that exists at the source but was not recorded) keeps
/// the honest `data_unavailable` refusal. Narrowing the universe to the
/// source-absent session alone answers strictly again.
#[test]
fn search_sessions_source_absent_plus_unread_gap_still_refuses() -> Result<()> {
    let mut bridge = gold_harness()?;
    set_facts_coverage(&bridge, 5, "unavailable", codex_encrypted_manifest())?;
    set_facts_coverage(&bridge, 4, "partial", claude_unread_tool_output_manifest())?;

    // S4's unrecorded tool output could still hold "quux": the strict
    // answer stays refused — the (b) relaxation never weakens an (a) gap.
    let page = search(&mut bridge, json!({"query":"quux"}))?;
    ensure!(page["ok"] == false, "the unread gap must refuse: {page}");
    ensure!(
        page["error"]["kind"] == "data_unavailable",
        "expected data_unavailable, got {page}"
    );

    // With the universe narrowed to the source-absent session alone, the
    // strict answer is exact again.
    let page = search(
        &mut bridge,
        json!({"query":"quux","filters":{"provider":"codex"}}),
    )?;
    assert_members(&page, &[5])?;
    let s5 = result_item(&page, 5)?;
    ensure!(
        s5["source_text_absent"] == json!(["agent_message_encrypted"]),
        "the source-absent session must be annotated: {s5}"
    );
    ensure!(
        page["result"]["source_absent_sessions"] == 1,
        "one evaluated session had a source-absent gap: {page}"
    );
    bridge.shutdown()
}

/// (iii) NOT queries over a source-absent session: its existing text
/// provably lacks the term, so the session IS a NOT-match — exact strict
/// membership, annotated like any other result item.
#[test]
fn search_sessions_not_query_treats_source_absent_session_as_exact() -> Result<()> {
    let mut bridge = gold_harness()?;
    set_facts_coverage(&bridge, 5, "unavailable", codex_encrypted_manifest())?;

    // No session contains the term: every non-subagent session is a
    // NOT-match, including the source-absent S5.
    let page = search(&mut bridge, json!({"query":"NOT zzz_absent_literal"}))?;
    assert_members(&page, &[1, 2, 3, 4, 5, 7])?;
    let s5 = result_item(&page, 5)?;
    ensure!(
        s5["source_text_absent"] == json!(["agent_message_encrypted"]),
        "a NOT-matching source-absent session carries the same annotation: {s5}"
    );
    ensure!(
        page["result"]["source_absent_sessions"] == 1,
        "one evaluated session had a source-absent gap: {page}"
    );

    // S5's existing text contains "quux", so under NOT it is a proven
    // non-member: the answer stays strict and complete without it.
    let page = search(&mut bridge, json!({"query":"NOT quux"}))?;
    assert_members(&page, &[1, 2, 4, 7])?;
    ensure!(
        page["result"]["source_absent_sessions"] == 1,
        "S5 was evaluated (and excluded) under source-absence: {page}"
    );
    bridge.shutdown()
}

/// (iv) The classification is a CLOSED ALLOWLIST: a reason code it does
/// not name — however new or plausible — is a NOT-READ gap and keeps
/// blocking, even mixed with an allowlisted code. The queries use `foo`,
/// a term S5's existing text lacks, so S5's membership is genuinely
/// unknown (a verified positive match would dominate regardless — `quux`
/// answers with S5 either way). `allow_partial` serves the verified
/// membership with the gap session dropped, and no source-absent
/// annotation or count is ever claimed for it.
#[test]
fn search_sessions_unknown_reason_code_still_blocks_strict() -> Result<()> {
    let mut bridge = gold_harness()?;

    // A brand-new reason code: not-read by default, strict stays refused.
    let mut unknown = codex_encrypted_manifest();
    unknown["fields"]["chat"]["reasons"] = json!(["brand_new_gap_code"]);
    unknown["fields"]["text_inventory"]["reasons"] = json!(["brand_new_gap_code"]);
    set_facts_coverage(&bridge, 5, "unavailable", unknown)?;
    let page = search(&mut bridge, json!({"query":"foo"}))?;
    ensure!(
        page["ok"] == false,
        "an unnamed reason code must keep strict search refused: {page}"
    );
    ensure!(
        page["error"]["kind"] == "data_unavailable",
        "expected data_unavailable, got {page}"
    );

    // allow_partial serves the verified membership (S1+S2) with S5
    // dropped as honestly unknown — and no annotation or source-absent
    // count is claimed for a session that is not provably absent at
    // source.
    let page = search(&mut bridge, json!({"query":"foo","allow_partial":true}))?;
    ensure!(page["ok"] == true, "partial opt-in must serve: {page}");
    ensure!(
        page["result"]["complete"] == false,
        "the unknown session keeps the page incomplete: {page}"
    );
    assert_eq!(
        ids(&page),
        vec![1, 2],
        "only the verified sessions serve: {page}"
    );
    let s1 = result_item(&page, 1)?;
    ensure!(
        s1["source_text_absent"] == json!([]),
        "no source-absent annotation for unnamed codes: {s1}"
    );
    ensure!(
        page["result"]["source_absent_sessions"] == 0,
        "no source-absent count for unnamed codes: {page}"
    );

    // Mixed allowlisted + unknown reasons on the same field: the unknown
    // member alone is enough to keep strict refused.
    let mut mixed = codex_encrypted_manifest();
    mixed["fields"]["chat"]["reasons"] = json!(["agent_message_encrypted", "brand_new_gap_code"]);
    mixed["fields"]["text_inventory"]["reasons"] =
        json!(["agent_message_encrypted", "brand_new_gap_code"]);
    set_facts_coverage(&bridge, 5, "unavailable", mixed)?;
    let page = search(&mut bridge, json!({"query":"foo"}))?;
    ensure!(
        page["ok"] == false,
        "a mixed reason set must keep strict search refused: {page}"
    );
    ensure!(
        page["error"]["kind"] == "data_unavailable",
        "expected data_unavailable, got {page}"
    );
    bridge.shutdown()
}

/// (v) The interrupted-call proof joins the source-absent allowlist: the
/// rollout provably holds no output record for the call, so membership
/// over the text that does exist stays exact. The session ANSWERS strict
/// search with the `tool_output_interrupted` annotation.
#[test]
fn search_sessions_interrupted_tool_output_answers_strict_with_annotation() -> Result<()> {
    let mut bridge = gold_harness()?;
    set_facts_coverage(&bridge, 5, "partial", codex_interrupted_call_manifest())?;

    // S5's chat text ("codex remote quux") still exists and matches: the
    // strict page answers S3+S5 exactly as if the facts were complete.
    let page = search(&mut bridge, json!({"query":"quux"}))?;
    assert_members(&page, &[3, 5])?;
    let s5 = result_item(&page, 5)?;
    ensure!(
        s5["source_text_absent"] == json!(["tool_output_interrupted"]),
        "the interrupted session must be annotated with its reason: {s5}"
    );
    ensure!(
        page["result"]["source_absent_sessions"] == 1,
        "one evaluated session had a source-absent gap: {page}"
    );

    // A term S5's existing text lacks is a PROVEN non-member.
    let page = search(&mut bridge, json!({"query":"foo"}))?;
    assert_members(&page, &[1, 2])?;
    bridge.shutdown()
}

/// (v-b) `has_mcp` rides the same source-absent classification as the
/// text lanes: the interrupted manifest's `tools` gap carries ONLY the
/// allowlisted `tool_output_interrupted` reason, so the tools inventory
/// is provably exhaustive over every record the rollout ever held — the
/// session is a PROVEN non-member for `has_mcp` (no tag, no tool name
/// mentions mcp), never an Unknown that blocks the strict page. The arm
/// must consult `field_blocks_strict("tools")` (source-absent aware),
/// not a bare `coverage_of("tools") == "complete"` comparison, which
/// treats the interrupted session as unread and refuses the query.
#[test]
fn search_sessions_has_mcp_treats_interrupted_tools_as_proven_absent() -> Result<()> {
    let mut bridge = gold_harness()?;
    set_facts_coverage(&bridge, 5, "partial", codex_interrupted_call_manifest())?;

    // has_mcp=true: S1 carries the `mcp-server` tag; the interrupted S5
    // is a proven non-member (not unknown), so the page answers strict.
    let page = search(
        &mut bridge,
        json!({"ast":{"type":"filter","field":"has_mcp","op":"EQ","value":true}}),
    )?;
    assert_members(&page, &[1])?;
    ensure!(
        page["result"]["source_absent_sessions"] == 1,
        "the interrupted session was evaluated and annotated: {page}"
    );

    // has_mcp=false: the interrupted session is now a PROVEN member —
    // its tools inventory is exhaustive, so no MCP call can hide in it.
    let page = search(
        &mut bridge,
        json!({"ast":{"type":"filter","field":"has_mcp","op":"EQ","value":false}}),
    )?;
    assert_members(&page, &[2, 3, 4, 5, 7])?;
    let s5 = result_item(&page, 5)?;
    ensure!(
        s5["source_text_absent"] == json!(["tool_output_interrupted"]),
        "the interrupted session carries its source-absent reason: {s5}"
    );
    bridge.shutdown()
}

/// (vi) A rewritten-replay conflict rides a custom `replay_conflict` scope:
/// both versions of the record are local indexed packet messages, so the
/// conflict never demotes a text verdict, never blocks strict search and
/// never claims a source-absent annotation (the rewritten text EXISTS —
/// twice).
#[test]
fn search_sessions_replay_conflict_scope_never_blocks_strict() -> Result<()> {
    let mut bridge = gold_harness()?;
    set_facts_coverage(&bridge, 4, "partial", claude_rewritten_replay_manifest())?;

    // S4's text still matches, and the conflict scope does not exclude it.
    let page = search(&mut bridge, json!({"query":"answer"}))?;
    assert_members(&page, &[4])?;
    let s4 = result_item(&page, 4)?;
    ensure!(
        s4["source_text_absent"] == json!([]),
        "a replay conflict is not a source-absent annotation: {s4}"
    );
    ensure!(
        page["result"]["source_absent_sessions"] == 0,
        "no source-absent count for a replay conflict: {page}"
    );

    // A term S4 lacks is a proven non-member; the evaluated conflict scope
    // keeps the strict answer complete.
    let page = search(&mut bridge, json!({"query":"foo"}))?;
    assert_members(&page, &[1, 2])?;
    bridge.shutdown()
}

/// (v) Owner follow-up (2026-11-07): the source-absent class covers text
/// the PROVIDER encrypted so no plaintext ever exists locally. A codex
/// session whose only gap is `reasoning_encrypted` (a reasoning item
/// carrying `encrypted_content`) must ANSWER strict search with the
/// `source_text_absent` annotation, exactly like
/// `agent_message_encrypted`.
#[test]
fn search_sessions_reasoning_encrypted_gap_answers_strict_with_annotation() -> Result<()> {
    let mut bridge = gold_harness()?;
    set_facts_coverage(
        &bridge,
        5,
        "unavailable",
        codex_reasoning_encrypted_manifest(),
    )?;

    // S5's chat text ("codex remote quux") still exists and matches: the
    // strict page answers S3+S5 exactly, with the encrypted-reasoning gap
    // annotated.
    let page = search(&mut bridge, json!({"query":"quux"}))?;
    assert_members(&page, &[3, 5])?;
    let s5 = result_item(&page, 5)?;
    ensure!(
        s5["source_text_absent"] == json!(["reasoning_encrypted"]),
        "the provider-encrypted reasoning gap must be annotated: {s5}"
    );
    let s3 = result_item(&page, 3)?;
    ensure!(
        s3["source_text_absent"] == json!([]),
        "a session without gaps keeps an empty annotation: {s3}"
    );
    ensure!(
        page["result"]["source_absent_sessions"] == 1,
        "one evaluated session had a source-absent gap: {page}"
    );

    // A term S5's existing text lacks is a PROVEN non-member: S5 drops
    // out of the result set, the strict answer stays complete, and the
    // gap keeps counting over the evaluated universe.
    let page = search(&mut bridge, json!({"query":"foo"}))?;
    assert_members(&page, &[1, 2])?;
    ensure!(
        page["result"]["source_absent_sessions"] == 1,
        "S5 was evaluated (and excluded) under source-absence: {page}"
    );
    bridge.shutdown()
}

/// (vi) Owner follow-up (2026-11-07), claude side: a session whose only
/// gap is a `redacted_thinking` block (`thinking_redacted`) answers
/// strict search with the annotation — same provider-encrypted class.
#[test]
fn search_sessions_thinking_redacted_gap_answers_strict_with_annotation() -> Result<()> {
    let mut bridge = gold_harness()?;
    set_facts_coverage(
        &bridge,
        4,
        "unavailable",
        claude_redacted_thinking_manifest(),
    )?;

    // S4's chat text ("answer follows") still exists and matches: the
    // strict page answers exactly, with the redacted-thinking gap
    // annotated.
    let page = search(&mut bridge, json!({"query":"answer"}))?;
    assert_members(&page, &[4])?;
    let s4 = result_item(&page, 4)?;
    ensure!(
        s4["source_text_absent"] == json!(["thinking_redacted"]),
        "the redacted-thinking gap must be annotated: {s4}"
    );
    ensure!(
        page["result"]["source_absent_sessions"] == 1,
        "one evaluated session had a source-absent gap: {page}"
    );

    // A term S4's existing text lacks is a PROVEN non-member: S4 drops
    // out, the strict answer stays complete, and the gap keeps counting.
    let page = search(&mut bridge, json!({"query":"foo"}))?;
    assert_members(&page, &[1, 2])?;
    ensure!(
        page["result"]["source_absent_sessions"] == 1,
        "S4 was evaluated (and excluded) under source-absence: {page}"
    );
    bridge.shutdown()
}

/// (vii) Owner follow-up (2026-11-08), antigravity side: the F10
/// `truncated_fields` passthrough marker is a source-absent gap — the
/// source app cut the named fields before persisting, so no read of any
/// local artifact could recover them. A session whose only gaps carry
/// that marker answers strict search over its surviving text, annotated
/// exactly like the provider-encrypted class.
#[test]
fn search_sessions_agy_source_truncated_gap_answers_strict_with_annotation() -> Result<()> {
    let mut bridge = gold_harness()?;
    set_facts_coverage(
        &bridge,
        5,
        "partial",
        antigravity_source_truncated_manifest(),
    )?;

    // S5's chat text ("codex remote quux") still exists and matches: the
    // strict page answers S3+S5 exactly, with the truncation gap
    // annotated.
    let page = search(&mut bridge, json!({"query":"quux"}))?;
    assert_members(&page, &[3, 5])?;
    let s5 = result_item(&page, 5)?;
    ensure!(
        s5["source_text_absent"] == json!(["agy_source_truncated"]),
        "the source-truncation gap must be annotated: {s5}"
    );
    let s3 = result_item(&page, 3)?;
    ensure!(
        s3["source_text_absent"] == json!([]),
        "a session without gaps keeps an empty annotation: {s3}"
    );
    ensure!(
        page["result"]["source_absent_sessions"] == 1,
        "one evaluated session had a source-absent gap: {page}"
    );

    // A term S5's existing text lacks is a PROVEN non-member: S5 drops
    // out, the strict answer stays complete, and the gap keeps counting.
    let page = search(&mut bridge, json!({"query":"foo"}))?;
    assert_members(&page, &[1, 2])?;
    ensure!(
        page["result"]["source_absent_sessions"] == 1,
        "S5 was evaluated (and excluded) under source-absence: {page}"
    );
    bridge.shutdown()
}

/// (ix) Owner follow-up (2026-11-08), claude side: the Desktop sidecar's
/// body-cull marker is a source-absent gap — the app's own
/// `body_available: false` envelope proves the culled conversation body
/// never existed in any local record. A session whose only gaps carry
/// that marker answers strict search over its surviving text (the
/// metadata lines plus the `initialMessage` prompt region), annotated
/// exactly like the provider-encrypted class.
#[test]
fn search_sessions_claude_sidecar_culled_gap_answers_strict_with_annotation() -> Result<()> {
    let mut bridge = gold_harness()?;
    set_facts_coverage(&bridge, 5, "unavailable", claude_sidecar_culled_manifest())?;

    // S5's chat text ("codex remote quux") still exists and matches: the
    // strict page answers S3+S5 exactly, with the body-cull gap annotated.
    let page = search(&mut bridge, json!({"query":"quux"}))?;
    assert_members(&page, &[3, 5])?;
    let s5 = result_item(&page, 5)?;
    ensure!(
        s5["source_text_absent"] == json!(["claude_sidecar_body_culled"]),
        "the sidecar body-cull gap must be annotated: {s5}"
    );
    let s3 = result_item(&page, 3)?;
    ensure!(
        s3["source_text_absent"] == json!([]),
        "a session without gaps keeps an empty annotation: {s3}"
    );
    ensure!(
        page["result"]["source_absent_sessions"] == 1,
        "one evaluated session had a source-absent gap: {page}"
    );

    // A term S5's existing text lacks is a PROVEN non-member: S5 drops
    // out, the strict answer stays complete, and the gap keeps counting.
    let page = search(&mut bridge, json!({"query":"foo"}))?;
    assert_members(&page, &[1, 2])?;
    ensure!(
        page["result"]["source_absent_sessions"] == 1,
        "S5 was evaluated (and excluded) under source-absence: {page}"
    );
    bridge.shutdown()
}

/// (x) The new allowlist member never over-unlocks: a session whose
/// inventory gap mixes the body-cull marker with an unknown-shape mark is
/// NOT provably source-absent — matching regions could still hide behind
/// the unknown shape — so strict search keeps its honest
/// `data_unavailable` refusal.
#[test]
fn search_sessions_claude_sidecar_cull_mixed_with_unknown_still_refuses_strict() -> Result<()> {
    let mut bridge = gold_harness()?;
    let mut manifest = claude_sidecar_culled_manifest();
    manifest["fields"]["text_inventory"] = json!({"state":"unavailable","reasons":["claude_sidecar_body_culled","claude_shape_unknown"]});
    set_facts_coverage(&bridge, 5, "unavailable", manifest)?;

    let page = search(&mut bridge, json!({"query":"foo"}))?;
    ensure!(
        page["ok"] == false,
        "the mixed cull+unknown gap must keep strict search refused: {page}"
    );
    ensure!(
        page["error"]["kind"] == "data_unavailable",
        "expected data_unavailable, got {page}"
    );
    bridge.shutdown()
}

/// (viii) The allowlist member never over-unlocks: a realistic agy session
/// also carries the canonical-envelope mark — a NOT-READ gap that can
/// still hide matching regions — so strict search keeps its honest
/// `data_unavailable` refusal even though every mark on the text and
/// tools scopes (`agy_source_truncated`) is allowlisted. The probe uses
/// `foo`, a term S5's verified text lacks: a verified positive match would
/// dominate regardless, but S5's non-membership is exactly what the
/// envelope gap leaves unprovable.
#[test]
fn search_sessions_agy_realistic_marks_still_refuse_strict() -> Result<()> {
    let mut bridge = gold_harness()?;
    set_facts_coverage(&bridge, 5, "partial", antigravity_f10_realistic_manifest())?;

    let page = search(&mut bridge, json!({"query":"foo"}))?;
    ensure!(
        page["ok"] == false,
        "the envelope gap must keep strict search refused: {page}"
    );
    ensure!(
        page["error"]["kind"] == "data_unavailable",
        "expected data_unavailable, got {page}"
    );
    bridge.shutdown()
}

/// (viii-b) The raw-verified shape is what the F15 extractor now
/// publishes for the dominant archive session: the block inventory is
/// complete, and the only text-scope gap is the allowlisted
/// source-truncation marker — nothing that can hide a matching region —
/// so strict search must NOT refuse the session. This pins the
/// end-to-end outcome of the raw-record verification: with
/// `agy_canonical_envelope` retired, the strict gate evaluates the
/// session instead of degrading to `data_unavailable`.
#[test]
fn search_sessions_agy_raw_verified_no_longer_refuses_strict() -> Result<()> {
    let mut bridge = gold_harness()?;
    set_facts_coverage(&bridge, 5, "partial", antigravity_raw_verified_manifest())?;

    // The probe term is absent from S5's verified regions, so S5 is a
    // proven non-member — but the search must RUN: no
    // `data_unavailable` refusal from an inventory gap.
    let page = search(&mut bridge, json!({"query":"foo"}))?;
    ensure!(
        page["ok"] == true,
        "the raw-verified session must not refuse strict search: {page}"
    );
    bridge.shutdown()
}

#[test]
fn search_sessions_agy_synthetic_call_ids_answer_strict_tool_predicates() -> Result<()> {
    let mut sessions = gold_fixture();
    sessions.push(antigravity_synthetic_call_session());
    let mut bridge = gold_harness_full(&sessions, &[])?;

    // Replace the seeded fixture-complete row with the REAL manifest the
    // ingest generation computes, so the strict lane evaluates exactly
    // what a real ingest would publish.
    let writer = Connection::open(bridge.db.to_string_lossy())?;
    let agy = sessions.pop().expect("the antigravity session");
    let generation = coding_agent_search::viewer_extensions::projection::generation_for_canonical(
        &writer,
        &gold_conversation(&agy),
        agy.id,
    )?;
    drop(writer);
    let facts = generation.facts;
    ensure!(
        facts
            .coverage
            .iter()
            .any(|entry| entry.field == "tools" && entry.state == "complete"),
        "the real manifest must certify the tools scope complete: {:?}",
        facts.coverage
    );
    set_facts_coverage(
        &bridge,
        agy.id,
        facts.coverage_state.as_str(),
        real_facts_manifest(&facts),
    )?;

    // Strict tool membership over the nameless step region: with the
    // tools scope complete the region evaluates (False for a missing
    // name), so the page answers instead of refusing.
    let page = search(&mut bridge, json!({"query": "tool:Read"}))?;
    ensure!(page["ok"] == true, "strict tool: must not refuse: {page}");
    ensure!(!ids(&page).contains(&8), "S8 has no Read call: {page}");

    // And the synthesized call's name answers as a member from the region
    // tool-name inventory.
    let page = search(&mut bridge, json!({"query": "tool:view_file"}))?;
    assert_members(&page, &[8])?;
    bridge.shutdown()
}
