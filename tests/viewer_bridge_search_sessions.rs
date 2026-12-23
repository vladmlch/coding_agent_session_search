//! Task 9: `search_sessions` — session-level lexical search over Quill +
//! typed SQL constraints, evaluated against a gold fixture corpus.
//!
//! Pins: exact DSL membership (same-block AND, negation, tool/error/scope
//! predicates, category/provider/tag/timestamp controls), deep-link
//! witnesses, generation-bound cursors without duplicate sessions across
//! pages, and typed refusals for unsupported shapes/modes.
#![allow(clippy::missing_errors_doc)]
#[path = "viewer_bridge_support/mod.rs"]
mod support;

use anyhow::{Result, ensure};

use cass_viewer_bridge::viewer_bridge::test_support::revisions;

use coding_agent_search::franken_sync::compat::{RowExt, param_slice_to_values};

use coding_agent_search::franken_sync::{Connection, params};

use coding_agent_search::model::types::{Agent, AgentKind, Conversation, Message, MessageRole};

use coding_agent_search::search::quill_bridge::QuillCassIndex;

use coding_agent_search::search::tantivy::expected_index_dir;

use coding_agent_search::storage::sqlite::FrankenStorage;

use coding_agent_search::viewer_extensions::schema;

use frankensearch::quill::cass::CassDocument;

use serde_json::{Value, json};

use std::collections::BTreeMap;

use std::path::{Path, PathBuf};

use std::time::{Duration, Instant};

use support::BridgeHarness;

// ---------------------------------------------------------------------------
// Fixture
// ---------------------------------------------------------------------------

struct GoldSession {
    id: i64,
    agent: &'static str,
    source_id: &'static str,
    external_id: &'static str,
    source_path: &'static str,
    workspace: Option<&'static str>,
    title: &'static str,
    started_at: Option<i64>,
    ended_at: Option<i64>,
    origin_host: Option<&'static str>,
    metadata: Value,
    /// (idx, role, content, extra_json)
    messages: Vec<(i64, MessageRole, &'static str, Option<Value>)>,
}

fn gold_fixture() -> Vec<GoldSession> {
    vec![
        // S1: chat session with foo+bar in ONE message; notes/tags overlay.
        GoldSession {
            id: 1,
            agent: "claude_code",
            source_id: "local",
            external_id: "s-1-chat",
            source_path: "/sessions/s-1-chat.jsonl",
            workspace: Some("/data/projects/alpha"),
            title: "alpha review",
            started_at: Some(1_000),
            ended_at: Some(9_000),
            origin_host: None,
            metadata: json!({"cass":{"origin":{"kind":"local"}}}),
            messages: vec![
                (0, MessageRole::User, "foo bar combined request", None),
                (1, MessageRole::Agent, "done", None),
            ],
        },
        // S2: foo and bar split across DIFFERENT messages (same-block rule).
        GoldSession {
            id: 2,
            agent: "claude_code",
            source_id: "local",
            external_id: "s-2-split",
            source_path: "/sessions/s-2-split.jsonl",
            workspace: Some("/data/projects/alpha"),
            title: "split session",
            started_at: Some(2_000),
            ended_at: Some(8_000),
            origin_host: None,
            metadata: json!({"cass":{"origin":{"kind":"local"}}}),
            messages: vec![
                (0, MessageRole::User, "foo here only", None),
                (1, MessageRole::Agent, "bar there only", None),
            ],
        },
        // S3: tool session — a Bash call recording quux + an erroring result.
        GoldSession {
            id: 3,
            agent: "claude_code",
            source_id: "local",
            external_id: "s-3-tools",
            source_path: "/sessions/s-3-tools.jsonl",
            workspace: Some("/data/projects/beta"),
            title: "tool runner",
            started_at: Some(3_000),
            ended_at: Some(7_000),
            origin_host: None,
            metadata: json!({"cass":{"origin":{"kind":"local"}}}),
            messages: vec![
                (0, MessageRole::User, "run the deploy", None),
                (
                    1,
                    MessageRole::Agent,
                    "calling deploy tool",
                    Some(
                        json!({"type":"assistant","message":{"role":"assistant","content":[
                        {"type":"tool_use","id":"call-1","name":"Bash",
                         "input":{"command":"quux deploy -v"}}]}}),
                    ),
                ),
                (
                    2,
                    MessageRole::Tool,
                    "deploy quux failed",
                    Some(json!({"type":"tool_result","tool_use_id":"call-1",
                        "is_error":true,"exit_code":2,"content":"deploy quux failed"})),
                ),
            ],
        },
        // S4: thinking session — zeta lives only inside a thinking block.
        GoldSession {
            id: 4,
            agent: "claude_code",
            source_id: "local",
            external_id: "s-4-thinking",
            source_path: "/sessions/s-4-thinking.jsonl",
            workspace: None,
            title: "pondering session",
            started_at: Some(4_000),
            ended_at: Some(6_000),
            origin_host: None,
            metadata: json!({"cass":{"origin":{"kind":"local"}}}),
            messages: vec![
                (0, MessageRole::User, "think about it", None),
                (
                    1,
                    MessageRole::Agent,
                    "answer follows",
                    Some(
                        json!({"type":"assistant","message":{"role":"assistant","content":[
                        {"type":"thinking","thinking":"pondering zeta"},
                        {"type":"text","text":"answer follows"}]}}),
                    ),
                ),
            ],
        },
        // S5: remote codex session with quux in chat text.
        GoldSession {
            id: 5,
            agent: "codex",
            source_id: "ssh:builder",
            external_id: "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee",
            source_path: "/codex/sessions/2026/01/02/rollout-2026-01-02T03-04-05-aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee.jsonl",
            workspace: None,
            title: "remote codex",
            started_at: Some(5_000),
            ended_at: Some(6_500),
            origin_host: Some("builder"),
            metadata: json!({"cass":{"origin":{"kind":"remote"}}}),
            messages: vec![(0, MessageRole::Agent, "codex remote quux", None)],
        },
        // S6: subagent child of S1 — claude sidechain provenance evidence
        // (`parentSessionId` + `agent-*` filename under `<parent>/subagents/`).
        GoldSession {
            id: 6,
            agent: "claude_code",
            source_id: "local",
            external_id: "s-1-chat/subagents/agent-worker.jsonl",
            source_path: "/sessions/s-1-chat/subagents/agent-worker.jsonl",
            workspace: Some("/data/projects/alpha"),
            title: "subagent worker zephyr",
            started_at: Some(2_500),
            ended_at: Some(3_500),
            origin_host: None,
            metadata: json!({"source":"claude_code","sidechain":true,
                "parentSessionId":"s-1-chat",
                "cass":{"origin":{"kind":"local"}}}),
            messages: vec![(0, MessageRole::User, "child task input", None)],
        },
        // S7: attachment-bearing session for the artifacts scope.
        GoldSession {
            id: 7,
            agent: "claude_code",
            source_id: "local",
            external_id: "s-7-artifacts",
            source_path: "/sessions/s-7-artifacts.jsonl",
            workspace: None,
            title: "attachment session",
            started_at: Some(1_500),
            ended_at: Some(4_500),
            origin_host: None,
            metadata: json!({"cass":{"origin":{"kind":"local"}}}),
            messages: vec![(
                0,
                MessageRole::Agent,
                "see attached",
                Some(json!({"type":"attachment","file_path":"/tmp/evidence.png",
                    "name":"evidence.png"})),
            )],
        },
    ]
}

/// The canonical `Conversation` one fixture session inserts — kept as a
/// builder because Task 5's region publication replays the same value
/// through `generation_for_canonical` (the ingest path's shared packet +
/// structural projection inputs).
fn gold_conversation(session: &GoldSession) -> Conversation {
    Conversation {
        id: None,
        agent_slug: session.agent.to_owned(),
        workspace: session.workspace.map(PathBuf::from),
        external_id: Some(session.external_id.to_owned()),
        title: Some(session.title.to_owned()),
        source_path: session.source_path.to_owned().into(),
        started_at: session.started_at,
        ended_at: session.ended_at,
        approx_tokens: Some(1_234),
        metadata_json: session.metadata.clone(),
        source_id: session.source_id.to_owned(),
        origin_host: session.origin_host.map(str::to_owned),
        messages: session
            .messages
            .iter()
            .map(|(idx, role, content, extra)| Message {
                id: None,
                idx: *idx,
                role: role.clone(),
                author: None,
                created_at: session.started_at.map(|base| base + idx),
                content: (*content).to_owned(),
                extra_json: extra.clone().unwrap_or_else(|| json!({"seed":idx})),
                snippets: Vec::new(),
            })
            .collect(),
    }
}

/// Seed canonical rows + Quill docs with per-message content, then the
/// `viewer_*` extension profile, overlays AND the Task-5 persisted
/// region inventory (published through the same generation path ingest
/// runs) with its Quill region documents. Returns the spawned harness.
fn gold_harness() -> Result<BridgeHarness> {
    gold_harness_full(&gold_fixture(), &[])
}

/// Seed the canonical rows, `viewer_*` extension profile, overlays
/// (facts/annotations/tags) and the persisted Task-5 region inventory —
/// everything that is NOT the lexical index. Returns the open writer so
/// callers can stage/stamp region documents and run assertions; tests
/// that need the no-index state stop here.
fn gold_seed(fixture: &[GoldSession], db: &Path) -> Result<Connection> {
    {
        let storage = FrankenStorage::open(db)?;
        let mut agents: BTreeMap<String, i64> = BTreeMap::new();
        let mut workspaces: BTreeMap<String, i64> = BTreeMap::new();
        for session in fixture {
            let agent_id = match agents.get(session.agent) {
                Some(id) => *id,
                None => {
                    let id = storage.ensure_agent(&Agent {
                        id: None,
                        slug: session.agent.to_owned(),
                        name: session.agent.to_owned(),
                        version: None,
                        kind: AgentKind::Cli,
                    })?;
                    agents.insert(session.agent.to_owned(), id);
                    id
                }
            };
            let workspace_id = match session.workspace {
                Some(path) => match workspaces.get(path) {
                    Some(id) => Some(*id),
                    None => {
                        let id = storage.ensure_workspace(Path::new(path), None)?;
                        workspaces.insert(path.to_owned(), id);
                        Some(id)
                    }
                },
                None => None,
            };
            let outcome = storage.insert_conversation_tree(
                agent_id,
                workspace_id,
                &gold_conversation(session),
            )?;
            ensure!(
                outcome.conversation_id == session.id,
                "gold fixture insertion order must pin conversation ids"
            );
        }
    }
    // Extension profile + overlays (facts, annotations, tags) must commit
    // BEFORE region publication: `meta:*` rows and the subagents scope
    // derive from exactly these tables.
    let writer = Connection::open(db.to_string_lossy())?;
    schema::ensure_schema(&writer)?;
    // S1 annotations: notes/tags/pin/custom title (chat-scope blocks).
    writer.execute(
        "INSERT INTO viewer_annotations \
         (conversation_id,is_pinned,custom_title,notes,revision,updated_at_ms) \
         VALUES (1,1,'custom alpha title','the fluxcap release note',1,1700000000001)",
    )?;
    for tag in ["mcp-server", "release-blocker"] {
        writer.execute_with_params(
            "INSERT INTO viewer_tags (conversation_id,tag,created_at_ms) VALUES (1,?1,1)",
            &param_slice_to_values(params![tag]),
        )?;
    }
    // Facts: S1 category bugfix + full coverage; S6 is_subagent + parent;
    // every extra fixture session gets the same complete-coverage row so
    // case fixtures stay in the known-evidence universe.
    for session in fixture {
        let cid = session.id;
        let (is_sub, parent, category): (i64, Option<i64>, Option<&str>) = match cid {
            1 => (0, None, Some("bugfix")),
            6 => (1, Some(1), Some("feature")),
            _ => (0, None, Some("feature")),
        };
        let coverage = "complete";
        writer.execute_with_params(
            "INSERT INTO viewer_session_facts \
             (conversation_id,extractor_version,source_revision,coverage_state,\
              coverage_detail_json,is_subagent,parent_conversation_id,task_category,\
              thinking_block_count,tool_error_count,subagent_count) \
             VALUES (?1,1,1,?2,?3,?4,?5,?6,?7,?8,?9)",
            &param_slice_to_values(params![
                cid,
                coverage,
                "{\"extractor\":\"fixture-facts-v1\",\"fields\":{\
                 \"chat\":{\"state\":\"complete\",\"reasons\":[]},\
                 \"tools\":{\"state\":\"complete\",\"reasons\":[]},\
                 \"thinking\":{\"state\":\"complete\",\"reasons\":[]},\
                 \"artifacts\":{\"state\":\"complete\",\"reasons\":[]},\
                 \"subagents\":{\"state\":\"complete\",\"reasons\":[]},\
                 \"tool_exit\":{\"state\":\"complete\",\"reasons\":[]},\
                 \"tool_error\":{\"state\":\"complete\",\"reasons\":[]},\
                 \"files\":{\"state\":\"complete\",\"reasons\":[]},\
                 \"title\":{\"state\":\"complete\",\"reasons\":[]},\
                 \"block_inventory\":{\"state\":\"complete\",\"reasons\":[]},\
                 \"text_inventory\":{\"state\":\"complete\",\"reasons\":[]},\
                 \"is_subagent\":{\"state\":\"complete\",\"reasons\":[]},\
                 \"parent_relation\":{\"state\":\"complete\",\"reasons\":[]},\
                 \"metrics\":{\"state\":\"complete\",\"reasons\":[]},\
                 \"mcp\":{\"state\":\"complete\",\"reasons\":[]}}}",
                is_sub,
                parent,
                category,
                if cid == 4 { 1_i64 } else { 0_i64 },
                if cid == 3 { 1_i64 } else { 0_i64 },
                if cid == 1 { 1_i64 } else { 0_i64 },
            ]),
        )?;
    }
    // Task 5: persisted region inventory — each fixture session replays
    // through `generation_for_canonical` (the shared packet + structural
    // projection ingest consumes), then `publish_search_regions` commits
    // the same row set ingest writes, with marks `pending` until the
    // region documents land in Quill below.
    for session in fixture {
        let conv = gold_conversation(session);
        let generation =
            coding_agent_search::viewer_extensions::projection::generation_for_canonical(
                &writer, &conv, session.id,
            )?;
        coding_agent_search::viewer_extensions::search_regions::publish_search_regions(
            &writer,
            session.id,
            &generation.packet,
            &generation.structure,
        )?;
    }
    Ok(writer)
}

/// Same publication as [`gold_harness`] over an arbitrary fixture set —
/// the seven gold sessions plus any case-specific extras — and optional
/// bridge args (e.g. `--enable-viewer-writes` for the annotation lane).
fn gold_harness_full(fixture: &[GoldSession], extra_args: &[&str]) -> Result<BridgeHarness> {
    let temp = tempfile::tempdir()?;
    let data_dir = temp.path().join("data");
    std::fs::create_dir(&data_dir)?;
    let db = data_dir.join("archive.db");
    let writer = gold_seed(fixture, &db)?;
    // Quill projection: one doc per canonical message, then every
    // session's persisted region documents (derived/meta/noise-chat
    // slots) reconciled by the same lane ingest calls.
    {
        let mut docs = Vec::new();
        for session in fixture {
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
                    origin_kind: if session.source_id == "local" {
                        "local".to_owned()
                    } else {
                        "ssh".to_owned()
                    },
                    origin_host: session.origin_host.map(str::to_owned),
                    conversation_id: Some(session.id),
                });
            }
        }
        let path = expected_index_dir(&data_dir);
        let mut index = QuillCassIndex::open_or_create(&path)?;
        index.add_cass_documents(&docs)?;
        // Two-phase publication — the real lane's stage → commit → stamp
        // order, so the fixture asserts exactly what ingest ships.
        let mut stamps = Vec::new();
        for session in fixture {
            let (_docs, stamp) =
                coding_agent_search::viewer_extensions::search_regions::stage_region_docs(
                    &mut index, &writer, session.id,
                )?;
            if let Some(stamp) = stamp {
                stamps.push(stamp);
            }
        }
        index.commit()?;
        coding_agent_search::viewer_extensions::search_regions::stamp_region_docs_published(
            &writer, &stamps,
        )?;
        std::fs::write(
            path.join("schema_hash.json"),
            serde_json::to_vec(&json!({
                "schema_hash": coding_agent_search::search::tantivy::SCHEMA_HASH,
            }))?,
        )?;
    }
    drop(writer);
    BridgeHarness::spawn_fixture(temp, data_dir, db, extra_args)
}

// ---------------------------------------------------------------------------
// Request helpers
// ---------------------------------------------------------------------------

fn search(bridge: &mut BridgeHarness, body: Value) -> Result<Value> {
    let mut request = json!({"op":"search_sessions"});
    request
        .as_object_mut()
        .expect("object")
        .extend(body.as_object().expect("search body").clone());
    bridge.exchange(request)
}

fn ids(page: &Value) -> Vec<i64> {
    let mut out = page["result"]["items"]
        .as_array()
        .expect("items array")
        .iter()
        .map(|item| item["conversation_id"].as_i64().expect("conversation_id"))
        .collect::<Vec<_>>();
    out.sort_unstable();
    out
}

fn assert_members(page: &Value, expected: &[i64]) -> Result<()> {
    ensure!(page["ok"] == true, "search_sessions refused: {page}");
    ensure!(
        ids(page) == expected,
        "membership mismatch: got {:?}, want {expected:?}: {page}",
        ids(page)
    );
    ensure!(
        page["result"]["complete"] == true,
        "page must be complete: {page}"
    );
    ensure!(
        page["result"]["generation"]["canonical_revision"].is_i64(),
        "generation must bind logical revisions: {page}"
    );
    Ok(())
}

// ---------------------------------------------------------------------------
// Strict search: text ABSENT AT THE SOURCE vs text NOT READ (owner
// decision 2026-11-07)
// ---------------------------------------------------------------------------
//
// A coverage gap whose reason code is on the closed source-absent
// allowlist — text provably non-existent in ANY local record, e.g. the
// provider-encrypted codex `agent_message` handoff — must NOT block
// strict search: membership is exact over the text that exists, with a
// per-item `source_text_absent` annotation and a response-level count of
// the sessions that carried such gaps. Everything else (unread text,
// unknown shapes, extractor gaps, facts pending, or a reason code the
// allowlist does not name) keeps blocking exactly as before.
// ---------------------------------------------------------------------------

/// Overwrite one session's persisted facts coverage after spawn. The
/// bridge re-reads `viewer_session_facts` on every request, so the next
/// `search_sessions` evaluates the new manifest — the same post-spawn
/// mutation lane the large-universe honesty test uses.
fn set_facts_coverage(bridge: &BridgeHarness, id: i64, state: &str, detail: Value) -> Result<()> {
    let writer = Connection::open(bridge.db.to_string_lossy())?;
    writer.execute_with_params(
        "UPDATE viewer_session_facts SET coverage_state=?1, coverage_detail_json=?2 \
         WHERE conversation_id=?3",
        &param_slice_to_values(params![state, detail.to_string(), id]),
    )?;
    Ok(())
}

/// The bridge-side manifest JSON for a REAL extractor publication — the
/// shape a real ingest writes to `coverage_detail_json`, so a test that
/// installs it makes the strict lane evaluate exactly what ingest would
/// publish (the seeded fixture rows are hand-written complete manifests).
fn real_facts_manifest(
    facts: &coding_agent_search::viewer_extensions::facts::FactPublication,
) -> Value {
    let mut fields = serde_json::Map::new();
    for entry in &facts.coverage {
        fields.insert(
            entry.field.clone(),
            json!({"state": entry.state, "reasons": entry.reasons}),
        );
    }
    json!({
        "extractor": facts.extractor,
        "extractor_version": facts.extractor_version,
        "provider": facts.provider,
        "fields": fields,
        "counts": {
            "tool_calls": facts.tools.len(),
            "paired_calls": facts.tools.iter().filter(|t| t.has_result).count(),
        }
    })
}

/// The manifest the codex extractor publishes for a session whose ONLY
/// inventory gap is a provider-encrypted `agent_message` handoff — the
/// exact shape `codex_agent_message_encrypted_payload_is_known_unreadable`
/// pins in the ingest suite: `chat` partial (the readable envelope header
/// is evidence), `text_inventory` unavailable with `agent_message_encrypted`,
/// `block_inventory` complete, plus the fixed overlay/metrics/compaction
/// entries every publication carries. The encrypted text never existed in
/// any local record, so its absence is provable at the source.
fn codex_encrypted_manifest() -> Value {
    json!({
        "extractor": "codex-facts-v1",
        "extractor_version": 2,
        "provider": "codex",
        "fields": {
            "chat": {"state":"partial","reasons":["agent_message_encrypted"]},
            "tools": {"state":"complete","reasons":[]},
            "thinking": {"state":"complete","reasons":[]},
            "tool_exit": {"state":"complete","reasons":[]},
            "tool_error": {"state":"complete","reasons":[]},
            "block_inventory": {"state":"complete","reasons":[]},
            "text_inventory": {"state":"unavailable","reasons":["agent_message_encrypted"]},
            "files": {"state":"complete","reasons":[]},
            "mcp": {"state":"complete","reasons":[]},
            "title": {"state":"unavailable","reasons":["overlay_not_supplied"]},
            "artifacts": {"state":"unavailable","reasons":["overlay_not_supplied"]},
            "subagents": {"state":"unavailable","reasons":["overlay_not_supplied"]},
            "is_subagent": {"state":"complete","reasons":[]},
            "parent_relation": {"state":"complete","reasons":[]},
            "metrics": {"state":"partial","reasons":["native_metrics_partial"]},
            "compaction": {"state":"unavailable","reasons":["boundary_records_not_normalized"]}
        },
        "counts": {"tool_calls": 0, "paired_calls": 0}
    })
}

/// The manifest the claude extractor publishes when a tool result's text
/// exists at the source but was not recorded — a NOT-READ gap
/// (`tool_output_not_recorded`): strict search must keep refusing on it.
fn claude_unread_tool_output_manifest() -> Value {
    json!({
        "extractor": "claude-facts-v1",
        "extractor_version": 2,
        "provider": "claude_code",
        "fields": {
            "chat": {"state":"complete","reasons":[]},
            "tools": {"state":"partial","reasons":["tool_output_not_recorded"]},
            "thinking": {"state":"complete","reasons":[]},
            "tool_exit": {"state":"complete","reasons":[]},
            "tool_error": {"state":"complete","reasons":[]},
            "block_inventory": {"state":"complete","reasons":[]},
            "text_inventory": {"state":"partial","reasons":["tool_output_not_recorded"]},
            "files": {"state":"complete","reasons":[]},
            "mcp": {"state":"complete","reasons":[]},
            "title": {"state":"unavailable","reasons":["overlay_not_supplied"]},
            "artifacts": {"state":"unavailable","reasons":["overlay_not_supplied"]},
            "subagents": {"state":"unavailable","reasons":["overlay_not_supplied"]},
            "is_subagent": {"state":"complete","reasons":[]},
            "parent_relation": {"state":"complete","reasons":[]},
            "metrics": {"state":"partial","reasons":["native_metrics_partial"]},
            "compaction": {"state":"unavailable","reasons":["boundary_records_not_normalized"]}
        },
        "counts": {"tool_calls": 1, "paired_calls": 1}
    })
}

fn result_item(page: &Value, id: i64) -> Result<Value> {
    page["result"]["items"]
        .as_array()
        .expect("items array")
        .iter()
        .find(|item| item["conversation_id"] == id)
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("session {id} missing from items: {page}"))
}

/// The manifest the codex extractor publishes for a session whose ONLY
/// inventory gap is an interrupted call (codex-facts-v2): the rollout
/// provably ended mid-call — the call is the packet's last event, or the
/// next task's user message cut the pending turn (codex never accepts user
/// input mid-turn) — so the result text never existed in any local record.
/// `tools` and `text_inventory` go partial with `tool_output_interrupted`
/// (on the source-absent allowlist); the tool-verdict scopes keep their
/// honest unrecorded gaps, which are not text claims.
fn codex_interrupted_call_manifest() -> Value {
    json!({
        "extractor": "codex-facts-v2",
        "extractor_version": 2,
        "provider": "codex",
        "fields": {
            "chat": {"state":"complete","reasons":[]},
            "tools": {"state":"partial","reasons":["tool_output_interrupted"]},
            "thinking": {"state":"complete","reasons":[]},
            "tool_exit": {"state":"unavailable","reasons":["tool_exit_not_recorded"]},
            "tool_error": {"state":"unavailable","reasons":["tool_error_not_recorded"]},
            "block_inventory": {"state":"complete","reasons":[]},
            "text_inventory": {"state":"partial","reasons":["tool_output_interrupted"]},
            "files": {"state":"complete","reasons":[]},
            "mcp": {"state":"complete","reasons":[]},
            "title": {"state":"unavailable","reasons":["overlay_not_supplied"]},
            "artifacts": {"state":"unavailable","reasons":["overlay_not_supplied"]},
            "subagents": {"state":"unavailable","reasons":["overlay_not_supplied"]},
            "is_subagent": {"state":"complete","reasons":[]},
            "parent_relation": {"state":"complete","reasons":[]},
            "metrics": {"state":"partial","reasons":["native_metrics_partial"]},
            "compaction": {"state":"unavailable","reasons":["boundary_records_not_normalized"]}
        },
        "counts": {"tool_calls": 1, "paired_calls": 0}
    })
}

/// The manifest the claude extractor publishes for a rewritten-replay pair
/// (claude-facts-v3): the live record survives the facts lane, BOTH texts
/// index as packet messages, and the conflict is recorded on the dedicated
/// `replay_conflict` scope — a custom scope no strict gate consults — so
/// every core text verdict stays complete.
fn claude_rewritten_replay_manifest() -> Value {
    json!({
        "extractor": "claude-facts-v3",
        "extractor_version": 2,
        "provider": "claude_code",
        "fields": {
            "chat": {"state":"complete","reasons":[]},
            "tools": {"state":"complete","reasons":[]},
            "thinking": {"state":"complete","reasons":[]},
            "tool_exit": {"state":"complete","reasons":[]},
            "tool_error": {"state":"complete","reasons":[]},
            "block_inventory": {"state":"complete","reasons":[]},
            "text_inventory": {"state":"complete","reasons":[]},
            "files": {"state":"complete","reasons":[]},
            "mcp": {"state":"complete","reasons":[]},
            "replay_conflict": {"state":"partial","reasons":["claude_rewritten_replay"]},
            "title": {"state":"unavailable","reasons":["overlay_not_supplied"]},
            "artifacts": {"state":"unavailable","reasons":["overlay_not_supplied"]},
            "subagents": {"state":"unavailable","reasons":["overlay_not_supplied"]},
            "is_subagent": {"state":"complete","reasons":[]},
            "parent_relation": {"state":"complete","reasons":[]},
            "metrics": {"state":"partial","reasons":["native_metrics_partial"]},
            "compaction": {"state":"unavailable","reasons":["boundary_records_not_normalized"]}
        },
        "counts": {"tool_calls": 0, "paired_calls": 0}
    })
}

/// The manifest the codex extractor publishes for a session whose ONLY
/// inventory gap is a reasoning item carrying `encrypted_content` — the
/// exact shape the encrypted arm of `fn reasoning()` in
/// `src/viewer_extensions/providers/codex.rs` produces (the code is
/// emitted only there, never for a parse failure): `thinking` and
/// `text_inventory` unavailable with `reasoning_encrypted`, `chat`
/// complete (the readable chat text is evidence), plus the fixed
/// overlay/metrics/compaction entries. The provider hands the reasoning
/// over already encrypted, so no plaintext ever existed locally.
fn codex_reasoning_encrypted_manifest() -> Value {
    json!({
        "extractor": "codex-facts-v1",
        "extractor_version": 2,
        "provider": "codex",
        "fields": {
            "chat": {"state":"complete","reasons":[]},
            "tools": {"state":"complete","reasons":[]},
            "thinking": {"state":"unavailable","reasons":["reasoning_encrypted"]},
            "tool_exit": {"state":"complete","reasons":[]},
            "tool_error": {"state":"complete","reasons":[]},
            "block_inventory": {"state":"complete","reasons":[]},
            "text_inventory": {"state":"unavailable","reasons":["reasoning_encrypted"]},
            "files": {"state":"complete","reasons":[]},
            "mcp": {"state":"complete","reasons":[]},
            "title": {"state":"unavailable","reasons":["overlay_not_supplied"]},
            "artifacts": {"state":"unavailable","reasons":["overlay_not_supplied"]},
            "subagents": {"state":"unavailable","reasons":["overlay_not_supplied"]},
            "is_subagent": {"state":"complete","reasons":[]},
            "parent_relation": {"state":"complete","reasons":[]},
            "metrics": {"state":"partial","reasons":["native_metrics_partial"]},
            "compaction": {"state":"unavailable","reasons":["boundary_records_not_normalized"]}
        },
        "counts": {"tool_calls": 0, "paired_calls": 0}
    })
}

/// The manifest the claude extractor publishes for a session whose ONLY
/// inventory gap is a `redacted_thinking` block — the exact shape the
/// `redacted_thinking` arm of `fn part()` in
/// `src/viewer_extensions/providers/claude.rs` produces (pinned by the
/// details suite's thinking fixture; the code is emitted only for that
/// explicit block type, never for an unknown shape): `thinking` and
/// `text_inventory` unavailable with `thinking_redacted`, `chat`
/// complete. Anthropic returns redacted thinking only encrypted, so no
/// plaintext ever existed locally.
fn claude_redacted_thinking_manifest() -> Value {
    json!({
        "extractor": "claude-facts-v1",
        "extractor_version": 2,
        "provider": "claude_code",
        "fields": {
            "chat": {"state":"complete","reasons":[]},
            "tools": {"state":"complete","reasons":[]},
            "thinking": {"state":"unavailable","reasons":["thinking_redacted"]},
            "tool_exit": {"state":"complete","reasons":[]},
            "tool_error": {"state":"complete","reasons":[]},
            "block_inventory": {"state":"complete","reasons":[]},
            "text_inventory": {"state":"unavailable","reasons":["thinking_redacted"]},
            "files": {"state":"complete","reasons":[]},
            "mcp": {"state":"complete","reasons":[]},
            "title": {"state":"unavailable","reasons":["overlay_not_supplied"]},
            "artifacts": {"state":"unavailable","reasons":["overlay_not_supplied"]},
            "subagents": {"state":"unavailable","reasons":["overlay_not_supplied"]},
            "is_subagent": {"state":"complete","reasons":[]},
            "parent_relation": {"state":"complete","reasons":[]},
            "metrics": {"state":"partial","reasons":["native_metrics_partial"]},
            "compaction": {"state":"unavailable","reasons":["boundary_records_not_normalized"]}
        },
        "counts": {"tool_calls": 0, "paired_calls": 0}
    })
}

/// The manifest the v3 antigravity extractor publishes for a session whose
/// ONLY text gap is the source-side truncation marker — the exact shape
/// `antigravity_f10_truncated_fields_mark_scopes_source_absent` pins in
/// the ingest suite: `chat`/`thinking`/`files` partial and `text_inventory`
/// unavailable, every one with `agy_source_truncated` only. The F10
/// passthrough marker proves the source application cut the named fields
/// BEFORE persisting, so the cut text never existed in any local record.
/// A session without MODEL-step envelopes keeps the block inventory
/// complete, so strict search answers over the surviving text.
fn antigravity_source_truncated_manifest() -> Value {
    json!({
        "extractor": "antigravity-facts-v3",
        "extractor_version": 3,
        "provider": "antigravity",
        "fields": {
            "chat": {"state":"partial","reasons":["agy_source_truncated"]},
            "tools": {"state":"complete","reasons":[]},
            "thinking": {"state":"partial","reasons":["agy_source_truncated"]},
            "tool_exit": {"state":"complete","reasons":[]},
            "tool_error": {"state":"complete","reasons":[]},
            "block_inventory": {"state":"complete","reasons":[]},
            "text_inventory": {"state":"unavailable","reasons":["agy_source_truncated"]},
            "files": {"state":"partial","reasons":["agy_source_truncated"]},
            "mcp": {"state":"complete","reasons":[]},
            "title": {"state":"unavailable","reasons":["overlay_not_supplied"]},
            "artifacts": {"state":"unavailable","reasons":["overlay_not_supplied"]},
            "subagents": {"state":"unavailable","reasons":["overlay_not_supplied"]},
            "is_subagent": {"state":"complete","reasons":[]},
            "parent_relation": {"state":"complete","reasons":[]},
            "metrics": {"state":"partial","reasons":["native_metrics_partial"]},
            "compaction": {"state":"unavailable","reasons":["boundary_records_not_normalized"]}
        },
        "counts": {"tool_calls": 0, "paired_calls": 0}
    })
}

/// The manifest the v2 claude extractor publishes for a Desktop sidecar
/// session whose ONLY inventory gap is the app's own body-cull marker —
/// the exact shape `claude_desktop_sidecar_envelope_is_a_known_shape`
/// pins in the ingest suite: `chat` complete (the metadata lines and the
/// `raw.initialMessage` prompt region are the session's real, indexed
/// text), `block_inventory`/`text_inventory` unavailable with
/// `claude_sidecar_body_culled`. The sidecar's explicit
/// `cass.body_available == false` envelope is the Desktop app stating
/// the CLI conversation body was culled before the sidecar was written,
/// so the missing body text never existed in any local record.
fn claude_sidecar_culled_manifest() -> Value {
    json!({
        "extractor": "claude-facts-v2",
        "extractor_version": 6,
        "provider": "claude_code",
        "fields": {
            "chat": {"state":"complete","reasons":[]},
            "tools": {"state":"complete","reasons":[]},
            "thinking": {"state":"complete","reasons":[]},
            "tool_exit": {"state":"complete","reasons":[]},
            "tool_error": {"state":"complete","reasons":[]},
            "block_inventory": {"state":"unavailable","reasons":["claude_sidecar_body_culled"]},
            "text_inventory": {"state":"unavailable","reasons":["claude_sidecar_body_culled"]},
            "files": {"state":"complete","reasons":[]},
            "mcp": {"state":"complete","reasons":[]},
            "title": {"state":"unavailable","reasons":["overlay_not_supplied"]},
            "artifacts": {"state":"unavailable","reasons":["overlay_not_supplied"]},
            "subagents": {"state":"unavailable","reasons":["overlay_not_supplied"]},
            "is_subagent": {"state":"complete","reasons":[]},
            "parent_relation": {"state":"complete","reasons":[]},
            "metrics": {"state":"partial","reasons":["native_metrics_partial"]},
            "compaction": {"state":"unavailable","reasons":["boundary_records_not_normalized"]}
        },
        "counts": {"tool_calls": 0, "paired_calls": 0}
    })
}

/// The manifest the post-§5.2 antigravity extractor publishes for a
/// REALISTIC F10 session that also carries truncation markers: the
/// canonical `agy_type` envelope (block inventory) and the F10
/// lifecycle-status verdicts (tool_exit/tool_error partial) sit alongside
/// the truncation marker. After §5.2 the name-only planner calls collect
/// under synthetic ids, so `tools` carries the truncation marker only — a
/// pure source-absent gap — and the result-identity reason narrows to the
/// exit/error scopes. The ENVELOPE mark stays an honest NOT-READ gap —
/// structure the connector does not preserve, so matching regions could
/// still hide behind it, and strict search keeps refusing.
fn antigravity_f10_realistic_manifest() -> Value {
    json!({
        "extractor": "antigravity-facts-v6",
        "extractor_version": 13,
        "provider": "antigravity",
        "fields": {
            "chat": {"state":"partial","reasons":["agy_source_truncated"]},
            "tools": {"state":"partial","reasons":["agy_source_truncated"]},
            "thinking": {"state":"partial","reasons":["agy_source_truncated"]},
            "tool_exit": {"state":"partial","reasons":[
                "agy_status_unpaired",
                "agy_tool_result_identity_missing"
            ]},
            "tool_error": {"state":"partial","reasons":[
                "agy_status_unpaired",
                "agy_tool_result_identity_missing"
            ]},
            "block_inventory": {"state":"partial","reasons":["agy_canonical_envelope"]},
            "text_inventory": {"state":"partial","reasons":["agy_source_truncated"]},
            "files": {"state":"partial","reasons":["agy_source_truncated"]},
            "mcp": {"state":"complete","reasons":[]},
            "title": {"state":"unavailable","reasons":["overlay_not_supplied"]},
            "artifacts": {"state":"unavailable","reasons":["overlay_not_supplied"]},
            "subagents": {"state":"unavailable","reasons":["overlay_not_supplied"]},
            "is_subagent": {"state":"complete","reasons":[]},
            "parent_relation": {"state":"complete","reasons":[]},
            "metrics": {"state":"partial","reasons":["native_metrics_partial"]},
            "compaction": {"state":"unavailable","reasons":["boundary_records_not_normalized"]}
        },
        "counts": {"tool_calls": 0, "paired_calls": 0}
    })
}

/// The manifest the post-F15, post-§5.2 antigravity extractor publishes
/// for the dominant real-archive shape once every emitted record archives
/// its raw source: the block inventory is VERIFIED complete (the raw
/// record is present and every field accounted for), the name-only
/// planner calls collect under synthetic ids (§5.2) so `tools` carries
/// only the allowlisted `agy_source_truncated`, and the result-identity
/// reason narrows to the exit/error scopes. Strict search may evaluate
/// such a session.
fn antigravity_raw_verified_manifest() -> Value {
    json!({
        "extractor": "antigravity-facts-v6",
        "extractor_version": 13,
        "provider": "antigravity",
        "fields": {
            "chat": {"state":"partial","reasons":["agy_source_truncated"]},
            "tools": {"state":"partial","reasons":["agy_source_truncated"]},
            "thinking": {"state":"partial","reasons":["agy_source_truncated"]},
            "tool_exit": {"state":"partial","reasons":[
                "agy_status_unpaired",
                "agy_tool_result_identity_missing"
            ]},
            "tool_error": {"state":"partial","reasons":[
                "agy_status_unpaired",
                "agy_tool_result_identity_missing"
            ]},
            "block_inventory": {"state":"complete","reasons":[]},
            "text_inventory": {"state":"partial","reasons":["agy_source_truncated"]},
            "files": {"state":"partial","reasons":["agy_source_truncated"]},
            "mcp": {"state":"complete","reasons":[]},
            "title": {"state":"unavailable","reasons":["overlay_not_supplied"]},
            "artifacts": {"state":"unavailable","reasons":["overlay_not_supplied"]},
            "subagents": {"state":"unavailable","reasons":["overlay_not_supplied"]},
            "is_subagent": {"state":"complete","reasons":[]},
            "parent_relation": {"state":"complete","reasons":[]},
            "metrics": {"state":"partial","reasons":["native_metrics_partial"]},
            "compaction": {"state":"unavailable","reasons":["boundary_records_not_normalized"]}
        },
        "counts": {"tool_calls": 0, "paired_calls": 0}
    })
}

/// §5.2 end-to-end (owner decision, 2026-11-10): a REAL antigravity session
/// whose planner invocations carry tool names but NO call ids — the exact
/// archive shape (corpus census: all 10,103 archived calls name-only) —
/// evaluated through the REAL extractor generation. Pre-§5.2 the
/// identity-missing partial made every nameless tool-step region
/// `Unknown`, so strict `tool:` refused the whole page; with the synthetic
/// `agy-anon:` ids the tools scope certifies complete and the strict page
/// answers from the region tool-name inventory.
fn antigravity_synthetic_call_session() -> GoldSession {
    GoldSession {
        id: 8,
        agent: "antigravity",
        source_id: "local",
        external_id: "s-8-agy-synthetic",
        source_path: "/sessions/s-8-agy-synthetic.jsonl",
        workspace: None,
        title: "agy synthetic call ids",
        started_at: Some(9_000),
        ended_at: Some(9_900),
        origin_host: None,
        metadata: json!({"cass":{"origin":{"kind":"local"}}}),
        messages: vec![
            // USER_INPUT shape (role user + wrapper-lift keys): a bare
            // message would classify as connector drift and re-block the
            // very scopes this test heals.
            (
                0,
                MessageRole::User,
                "made-up agy user request text",
                Some(json!({"settings_change": "made-up agy settings change text"})),
            ),
            (
                1,
                MessageRole::Agent,
                "made-up agy planner narration",
                Some(json!({
                    "thinking": "made-up agy thinking text",
                    "cass": {"invocations": [
                        {"kind": "tool", "name": "view_file",
                         "arguments": {"TargetFile": "/made/up/agy-syn-target.rs"}}
                    ]}
                })),
            ),
            // A MODEL-step record: nameless tools-scope region text — the
            // exact region shape that was `Unknown` while the tools scope
            // carried the identity gap.
            (
                2,
                MessageRole::Tool,
                "made-up agy step output",
                Some(json!({"agy_type": "GENERIC"})),
            ),
        ],
    }
}

/// §5.3 end-to-end (owner decision, 2026-11-10): a REAL devin session whose
/// sparse records carry the archived `cass.invocations` (the connector's
/// normalized calls — corpus census: 20,978 records carry both the
/// rendered `[tool_call:` line and the invocations). Pre-§5.3 the facts
/// lane could not see the calls: `devin_tool_calls_not_normalized` +
/// `orphan_tool_result` kept `tools`/`files` partial, so strict `file:` and
/// `has_mcp` refused. With the invocations collected through the same
/// `ToolCollector` path, the file path in the call arguments heals `files`
/// and strict `file:` answers.
fn devin_archived_invocations_session() -> GoldSession {
    GoldSession {
        id: 8,
        agent: "devin",
        source_id: "local",
        external_id: "s-8-devin-invocations",
        source_path: "/sessions/s-8-devin-invocations.jsonl",
        workspace: None,
        title: "devin archived invocations",
        started_at: Some(9_000),
        ended_at: Some(9_900),
        origin_host: None,
        metadata: json!({"cass":{"origin":{"kind":"local"}}}),
        messages: vec![
            // cli_user sparse shape (message_id + is_user_input): a bare
            // message would classify as drift and re-block the healed scopes.
            (
                0,
                MessageRole::User,
                "Fix the broken checks.",
                Some(json!({"message_id": "m2", "is_user_input": true})),
            ),
            (
                1,
                MessageRole::Agent,
                "Reading the file.\n[tool_call: read_file]",
                Some(json!({
                    "cass": {"invocations": [
                        {"kind": "tool", "name": "read_file", "call_id": "inv_1",
                         "arguments": {"TargetFile": "/made/up/devin-target.rs"}}
                    ]}
                })),
            ),
            (
                2,
                MessageRole::Tool,
                "made-up devin file body",
                Some(json!({"tool_call_id": "inv_1"})),
            ),
        ],
    }
}

/// Follow-up 1 end-to-end (owner decision, 2026-11-11): a REAL codex
/// session whose `exec_command` output carries NO rendered trailer — the
/// shape of 773 of 10,622 corpus outputs. `exec_command` is a proven
/// status renderer (9,785 outputs carry `Process exited with code N`), so
/// the missing trailer is a not-read gap: the exit/error scopes keep
/// `tool_exit_not_recorded`/`tool_error_not_recorded` and strict
/// `exit:`/`has:error` REFUSE with `data_unavailable` instead of
/// evaluating a fabricated False.
fn codex_exec_command_no_rendered_status_session() -> GoldSession {
    GoldSession {
        id: 8,
        agent: "codex",
        source_id: "local",
        external_id: "s-8-codex-no-rendered-exit",
        source_path: "/sessions/s-8-codex-no-rendered-exit.jsonl",
        workspace: None,
        title: "codex exec_command without rendered status",
        started_at: Some(9_000),
        ended_at: Some(9_900),
        origin_host: None,
        metadata: json!({"cass":{"origin":{"kind":"local"}}}),
        messages: vec![
            // event_msg user_message shape: a bare message would classify
            // as drift and re-block the healed scopes.
            (
                0,
                MessageRole::User,
                "run the checks",
                Some(json!({"type": "event_msg",
                       "payload": {"type": "user_message", "message": "run the checks"}})),
            ),
            (
                1,
                MessageRole::Agent,
                "[Tool: exec_command]",
                Some(json!({"type": "response_item",
                       "payload": {"type": "function_call", "call_id": "call_exec",
                                   "name": "exec_command",
                                   "arguments": "{\"cmd\": \"made-up check\"}",
                                   "id": "resp-1"}})),
            ),
            (
                2,
                MessageRole::Tool,
                "made-up check output",
                Some(json!({"type": "response_item",
                       "payload": {"type": "function_call_output", "call_id": "call_exec",
                                   "output": "made-up check output", "id": "resp-2"}})),
            ),
        ],
    }
}

/// Follow-up 1 fixtures: the per-name census pins two verdict regimes for
/// strict exit predicates. `exec_command` renders its exit status as text
/// (`Process exited with code N`; 9,785 of 10,622 outputs) — the rendered
/// line IS the recorded verdict, so strict `exit:`/`has:error` answer
/// True/False exactly. `wait_agent` never renders status in any shape
/// (1,385 outputs, zero renderings) — its gap keeps the allowlisted
/// source-absent verdict and the strict page still answers, evaluating
/// the session as a proven False.
fn codex_exec_trailer_session(
    id: i64,
    external: &'static str,
    title: &'static str,
    output: &'static str,
) -> GoldSession {
    GoldSession {
        id,
        agent: "codex",
        source_id: "local",
        external_id: external,
        // Native rollout shape with the external UUID embedded: once the
        // region pairing records the rendered exit code, the session
        // becomes an `exit:`/`has:error` evaluation candidate and the
        // strict codex identity lane (`viewer_bridge/identity.rs::
        // codex_native_id`) demands a rollout filename or bare-UUID
        // external whose UUIDs agree.
        source_path: Box::leak(
            format!("/codex/sessions/2026/11/11/rollout-2026-11-11T00-00-00-{external}.jsonl")
                .into_boxed_str(),
        ),
        workspace: None,
        title,
        started_at: Some(9_000),
        ended_at: Some(9_900),
        origin_host: None,
        metadata: json!({"cass":{"origin":{"kind":"local"}}}),
        messages: vec![
            (
                0,
                MessageRole::User,
                "run the checks",
                Some(json!({"type": "event_msg",
                       "payload": {"type": "user_message", "message": "run the checks"}})),
            ),
            (
                1,
                MessageRole::Agent,
                "[Tool: exec_command]",
                Some(json!({"type": "response_item",
                       "payload": {"type": "function_call", "call_id": "call_exec",
                                   "name": "exec_command",
                                   "arguments": "{\"cmd\": \"made-up check\"}",
                                   "id": "resp-1"}})),
            ),
            (
                2,
                MessageRole::Tool,
                "made-up check output",
                Some(json!({"type": "response_item",
                       "payload": {"type": "function_call_output", "call_id": "call_exec",
                                   "output": output, "id": "resp-2"}})),
            ),
        ],
    }
}

fn codex_wait_agent_session() -> GoldSession {
    GoldSession {
        id: 10,
        agent: "codex",
        source_id: "local",
        // Rollout-shaped identity (see the trailer fixture note): the
        // wait_agent gap evaluates False via the source-absent swap, and
        // the strict codex identity lane runs for every evaluated
        // candidate.
        external_id: "bbbbbbbb-cccc-dddd-eeee-ffffffffffff",
        source_path: "/codex/sessions/2026/11/11/rollout-2026-11-11T00-00-02-bbbbbbbb-cccc-dddd-eeee-ffffffffffff.jsonl",
        workspace: None,
        title: "codex wait_agent status-less",
        started_at: Some(9_000),
        ended_at: Some(9_900),
        origin_host: None,
        metadata: json!({"cass":{"origin":{"kind":"local"}}}),
        messages: vec![
            (
                0,
                MessageRole::User,
                "wait for the agent",
                Some(json!({"type": "event_msg",
                       "payload": {"type": "user_message", "message": "wait for the agent"}})),
            ),
            (
                1,
                MessageRole::Agent,
                "[Tool: wait_agent]",
                Some(json!({"type": "response_item",
                       "payload": {"type": "function_call", "call_id": "call_wait",
                                   "name": "wait_agent",
                                   "arguments": "{\"agent\": \"made-up agent\"}",
                                   "id": "resp-1"}})),
            ),
            (
                2,
                MessageRole::Tool,
                "made-up agent finished",
                Some(json!({"type": "response_item",
                       "payload": {"type": "function_call_output", "call_id": "call_wait",
                                   "output": "made-up agent finished", "id": "resp-2"}})),
            ),
        ],
    }
}

/// The fixture session for (ix): the real F10 shape the v3 report
/// quantified as the archive's only not-read gap — a tool-step GENERIC
/// record whose `error` passthrough failure text differs from the step
/// narration, plus a system ERROR_MESSAGE announcing a different
/// failure. The needles "gyrocopter" and "wobbledrive" appear ONLY in
/// the error fields.
fn antigravity_error_field_session() -> GoldSession {
    GoldSession {
        id: 8,
        agent: "antigravity",
        source_id: "local",
        external_id: "s-8-agy-error",
        source_path: "/sessions/s-8-agy-error.jsonl",
        workspace: None,
        title: "agy error passthrough",
        started_at: Some(6_000),
        ended_at: Some(9_500),
        origin_host: None,
        metadata: json!({"cass":{"origin":{"kind":"local"}}}),
        messages: vec![
            (0, MessageRole::User, "assemble the widget", None),
            (
                1,
                MessageRole::Tool,
                "step narration content",
                Some(json!({"agy_type":"GENERIC","status":"ERROR",
                    "error":"step gyrocopter failure detail"})),
            ),
            (
                2,
                MessageRole::System,
                "assembly failure summary",
                Some(json!({"agy_type":"ERROR_MESSAGE","agy_source":"SYSTEM",
                    "status":"ERROR",
                    "error":"pipeline wobbledrive failure detail"})),
            ),
        ],
    }
}

#[path = "viewer_bridge_search_sessions/extensions_and_drift.rs"]
mod extensions_and_drift;
#[path = "viewer_bridge_search_sessions/membership_and_filters.rs"]
mod membership_and_filters;
#[path = "viewer_bridge_search_sessions/regions_and_receipts.rs"]
mod regions_and_receipts;
