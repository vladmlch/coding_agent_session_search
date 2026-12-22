//! Task 7: provider-specific session facts extracted inside the CASS ingest
//! pass (spec decisions 4/5). Behavioral oracle: the Viewer's
//! `viewer/backends/cass/facts/{claude,codex}.py` — ported semantics, not code.
//!
//! These tests pin: exact tool call IDs, tool outcomes, source anchors,
//! thinking counts, missing-vs-null (unrecorded stays NULL/unknown),
//! conflicting IDs never merging, parent/category/first_prompt, and
//! deterministic idempotent publication keyed on
//! (extractor_version, source_revision).

use anyhow::{Result, ensure};
use coding_agent_search::connectors::{
    NormalizedConversation, NormalizedMessage, NormalizedSnippet,
};
use coding_agent_search::franken_sync::compat::RowExt;
use coding_agent_search::model::conversation_packet::{
    ConversationPacket, ConversationPacketProvenance,
};
use coding_agent_search::model::types::{Agent, AgentKind, Conversation, Message, MessageRole};
use coding_agent_search::storage::sqlite::FrankenStorage;
use coding_agent_search::viewer_extensions::facts::{
    FACTS_EXTRACTOR_VERSION, FactPublishOutcome, extract_session_facts, fixup_pending_parent_links,
    is_source_absent_gap, publish_session_facts,
};
use coding_agent_search::viewer_extensions::schema;
use coding_agent_search::viewer_extensions::search_regions::derive_message_regions;
use serde_json::{Value, json};
use std::collections::BTreeSet;

fn msg(idx: i64, role: &str, content: &str, extra: Value) -> NormalizedMessage {
    NormalizedMessage {
        idx,
        role: role.to_string(),
        author: None,
        created_at: Some(1_700_000_000_000 + idx),
        content: content.to_string(),
        extra,
        invocations: Vec::new(),
        snippets: Vec::<NormalizedSnippet>::new(),
    }
}

fn packet(
    agent_slug: &str,
    metadata: Value,
    messages: Vec<NormalizedMessage>,
) -> ConversationPacket {
    let conv = NormalizedConversation {
        agent_slug: agent_slug.to_string(),
        external_id: Some("fixture-ext".to_string()),
        title: Some("fixture".to_string()),
        workspace: None,
        source_path: "/tmp/fixture.jsonl".into(),
        started_at: Some(1_700_000_000_000),
        ended_at: Some(1_700_000_000_100),
        metadata,
        messages,
    };
    coding_agent_search::connectors::packet_bridge::conversation_packet_from_normalized(
        &conv,
        ConversationPacketProvenance::local(),
    )
}

fn coverage<'a>(
    publication: &'a coding_agent_search::viewer_extensions::facts::FactPublication,
    field: &str,
) -> Option<&'a coding_agent_search::viewer_extensions::facts::CoverageEntry> {
    publication
        .coverage
        .iter()
        .find(|entry| entry.field == field)
}

#[test]
fn provider_subagent_verdicts_preserve_known_and_unknown_metadata() {
    for provider in ["antigravity", "cursor", "devin", "qoder"] {
        for (metadata, expected_subagent, expected_parent) in [
            (json!({}), None, None),
            (json!({"is_subagent": false}), Some(false), None),
            (
                json!({"is_subagent": true, "parent_id": "parent-123"}),
                Some(true),
                Some("parent-123"),
            ),
            (json!({"is_subagent": "true", "parent_id": ""}), None, None),
            (json!({"is_subagent": null, "parent_id": 42}), None, None),
        ] {
            let publication =
                extract_session_facts(&packet(provider, metadata, Vec::new()), provider);
            assert_eq!(publication.is_subagent, expected_subagent, "{provider}");
            assert_eq!(
                publication.parent_external_id.as_deref(),
                expected_parent,
                "{provider}"
            );
        }
    }
}

#[test]
fn qoder_facts_use_retained_claude_records_and_metadata_model_fallback() {
    let make = |record_model: Option<&str>| {
        let mut record = json!({
            "type": "assistant", "uuid": "qoder-message", "requestId": "qoder-request",
            "message": {"id": "qoder-reply", "role": "assistant", "content": [
                {"type": "text", "text": "A retained Qoder answer"}
            ]}
        });
        if let Some(model) = record_model {
            record["message"]["model"] = json!(model);
        }
        packet(
            "qoder",
            json!({"source": "qoder_jsonl", "is_subagent": false, "model": "runtime-model"}),
            vec![msg(0, "assistant", "A retained Qoder answer", record)],
        )
    };
    let fallback = extract_session_facts(&make(None), "qoder");
    assert_eq!(fallback.provider, "qoder");
    assert_ne!(fallback.extractor, "extractor_unavailable");
    assert_eq!(fallback.model_set, vec!["runtime-model"]);
    assert_eq!(fallback.is_subagent, Some(false));
    assert!(fallback.parent_external_id.is_none());
    assert_eq!(coverage(&fallback, "chat").expect("chat").state, "complete");
    let recorded = extract_session_facts(&make(Some("recorded-model")), "qoder");
    assert_eq!(recorded.model_set, vec!["recorded-model"]);
}

// ---------------------------------------------------------------------------
// Claude fixture: tool_use/tool_result pairing, streaming dedup, thinking,
// conflicting uuid events, conflicting call IDs, orphan result.
// ---------------------------------------------------------------------------

fn claude_packet() -> ConversationPacket {
    let extra_user = |uuid: &str| {
        json!({
            "type": "user", "uuid": uuid, "sessionId": "sess-1",
            "message": {"role": "user", "content": [{"type": "text", "text": "please fix the flaky test"}]}
        })
    };
    // One logical assistant reply split across two physical records (same
    // requestId + message.id): identical blocks must dedup, thinking counted once.
    let extra_asst = |uuid: &str, blocks: Value| {
        json!({
            "type": "assistant", "uuid": uuid, "sessionId": "sess-1", "requestId": "r1",
            "message": {"id": "m1", "role": "assistant", "model": "claude-opus-5",
                        "content": blocks, "usage": {"input_tokens": 10, "output_tokens": 7}}
        })
    };
    let tool_result = |call: &str, is_error: bool, text: &str| json!({"source": "tool_result", "tool_use_id": call, "is_error": is_error, "_text": text});
    packet(
        "claude_code",
        json!({"source": "claude_code", "sidechain": true, "parentSessionId": "parent-sess"}),
        vec![
            msg(0, "user", "please fix the flaky test", extra_user("u1")),
            // Duplicate uuid with IDENTICAL semantic content: dedups to one event.
            msg(1, "user", "please fix the flaky test", extra_user("u1")),
            // Conflicting uuid pair: same uuid, different record -> unknown, no merge.
            msg(2, "assistant", "conflict A", {
                let mut e = extra_asst("uc", json!([{"type": "text", "text": "conflict A"}]));
                e["requestId"] = json!("rc1");
                e
            }),
            msg(10, "assistant", "conflict B", {
                let mut e = extra_asst("uc", json!([{"type": "text", "text": "conflict B"}]));
                e["requestId"] = json!("rc2");
                e
            }),
            msg(
                3,
                "assistant",
                "thinking text",
                extra_asst(
                    "a1",
                    json!([
                        {"type": "thinking", "thinking": "plan the fix"},
                        {"type": "tool_use", "id": "toolu_1", "name": "Read",
                         "input": {"file_path": "/src/a.rs"}}
                    ]),
                ),
            ),
            // Same logical reply (r1/m1), repeated text block: dedup'd.
            msg(
                4,
                "assistant",
                "thinking text",
                extra_asst(
                    "a2",
                    json!([
                        {"type": "thinking", "thinking": "plan the fix"},
                        {"type": "tool_use", "id": "toolu_1", "name": "Read",
                         "input": {"file_path": "/src/a.rs"}},
                        {"type": "tool_use", "id": "toolu_2", "name": "Bash",
                         "input": {"command": "cargo test"}}
                    ]),
                ),
            ),
            msg(
                5,
                "tool",
                "file body",
                tool_result("toolu_1", false, "file body"),
            ),
            msg(
                6,
                "tool",
                "1 failed",
                tool_result("toolu_2", true, "1 failed"),
            ),
            // Orphan result: no recorded call for toolu_orphan.
            msg(
                7,
                "tool",
                "lost",
                tool_result("toolu_orphan", false, "lost"),
            ),
            // Conflicting call IDs: same id, different inputs -> ambiguous, not merged.
            msg(
                8,
                "assistant",
                "x",
                extra_asst(
                    "a3",
                    json!([{"type": "tool_use", "id": "toolu_dup", "name": "Read",
                            "input": {"file_path": "/one.rs"}}]),
                ),
            ),
            msg(
                9,
                "assistant",
                "y",
                extra_asst(
                    "a4",
                    json!([{"type": "tool_use", "id": "toolu_dup", "name": "Read",
                            "input": {"file_path": "/two.rs"}}]),
                ),
            ),
        ],
    )
}

#[test]
fn claude_facts_pair_tools_dedup_and_coverage() {
    let publication = extract_session_facts(&claude_packet(), "claude_code");

    // Exact call IDs: toolu_1/toolu_2 paired, toolu_orphan unpaired,
    // toolu_dup ambiguous and NOT merged (absent from tools).
    let ids: Vec<&str> = publication
        .tools
        .iter()
        .map(|t| t.call_id.as_str())
        .collect();
    assert!(ids.contains(&"toolu_1"), "tools: {ids:?}");
    assert!(ids.contains(&"toolu_2"), "tools: {ids:?}");
    assert!(
        !ids.contains(&"toolu_dup"),
        "conflicting call ids must not merge: {ids:?}"
    );

    let read = publication
        .tools
        .iter()
        .find(|t| t.call_id == "toolu_1")
        .expect("toolu_1");
    assert_eq!(read.name, "Read");
    assert_eq!(read.is_error, Some(false));
    assert_eq!(read.file_path.as_deref(), Some("/src/a.rs"));
    assert!(read.has_result, "toolu_1 must pair its tool_result");
    // Source anchor: the call came from packet message idx 3 (or 4 after dedup).
    assert!(read.source_idx == 3 || read.source_idx == 4);

    let bash = publication
        .tools
        .iter()
        .find(|t| t.call_id == "toolu_2")
        .expect("toolu_2");
    assert_eq!(bash.is_error, Some(true));

    // Streaming dedup: one thinking block even though the reply is split.
    assert_eq!(publication.thinking_block_count, Some(1));
    assert_eq!(publication.tool_error_count, Some(1));
    // No exit codes recorded for Claude tool blocks.
    assert_eq!(publication.tool_calls_with_exit_status, Some(0));
    assert_eq!(publication.file_fact_count, Some(1));

    // Parent/subagent evidence from connector-verified metadata_json.
    assert_eq!(publication.is_subagent, Some(true));
    assert_eq!(
        publication.parent_external_id.as_deref(),
        Some("parent-sess")
    );

    // first_prompt / turn / category. Two identical u1 records dedup to one
    // user turn; the conflicting u1 record is excluded as unknown evidence.
    assert_eq!(
        publication.first_prompt.as_deref(),
        Some("please fix the flaky test")
    );
    assert_eq!(publication.turn_count, Some(1));
    assert_eq!(publication.task_category.as_deref(), Some("testing"));

    assert_eq!(publication.model_set, vec!["claude-opus-5".to_string()]);

    // Coverage: conflicting events + orphan result must surface reasons.
    let tools = coverage(&publication, "tools").expect("tools coverage");
    assert_ne!(tools.state, "complete");
    let reasons = tools.reasons.join(",");
    assert!(reasons.contains("orphan_tool_result"), "tools: {reasons}");
    assert!(reasons.contains("conflicting_event"), "tools: {reasons}");
    let exit = coverage(&publication, "tool_exit").expect("tool_exit");
    assert_eq!(exit.state, "unavailable", "exit: {exit:?}");
}

// ---------------------------------------------------------------------------
// Codex fixture: function_call/output pairing, compaction-delimited call-ID
// scoping, response-id dedup, reasoning->thinking, control records.
// ---------------------------------------------------------------------------

fn codex_packet() -> ConversationPacket {
    let response_item = |payload: Value| json!({"type": "response_item", "payload": payload});
    let event_msg = |payload: Value| json!({"type": "event_msg", "payload": payload});
    packet(
        "codex",
        json!({"source": "rollout"}),
        vec![
            // Control records never become facts but must not be unknown.
            msg(
                0,
                "user",
                "x",
                json!({"type": "session_meta", "payload": {"id": "sess-c"}}),
            ),
            msg(
                1,
                "user",
                "list the files",
                event_msg(json!({
                    "type": "user_message", "message": "list the files"
                })),
            ),
            msg(
                2,
                "assistant",
                "[Tool: exec_command]",
                response_item(json!({
                    "type": "function_call", "call_id": "call_1", "name": "exec_command",
                    "arguments": "{\"cmd\": \"ls\"}", "id": "resp-1"
                })),
            ),
            msg(
                3,
                "tool",
                "file1\nfile2",
                response_item(json!({
                    "type": "function_call_output", "call_id": "call_1",
                    "output": "file1\nfile2", "id": "resp-2"
                })),
            ),
            msg(
                4,
                "assistant",
                "reasoning text",
                response_item(json!({
                    "type": "reasoning",
                    "summary": [{"type": "summary_text", "text": "reasoning text"}],
                    "id": "resp-3"
                })),
            ),
            // Compaction boundary: call IDs after it are segment-scoped.
            msg(
                5,
                "system",
                "",
                json!({"type": "compacted", "payload": {"type": "context_compacted"}}),
            ),
            // Same raw call_id AFTER the boundary: must NOT merge with seg-0 call.
            msg(
                6,
                "assistant",
                "[Tool: exec_command]",
                response_item(json!({
                    "type": "function_call", "call_id": "call_1", "name": "exec_command",
                    "arguments": "{\"cmd\": \"pwd\"}", "id": "resp-4"
                })),
            ),
            msg(
                7,
                "tool",
                "/work",
                response_item(json!({
                    "type": "function_call_output", "call_id": "call_1",
                    "output": "/work", "id": "resp-5"
                })),
            ),
            // Response-id dedup: identical record replayed post-boundary.
            msg(
                8,
                "tool",
                "/work",
                response_item(json!({
                    "type": "function_call_output", "call_id": "call_1",
                    "output": "/work", "id": "resp-5"
                })),
            ),
            // agent_reasoning event_msg counts as thinking (matrix-mandated arm).
            msg(
                9,
                "assistant",
                "chain",
                event_msg(json!({"type": "agent_reasoning", "text": "chain"})),
            ),
            // Encrypted reasoning: recorded but unreadable -> unavailable.
            msg(
                10,
                "assistant",
                "",
                response_item(json!({
                    "type": "reasoning", "encrypted_content": "cafe", "id": "resp-6"
                })),
            ),
        ],
    )
}

#[test]
fn codex_facts_segment_scoped_call_ids_and_coverage() {
    let publication = extract_session_facts(&codex_packet(), "codex");

    // Pre-boundary call stays unqualified; post-boundary is segment-qualified
    // so the same raw call_id never merges across a compaction.
    let pre = publication
        .tools
        .iter()
        .find(|t| t.call_id == "call_1")
        .expect("pre-boundary call_1");
    assert_eq!(pre.raw_call_id, "call_1");
    assert_eq!(pre.name, "exec_command");
    assert!(pre.has_result);

    let post = publication
        .tools
        .iter()
        .find(|t| t.call_id != "call_1")
        .expect("post-boundary qualified call");
    assert!(
        post.call_id.starts_with("codex-segment:"),
        "post-boundary call must be qualified: {}",
        post.call_id
    );
    assert_eq!(post.raw_call_id, "call_1");
    assert!(post.has_result, "post-boundary result must pair");

    // Response-id replay deduped: exactly one result for the post call.
    assert_eq!(publication.tools.len(), 2, "tools: {:?}", publication.tools);

    assert_eq!(publication.compaction_count, Some(1));
    // reasoning summary + agent_reasoning event = 2 thinking blocks; the
    // encrypted reasoning is counted unavailable, not as a text block.
    assert_eq!(publication.thinking_block_count, Some(2));
    assert_eq!(publication.tool_error_count, Some(0));
    assert_eq!(publication.first_prompt.as_deref(), Some("list the files"));
    assert_eq!(publication.turn_count, Some(1));

    // is_subagent has no evidence for codex (session_meta carries no emitted
    // parent evidence in normalized input) -> stays unknown, never fabricated.
    assert_eq!(publication.is_subagent, None);

    let thinking = coverage(&publication, "thinking").expect("thinking coverage");
    assert_ne!(thinking.state, "complete");
    assert!(
        thinking.reasons.iter().any(|r| r.contains("reasoning")),
        "thinking reasons: {:?}",
        thinking.reasons
    );

    // Coverage manifest is never a blanket "complete" with open reasons.
    assert!(publication.coverage_state != "unknown");
}

// ---------------------------------------------------------------------------
// Codex agent_message items: `response_item` inter-agent handoffs carry the
// text in content[].input_text parts (the `event_msg` form keeps a bare
// `message` string); a record with no usable text stays malformed.
// ---------------------------------------------------------------------------

fn codex_agent_message_packet(record: Value) -> ConversationPacket {
    packet(
        "codex",
        json!({"source": "rollout"}),
        vec![msg(0, "assistant", "handoff body", record)],
    )
}

#[test]
fn codex_agent_message_response_item_reads_content_parts() {
    let publication = extract_session_facts(
        &codex_agent_message_packet(json!({
            "type": "response_item",
            "payload": {
                "type": "agent_message",
                "role": "agent",
                "content": [{"type": "input_text", "text": "subagent handoff body"}]
            }
        })),
        "codex",
    );
    let chat = coverage(&publication, "chat").expect("chat coverage");
    assert_eq!(chat.state, "complete", "chat: {chat:?}");
    assert!(
        chat.reasons.is_empty(),
        "agent_message content parts must not be malformed: {:?}",
        chat.reasons
    );
}

#[test]
fn codex_agent_message_event_msg_keeps_bare_message_string() {
    let publication = extract_session_facts(
        &codex_agent_message_packet(json!({
            "type": "event_msg",
            "payload": {"type": "agent_message", "message": "inter-agent note"}
        })),
        "codex",
    );
    let chat = coverage(&publication, "chat").expect("chat coverage");
    assert_eq!(chat.state, "complete", "chat: {chat:?}");
}

#[test]
fn codex_agent_message_without_usable_text_stays_malformed() {
    let publication = extract_session_facts(
        &codex_agent_message_packet(json!({
            "type": "response_item",
            "payload": {
                "type": "agent_message",
                "role": "agent",
                "content": [{"type": "input_text"}]
            }
        })),
        "codex",
    );
    let chat = coverage(&publication, "chat").expect("chat coverage");
    assert_eq!(chat.state, "unavailable", "chat: {chat:?}");
    assert!(
        chat.reasons.iter().any(|r| r == "codex_message_malformed"),
        "chat reasons: {:?}",
        chat.reasons
    );
}

// ---------------------------------------------------------------------------
// Codex agent_message encrypted payloads. Inter-agent handoffs (codex
// protocol `AgentMessageInputContent`) arrive either as a plaintext
// `input_text` part or as an envelope-header `input_text` plus the actual
// payload in an `encrypted_content` part — a Fernet ciphertext the model
// provider produced and the sending agent hands over already encrypted, so
// the rollout never held the plaintext. A known, deliberately unreadable
// shape: the payload marks the text inventory unavailable, the readable
// header still counts as chat evidence, and no field claims ignorance.
// ---------------------------------------------------------------------------

#[test]
fn codex_agent_message_encrypted_payload_is_known_unreadable() {
    let publication = extract_session_facts(
        &codex_agent_message_packet(json!({
            "type": "response_item",
            "payload": {
                "type": "agent_message",
                "id": "amsg_1",
                "author": "/root/worker",
                "recipient": "/root",
                "content": [
                    {"type": "input_text",
                     "text": "Message Type: MESSAGE\nTask name: /root\nSender: /root/worker\nPayload:\n"},
                    {"type": "encrypted_content", "encrypted_content": "gAAAAAB-fixture-ciphertext"}
                ]
            }
        })),
        "codex",
    );

    // The payload's text is provider-encrypted: a known shape, unreadable
    // text — the same verdict redacted thinking earns, never "unknown".
    let text = coverage(&publication, "text_inventory").expect("text_inventory");
    assert_eq!(text.state, "unavailable", "text_inventory: {text:?}");
    assert!(
        text.reasons.iter().any(|r| r == "agent_message_encrypted"),
        "text_inventory reasons: {:?}",
        text.reasons
    );
    assert!(
        !text
            .reasons
            .iter()
            .any(|r| r == "codex_message_part_unknown"),
        "an encrypted part is not an unknown shape: {:?}",
        text.reasons
    );

    // The readable envelope header is still chat evidence (partial, not
    // absent), and a message part never touches the tool scopes.
    let chat = coverage(&publication, "chat").expect("chat coverage");
    assert_eq!(chat.state, "partial", "chat: {chat:?}");
    let tools = coverage(&publication, "tools").expect("tools coverage");
    assert_eq!(tools.state, "complete", "tools: {tools:?}");
}

// ---------------------------------------------------------------------------
// Codex extra-compaction envelopes. The compaction layers that produced
// them (cass ≥16 MiB, FAD ≥32 MiB) were removed 2026-11-08, but archives
// indexed before that carry per-message extras reduced to the `{"cass":{…}}`
// skeleton or its empty `{}` product; the message text itself stays in
// `content`. The connector only ever emits `response_item`/`event_msg`
// records, so an unwrappable codex record IS the envelope: the honest
// verdict is the partial `extra_compacted`, never an unknown-shape claim.
// Legacy-format rollout items (`{"role":…,"content":…}`) are not envelopes
// and keep the unknown-shape verdict.
// ---------------------------------------------------------------------------

#[test]
fn codex_compacted_extra_envelope_is_a_known_shape() {
    let publication = extract_session_facts(
        &packet(
            "codex",
            json!({"source": "rollout"}),
            vec![
                // A plain record anchors the session and parses normally.
                msg(
                    0,
                    "user",
                    "run the sweep",
                    json!({"type": "event_msg",
                           "payload": {"type": "user_message", "message": "run the sweep"}}),
                ),
                // `{"cass":{…}}` skeleton — a tool-call record whose
                // invocation survived the compaction merge.
                msg(
                    1,
                    "assistant",
                    "[Tool: exec]",
                    json!({"cass": {"invocations": [
                        {"kind": "tool", "name": "exec", "call_id": "call_9",
                         "arguments": "{\"command\": \"ls\"}"}]}}),
                ),
                // The empty `{}` product of the same compaction.
                msg(2, "tool", "file-a\nfile-b", json!({})),
                // Model-bearing skeleton variant.
                msg(
                    3,
                    "assistant",
                    "done",
                    json!({"cass": {"model": "gpt-fixture"}}),
                ),
            ],
        ),
        "codex",
    );

    let text = coverage(&publication, "text_inventory").expect("text_inventory");
    assert_eq!(text.state, "partial", "text_inventory: {text:?}");
    assert!(
        text.reasons.iter().any(|r| r == "extra_compacted"),
        "text_inventory reasons: {:?}",
        text.reasons
    );
    assert!(
        !text.reasons.iter().any(|r| r == "codex_shape_unknown"),
        "the compaction envelope is a known shape: {:?}",
        text.reasons
    );
    let tools = coverage(&publication, "tools").expect("tools coverage");
    assert_eq!(tools.state, "partial", "tools: {tools:?}");
    assert!(
        tools.reasons.iter().any(|r| r == "extra_compacted"),
        "tools reasons: {:?}",
        tools.reasons
    );
}

#[test]
fn codex_unwrapped_non_envelope_record_stays_shape_unknown() {
    // A legacy-format rollout item carries role/content keys and no `type`:
    // not a compaction product, so the unknown-shape verdict must survive.
    let publication = extract_session_facts(
        &packet(
            "codex",
            json!({"source": "rollout"}),
            vec![msg(
                0,
                "user",
                "legacy body",
                json!({"role": "user", "content": "legacy body"}),
            )],
        ),
        "codex",
    );
    let text = coverage(&publication, "text_inventory").expect("text_inventory");
    assert_eq!(text.state, "unavailable", "text_inventory: {text:?}");
    assert!(
        text.reasons.iter().any(|r| r == "codex_shape_unknown"),
        "text_inventory reasons: {:?}",
        text.reasons
    );
}

// ---------------------------------------------------------------------------
// Unpaired tool calls. FAD's claude_code connector drops `tool_result`
// content with no `text` part (ToolSearch `tool_reference` results, Read
// `image` results), so for Claude an unpaired call never means session text
// was lost: `tools` stays partial, the inventories stay complete. Codex
// keeps the strict verdict — there the result record itself is missing
// from storage, so its text really is gone.
// ---------------------------------------------------------------------------

fn claude_unpaired_call_packet() -> ConversationPacket {
    let user = json!({
        "type": "user", "uuid": "u1", "sessionId": "sess-2",
        "message": {"role": "user", "content": [{"type": "text", "text": "search the tools"}]}
    });
    // A ToolSearch answer carries a `tool_reference` part with no text: FAD
    // drops the tool_result record, so the call stays unpaired in the packet.
    let call = json!({
        "type": "assistant", "uuid": "a1", "sessionId": "sess-2",
        "message": {"id": "m1", "role": "assistant", "model": "claude-opus-5",
                    "content": [{"type": "tool_use", "id": "toolu_noresult",
                                 "name": "ToolSearch", "input": {"query": "walrus"}}]}
    });
    packet(
        "claude_code",
        json!({"source": "claude_code"}),
        vec![
            msg(0, "user", "search the tools", user),
            msg(1, "assistant", "", call),
        ],
    )
}

#[test]
fn claude_unpaired_call_keeps_text_inventory_complete() {
    let publication = extract_session_facts(&claude_unpaired_call_packet(), "claude_code");

    // The pairing gap is real and stays visible on `tools`.
    let tools = coverage(&publication, "tools").expect("tools coverage");
    assert_eq!(tools.state, "partial", "tools: {tools:?}");
    assert!(
        tools.reasons.iter().any(|r| r == "tool_result_missing"),
        "tools reasons: {:?}",
        tools.reasons
    );

    // ...but no session text is missing: the dropped result had no text part.
    let text = coverage(&publication, "text_inventory").expect("text_inventory");
    assert_eq!(text.state, "complete", "text_inventory: {text:?}");
    assert!(
        !text.reasons.iter().any(|r| r == "tool_result_missing"),
        "text_inventory reasons: {:?}",
        text.reasons
    );
    let blocks = coverage(&publication, "block_inventory").expect("block_inventory");
    assert_eq!(blocks.state, "complete", "block_inventory: {blocks:?}");
}

/// The rollout's literal LAST event is the unpaired function_call: the run
/// was cut mid-call. An append-only rollout that ends with the call proves
/// no output record was ever written, so the missing result text is absent
/// at the source (`tool_output_interrupted`, allowlisted) — not the
/// not-read `tool_result_missing`.
fn codex_unpaired_call_packet() -> ConversationPacket {
    packet(
        "codex",
        json!({"source": "rollout"}),
        vec![
            msg(
                0,
                "user",
                "run the probe",
                json!({"type": "event_msg",
                       "payload": {"type": "user_message", "message": "run the probe"}}),
            ),
            // No function_call_output follows: the call is the last event.
            msg(
                1,
                "assistant",
                "[Tool: shell]",
                json!({"type": "response_item",
                       "payload": {"type": "function_call", "call_id": "call_unpaired",
                                   "name": "shell",
                                   "arguments": "{\"command\": \"probe\"}",
                                   "id": "resp-1"}}),
            ),
        ],
    )
}

#[test]
fn codex_unpaired_call_at_rollout_end_marks_source_absent_interrupted() {
    let publication = extract_session_facts(&codex_unpaired_call_packet(), "codex");

    let tools = coverage(&publication, "tools").expect("tools coverage");
    assert_eq!(tools.state, "partial", "tools: {tools:?}");
    assert!(
        tools.reasons.iter().any(|r| r == "tool_output_interrupted"),
        "tools reasons: {:?}",
        tools.reasons
    );

    // The rollout provably ends mid-call: the result text never existed in
    // any local record, so the inventory gap is source-absent, not not-read.
    let text = coverage(&publication, "text_inventory").expect("text_inventory");
    assert_eq!(text.state, "partial", "text_inventory: {text:?}");
    assert!(
        text.reasons.iter().any(|r| r == "tool_output_interrupted"),
        "text_inventory reasons: {:?}",
        text.reasons
    );
    assert!(
        !text.reasons.iter().any(|r| r == "tool_result_missing"),
        "an interrupted call is not a not-read gap: {:?}",
        text.reasons
    );
    assert!(
        is_source_absent_gap(&text.state, &text.reasons),
        "the interrupted proof must classify the gap source-absent"
    );
}

/// An unpaired call mid-turn: reasoning and an assistant message follow the
/// call, but no new user message does and the call is not the last event.
/// Nothing proves the output record absent — it may exist in the file but
/// be dropped by the pipeline — so the verdict stays the honest not-read
/// `tool_result_missing`.
fn codex_unpaired_call_mid_turn_packet() -> ConversationPacket {
    packet(
        "codex",
        json!({"source": "rollout"}),
        vec![
            msg(
                0,
                "user",
                "run the mid-turn probe",
                json!({"type": "event_msg",
                       "payload": {"type": "user_message",
                                   "message": "run the mid-turn probe"}}),
            ),
            msg(
                1,
                "assistant",
                "[Tool: shell]",
                json!({"type": "response_item",
                       "payload": {"type": "function_call", "call_id": "call_midturn",
                                   "name": "shell",
                                   "arguments": "{\"command\": \"probe\"}",
                                   "id": "resp-1"}}),
            ),
            msg(
                2,
                "assistant",
                "made-up reasoning text",
                json!({"type": "response_item",
                       "payload": {"type": "reasoning",
                                   "content": [{"type": "reasoning_text",
                                                "text": "made-up reasoning text"}]}}),
            ),
            msg(
                3,
                "assistant",
                "made-up assistant follow-up",
                json!({"type": "event_msg",
                       "payload": {"type": "agent_message",
                                   "message": "made-up assistant follow-up"}}),
            ),
        ],
    )
}

#[test]
fn codex_unpaired_call_mid_turn_keeps_tool_result_missing() {
    let publication = extract_session_facts(&codex_unpaired_call_mid_turn_packet(), "codex");

    let text = coverage(&publication, "text_inventory").expect("text_inventory");
    assert_eq!(text.state, "partial", "text_inventory: {text:?}");
    assert!(
        text.reasons.iter().any(|r| r == "tool_result_missing"),
        "a mid-turn unpaired call is an honest not-read gap: {:?}",
        text.reasons
    );
    assert!(
        !text.reasons.iter().any(|r| r == "tool_output_interrupted"),
        "no interruption proof exists mid-turn: {:?}",
        text.reasons
    );
    assert!(
        !is_source_absent_gap(&text.state, &text.reasons),
        "mid-turn unpaired calls keep blocking strict search"
    );
}

/// An unpaired call followed by a NEW task's user message: codex never
/// accepts user input mid-turn, so the pending turn was cut and the next
/// task began — the complete rollout file holds no output record for the
/// call id, and the missing result text never existed locally.
fn codex_interrupted_call_next_task_packet() -> ConversationPacket {
    packet(
        "codex",
        json!({"source": "rollout"}),
        vec![
            msg(
                0,
                "user",
                "run the first task",
                json!({"type": "event_msg",
                       "payload": {"type": "user_message", "message": "run the first task"}}),
            ),
            msg(
                1,
                "assistant",
                "[Tool: shell]",
                json!({"type": "response_item",
                       "payload": {"type": "function_call", "call_id": "call_cut",
                                   "name": "shell",
                                   "arguments": "{\"command\": \"probe\"}",
                                   "id": "resp-1"}}),
            ),
            msg(
                2,
                "user",
                "start the made-up second task",
                json!({"type": "event_msg",
                       "payload": {"type": "user_message",
                                   "message": "start the made-up second task"}}),
            ),
        ],
    )
}

#[test]
fn codex_interrupted_call_followed_by_next_task_marks_source_absent() {
    let publication = extract_session_facts(&codex_interrupted_call_next_task_packet(), "codex");

    let text = coverage(&publication, "text_inventory").expect("text_inventory");
    assert_eq!(text.state, "partial", "text_inventory: {text:?}");
    assert!(
        text.reasons.iter().any(|r| r == "tool_output_interrupted"),
        "text_inventory reasons: {:?}",
        text.reasons
    );
    assert!(
        !text.reasons.iter().any(|r| r == "tool_result_missing"),
        "the next-task cut is not a not-read gap: {:?}",
        text.reasons
    );
    assert!(
        is_source_absent_gap(&text.state, &text.reasons),
        "a turn cut by the next task's user message proves the output text never existed"
    );
}

/// Follow-up 1 fixtures (owner decision, 2026-11-11): one user turn, one
/// named `function_call`, one paired `function_call_output` whose `output`
/// string rides verbatim. The per-name census
/// (`.scratch/glm/2026-11-10-tool-coverage-fixes/census_text_receipt.txt`,
/// 2,521 local rollouts, every output classified by exit-rendering shape)
/// replaces §5.5a's every-`function_call` rule: `exec_command` and
/// `write_stdin` DO render the exit status as text (`Process exited with
/// code N` in 9,785 of 10,622 and 633 of 1,329 outputs), so their verdicts
/// come from the rendered trailer; names with zero renderings of ANY shape
/// keep the source-absent swap; every other name stays not-read.
fn codex_function_io_packet(name: &str, output: &str) -> ConversationPacket {
    packet(
        "codex",
        json!({"source": "rollout"}),
        vec![
            msg(
                0,
                "user",
                "run the checks",
                json!({"type": "event_msg",
                       "payload": {"type": "user_message", "message": "run the checks"}}),
            ),
            msg(
                1,
                "assistant",
                &format!("[Tool: {name}]"),
                json!({"type": "response_item",
                       "payload": {"type": "function_call", "call_id": "call_exec",
                                   "name": name,
                                   "arguments": "{\"cmd\": \"made-up check\"}",
                                   "id": "resp-1"}}),
            ),
            msg(
                2,
                "tool",
                output,
                json!({"type": "response_item",
                       "payload": {"type": "function_call_output", "call_id": "call_exec",
                                   "output": output, "id": "resp-2"}}),
            ),
        ],
    )
}

/// Follow-up 1: `exec_command` outputs render the exit status at the
/// source (census: 9,839 of 10,622 outputs carry a rendering), so an
/// output WITHOUT the rendered trailer is a not-read gap — the status
/// page provably exists for this tool, this record just does not carry
/// it. It keeps `tool_exit_not_recorded` and blocks strict.
#[test]
fn codex_facts_exec_command_without_rendered_status_stays_not_read() {
    let publication = extract_session_facts(
        &codex_function_io_packet("exec_command", "made-up check output"),
        "codex",
    );

    assert_eq!(publication.tools.len(), 1, "{:?}", publication.tools);
    assert!(publication.tools[0].has_result);
    assert_eq!(publication.tools[0].exit_code, None);
    assert_eq!(publication.tools[0].is_error, None);
    let expected = [
        ("tool_exit", "tool_exit_not_recorded"),
        ("tool_error", "tool_error_not_recorded"),
    ];
    for (field, reason) in expected {
        let entry = coverage(&publication, field).unwrap_or_else(|| panic!("{field}"));
        assert_ne!(entry.state, "complete", "{field}: {entry:?}");
        assert!(
            entry.reasons.iter().any(|r| r == reason),
            "{field} keeps the not-read verdict: {entry:?}"
        );
        assert!(
            !entry
                .reasons
                .iter()
                .any(|r| r == "codex_tool_status_absent_at_source"),
            "exec_command renders exit status at the source, so its gaps are never source-absent: {entry:?}"
        );
        assert!(
            !is_source_absent_gap(entry.state.as_str(), &entry.reasons),
            "{field} must stay a strict-blocking not-read gap: {entry:?}"
        );
    }
}

/// Follow-up 1: `wait_agent` outputs NEVER render exit status in ANY
/// shape (census: 1,385 outputs, zero field/`Process exited with code`/
/// `Exit code:` renderings), so its status-less output keeps the
/// allowlisted source-absent verdict — strict `exit:`/`has:error`
/// evaluate a proven False instead of refusing.
#[test]
fn codex_facts_wait_agent_status_absent_marks_source_absent() {
    let publication = extract_session_facts(
        &codex_function_io_packet("wait_agent", "made-up agent finished"),
        "codex",
    );

    assert_eq!(publication.tools.len(), 1, "{:?}", publication.tools);
    for field in ["tool_exit", "tool_error"] {
        let entry = coverage(&publication, field).unwrap_or_else(|| panic!("{field}"));
        assert_ne!(entry.state, "complete", "{field}: {entry:?}");
        assert!(
            entry
                .reasons
                .iter()
                .any(|r| r == "codex_tool_status_absent_at_source"),
            "{field}: {entry:?}"
        );
        assert!(
            is_source_absent_gap(entry.state.as_str(), &entry.reasons),
            "{field} must classify as source-absent: {entry:?}"
        );
    }
}

/// Follow-up 1: the rendered `Process exited with code 0` trailer is a
/// recorded exit verdict — the facts carry exit_code 0 / is_error false
/// and the exit/error scopes go complete, so strict `exit:0` can answer
/// True and `has:error` False for the session.
#[test]
fn codex_facts_exec_command_rendered_trailer_records_exit() {
    let publication = extract_session_facts(
        &codex_function_io_packet(
            "exec_command",
            "made-up checks passed\nProcess exited with code 0\n",
        ),
        "codex",
    );

    assert_eq!(publication.tools.len(), 1, "{:?}", publication.tools);
    assert_eq!(publication.tools[0].exit_code, Some(0));
    assert_eq!(publication.tools[0].is_error, Some(false));
    for field in ["tool_exit", "tool_error"] {
        let entry = coverage(&publication, field).unwrap_or_else(|| panic!("{field}"));
        assert_eq!(entry.state, "complete", "{field}: {entry:?}");
    }
}

/// Follow-up 1: a nonzero rendered trailer is a recorded error verdict —
/// exit_code 1, is_error true, both scopes complete.
#[test]
fn codex_facts_exec_command_rendered_trailer_nonzero_is_error() {
    let publication = extract_session_facts(
        &codex_function_io_packet(
            "exec_command",
            "made-up checks failed\nProcess exited with code 1\n",
        ),
        "codex",
    );

    assert_eq!(publication.tools.len(), 1, "{:?}", publication.tools);
    assert_eq!(publication.tools[0].exit_code, Some(1));
    assert_eq!(publication.tools[0].is_error, Some(true));
    for field in ["tool_exit", "tool_error"] {
        let entry = coverage(&publication, field).unwrap_or_else(|| panic!("{field}"));
        assert_eq!(entry.state, "complete", "{field}: {entry:?}");
    }
}

/// Follow-up 1: a command may echo the trailer line in its own stdout
/// before codex appends the real one, so the LAST rendered line is the
/// verdict (corpus probe: 20 of 9,785 trailer-bearing exec_command
/// outputs carry more than one match; the last is the trailer).
#[test]
fn codex_facts_exec_command_trailer_last_match_wins() {
    let publication = extract_session_facts(
        &codex_function_io_packet(
            "exec_command",
            "made-up echo: Process exited with code 7\n\
             made-up real trailer follows\nProcess exited with code 0\n",
        ),
        "codex",
    );

    assert_eq!(publication.tools.len(), 1, "{:?}", publication.tools);
    assert_eq!(publication.tools[0].exit_code, Some(0));
    assert_eq!(publication.tools[0].is_error, Some(false));
}

/// Follow-up 1: `write_stdin` renders the same trailer (census: 633 of
/// 1,329 outputs), so it extracts exactly like exec_command.
#[test]
fn codex_facts_write_stdin_rendered_trailer_records_exit() {
    let publication = extract_session_facts(
        &codex_function_io_packet(
            "write_stdin",
            "made-up stdin sent\nProcess exited with code 2\n",
        ),
        "codex",
    );

    assert_eq!(publication.tools.len(), 1, "{:?}", publication.tools);
    assert_eq!(publication.tools[0].exit_code, Some(2));
    assert_eq!(publication.tools[0].is_error, Some(true));
}

/// Follow-up 1: a name the census has NOT proven (never observed, or
/// observed WITH a rendering) never gets the source-absent swap — its
/// status-less outputs keep the not-read verdict and block strict.
#[test]
fn codex_facts_uncensused_name_status_absence_stays_not_read() {
    let publication = extract_session_facts(
        &codex_function_io_packet("mcp__future__probe", "made-up probe result"),
        "codex",
    );

    let expected = [
        ("tool_exit", "tool_exit_not_recorded"),
        ("tool_error", "tool_error_not_recorded"),
    ];
    for (field, reason) in expected {
        let entry = coverage(&publication, field).unwrap_or_else(|| panic!("{field}"));
        assert!(
            entry.reasons.iter().any(|r| r == reason),
            "{field} keeps the not-read verdict: {entry:?}"
        );
        assert!(
            !entry
                .reasons
                .iter()
                .any(|r| r == "codex_tool_status_absent_at_source"),
            "an uncensused name has no source-absent proof: {entry:?}"
        );
    }
}

/// §5.5a boundary: `apply_patch` SOMETIMES carries exit status at the
/// source (corpus proof: 611 of 734 outputs record `exit_code`), so its
/// status-less outputs keep the honest not-read `tool_exit_not_recorded`
/// — never the source-absent swap. Same for any tool name the corpus
/// proof has not covered.
#[test]
fn codex_facts_apply_patch_status_absence_stays_not_read() {
    let publication = extract_session_facts(
        &packet(
            "codex",
            json!({"source": "rollout"}),
            vec![
                msg(
                    0,
                    "user",
                    "apply the change",
                    json!({"type": "event_msg",
                           "payload": {"type": "user_message", "message": "apply the change"}}),
                ),
                msg(
                    1,
                    "assistant",
                    "[Tool: apply_patch]",
                    json!({"type": "response_item",
                           "payload": {"type": "custom_tool_call", "call_id": "call_patch",
                                       "name": "apply_patch",
                                       "input": "made-up patch body", "id": "resp-1"}}),
                ),
                msg(
                    2,
                    "tool",
                    "made-up patch output",
                    json!({"type": "response_item",
                           "payload": {"type": "custom_tool_call_output", "call_id": "call_patch",
                                       "output": "made-up patch output", "id": "resp-2"}}),
                ),
            ],
        ),
        "codex",
    );

    for field in ["tool_exit", "tool_error"] {
        let entry = coverage(&publication, field).unwrap_or_else(|| panic!("{field}"));
        assert!(
            entry
                .reasons
                .iter()
                .any(|r| r == "tool_exit_not_recorded" || r == "tool_error_not_recorded"),
            "a sometimes-status tool keeps the not-read verdict: {entry:?}"
        );
        assert!(
            !entry
                .reasons
                .iter()
                .any(|r| r == "codex_tool_status_absent_at_source"),
            "the swap is proven per tool type, never blanket: {entry:?}"
        );
        assert!(
            !is_source_absent_gap(entry.state.as_str(), &entry.reasons),
            "{field} keeps blocking strict search: {entry:?}"
        );
    }
}

/// The cass-side half of FAD F13 (branch cass-last-eight): a
/// `function_call_output` whose captured output is an image-only part list
/// carries no text, but the record still links to its call — `recorded_text`
/// treats image parts as known non-text, so the result records with empty
/// text, the call PAIRS, and no missing-result mark degrades the text
/// inventory. Without the F13 emission these calls arrive unpaired
/// (`tool_result_missing`); with it, the session's text verdicts stay
/// complete (cid 2629's shape).
#[test]
fn codex_image_only_tool_output_pairs_without_text_marks() {
    let p = packet(
        "codex",
        json!({"source": "rollout"}),
        vec![
            msg(
                0,
                "user",
                "inspect the made-up screenshot",
                json!({"type": "event_msg",
                       "payload": {"type": "user_message",
                                   "message": "inspect the made-up screenshot"}}),
            ),
            msg(
                1,
                "assistant",
                "[Tool: view_image]",
                json!({"type": "response_item",
                       "payload": {"type": "function_call", "call_id": "call_img",
                                   "name": "view_image",
                                   "arguments": "{\"path\": \"/made-up.png\"}",
                                   "id": "resp-1"}}),
            ),
            msg(
                2,
                "tool",
                "",
                json!({"type": "response_item",
                       "payload": {"type": "function_call_output", "call_id": "call_img",
                                   "id": "resp-2",
                                   "output": [{"type": "image_url",
                                               "image_url": {"url": "data:image/png;base64,MADEUP"}}]}}),
            ),
        ],
    );
    let publication = extract_session_facts(&p, "codex");

    for field in ["tools", "text_inventory"] {
        let entry = coverage(&publication, field).unwrap_or_else(|| panic!("{field}"));
        assert_eq!(entry.state, "complete", "{field}: {entry:?}");
        assert!(
            !entry.reasons.iter().any(|r| r == "tool_result_missing"),
            "the image-only output paired its call: {entry:?}"
        );
        assert!(
            !entry
                .reasons
                .iter()
                .any(|r| r == "tool_output_not_recorded"),
            "image parts are known non-text, never a malformed output: {entry:?}"
        );
    }
    let facts = publication
        .tools
        .iter()
        .find(|fact| fact.raw_call_id == "call_img")
        .expect("the call pairs with the image-only result");
    assert!(facts.has_result, "tool fact: {facts:?}");
}

// ---------------------------------------------------------------------------
// Claude known non-block records. FAD lifts queued_command attachment
// prompts into user message content (cass GH #500), so their text is never
// missing; compacted `{"cass":{…}}` extras already carry their partial
// verdict through mark_compacted. Neither is an unknown shape.
// ---------------------------------------------------------------------------

fn claude_queued_command_packet() -> ConversationPacket {
    // Verbatim FAD shape: the raw attachment record plus the cass provenance
    // `queued_command_message` inserts; the prompt is the message content.
    let attachment = json!({
        "type": "attachment", "uuid": "q1", "sessionId": "sess-3",
        "timestamp": "2026-09-24T10:00:12.000Z",
        "attachment": {
            "type": "queued_command", "prompt": "also check the walrus path",
            "source_uuid": "src1", "commandMode": "prompt",
            "origin": {"kind": "human"}
        },
        "cass": {"queued_command": {"command_mode": "prompt",
                                    "authorship": "human", "source_uuid": "src1"}}
    });
    let reply = json!({
        "type": "assistant", "uuid": "a1", "sessionId": "sess-3",
        "message": {"id": "m1", "role": "assistant", "model": "claude-opus-5",
                    "content": [{"type": "text", "text": "checked the walrus path"}]}
    });
    packet(
        "claude_code",
        json!({"source": "claude_code"}),
        vec![
            msg(0, "user", "also check the walrus path", attachment),
            msg(1, "assistant", "checked the walrus path", reply),
        ],
    )
}

#[test]
fn claude_queued_command_attachment_is_known_non_block() {
    let publication = extract_session_facts(&claude_queued_command_packet(), "claude_code");

    // The prompt text lives in the message content, so no scope may report
    // an unknown shape for the attachment record.
    for entry in &publication.coverage {
        assert!(
            !entry.reasons.iter().any(|r| r == "claude_shape_unknown"),
            "{} must not be shape-unknown: {:?}",
            entry.field,
            entry.reasons
        );
    }
    let text = coverage(&publication, "text_inventory").expect("text_inventory");
    assert_eq!(text.state, "complete", "text_inventory: {text:?}");
    let blocks = coverage(&publication, "block_inventory").expect("block_inventory");
    assert_eq!(blocks.state, "complete", "block_inventory: {blocks:?}");

    // The queued command is a real user turn, not a dropped record.
    assert_eq!(
        publication.first_prompt.as_deref(),
        Some("also check the walrus path")
    );
    assert_eq!(publication.turn_count, Some(1));
}

fn claude_compacted_extra_packet() -> ConversationPacket {
    packet(
        "claude_code",
        json!({"source": "claude_code"}),
        vec![msg(
            0,
            "user",
            "the recorded structure was compacted away",
            // Large-session compaction reduces extra to the `{"cass":{…}}`
            // skeleton; the flattened text stays in the message content.
            json!({"cass": {"model": "claude-opus-5"}}),
        )],
    )
}

#[test]
fn claude_compacted_extra_stays_partial_not_unknown() {
    let publication = extract_session_facts(&claude_compacted_extra_packet(), "claude_code");

    // mark_compacted already recorded the partial verdict on every core
    // scope; the skeleton shape must not raise it to unavailable.
    for field in ["text_inventory", "block_inventory", "chat", "tools"] {
        let entry = coverage(&publication, field).expect(field);
        assert_eq!(entry.state, "partial", "{field}: {entry:?}");
        assert!(
            entry.reasons.iter().any(|r| r == "extra_compacted"),
            "{field} reasons: {:?}",
            entry.reasons
        );
        assert!(
            !entry.reasons.iter().any(|r| r == "claude_shape_unknown"),
            "{field} must not be shape-unknown: {:?}",
            entry.reasons
        );
    }
}

// ---------------------------------------------------------------------------
// Claude Desktop sidecar sessions, empty-`{}` compaction products and
// audit-log replay pairs — the residual shapes of the 2026-11-08
// residual-shapes pass. Fixtures replicate the pinned FAD connector's
// output shapes with made-up text (the real archive is read-only and never
// copied here).
// ---------------------------------------------------------------------------

/// The FAD Claude Desktop sidecar envelope (`claude-code-sessions` /
/// `local-agent-mode-sessions` metadata stubs): ONE system message whose
/// content is the metadata lines, extra = the `cass` sidecar provenance plus
/// the whole raw metadata object. The conversation body is explicitly culled
/// at the source (`body_available: false`); the user-typed first prompt
/// rides unlifted in `raw.initialMessage`.
fn claude_desktop_sidecar_packet_with_slug(slug: &str) -> ConversationPacket {
    let content = [
        "Claude Code Desktop session metadata",
        "Title: made-up sidecar title",
        "Workspace: /made/up/workspace",
        "Model: claude-made-up",
        "Permission mode: default",
        "CLI session id: sidecar-cli-made-up",
        "Conversation body unavailable in this Desktop sidecar; Claude Code may have culled the CLI JSONL body.",
    ]
    .join("\n");
    packet(
        slug,
        json!({"source": "claude_code"}),
        vec![msg(
            0,
            "system",
            &content,
            json!({
                "cass": {
                    "source": "claude_code_desktop_sidecar",
                    "body_available": false,
                    "body_cull_note": "Claude Code may auto-cull CLI JSONL bodies while Desktop sidecars retain title/workspace metadata."
                },
                "raw": {
                    "title": "made-up sidecar title",
                    "cwd": "/made/up/workspace",
                    "model": "claude-made-up",
                    "cliSessionId": "sidecar-cli-made-up",
                    "initialMessage": "made-up sidecar first prompt"
                }
            }),
        )],
    )
}

fn claude_desktop_sidecar_packet() -> ConversationPacket {
    claude_desktop_sidecar_packet_with_slug("claude_code")
}

#[test]
fn claude_desktop_sidecar_envelope_is_a_known_shape() {
    let publication = extract_session_facts(&claude_desktop_sidecar_packet(), "claude_code");

    // The envelope is known: no scope may claim an unknown shape.
    for entry in &publication.coverage {
        assert!(
            !entry.reasons.iter().any(|r| r == "claude_shape_unknown"),
            "{} must not be shape-unknown: {:?}",
            entry.field,
            entry.reasons
        );
    }
    // The culled conversation body never existed in any local record — the
    // app's own `body_available: false` marker proves it — so the inventory
    // gap is source-absent, never a not-read gap.
    for field in ["block_inventory", "text_inventory"] {
        let entry = coverage(&publication, field).expect(field);
        assert_eq!(entry.state, "unavailable", "{field}: {entry:?}");
        assert_eq!(
            entry.reasons,
            vec!["claude_sidecar_body_culled".to_string()],
            "{field}: {entry:?}"
        );
        assert!(
            is_source_absent_gap(&entry.state, &entry.reasons),
            "{field} must be a source-absent gap: {entry:?}"
        );
    }
    // The sidecar's own text (the metadata lines plus the initialMessage
    // region) is the session's chat — fully present and indexed.
    let chat = coverage(&publication, "chat").expect("chat");
    assert_eq!(chat.state, "complete", "chat: {chat:?}");
    // No tool records exist in the sidecar; nothing may claim a tool gap.
    let tools = coverage(&publication, "tools").expect("tools");
    assert_eq!(tools.state, "complete", "tools: {tools:?}");
}

#[test]
fn claude_sidecar_cull_verdict_requires_the_explicit_marker() {
    // Same envelope shape with `body_available: true` (or absent): without
    // the app's explicit cull marker the extractor may not claim the body
    // is source-absent — the conservative unknown-shape verdict survives.
    for body_available in [json!(true), Value::Null] {
        let extra = json!({
            "cass": {"source": "claude_code_desktop_sidecar",
                     "body_available": body_available},
            "raw": {"title": "made-up title", "initialMessage": "made-up prompt"}
        });
        let p = packet(
            "claude_code",
            json!({"source": "claude_code"}),
            vec![msg(
                0,
                "system",
                "Claude Code Desktop session metadata\nTitle: made-up title",
                extra,
            )],
        );
        let publication = extract_session_facts(&p, "claude_code");
        let entry = coverage(&publication, "text_inventory").expect("text_inventory");
        assert_eq!(entry.state, "unavailable", "{entry:?}");
        assert!(
            entry.reasons.iter().any(|r| r == "claude_shape_unknown"),
            "no cull marker, no cull verdict: {entry:?}"
        );
        assert!(!is_source_absent_gap(&entry.state, &entry.reasons));
    }
}

#[test]
fn claude_empty_extra_object_is_the_compaction_product() {
    // FAD's former `compact_message_extra` returned `{}` for records with
    // no model/message_id/request_id/token_usage/tool_call_count — the plain
    // user/text turns of a >=32 MiB session; their text stays in `content`.
    // The layer is gone (2026-11-08) but archives indexed before it carry
    // the product, and the empty object IS that compaction product: the same
    // partial `extra_compacted` verdict codex gives it, never an unknown
    // shape.
    let publication = extract_session_facts(
        &packet(
            "claude_code",
            json!({"source": "claude_code"}),
            vec![
                msg(0, "user", "made-up compacted user turn", json!({})),
                msg(
                    1,
                    "assistant",
                    "made-up compacted reply",
                    json!({"cass": {"model": "claude-made-up"}}),
                ),
            ],
        ),
        "claude_code",
    );
    for entry in &publication.coverage {
        assert!(
            !entry.reasons.iter().any(|r| r == "claude_shape_unknown"),
            "{} must not be shape-unknown: {:?}",
            entry.field,
            entry.reasons
        );
    }
    for field in ["text_inventory", "block_inventory", "chat"] {
        let entry = coverage(&publication, field).expect(field);
        assert_eq!(entry.state, "partial", "{field}: {entry:?}");
        assert!(
            entry.reasons.iter().any(|r| r == "extra_compacted"),
            "{field} reasons: {:?}",
            entry.reasons
        );
    }
}

/// One Claude Desktop `audit.jsonl` replay pair: the live record and its
/// `isReplay: true` re-emission under the same uuid, differing exactly in
/// the transport/audit envelope keys (`client_platform`, `origin`,
/// `session_id`, `timestamp`, `_audit_hmac`, `_audit_timestamp`).
fn claude_audit_replay_packet(live_text: &str, replay_text: &str) -> ConversationPacket {
    let live = json!({
        "type": "user", "uuid": "u-replay", "session_id": "sess-made-up-1",
        "timestamp": "2026-11-01T10:00:00.000Z", "client_platform": "darwinCLI",
        "message": {"role": "user", "content": [{"type": "text", "text": live_text}]}
    });
    let replay = json!({
        "type": "user", "uuid": "u-replay", "session_id": "sess-made-up-2",
        "timestamp": "2026-11-01T11:00:00.000Z", "isReplay": true,
        "origin": {"kind": "human"},
        "_audit_hmac": "made-up-hmac", "_audit_timestamp": "2026-11-01T11:00:01.000Z",
        "message": {"role": "user", "content": [{"type": "text", "text": replay_text}]}
    });
    packet(
        "claude_code",
        json!({"source": "claude_code"}),
        vec![
            msg(0, "user", live_text, live),
            msg(1, "user", replay_text, replay),
        ],
    )
}

#[test]
fn claude_audit_replay_pair_with_identical_content_dedups() {
    // The Desktop audit log re-emits a live record under the same uuid with
    // an explicit `isReplay: true` marker and fresh audit/transport
    // bookkeeping. Identical recorded content makes the pair a transport
    // copy, not a conflict: the live record survives, the text counts once
    // and no scope claims conflicting evidence.
    let p = claude_audit_replay_packet("made-up audit live prompt", "made-up audit live prompt");
    let publication = extract_session_facts(&p, "claude_code");
    for entry in &publication.coverage {
        assert!(
            !entry.reasons.iter().any(|r| r == "conflicting_event"),
            "{} must not be conflicting: {:?}",
            entry.field,
            entry.reasons
        );
    }
    let text = coverage(&publication, "text_inventory").expect("text_inventory");
    assert_eq!(text.state, "complete", "{text:?}");
    // The deduped session keeps exactly the live prompt as its first prompt.
    assert_eq!(
        publication.first_prompt.as_deref(),
        Some("made-up audit live prompt")
    );
}

#[test]
fn claude_rewritten_replay_keeps_text_verdicts_and_records_the_conflict() {
    // A replay that REWRITES the record (the real audit shape: a short live
    // first user message and a fuller replayed copy under the same uuid) is
    // still a conflict — but BOTH texts are local packet messages and the
    // regions lane indexes every packet message, so no session text is
    // missing. The live record survives the facts lane, the conflict lands
    // on a dedicated `replay_conflict` scope (no strict gate consults it),
    // and the core text verdicts stay complete.
    let p = claude_audit_replay_packet(
        "made-up short prompt",
        "made-up short prompt with made-up appended context",
    );
    let publication = extract_session_facts(&p, "claude_code");
    for entry in &publication.coverage {
        assert!(
            !entry.reasons.iter().any(|r| r == "conflicting_event"),
            "{} must not be conflicting: {:?}",
            entry.field,
            entry.reasons
        );
    }
    for field in ["chat", "block_inventory", "text_inventory"] {
        let entry = coverage(&publication, field).expect(field);
        assert_eq!(entry.state, "complete", "{field}: {entry:?}");
    }
    let conflict = coverage(&publication, "replay_conflict").expect("replay_conflict scope");
    assert_eq!(conflict.state, "partial", "{conflict:?}");
    assert!(
        conflict
            .reasons
            .iter()
            .any(|r| r == "claude_rewritten_replay"),
        "the rewritten replay records its conflict: {conflict:?}"
    );
    // The deduped session keeps the LIVE prompt as its first prompt.
    assert_eq!(
        publication.first_prompt.as_deref(),
        Some("made-up short prompt")
    );
    // Both versions stay region-indexed: the regions lane iterates every
    // packet message (no uuid dedup), so each replay version keeps its own
    // chat region and stays searchable.
    let structure = project_session_structure(&p, &publication);
    let regions = derive_message_regions(1, &p, &structure);
    for idx in [0, 1] {
        let region = regions
            .iter()
            .find(|r| r.region_key == format!("m{idx}:chat"))
            .unwrap_or_else(|| panic!("both replay versions must index: {regions:?}"));
        assert_eq!(
            region.scope, "chat",
            "user text indexes as chat: {region:?}"
        );
        assert_eq!(
            region.message_idx,
            Some(idx),
            "the region anchors its own packet message: {region:?}"
        );
    }
}

#[test]
fn claude_unmarked_uuid_conflict_stays_conflicting() {
    // Without the explicit `isReplay` marker, two different-content records
    // under one uuid are unexplained conflicting evidence: the text
    // verdicts stay unavailable and conflicting — the rewritten-replay arm
    // above is keyed on the marker, never on content similarity, so an
    // unmarked pair (true corruption) fails closed.
    let first = json!({
        "type": "user", "uuid": "u-plain", "session_id": "sess-made-up-3",
        "message": {"role": "user", "content": [{"type": "text", "text": "made-up plain one"}]}
    });
    let second = json!({
        "type": "user", "uuid": "u-plain", "session_id": "sess-made-up-3",
        "message": {"role": "user", "content": [{"type": "text", "text": "made-up plain two"}]}
    });
    let p = packet(
        "claude_code",
        json!({"source": "claude_code"}),
        vec![
            msg(0, "user", "made-up plain one", first),
            msg(1, "user", "made-up plain two", second),
        ],
    );
    let publication = extract_session_facts(&p, "claude_code");
    for field in ["chat", "block_inventory", "text_inventory"] {
        let entry = coverage(&publication, field).expect(field);
        assert_eq!(entry.state, "unavailable", "{field}: {entry:?}");
        assert!(
            entry.reasons.iter().any(|r| r == "conflicting_event"),
            "{field} reasons: {:?}",
            entry.reasons
        );
    }
    assert!(
        coverage(&publication, "replay_conflict").is_none(),
        "no replay marker means no replay_conflict scope: {:?}",
        publication.coverage
    );
}

#[test]
fn claude_compacted_invocation_arguments_reach_tools_regions() {
    // Compacted claude extras (`{"cass":{…}}` skeleton): the raw tool_use
    // blocks are gone, so `cass.invocations` (the post-compaction merge) is
    // the only surviving record of the call arguments — they must index as
    // tools regions.
    let p = packet(
        "claude_code",
        json!({"source": "claude_code"}),
        vec![
            msg(
                0,
                "user",
                "made-up compacted sweep request",
                json!({"type": "user", "uuid": "u1", "message": {"role": "user", "content": [
                    {"type": "text", "text": "made-up compacted sweep request"}]}}),
            ),
            msg(
                1,
                "agent",
                "[Tool: Bash]",
                json!({"cass": {"invocations": [
                    {"kind": "tool", "name": "Bash", "call_id": "toolu_made_up_9",
                     "arguments": {"command": "made-up-compacted-sweep --all"}}]}}),
            ),
        ],
    );
    let facts = extract_session_facts(&p, "claude_code");
    let structure = project_session_structure(&p, &facts);
    let regions = derive_message_regions(1, &p, &structure);
    let region = regions
        .iter()
        .find(|r| r.tool_name.as_deref() == Some("Bash"))
        .unwrap_or_else(|| panic!("Bash invocation region missing: {regions:?}"));
    assert_eq!(region.scope, "tools", "{region:?}");
    assert!(
        region
            .indexed_text
            .as_deref()
            .is_some_and(|text| text.contains("made-up-compacted-sweep")),
        "{region:?}"
    );
}

#[test]
fn codex_compacted_invocation_arguments_reach_tools_regions() {
    // The codex compaction envelope keeps call arguments only in
    // `cass.invocations`; they must index as tools regions.
    let p = packet(
        "codex",
        json!({"source": "rollout"}),
        vec![
            msg(
                0,
                "user",
                "run the made-up sweep",
                json!({"type": "event_msg",
                       "payload": {"type": "user_message", "message": "run the made-up sweep"}}),
            ),
            msg(
                1,
                "assistant",
                "[Tool: exec]",
                json!({"cass": {"invocations": [
                    {"kind": "tool", "name": "exec", "call_id": "call_made_up_1",
                     "arguments": "{\"command\": \"made-up-codex-sweep --flag\"}"}]}}),
            ),
        ],
    );
    let facts = extract_session_facts(&p, "codex");
    let structure = project_session_structure(&p, &facts);
    let regions = derive_message_regions(1, &p, &structure);
    let region = regions
        .iter()
        .find(|r| r.tool_name.as_deref() == Some("exec"))
        .unwrap_or_else(|| panic!("exec invocation region missing: {regions:?}"));
    assert_eq!(region.scope, "tools", "{region:?}");
    assert!(
        region
            .indexed_text
            .as_deref()
            .is_some_and(|text| text.contains("made-up-codex-sweep")),
        "{region:?}"
    );
}

#[test]
fn devin_invocation_arguments_reach_tools_regions() {
    // FAD's devin connector normalizes `tool_calls` away from the extras;
    // the canonical merge keeps them in `cass.invocations` — the only
    // record of the call arguments (the rendered content lines carry just
    // the tool name). They must index as tools regions for devin too.
    let p = packet(
        "devin",
        json!({"source": "sqlite", "session_id": "made-up-devin"}),
        vec![
            msg(
                0,
                "user",
                "Fix the made-up devin fixture.",
                json!({"message_id": "m1", "is_user_input": true}),
            ),
            msg(
                1,
                "assistant",
                "Reading it.\n[tool_call: read_file]",
                json!({"message_id": "m2", "thinking": "read first",
                       "cass": {"invocations": [
                           {"kind": "tool", "name": "read_file", "call_id": "tc_made_up_1",
                            "arguments": {"path": "/made/up/devin/target.rs"}}]}}),
            ),
        ],
    );
    let facts = extract_session_facts(&p, "devin");
    let structure = project_session_structure(&p, &facts);
    let regions = derive_message_regions(1, &p, &structure);
    let region = regions
        .iter()
        .find(|r| r.tool_name.as_deref() == Some("read_file"))
        .unwrap_or_else(|| panic!("read_file invocation region missing: {regions:?}"));
    assert_eq!(region.scope, "tools", "{region:?}");
    assert!(
        region
            .indexed_text
            .as_deref()
            .is_some_and(|text| text.contains("/made/up/devin/target.rs")),
        "{region:?}"
    );
}

#[test]
fn devin_duplicate_text_tool_results_pair_through_archive_replay() -> Result<()> {
    // Devin's sparse tool rows carry the call identity ONLY as a top-level
    // `tool_call_id`, and one turn's rows share `created_at`
    // (second-granularity node timestamps) — so repeated identical reads in
    // one turn differ only by that id. The persist replay-dedupe must read
    // it, or the archive silently loses the 2nd..Nth duplicate-text results
    // and every replay from the archived rows marks their calls
    // `tool_result_missing` (62 devin sessions, 507 unpaired calls on the
    // owner archive; the ingest hook's pre-persist facts stay complete and
    // the two verdicts flap by convergence path forever).
    let db = db()?;
    let devin_agent_id = db.storage.ensure_agent(&Agent {
        id: None,
        slug: "devin".into(),
        name: "devin".into(),
        version: None,
        kind: AgentKind::Cli,
    })?;
    let turn_ts = 1_700_000_000_000i64;
    let devin_msg = |idx: i64, role: MessageRole, content: &str, extra: Value| Message {
        id: None,
        idx,
        role,
        author: None,
        created_at: Some(turn_ts),
        content: content.to_string(),
        extra_json: extra,
        snippets: Vec::new(),
    };
    let conv = canonical_conversation(
        "devin",
        "devin-dup-tool-results",
        json!({"source": "sqlite", "session_id": "made-up-devin-dup"}),
        vec![
            devin_msg(
                0,
                MessageRole::User,
                "check both configs",
                json!({"message_id": "m0", "is_user_input": true}),
            ),
            devin_msg(
                1,
                MessageRole::Agent,
                "[tool_call: read_file]",
                json!({"message_id": "m1", "cass": {"invocations": [
                    {"kind": "tool", "name": "read_file", "call_id": "tc_a",
                     "arguments": {"path": "/made/up/a.toml"}},
                    {"kind": "tool", "name": "read_file", "call_id": "tc_b",
                     "arguments": {"path": "/made/up/b.toml"}}]}}),
            ),
            devin_msg(
                2,
                MessageRole::Tool,
                "0 matches",
                json!({"message_id": "m2", "tool_call_id": "tc_a"}),
            ),
            devin_msg(
                3,
                MessageRole::Tool,
                "0 matches",
                json!({"message_id": "m3", "tool_call_id": "tc_b"}),
            ),
        ],
    );
    let conversation_id = db
        .storage
        .insert_conversation_tree(devin_agent_id, None, &conv)?
        .conversation_id;

    // The pre-persist packet (what the ingest hook extracts) pairs both
    // calls — this lane was never broken.
    let packet =
        ConversationPacket::from_canonical_replay(&conv, ConversationPacketProvenance::local());
    let live = extract_session_facts(&packet, "devin");
    for call_id in ["tc_a", "tc_b"] {
        let call = live
            .tools
            .iter()
            .find(|t| t.raw_call_id == call_id)
            .unwrap_or_else(|| panic!("{call_id} must pair pre-persist: {:?}", live.tools));
        assert!(call.has_result, "{call_id} has_result: {call:?}");
    }

    // The archived tree must carry the same evidence: the two
    // duplicate-text results are DISTINCT records with distinct ids.
    let mut archived = conv.clone();
    archived.messages = db.storage.fetch_messages(conversation_id)?;
    ensure!(
        archived.messages.len() == 4,
        "archive must keep all four rows, kept idx: {:?}",
        archived.messages.iter().map(|m| m.idx).collect::<Vec<_>>()
    );
    let replay =
        ConversationPacket::from_canonical_replay(&archived, ConversationPacketProvenance::local());
    let facts = extract_session_facts(&replay, "devin");
    for call_id in ["tc_a", "tc_b"] {
        let call = facts
            .tools
            .iter()
            .find(|t| t.raw_call_id == call_id)
            .unwrap_or_else(|| panic!("{call_id} must survive replay: {:?}", facts.tools));
        assert!(call.has_result, "{call_id} has_result: {call:?}");
    }
    for field in ["tools", "text_inventory"] {
        let entry = coverage(&facts, field).unwrap_or_else(|| panic!("{field} coverage"));
        assert_eq!(
            entry.state, "complete",
            "replayed {field} coverage must be complete: {entry:?}"
        );
    }
    Ok(())
}

#[test]
fn claude_raw_tool_blocks_are_not_double_indexed_from_invocations() {
    // A non-compacted claude record carries the raw `message.content`
    // tool_use blocks AND the merged `cass.invocations` copy. The
    // invocations lane must stay off there: the raw block already indexes
    // the arguments exactly once.
    let p = packet(
        "claude_code",
        json!({"source": "claude_code"}),
        vec![msg(
            0,
            "assistant",
            "[Tool: Bash]",
            json!({"type": "assistant", "uuid": "a1",
                   "message": {"role": "assistant", "content": [
                       {"type": "tool_use", "id": "toolu_raw_1", "name": "Bash",
                        "input": {"command": "made-up-raw-block-command"}}]},
                   "cass": {"invocations": [
                       {"kind": "tool", "name": "Bash", "call_id": "toolu_raw_1",
                        "arguments": {"command": "made-up-raw-block-command"}}]}}),
        )],
    );
    let facts = extract_session_facts(&p, "claude_code");
    let structure = project_session_structure(&p, &facts);
    let regions = derive_message_regions(1, &p, &structure);
    let hits = regions
        .iter()
        .filter(|r| {
            r.indexed_text
                .as_deref()
                .is_some_and(|text| text.contains("made-up-raw-block-command"))
        })
        .count();
    assert_eq!(hits, 1, "arguments must index exactly once: {regions:?}");
}

#[test]
fn claude_desktop_sidecar_initial_message_indexes_as_chat_region() {
    // The connector leaves the user-typed first prompt in
    // `raw.initialMessage`; it is real conversation text the sidecar
    // carries, so it must index as its own chat region.
    let p = claude_desktop_sidecar_packet();
    let facts = extract_session_facts(&p, "claude_code");
    let structure = project_session_structure(&p, &facts);
    let regions = derive_message_regions(1, &p, &structure);
    let region = regions
        .iter()
        .find(|r| r.region_key == "m0:initial_prompt")
        .unwrap_or_else(|| panic!("m0:initial_prompt missing: {regions:?}"));
    assert_eq!(region.scope, "chat", "{region:?}");
    assert!(
        region
            .indexed_text
            .as_deref()
            .is_some_and(|text| text.contains("made-up sidecar first prompt")),
        "{region:?}"
    );
    // The metadata content itself stays the m0:chat region.
    assert!(
        regions.iter().any(|r| r.region_key == "m0:chat"),
        "{regions:?}"
    );

    // The provider gate: the same envelope under a foreign slug must not
    // grow the region.
    let foreign = claude_desktop_sidecar_packet_with_slug("codex");
    let foreign_facts = extract_session_facts(&foreign, "codex");
    let foreign_structure = project_session_structure(&foreign, &foreign_facts);
    let foreign_regions = derive_message_regions(1, &foreign, &foreign_structure);
    assert!(
        !foreign_regions
            .iter()
            .any(|r| r.region_key == "m0:initial_prompt"),
        "foreign slug must not derive the sidecar region: {foreign_regions:?}"
    );
}

// ---------------------------------------------------------------------------
// Antigravity fixture: `agy_type` envelopes, `cass.invocations` calls,
// TOOL_OUTPUT/VIEW_FILE/RUN_COMMAND results, explicit exit codes only where
// recorded, unlinked outputs, thinking hints, unknown-kind events.
// ---------------------------------------------------------------------------

fn antigravity_packet() -> ConversationPacket {
    packet(
        "antigravity",
        json!({"source": "antigravity", "model": "Gemini 3.1 Pro (High)"}),
        vec![
            // FAD USER_INPUT: the connector emits no agy_type for user turns;
            // model detection is lifted to conversation metadata.
            msg(
                0,
                "user",
                "read data.txt then run the tests",
                json!({"settings_change": "set model to Gemini 3.1 Pro (High)"}),
            ),
            // PLANNER_RESPONSE: thinking plus normalized `cass.invocations`
            // calls (the F3 envelope the pinned connector emits).
            msg(
                1,
                "assistant",
                "[Tool: view_file]\n[Tool: run_command]",
                json!({
                    "thinking": "plan the read then the test run",
                    "cass": {"invocations": [
                        {"kind": "tool", "name": "view_file", "call_id": "call_view_1",
                         "arguments": {"TargetFile": "/data.txt"}},
                        {"kind": "tool", "name": "run_command", "call_id": "call_run_1",
                         "arguments": {"CommandLine": "cargo test"}}
                    ]}
                }),
            ),
            // Paired output with an explicit recorded exit code.
            msg(
                2,
                "tool",
                "3 passed",
                json!({"agy_type": "TOOL_OUTPUT", "call_id": "call_run_1",
                       "output": "3 passed", "exit_code": 0, "is_error": false}),
            ),
            // Paired output without status evidence: unknown, not zero.
            msg(
                3,
                "tool",
                "file body",
                json!({"agy_type": "VIEW_FILE", "call_id": "call_view_1",
                       "content": "file body"}),
            ),
            // Output with no recorded identifier: never positionally linked.
            msg(
                4,
                "tool",
                "lost output",
                json!({"agy_type": "RUN_COMMAND", "content": "lost output"}),
            ),
            // Explicit error record kind.
            msg(
                5,
                "system",
                "the run blew up",
                json!({"agy_type": "ERROR_MESSAGE", "content": "the run blew up"}),
            ),
            // Connector drift: a record outside the verified FAD output
            // contract (role `agent` with an unmapped extra key) keeps the
            // unknown-record arm. A bare `assistant` message with an empty
            // extra is a REAL planner shape (planner response with neither
            // thinking nor calls) and must not land here.
            msg(
                6,
                "assistant",
                "trailing text",
                json!({"unmapped_future_key": "made-up drift value"}),
            ),
        ],
    )
}

#[test]
fn antigravity_facts_agy_tools_exit_codes_and_coverage() {
    let publication = extract_session_facts(&antigravity_packet(), "antigravity");

    // Exact recorded call IDs: both planner calls recorded, run_command
    // paired with its exit-coded output; view_file paired with its output.
    let run = publication
        .tools
        .iter()
        .find(|t| t.call_id == "call_run_1")
        .expect("call_run_1");
    assert_eq!(run.raw_call_id, "call_run_1");
    assert_eq!(run.name, "run_command");
    assert!(run.has_result);
    assert_eq!(run.exit_code, Some(0));
    assert_eq!(run.is_error, Some(false));

    let view = publication
        .tools
        .iter()
        .find(|t| t.call_id == "call_view_1")
        .expect("call_view_1");
    assert_eq!(view.name, "view_file");
    assert!(view.has_result);
    // No status evidence recorded: NULL, never a fabricated success/zero.
    assert_eq!(view.exit_code, None);
    assert_eq!(view.is_error, None);
    assert_eq!(view.file_path.as_deref(), Some("/data.txt"));

    assert_eq!(publication.tools.len(), 2, "tools: {:?}", publication.tools);
    assert_eq!(publication.thinking_block_count, Some(1));
    assert_eq!(publication.tool_error_count, Some(0));
    assert_eq!(publication.tool_calls_with_exit_status, Some(1));
    assert_eq!(publication.file_fact_count, Some(1));

    assert_eq!(publication.turn_count, Some(1));
    assert_eq!(
        publication.first_prompt.as_deref(),
        Some("read data.txt then run the tests")
    );
    assert_eq!(publication.task_category.as_deref(), Some("testing"));
    assert_eq!(publication.model_set, vec!["Gemini 3.1 Pro (High)"]);

    // No relation evidence for antigravity.
    assert_eq!(publication.is_subagent, None);
    assert_eq!(publication.parent_external_id, None);
    assert_eq!(publication.compaction_count, None);

    // Coverage: the identity-less output record (§5.2) is a result-side
    // verdict gap only — the tool NAME inventory lives on the call side,
    // which this packet records completely. `tools` keeps ONLY the packet's
    // deliberate connector-drift record reason (asserted again below); the
    // identity reason narrows to the exit/error scopes where the unlinked
    // result leaves its verdicts unprovable.
    let tools = coverage(&publication, "tools").expect("tools coverage");
    assert_eq!(tools.state, "partial", "tools: {tools:?}");
    assert_eq!(
        tools.reasons,
        vec!["agy_record_unknown".to_string()],
        "the call side is fully collected; only the drift record remains: {tools:?}"
    );
    let exit = coverage(&publication, "tool_exit").expect("tool_exit");
    assert_ne!(exit.state, "complete", "exit: {exit:?}");
    assert!(
        exit.reasons
            .iter()
            .any(|r| r == "agy_tool_result_identity_missing"),
        "the identity reason moves to the exit/error verdict scopes: {exit:?}"
    );
    let error = coverage(&publication, "tool_error").expect("tool_error");
    assert!(
        error
            .reasons
            .iter()
            .any(|r| r == "agy_tool_result_identity_missing"),
        "the identity reason moves to the exit/error verdict scopes: {error:?}"
    );
    let relation = coverage(&publication, "parent_relation").expect("parent_relation");
    assert_eq!(relation.state, "unavailable");
    assert!(
        publication
            .coverage
            .iter()
            .any(|entry| entry.reasons.iter().any(|r| r == "agy_record_unknown")),
        "coverage: {:?}",
        publication.coverage
    );
}

// ---------------------------------------------------------------------------
// Antigravity REAL-shape fixture: the exact extra/role shapes the pinned FAD
// connector emits for live transcripts (verified message-by-message against
// 96,722 persisted antigravity messages, synthetic text only):
//   - USER_INPUT  -> role user,    extra ⊆ {settings_change, additional_metadata}
//   - PLANNER_RESPONSE -> role agent/assistant, extra ⊆ {cass, thinking},
//     with `cass.invocations[]` carrying {kind:"tool", name, call_id: null,
//     arguments} — call ids are NEVER recorded by the connector.
//   - MODEL steps (GENERIC …) -> role tool, bare `agy_type` envelope, no
//     call identity and no status (the raw `status` field is dropped).
//   - SYSTEM_MESSAGE/CHECKPOINT -> role system, `agy_type` envelope.
// ---------------------------------------------------------------------------

fn antigravity_real_shape_packet_with_slug(slug: &str) -> ConversationPacket {
    packet(
        slug,
        json!({"source": "antigravity", "model": "MadeUp Model"}),
        vec![
            msg(
                0,
                "user",
                "made-up user request text",
                json!({
                    "settings_change": "made-up settings change text",
                    "additional_metadata": "made-up additional metadata text"
                }),
            ),
            msg(
                1,
                "assistant",
                "made-up planner narration",
                json!({
                    "thinking": "made-up thinking text",
                    "cass": {"invocations": [
                        {"kind": "tool", "name": "view_file", "call_id": null,
                         "arguments": {"TargetFile": "/made/up/target.rs"}},
                        {"kind": "tool", "name": "run_command",
                         "arguments": {"CommandLine": "made-up-run --flag"}}
                    ]}
                }),
            ),
            msg(
                2,
                "tool",
                "made-up model step output",
                json!({"agy_type": "GENERIC"}),
            ),
            msg(
                3,
                "system",
                "made-up system message text",
                json!({"agy_type": "SYSTEM_MESSAGE"}),
            ),
            msg(
                4,
                "system",
                "made-up checkpoint state",
                json!({"agy_type": "CHECKPOINT", "agy_source": "made-up source"}),
            ),
            msg(
                5,
                "system",
                "made-up ephemeral notice text",
                json!({"agy_type": "EPHEMERAL_MESSAGE"}),
            ),
        ],
    )
}

fn antigravity_real_shape_packet() -> ConversationPacket {
    antigravity_real_shape_packet_with_slug("antigravity")
}

#[test]
fn antigravity_facts_pre_f10_packet_text_scopes_complete_status_unavailable() {
    // The pre-F10 connector shape (no `truncated_fields`/`status`/`error`/
    // `media` extras — the packet the v2 extractor was written against).
    // The blanket connector-drop mark is gone, so the text scopes certify
    // complete for a session with no truncation markers, and with no
    // lifecycle `status` in the packet the exit/error verdicts stay
    // unavailable-by-connector-drop (the pre-F10 branch of the status
    // gate).
    let publication = extract_session_facts(&antigravity_real_shape_packet(), "antigravity");

    // Every real FAD output shape classifies as known: no unknown-record
    // degradation anywhere.
    assert!(
        !publication
            .coverage
            .iter()
            .any(|entry| entry.reasons.iter().any(|r| r == "agy_record_unknown")),
        "coverage: {:?}",
        publication.coverage
    );

    // No truncation markers and no dropped-record signal in the packet:
    // the text scopes are complete — the v2 blanket mark
    // (`agy_connector_drops_source_text`) is retired.
    for field in ["chat", "thinking", "text_inventory", "files"] {
        let entry = coverage(&publication, field).unwrap_or_else(|| panic!("{field}"));
        assert_eq!(entry.state, "complete", "{field}: {entry:?}");
        assert!(entry.reasons.is_empty(), "{field}: {entry:?}");
    }

    // The canonical envelope loses raw record structure — block inventory
    // only. Its text IS the message content and lands in chat regions, so
    // text_inventory must not carry the envelope reason.
    let block = coverage(&publication, "block_inventory").expect("block_inventory");
    assert_eq!(block.state, "partial", "{block:?}");
    assert!(
        block.reasons.iter().any(|r| r == "agy_canonical_envelope"),
        "{block:?}"
    );
    let text_inventory = coverage(&publication, "text_inventory").expect("text_inventory");
    assert!(
        !text_inventory
            .reasons
            .iter()
            .any(|r| r == "agy_canonical_envelope"),
        "{text_inventory:?}"
    );

    // §5.2 (owner decision, 2026-11-10): planner calls whose invocations
    // carry a tool NAME but no call id get a stable cass-side synthetic id
    // (`agy-anon:{event}:{n}`) instead of being dropped — the corpus
    // census (10,103 archived antigravity calls) shows EVERY source call
    // is name-only, so the name inventory is provably complete once the
    // name-only calls are collected. Both invocations of event 1 collect
    // with distinct ids; the fabricated id is a projection key, so
    // `raw_call_id` stays empty (no source identity was manufactured).
    assert_eq!(publication.tools.len(), 2, "{:?}", publication.tools);
    let first = &publication.tools[0];
    assert_eq!(first.call_id, "agy-anon:1:0");
    assert_eq!(first.raw_call_id, "");
    assert_eq!(first.name, "view_file");
    assert!(!first.has_result);
    assert_eq!(first.file_path.as_deref(), Some("/made/up/target.rs"));
    let second = &publication.tools[1];
    assert_eq!(second.call_id, "agy-anon:1:1");
    assert_eq!(second.raw_call_id, "");
    assert_eq!(second.name, "run_command");
    assert!(!second.has_result);

    // The source records antigravity outputs as nameless top-level records
    // (the corpus probe found ZERO output list items with ids), so a
    // synthesized call's absent result is not a `tool_result_missing`
    // not-read gap — `tools` and the text inventory stay complete.
    let tools = coverage(&publication, "tools").expect("tools");
    assert_eq!(tools.state, "complete", "{tools:?}");
    assert!(tools.reasons.is_empty(), "{tools:?}");
    assert!(
        !publication
            .coverage
            .iter()
            .any(|entry| entry.reasons.iter().any(|r| r == "tool_result_missing")),
        "no synthesized call may fabricate a missing-result gap: {:?}",
        publication.coverage
    );

    // MODEL-step records without identity keep the result-side reason, but
    // narrowed to the exit/error verdict scopes (§5.2): the step's text
    // lands in chat regions and its NAME inventory rides the call side,
    // so nothing tool-name-shaped can hide in the identity gap.
    for field in ["tool_exit", "tool_error"] {
        let entry = coverage(&publication, field).unwrap_or_else(|| panic!("{field}"));
        assert!(
            entry
                .reasons
                .iter()
                .any(|r| r == "agy_tool_result_identity_missing"),
            "the MODEL-step identity reason narrows to {field}: {entry:?}"
        );
    }

    // Pre-F10 packet: the connector dropped the lifecycle `status`, so
    // exit/error evidence is unavailable — never silently complete, and
    // never the v3 `agy_status_unpaired` verdict (that one requires a
    // status the packet can actually see).
    for field in ["tool_exit", "tool_error"] {
        let entry = coverage(&publication, field).unwrap_or_else(|| panic!("{field}"));
        assert_eq!(entry.state, "unavailable", "{field}: {entry:?}");
        assert!(
            entry
                .reasons
                .iter()
                .any(|r| r == "agy_status_dropped_by_connector"),
            "{field}: {entry:?}"
        );
        assert!(
            !entry.reasons.iter().any(|r| r == "agy_status_unpaired"),
            "{field}: {entry:?}"
        );
    }

    // The format has no mcp surface at all (verified against the raw
    // transcripts): no mcp evidence can be missing, so mcp stays complete.
    let mcp = coverage(&publication, "mcp").expect("mcp");
    assert_eq!(mcp.state, "complete", "{mcp:?}");

    assert_eq!(publication.thinking_block_count, Some(1));
}

/// §5.2 mechanism pin: synthetic ids are stable, collision-free per event,
/// and never displace a REAL recorded id — synthesis runs only in the
/// no-identity branch of `record_call`, so a call whose invocation carries
/// a call id keeps it verbatim. The synthetic prefix `agy-anon:` is
/// reserved by cass; the corpus census found zero ids matching it and zero
/// antigravity output records carrying any id at all, so a synthetic id
/// can never false-pair with a real output.
#[test]
fn antigravity_facts_synthetic_call_ids_are_stable_and_never_displace_real_ids() {
    let publication = extract_session_facts(
        &packet(
            "antigravity",
            json!({"source": "antigravity"}),
            vec![
                // An invocation WITH a recorded call id: the real id wins,
                // no synthetic id is minted for it.
                msg(
                    0,
                    "assistant",
                    "made-up planner narration with one named call",
                    json!({"cass": {"invocations": [
                        {"kind": "tool", "name": "view_file", "call_id": "call_real",
                         "arguments": {"TargetFile": "/made/up/syn-real.rs"}}
                    ]}}),
                ),
                // Two IDENTICAL name-only invocations on one event: distinct
                // stable ids (the per-event counter), never merged by the
                // signature dedup (which is per-id), never colliding.
                msg(
                    1,
                    "assistant",
                    "made-up planner narration with twin calls",
                    json!({"cass": {"invocations": [
                        {"kind": "tool", "name": "run_command",
                         "arguments": {"CommandLine": "made-up syn --flag"}},
                        {"kind": "tool", "name": "run_command",
                         "arguments": {"CommandLine": "made-up syn --flag"}}
                    ]}}),
                ),
                // The real call's paired output: a REAL id with a result
                // record pairs normally — only the synthesized calls have
                // no result, and for them no missing-result mark may fire.
                msg(
                    2,
                    "tool",
                    "made-up file body",
                    json!({"agy_type": "TOOL_OUTPUT", "call_id": "call_real",
                           "output": "made-up file body"}),
                ),
            ],
        ),
        "antigravity",
    );

    let ids: Vec<(&str, &str, bool)> = publication
        .tools
        .iter()
        .map(|t| (t.call_id.as_str(), t.raw_call_id.as_str(), t.has_result))
        .collect();
    assert_eq!(
        ids,
        vec![
            ("agy-anon:1:0", "", false),
            ("agy-anon:1:1", "", false),
            ("call_real", "call_real", true),
        ],
        "tools: {:?}",
        publication.tools
    );

    // No synthesized call fabricates a result gap: no missing-result mark
    // lands anywhere (the source records antigravity outputs as nameless
    // top-level records — corpus-proven — so the absent result is not a
    // not-read gap), and the tool inventory certifies complete.
    assert!(
        !publication.coverage.iter().any(|entry| entry
            .reasons
            .iter()
            .any(|r| r == "tool_result_missing" || r == "tool_output_interrupted")),
        "coverage: {:?}",
        publication.coverage
    );
    for field in ["tools", "text_inventory", "files", "mcp"] {
        let entry = coverage(&publication, field).unwrap_or_else(|| panic!("{field}"));
        assert_eq!(entry.state, "complete", "{field}: {entry:?}");
        assert!(entry.reasons.is_empty(), "{field}: {entry:?}");
    }
}

#[test]
fn antigravity_facts_unknown_future_shape_stays_unknown() {
    // Connector drift: a record outside the verified FAD antigravity
    // contract (role `agent` with an unmapped extra key) must keep the
    // unknown-record degradation — the gate never silently absorbs new
    // shapes as known.
    let drift = packet(
        "antigravity",
        json!({"source": "antigravity"}),
        vec![
            msg(0, "user", "made-up request", json!({})),
            msg(
                1,
                "assistant",
                "made-up drift record",
                json!({"unmapped_future_key": "made-up value"}),
            ),
        ],
    );
    let publication = extract_session_facts(&drift, "antigravity");
    for field in ["chat", "tools", "text_inventory", "block_inventory"] {
        let entry = coverage(&publication, field).unwrap_or_else(|| panic!("{field}"));
        assert_eq!(entry.state, "partial", "{field}: {entry:?}");
        assert!(
            entry.reasons.iter().any(|r| r == "agy_record_unknown"),
            "{field}: {entry:?}"
        );
    }
}

#[test]
fn antigravity_facts_ephemeral_message_shape_is_known() {
    // The connector maps EPHEMERAL_MESSAGE records to role `system` with
    // `agy_type: "EPHEMERAL_MESSAGE"` and the record text as the message
    // content (verified against the pinned FAD source and the persisted
    // archive: 11 records across 5 sessions). The label must classify as a
    // known envelope — an unknown kind here would leave real sessions
    // degraded for no reason.
    let ephemeral = packet(
        "antigravity",
        json!({"source": "antigravity"}),
        vec![
            msg(0, "user", "made-up request", json!({})),
            msg(
                1,
                "system",
                "made-up ephemeral notice text",
                json!({"agy_type": "EPHEMERAL_MESSAGE"}),
            ),
        ],
    );
    let publication = extract_session_facts(&ephemeral, "antigravity");

    assert!(
        !publication
            .coverage
            .iter()
            .any(|entry| entry.reasons.iter().any(|r| r == "agy_record_unknown")),
        "coverage: {:?}",
        publication.coverage
    );
    let block = coverage(&publication, "block_inventory").expect("block_inventory");
    assert_eq!(block.state, "partial", "{block:?}");
    assert!(
        block.reasons.iter().any(|r| r == "agy_canonical_envelope"),
        "{block:?}"
    );
}

#[test]
fn antigravity_facts_zero_thinking_session_proves_thinking_complete() {
    // Verified against the raw transcripts: only PLANNER_RESPONSE records
    // ever carry `thinking`, the connector never drops that record type,
    // and no record has thinking truncated to empty/absent at the source.
    // So a packet with zero thinking blocks provably had zero thinking text
    // at the source, and `thinking` keeps the claude-style complete empty
    // inventory — the connector-contract mark must not over-mark it.
    let zero_thinking = packet(
        "antigravity",
        json!({"source": "antigravity", "model": "MadeUp Model"}),
        vec![
            msg(0, "user", "made-up user request text", json!({})),
            msg(
                1,
                "assistant",
                "made-up planner narration without thinking",
                json!({"cass": {"invocations": [
                    {"kind": "tool", "name": "view_file", "call_id": null,
                     "arguments": {"TargetFile": "/made/up/target.rs"}}
                ]}}),
            ),
            msg(
                2,
                "tool",
                "made-up model step output",
                json!({"agy_type": "GENERIC"}),
            ),
        ],
    );
    let publication = extract_session_facts(&zero_thinking, "antigravity");
    assert_eq!(publication.thinking_block_count, Some(0));

    let thinking = coverage(&publication, "thinking").expect("thinking coverage");
    assert_eq!(thinking.state, "complete", "{thinking:?}");
    assert!(thinking.reasons.is_empty(), "{thinking:?}");

    // No truncation markers anywhere in this packet: the whole text
    // inventory certifies complete — the blanket mark that kept chat/
    // text_inventory/files partial for every antigravity session is gone.
    for field in ["chat", "text_inventory", "files"] {
        let entry = coverage(&publication, field).unwrap_or_else(|| panic!("{field}"));
        assert_eq!(entry.state, "complete", "{field}: {entry:?}");
        assert!(entry.reasons.is_empty(), "{field}: {entry:?}");
    }

    // This pre-F10 packet has no lifecycle `status` in the extras, so the
    // exit/error scopes keep the connector-drop verdict.
    for field in ["tool_exit", "tool_error"] {
        let entry = coverage(&publication, field).unwrap_or_else(|| panic!("{field}"));
        assert_eq!(entry.state, "unavailable", "{field}: {entry:?}");
        assert!(
            entry
                .reasons
                .iter()
                .any(|r| r == "agy_status_dropped_by_connector"),
            "{field}: {entry:?}"
        );
    }
}

// ---------------------------------------------------------------------------
// Antigravity F10 shapes: the pinned FAD connector (rev 3851a3a) passes the
// source fields through into message extras — `truncated_fields` (the
// source-side truncation markers), `status` (the record lifecycle
// DONE/RUNNING/ERROR/INVALID), `error` (the failure text), `media`
// ({mime_type, uri} attachment refs) — and emits error-only ERROR_MESSAGE
// records (the `error` text as content) plus text-bearing
// CONVERSATION_HISTORY records. Synthetic text only; real key/type
// structure only.
// ---------------------------------------------------------------------------

/// A clean F10 session: every record carries its lifecycle `status`, no
/// truncation markers, no media — the dominant real-archive shape.
fn antigravity_f10_clean_packet() -> ConversationPacket {
    packet(
        "antigravity",
        json!({"source": "antigravity", "model": "MadeUp Model"}),
        vec![
            msg(
                0,
                "user",
                "made-up clean request text",
                json!({
                    "additional_metadata": "made-up local time note",
                    "status": "DONE"
                }),
            ),
            msg(
                1,
                "assistant",
                "made-up clean planner narration",
                json!({
                    "thinking": "made-up clean thinking text",
                    "cass": {"invocations": [
                        {"kind": "tool", "name": "view_file", "call_id": null,
                         "arguments": {"TargetFile": "/made/up/clean/target.rs"}}
                    ]},
                    "status": "DONE"
                }),
            ),
            msg(
                2,
                "tool",
                "made-up clean step output",
                json!({
                    "agy_type": "GENERIC", "status": "DONE"
                }),
            ),
        ],
    )
}

#[test]
fn antigravity_f10_clean_session_text_scopes_complete() {
    let publication = extract_session_facts(&antigravity_f10_clean_packet(), "antigravity");

    // The blanket connector-drop mark is retired: a session whose records
    // carry no truncation markers certifies its text scopes complete.
    assert!(
        !publication.coverage.iter().any(|entry| entry
            .reasons
            .iter()
            .any(|r| r == "agy_connector_drops_source_text")),
        "coverage: {:?}",
        publication.coverage
    );
    // The F10 passthrough keys are part of the connector's verified output
    // contract: every record classifies as a known shape, no drift.
    assert!(
        !publication
            .coverage
            .iter()
            .any(|entry| entry.reasons.iter().any(|r| r == "agy_record_unknown")),
        "coverage: {:?}",
        publication.coverage
    );
    for field in ["chat", "thinking", "text_inventory", "files", "mcp"] {
        let entry = coverage(&publication, field).unwrap_or_else(|| panic!("{field}"));
        assert_eq!(entry.state, "complete", "{field}: {entry:?}");
        assert!(entry.reasons.is_empty(), "{field}: {entry:?}");
    }

    // Tool scopes keep their honest marks: the connector records no call
    // ids (identity), and the F10 lifecycle `status` — now visible in the
    // packet — never pairs with the planner call it belongs to, so
    // per-call exit/error stays unprovable: partial, never silently
    // complete, and never the retired connector-drop verdict.
    for field in ["tool_exit", "tool_error"] {
        let entry = coverage(&publication, field).unwrap_or_else(|| panic!("{field}"));
        assert_eq!(entry.state, "partial", "{field}: {entry:?}");
        assert!(
            entry.reasons.iter().any(|r| r == "agy_status_unpaired"),
            "{field}: {entry:?}"
        );
        assert!(
            !entry
                .reasons
                .iter()
                .any(|r| r == "agy_status_dropped_by_connector"),
            "{field}: {entry:?}"
        );
    }
    // §5.2: the name-only planner call synthesizes `agy-anon:1:0`, so the
    // tool name inventory certifies complete; the identity reasons narrow
    // to the exit/error scopes, joining `agy_status_unpaired` there (the
    // F10 lifecycle `status` still never pairs with the planner call).
    let tools = coverage(&publication, "tools").expect("tools");
    assert_eq!(tools.state, "complete", "{tools:?}");
    assert!(tools.reasons.is_empty(), "{tools:?}");
    assert_eq!(publication.tools.len(), 1, "{:?}", publication.tools);
    assert_eq!(publication.tools[0].call_id, "agy-anon:1:0");
    assert_eq!(publication.tools[0].name, "view_file");
    assert_eq!(
        publication.tools[0].file_path.as_deref(),
        Some("/made/up/clean/target.rs")
    );
    for field in ["tool_exit", "tool_error"] {
        let entry = coverage(&publication, field).unwrap_or_else(|| panic!("{field}"));
        assert!(
            entry
                .reasons
                .iter()
                .any(|r| r == "agy_tool_result_identity_missing"),
            "the identity reason narrows to {field}: {entry:?}"
        );
    }

    // The canonical envelope still loses raw record structure — block
    // inventory only.
    let block = coverage(&publication, "block_inventory").expect("block_inventory");
    assert_eq!(block.state, "partial", "{block:?}");
    assert!(
        block.reasons.iter().any(|r| r == "agy_canonical_envelope"),
        "{block:?}"
    );
}

#[test]
fn antigravity_f10_truncated_fields_mark_scopes_source_absent() {
    // A session whose records carry the source-side truncation markers:
    // the app cut the named fields before persisting, so the cut text
    // never existed in any local record — the affected scopes are partial
    // with `agy_source_truncated` only, the source-absent reason the
    // strict-search allowlist names.
    let truncated = packet(
        "antigravity",
        json!({"source": "antigravity"}),
        vec![
            // USER_INPUT with the request body truncated at the source.
            msg(
                0,
                "user",
                "made-up shortened request",
                json!({
                    "status": "DONE",
                    "truncated_fields": ["content"]
                }),
            ),
            // PLANNER_RESPONSE with thinking and tool_calls truncated.
            msg(
                1,
                "assistant",
                "made-up planner narration",
                json!({
                    "thinking": "made-up partial thinking",
                    "cass": {"invocations": [
                        {"kind": "tool", "name": "view_file", "call_id": null,
                         "arguments": {"TargetFile": "/made/up/truncated-target.rs"}}
                    ]},
                    "status": "DONE",
                    "truncated_fields": ["thinking", "tool_calls"]
                }),
            ),
            msg(
                2,
                "tool",
                "made-up step output",
                json!({
                    "agy_type": "GENERIC", "status": "DONE"
                }),
            ),
        ],
    );
    let publication = extract_session_facts(&truncated, "antigravity");

    // Content truncation degrades chat + the text inventory, and nothing
    // else piles onto those scopes.
    let chat = coverage(&publication, "chat").expect("chat");
    assert_eq!(chat.state, "partial", "{chat:?}");
    assert_eq!(
        chat.reasons,
        vec!["agy_source_truncated".to_string()],
        "{chat:?}"
    );
    let thinking = coverage(&publication, "thinking").expect("thinking");
    assert_eq!(thinking.state, "partial", "{thinking:?}");
    assert_eq!(
        thinking.reasons,
        vec!["agy_source_truncated".to_string()],
        "{thinking:?}"
    );
    let text_inventory = coverage(&publication, "text_inventory").expect("text_inventory");
    assert_eq!(text_inventory.state, "partial", "{text_inventory:?}");
    assert!(
        text_inventory
            .reasons
            .iter()
            .all(|r| r == "agy_source_truncated"),
        "{text_inventory:?}"
    );

    // The marker reason is on the source-absent allowlist: pure marker
    // gaps do not block strict search (the bridge suite pins the
    // end-to-end annotation).
    assert!(is_source_absent_gap(chat.state.as_str(), &chat.reasons));
    assert!(is_source_absent_gap(
        text_inventory.state.as_str(),
        &text_inventory.reasons
    ));

    // tool_calls truncation marks the tools scope with the marker ONLY:
    // after §5.2 the surviving name-only invocation collects under a
    // synthetic id instead of stacking a not-read identity reason, so the
    // marker-only reason set is a pure SOURCE-ABSENT gap — the source app
    // provably cut the calls, strict search answers with the annotation.
    let tools = coverage(&publication, "tools").expect("tools");
    assert_eq!(tools.state, "partial", "{tools:?}");
    assert!(
        tools.reasons.iter().all(|r| r == "agy_source_truncated"),
        "{tools:?}"
    );
    assert!(is_source_absent_gap(tools.state.as_str(), &tools.reasons));

    // tool_calls truncation also cuts call arguments — file paths ride in
    // those arguments, so the files scope degrades with the same marker-
    // only reason (a pure source-absent gap).
    let files = coverage(&publication, "files").expect("files");
    assert_eq!(files.state, "partial", "{files:?}");
    assert_eq!(
        files.reasons,
        vec!["agy_source_truncated".to_string()],
        "{files:?}"
    );
}

#[test]
fn antigravity_f10_truncated_fields_unknown_media_and_malformed() {
    // An unrecognized marker field name is still a real source-side
    // truncation: some field was cut, and if it held text that text is
    // absent at the source — text_inventory only, conservatively.
    let unknown_field = packet(
        "antigravity",
        json!({"source": "antigravity"}),
        vec![msg(
            0,
            "user",
            "made-up request",
            json!({
                "status": "DONE",
                "truncated_fields": ["made_up_future_field"]
            }),
        )],
    );
    let publication = extract_session_facts(&unknown_field, "antigravity");
    let text_inventory = coverage(&publication, "text_inventory").expect("text_inventory");
    assert_eq!(text_inventory.state, "partial", "{text_inventory:?}");
    assert_eq!(
        text_inventory.reasons,
        vec!["agy_source_truncated".to_string()],
        "{text_inventory:?}"
    );
    let chat = coverage(&publication, "chat").expect("chat");
    assert_eq!(chat.state, "complete", "{chat:?}");

    // `media` carries no text: a media truncation marker marks nothing.
    let media_only = packet(
        "antigravity",
        json!({"source": "antigravity"}),
        vec![msg(
            0,
            "user",
            "made-up request",
            json!({
                "status": "DONE",
                "truncated_fields": ["media"]
            }),
        )],
    );
    let publication = extract_session_facts(&media_only, "antigravity");
    for field in ["chat", "text_inventory", "thinking", "files"] {
        let entry = coverage(&publication, field).unwrap_or_else(|| panic!("{field}"));
        assert_eq!(entry.state, "complete", "{field}: {entry:?}");
        assert!(entry.reasons.is_empty(), "{field}: {entry:?}");
    }

    // A marker that fails to parse is NOT provable source truncation: a
    // separate not-read reason, never the allowlisted one.
    let malformed = packet(
        "antigravity",
        json!({"source": "antigravity"}),
        vec![
            msg(
                0,
                "user",
                "made-up request",
                json!({
                    "status": "DONE",
                    "truncated_fields": "content"
                }),
            ),
            msg(
                1,
                "assistant",
                "made-up narration",
                json!({
                    "status": "DONE",
                    "truncated_fields": ["content", 7]
                }),
            ),
        ],
    );
    let publication = extract_session_facts(&malformed, "antigravity");
    let text_inventory = coverage(&publication, "text_inventory").expect("text_inventory");
    assert_eq!(text_inventory.state, "partial", "{text_inventory:?}");
    assert!(
        text_inventory
            .reasons
            .iter()
            .any(|r| r == "agy_truncated_fields_malformed"),
        "{text_inventory:?}"
    );
    assert!(
        !text_inventory
            .reasons
            .iter()
            .any(|r| r == "agy_source_truncated"),
        "{text_inventory:?}"
    );
    assert!(!is_source_absent_gap(
        text_inventory.state.as_str(),
        &["agy_truncated_fields_malformed".to_string()]
    ));
}

#[test]
fn antigravity_f10_error_only_and_history_text_reach_chat_regions() {
    // F10 emits error-only ERROR_MESSAGE records (the `error` text as the
    // message content) and text-bearing CONVERSATION_HISTORY records: both
    // are known shapes, and their content is indexed as chat-scope region
    // text instead of vanishing with the record.
    let p = packet(
        "antigravity",
        json!({"source": "antigravity"}),
        vec![
            msg(0, "user", "made-up request", json!({"status": "DONE"})),
            msg(
                1,
                "system",
                "made-up widget pipeline failure",
                json!({
                    "agy_type": "ERROR_MESSAGE", "agy_source": "SYSTEM",
                    "error": "made-up widget pipeline failure", "status": "DONE"
                }),
            ),
            msg(
                2,
                "system",
                "made-up folded history note",
                json!({
                    "agy_type": "CONVERSATION_HISTORY", "agy_source": "SYSTEM",
                    "status": "DONE"
                }),
            ),
        ],
    );
    let facts = extract_session_facts(&p, "antigravity");
    assert!(
        !facts
            .coverage
            .iter()
            .any(|entry| entry.reasons.iter().any(|r| r == "agy_record_unknown")),
        "coverage: {:?}",
        facts.coverage
    );
    // The two records carry text the packet can fully account for: no
    // text-scope mark at all.
    for field in ["chat", "text_inventory"] {
        let entry = coverage(&facts, field).unwrap_or_else(|| panic!("{field}"));
        assert_eq!(entry.state, "complete", "{field}: {entry:?}");
        assert!(entry.reasons.is_empty(), "{field}: {entry:?}");
    }

    // Region derivation: each record's content lands as a chat-scope
    // region bound to its message (the m{idx}:chat region's document IS
    // the message), so the error text and the history text are searchable
    // chat text.
    let structure = project_session_structure(&p, &facts);
    let regions = derive_message_regions(1, &p, &structure);
    for idx in [1, 2] {
        let region = regions
            .iter()
            .find(|r| r.region_key == format!("m{idx}:chat"))
            .unwrap_or_else(|| panic!("m{idx}:chat region missing: {regions:?}"));
        assert_eq!(region.scope, "chat", "{region:?}");
        assert_eq!(region.message_idx, Some(idx), "{region:?}");
    }

    // The error-only record carries the error text AS its content — the
    // chat region IS its index. No separate error region may double-index
    // the same text: the derivation emits an error region only when the
    // string differs from the content.
    assert!(
        !regions.iter().any(|r| r.region_key == "m1:error"),
        "error == content must not grow a second region: {regions:?}"
    );
}

#[test]
fn antigravity_f10_error_field_indexes_as_searchable_regions() {
    // The `error` passthrough on a record whose message content is NOT the
    // same text: the failure text is packet-visible AND local, so it
    // indexes as its own searchable region instead of keeping the retired
    // `agy_error_field_not_indexed` not-read gap. Scope follows where the
    // record's own text indexes for every provider: a tool-role MODEL
    // step is an executed step, so its failure text is tool error text —
    // tools scope with the recorded error flags, exactly like a
    // tool_result carrying `is_error`; a system ERROR_MESSAGE is message
    // text the connector itself emits as chat content for error-only
    // records, so its differing error text stays chat. Error-only
    // ERROR_MESSAGE records carry the text AS their content (the
    // previous test pins that they never double-index).
    let messages = || {
        vec![
            msg(0, "user", "made-up request", json!({"status": "DONE"})),
            msg(
                1,
                "tool",
                "made-up step narration content",
                json!({
                    "agy_type": "GENERIC", "status": "ERROR",
                    "error": "made-up gyrocopter failure detail"
                }),
            ),
            msg(
                2,
                "system",
                "made-up widget failure summary",
                json!({
                    "agy_type": "ERROR_MESSAGE", "agy_source": "SYSTEM",
                    "status": "ERROR",
                    "error": "made-up wobbledrive failure detail"
                }),
            ),
        ]
    };
    let p = packet("antigravity", json!({"source": "antigravity"}), messages());
    let publication = extract_session_facts(&p, "antigravity");
    assert!(
        !publication
            .coverage
            .iter()
            .any(|entry| entry.reasons.iter().any(|r| r == "agy_record_unknown")),
        "coverage: {:?}",
        publication.coverage
    );
    // The error text is indexed: no coverage entry keeps the retired
    // reason, and the text scopes certify complete — no not-read gap
    // from the error field.
    assert!(
        !publication.coverage.iter().any(|entry| entry
            .reasons
            .iter()
            .any(|r| r == "agy_error_field_not_indexed")),
        "the error-field mark is retired: {:?}",
        publication.coverage
    );
    for field in ["chat", "text_inventory"] {
        let entry = coverage(&publication, field).unwrap_or_else(|| panic!("{field}"));
        assert_eq!(entry.state, "complete", "{field}: {entry:?}");
        assert!(entry.reasons.is_empty(), "{field}: {entry:?}");
    }

    // Region derivation: each differing error string becomes its own
    // region — the tool-step failure text under the tools scope with the
    // recorded error flags, the system announcement's detail as chat.
    let structure = project_session_structure(&p, &publication);
    let regions = derive_message_regions(1, &p, &structure);
    let tool_error = regions
        .iter()
        .find(|r| r.region_key == "m1:error")
        .unwrap_or_else(|| panic!("m1:error region missing: {regions:?}"));
    assert_eq!(tool_error.scope, "tools", "{tool_error:?}");
    assert_eq!(tool_error.message_idx, Some(1), "{tool_error:?}");
    assert_eq!(tool_error.has_error, Some(true), "{tool_error:?}");
    assert_eq!(
        tool_error.error_type.as_deref(),
        Some("tool"),
        "{tool_error:?}"
    );
    assert!(
        tool_error
            .indexed_text
            .as_deref()
            .is_some_and(|text| text.contains("gyrocopter")),
        "{tool_error:?}"
    );
    let chat_error = regions
        .iter()
        .find(|r| r.region_key == "m2:error")
        .unwrap_or_else(|| panic!("m2:error region missing: {regions:?}"));
    assert_eq!(chat_error.scope, "chat", "{chat_error:?}");
    assert_eq!(chat_error.has_error, None, "{chat_error:?}");
    assert_eq!(chat_error.error_type, None, "{chat_error:?}");
    assert!(
        chat_error
            .indexed_text
            .as_deref()
            .is_some_and(|text| text.contains("wobbledrive")),
        "{chat_error:?}"
    );
    // A record without an error field grows no error region.
    assert!(
        !regions.iter().any(|r| r.region_key == "m0:error"),
        "no error field on the user record: {regions:?}"
    );

    // The provider gate: the same shapes under a foreign slug must not
    // grow error regions (the F10 passthrough contract is
    // antigravity's; other providers' `error` keys are not it).
    let foreign = packet("pi_agent", json!({"source": "antigravity"}), messages());
    let foreign_facts = extract_session_facts(&foreign, "pi_agent");
    let foreign_structure = project_session_structure(&foreign, &foreign_facts);
    let foreign_regions = derive_message_regions(1, &foreign, &foreign_structure);
    assert!(
        !foreign_regions
            .iter()
            .any(|r| r.region_key.ends_with(":error")),
        "foreign slug must not derive error regions: {foreign_regions:?}"
    );
}

#[test]
fn antigravity_f10_media_refs_stay_known_without_text_marks() {
    // `media` attachment references ({mime_type, uri}) ride on USER_INPUT
    // and MODEL-step records. Attachments carry no text: media must not
    // degrade any text scope, and the records must classify as known
    // shapes (the key is part of the F10 contract, not drift).
    let p = packet(
        "antigravity",
        json!({"source": "antigravity"}),
        vec![
            msg(
                0,
                "user",
                "made-up request with attachment",
                json!({
                    "status": "DONE",
                    "media": [
                        {"mime_type": "image/png", "uri": "file:///tmp/made-up-doodle.png"}
                    ]
                }),
            ),
            msg(
                1,
                "tool",
                "made-up step output",
                json!({
                    "agy_type": "GENERIC", "status": "DONE",
                    "media": [
                        {"mime_type": "image/png", "uri": "file:///tmp/made-up-render.png"}
                    ]
                }),
            ),
        ],
    );
    let publication = extract_session_facts(&p, "antigravity");
    assert!(
        !publication
            .coverage
            .iter()
            .any(|entry| entry.reasons.iter().any(|r| r == "agy_record_unknown")),
        "coverage: {:?}",
        publication.coverage
    );
    for field in ["chat", "thinking", "text_inventory", "files"] {
        let entry = coverage(&publication, field).unwrap_or_else(|| panic!("{field}"));
        assert_eq!(entry.state, "complete", "{field}: {entry:?}");
        assert!(entry.reasons.is_empty(), "{field}: {entry:?}");
    }
}

#[test]
fn antigravity_f10_status_done_records_success_for_paired_results() {
    // A raw-shape packet whose TOOL_KINDS record carries call identity
    // (the oracle-port arm the extractor keeps for raw extras; the pinned
    // connector itself never records call ids, so real packets stay
    // unpaired — the clean test above pins that verdict). Paired with its
    // planner call, the lifecycle status becomes recorded exit/error
    // evidence: DONE is the recorded success verdict — an explicit error
    // flag, never a fabricated exit code — so the error scope certifies
    // complete while the exit-code scope honestly reports nothing
    // recorded.
    let p = packet(
        "antigravity",
        json!({"source": "antigravity"}),
        vec![
            msg(0, "user", "made-up request", json!({"status": "DONE"})),
            msg(
                1,
                "assistant",
                "made-up narration",
                json!({
                    "cass": {"invocations": [
                        {"kind": "tool", "name": "view_file", "call_id": "call_made_up_1",
                         "arguments": {"TargetFile": "/made/up/status-target.rs"}}
                    ]},
                    "status": "DONE"
                }),
            ),
            msg(
                2,
                "tool",
                "made-up file body",
                json!({
                    "agy_type": "VIEW_FILE", "call_id": "call_made_up_1",
                    "content": "made-up file body", "status": "DONE"
                }),
            ),
        ],
    );
    let publication = extract_session_facts(&p, "antigravity");

    let view = publication
        .tools
        .iter()
        .find(|t| t.call_id == "call_made_up_1")
        .expect("call_made_up_1");
    assert!(view.has_result);
    assert_eq!(view.is_error, Some(false));
    assert_eq!(view.exit_code, None, "no exit code is ever invented");
    assert_eq!(view.file_path.as_deref(), Some("/made/up/status-target.rs"));

    // Paired status is recorded error evidence: the error scope completes
    // and neither connector-drop nor unpaired verdict appears.
    let error = coverage(&publication, "tool_error").expect("tool_error");
    assert_eq!(error.state, "complete", "{error:?}");
    assert!(
        !error
            .reasons
            .iter()
            .any(|r| r == "agy_status_unpaired" || r == "agy_status_dropped_by_connector"),
        "{error:?}"
    );
    // The format records no numeric exit codes for the step: the exit
    // scope honestly stays not-recorded (collector convention).
    let exit = coverage(&publication, "tool_exit").expect("tool_exit");
    assert_eq!(exit.state, "unavailable", "{exit:?}");
    assert!(
        exit.reasons.iter().any(|r| r == "tool_exit_not_recorded"),
        "{exit:?}"
    );
    // The fully paired call set certifies the tools scope.
    let tools = coverage(&publication, "tools").expect("tools");
    assert_eq!(tools.state, "complete", "{tools:?}");
}

#[test]
fn antigravity_regions_index_planner_arguments_and_user_wrappers() {
    let packet = antigravity_real_shape_packet();
    let facts = extract_session_facts(&packet, "antigravity");
    let structure = project_session_structure(&packet, &facts);
    let regions = derive_message_regions(1, &packet, &structure);

    // Planner invocation arguments are packet text that must reach the
    // tools scope as searchable regions (the connector records no call
    // ids, so the region set is the only place the arguments live).
    let tools_regions: Vec<_> = regions.iter().filter(|r| r.scope == "tools").collect();
    let view = tools_regions
        .iter()
        .find(|r| r.tool_name.as_deref() == Some("view_file"))
        .expect("view_file call region");
    assert!(
        view.indexed_text
            .as_deref()
            .is_some_and(|text| text.contains("/made/up/target.rs")),
        "view_file region: {view:?}"
    );
    assert_eq!(view.file_path.as_deref(), Some("/made/up/target.rs"));
    let run = tools_regions
        .iter()
        .find(|r| r.tool_name.as_deref() == Some("run_command"))
        .expect("run_command call region");
    assert!(
        run.indexed_text
            .as_deref()
            .is_some_and(|text| text.contains("made-up-run --flag")),
        "run_command region: {run:?}"
    );

    // The MODEL-step fallback keeps its content in the tools scope.
    let fallback = tools_regions
        .iter()
        .find(|r| r.region_key.ends_with(":role:2"))
        .expect("role fallback region");
    assert!(
        fallback
            .indexed_text
            .as_deref()
            .is_some_and(|text| text.contains("made-up model step output")),
        "fallback region: {fallback:?}"
    );

    // USER_INPUT wrapper blocks the connector lifted to extra are user
    // turn text: chat-scope regions, deterministically keyed.
    for (key, needle) in [
        ("m0:user_settings_change", "made-up settings change text"),
        (
            "m0:user_additional_metadata",
            "made-up additional metadata text",
        ),
    ] {
        let region = regions
            .iter()
            .find(|r| r.region_key == key)
            .unwrap_or_else(|| panic!("{key} missing: {regions:?}"));
        assert_eq!(region.scope, "chat", "{region:?}");
        assert!(
            region
                .indexed_text
                .as_deref()
                .is_some_and(|text| text.contains(needle)),
            "{region:?}"
        );
    }

    // The provider gate: the same message shapes under a foreign slug must
    // not grow antigravity regions (no invocation regions, no wrappers).
    let foreign = antigravity_real_shape_packet_with_slug("pi_agent");
    let foreign_facts = extract_session_facts(&foreign, "pi_agent");
    let foreign_structure = project_session_structure(&foreign, &foreign_facts);
    let foreign_regions = derive_message_regions(1, &foreign, &foreign_structure);
    assert!(
        !foreign_regions
            .iter()
            .any(|r| r.tool_name.as_deref() == Some("view_file")
                || r.tool_name.as_deref() == Some("run_command")),
        "foreign slug must not derive invocation regions: {foreign_regions:?}"
    );
    assert!(
        !foreign_regions
            .iter()
            .any(|r| r.region_key.contains("user_settings_change")
                || r.region_key.contains("user_additional_metadata")),
        "foreign slug must not derive wrapper regions: {foreign_regions:?}"
    );
}

// ---------------------------------------------------------------------------
// Antigravity F15 shapes: the pinned FAD connector archives the full raw
// transcript record per message under `extra.agy_raw` (alongside the
// canonical `agy_type` envelope), so the extractor verifies the block
// inventory from the record itself — block_inventory certifies complete
// wherever every archived field is accounted for, keeps
// `agy_canonical_envelope` when no record was archived, and degrades to a
// precise NOT-READ reason when an archived field cannot be proven indexed.
// Synthetic text only; real key/type structure only.
// ---------------------------------------------------------------------------

/// The archived record of one synthetic source line, exactly as FAD F15
/// emits it: the canonical envelope keys plus `agy_raw` holding the whole
/// raw record verbatim.
fn agy_raw_envelope_msg(
    idx: i64,
    role: &str,
    agy_type: &str,
    content: &str,
    raw: Value,
    extra: Value,
) -> NormalizedMessage {
    let mut merged = extra;
    merged["agy_type"] = json!(agy_type);
    merged["agy_raw"] = raw;
    msg(idx, role, content, merged)
}

/// The USER_INPUT/PLANNER_RESPONSE shapes the connector emits WITHOUT an
/// `agy_type` envelope: `agy_raw` rides along the canonical key-set extras.
fn agy_raw_keyset_msg(
    idx: i64,
    role: &str,
    content: &str,
    raw: Value,
    extra: Value,
) -> NormalizedMessage {
    let mut merged = extra;
    merged["agy_raw"] = raw;
    msg(idx, role, content, merged)
}

#[test]
fn antigravity_facts_raw_record_proves_block_inventory_complete() {
    // Every record the pinned FAD shape emits carries its archived raw
    // record, and every archived field is accounted for: message text
    // (content), lifted reasoning (thinking), the passthrough failure
    // text (error), lifted planner calls (tool_calls → cass.invocations
    // regions), the truncation marker, media refs and the structural
    // metadata. The block inventory certifies COMPLETE — the
    // `agy_canonical_envelope` partial retires for verified records.
    let p = packet(
        "antigravity",
        json!({"source": "antigravity", "model": "MadeUp Model"}),
        vec![
            agy_raw_keyset_msg(
                0,
                "user",
                "made-up raw-record request body",
                json!({
                    "step_index": 0, "source": "USER_EXPLICIT",
                    "type": "USER_INPUT", "status": "DONE",
                    "created_at": "2026-06-11T20:14:42Z",
                    "content": "<USER_REQUEST>\nmade-up raw-record request body\n</USER_REQUEST>",
                    "input_tokens": 11, "output_tokens": 7, "cache_read_tokens": 3,
                    "media": [{"mime_type": "image/png", "uri": "file:///tmp/made-up.png"}]
                }),
                json!({
                    "status": "DONE",
                    "media": [{"mime_type": "image/png", "uri": "file:///tmp/made-up.png"}]
                }),
            ),
            agy_raw_keyset_msg(
                1,
                "assistant",
                "made-up raw-record planner narration",
                json!({
                    "step_index": 1, "source": "MODEL", "type": "PLANNER_RESPONSE",
                    "status": "DONE", "created_at": "2026-06-11T20:14:43Z",
                    "content": "made-up raw-record planner narration",
                    "thinking": "made-up raw-record thinking",
                    "tool_calls": [
                        {"name": "view_file", "args": {"TargetFile": "/made/up/raw-target.rs"}}
                    ]
                }),
                json!({
                    "status": "DONE",
                    "thinking": "made-up raw-record thinking",
                    "cass": {"invocations": [
                        {"kind": "tool", "name": "view_file",
                         "arguments": {"TargetFile": "/made/up/raw-target.rs"}}
                    ]}
                }),
            ),
            agy_raw_envelope_msg(
                2,
                "tool",
                "GENERIC",
                "made-up raw-record step output",
                json!({
                    "step_index": 2, "source": "MODEL", "type": "GENERIC",
                    "status": "DONE", "created_at": "2026-06-11T20:14:44Z",
                    "content": "made-up raw-record step output",
                    "truncated_fields": []
                }),
                json!({"status": "DONE", "truncated_fields": []}),
            ),
            agy_raw_envelope_msg(
                3,
                "system",
                "SYSTEM_MESSAGE",
                "made-up raw-record system notice",
                json!({
                    "step_index": 3, "source": "SYSTEM", "type": "SYSTEM_MESSAGE",
                    "status": "DONE", "created_at": "2026-06-11T20:14:45Z",
                    "content": "made-up raw-record system notice"
                }),
                json!({"status": "DONE"}),
            ),
            // Error-only ERROR_MESSAGE: the synthesized content carries the
            // raw `error` text; the archived record has no content at all.
            agy_raw_envelope_msg(
                4,
                "system",
                "ERROR_MESSAGE",
                "made-up raw-record pipeline failure",
                json!({
                    "step_index": 4, "source": "SYSTEM", "type": "ERROR_MESSAGE",
                    "status": "DONE", "created_at": "2026-06-11T20:14:46Z",
                    "error": "made-up raw-record pipeline failure"
                }),
                json!({
                    "status": "DONE",
                    "error": "made-up raw-record pipeline failure"
                }),
            ),
        ],
    );
    let publication = extract_session_facts(&p, "antigravity");

    // Every record classifies as a known shape — the `agy_raw` key is part
    // of the connector's verified output contract, not drift.
    assert!(
        !publication
            .coverage
            .iter()
            .any(|entry| entry.reasons.iter().any(|r| r == "agy_record_unknown")),
        "coverage: {:?}",
        publication.coverage
    );

    // The verified block inventory: no envelope taint, no unaccounted
    // field, nothing unverified.
    let block = coverage(&publication, "block_inventory").expect("block_inventory");
    assert_eq!(block.state, "complete", "{block:?}");
    assert!(
        block.reasons.is_empty(),
        "the raw-verified block inventory must carry no reasons: {block:?}"
    );
    assert!(
        !publication
            .coverage
            .iter()
            .any(|entry| entry.reasons.iter().any(|r| r == "agy_canonical_envelope")),
        "coverage: {:?}",
        publication.coverage
    );

    // The lifted thinking block is still counted. The planner call carries
    // NO call_id at the source (the real archive shape: antigravity
    // `tool_calls` items hold only name/args, and FAD lifts no identity),
    // so §5.2 synthesizes the stable `agy-anon:1:0` projection id: the
    // call ENTERS the tool facts with an empty `raw_call_id` (no source
    // identity is manufactured) and the tools scope certifies complete —
    // yet the archived `tool_calls` still verified against the lifted
    // invocation above, which is exactly what retired the envelope taint:
    // block verification is independent of call identity.
    assert_eq!(publication.thinking_block_count, Some(1));
    let tools = coverage(&publication, "tools").expect("tools");
    assert_eq!(tools.state, "complete", "{tools:?}");
    assert!(tools.reasons.is_empty(), "{tools:?}");
    assert_eq!(publication.tools.len(), 1, "{:?}", publication.tools);
    let call = &publication.tools[0];
    assert_eq!(call.call_id, "agy-anon:1:0");
    assert_eq!(call.raw_call_id, "");
    assert_eq!(call.name, "view_file");
    assert_eq!(call.file_path.as_deref(), Some("/made/up/raw-target.rs"));
    assert!(!call.has_result);
}

#[test]
fn antigravity_facts_raw_record_absent_keeps_envelope_partial() {
    // Old packets (pre-F15): no archived record, so the canonical
    // `agy_type` envelope is all the packet holds — the block inventory
    // stays honestly partial. The strict gate keeps refusing these.
    let p = packet(
        "antigravity",
        json!({"source": "antigravity"}),
        vec![
            msg(0, "user", "made-up request", json!({})),
            msg(
                1,
                "tool",
                "made-up step output",
                json!({"agy_type": "GENERIC", "status": "DONE"}),
            ),
        ],
    );
    let publication = extract_session_facts(&p, "antigravity");
    let block = coverage(&publication, "block_inventory").expect("block_inventory");
    assert_eq!(block.state, "partial", "{block:?}");
    assert!(
        block.reasons.iter().any(|r| r == "agy_canonical_envelope"),
        "{block:?}"
    );
}

#[test]
fn antigravity_facts_raw_record_unknown_field_keeps_block_inventory_partial() {
    // An archived field outside the verified field census (the raw
    // transcripts hold 14 distinct names) cannot be proven indexed, so it
    // keeps the block inventory partial — with the precise unaccounted
    // reason, never the retired blanket envelope mark.
    let p = packet(
        "antigravity",
        json!({"source": "antigravity"}),
        vec![
            msg(0, "user", "made-up request", json!({})),
            agy_raw_envelope_msg(
                1,
                "tool",
                "GENERIC",
                "made-up step output",
                json!({
                    "step_index": 1, "source": "MODEL", "type": "GENERIC",
                    "status": "DONE", "created_at": "2026-06-11T20:14:44Z",
                    "content": "made-up step output",
                    "future_field": {"nested": "made-up unaccounted text"}
                }),
                json!({"status": "DONE"}),
            ),
        ],
    );
    let publication = extract_session_facts(&p, "antigravity");
    let block = coverage(&publication, "block_inventory").expect("block_inventory");
    assert_eq!(block.state, "partial", "{block:?}");
    assert!(
        block
            .reasons
            .iter()
            .any(|r| r == "agy_raw_field_unaccounted"),
        "{block:?}"
    );
    assert!(
        !block.reasons.iter().any(|r| r == "agy_canonical_envelope"),
        "{block:?}"
    );
}

#[test]
fn antigravity_facts_raw_record_mismatch_stays_unverified() {
    // An archived record that cannot be attributed to this message (wrong
    // `type`, or not an object at all) proves nothing about the message's
    // blocks — the unverified reason keeps the gap honest and blocking.
    let mismatched = packet(
        "antigravity",
        json!({"source": "antigravity"}),
        vec![
            msg(0, "user", "made-up request", json!({})),
            agy_raw_envelope_msg(
                1,
                "tool",
                "GENERIC",
                "made-up step output",
                json!({
                    "step_index": 1, "source": "SYSTEM", "type": "SYSTEM_MESSAGE",
                    "status": "DONE", "created_at": "2026-06-11T20:14:44Z",
                    "content": "made-up step output"
                }),
                json!({"status": "DONE"}),
            ),
        ],
    );
    let publication = extract_session_facts(&mismatched, "antigravity");
    let block = coverage(&publication, "block_inventory").expect("block_inventory");
    assert_eq!(block.state, "partial", "{block:?}");
    assert!(
        block.reasons.iter().any(|r| r == "agy_raw_unverified"),
        "{block:?}"
    );

    // A non-object archive cannot be enumerated at all — same verdict.
    let malformed = packet(
        "antigravity",
        json!({"source": "antigravity"}),
        vec![
            msg(0, "user", "made-up request", json!({})),
            msg(
                1,
                "tool",
                "made-up step output",
                json!({"agy_type": "GENERIC", "agy_raw": "not-a-record"}),
            ),
        ],
    );
    let publication = extract_session_facts(&malformed, "antigravity");
    let block = coverage(&publication, "block_inventory").expect("block_inventory");
    assert_eq!(block.state, "partial", "{block:?}");
    assert!(
        block.reasons.iter().any(|r| r == "agy_raw_unverified"),
        "{block:?}"
    );
}

#[test]
fn antigravity_facts_raw_user_wrapper_residual_keeps_block_inventory_partial() {
    // USER_INPUT wrapper accounting (FAD `extract_user_request`
    // semantics): the connector lifts the request body plus the FIRST
    // settings/metadata block; any other text in the raw content —
    // residual prose outside closed wrapper blocks, a second metadata
    // block — reaches no region, so the record is not fully accounted
    // for and keeps a precise partial. The two real archive sessions with
    // this shape stay blocked by exactly this reason.
    let residual = packet(
        "antigravity",
        json!({"source": "antigravity"}),
        vec![agy_raw_keyset_msg(
            0,
            "user",
            "made-up request body",
            json!({
                "step_index": 0, "source": "USER_EXPLICIT",
                "type": "USER_INPUT", "status": "DONE",
                "created_at": "2026-06-11T20:14:42Z",
                "content": "<USER_REQUEST>\nmade-up request body\n</USER_REQUEST>\nmade-up loose trailing note"
            }),
            json!({"status": "DONE"}),
        )],
    );
    let publication = extract_session_facts(&residual, "antigravity");
    let block = coverage(&publication, "block_inventory").expect("block_inventory");
    assert_eq!(block.state, "partial", "{block:?}");
    assert!(
        block
            .reasons
            .iter()
            .any(|r| r == "agy_user_wrapper_unindexed"),
        "{block:?}"
    );

    // A second ADDITIONAL_METADATA block: the connector lifts only the
    // first, so the second block's text is unaccounted.
    let second_metadata = packet(
        "antigravity",
        json!({"source": "antigravity"}),
        vec![agy_raw_keyset_msg(
            0,
            "user",
            "made-up request body",
            json!({
                "step_index": 0, "source": "USER_EXPLICIT",
                "type": "USER_INPUT", "status": "DONE",
                "created_at": "2026-06-11T20:14:42Z",
                "content": "<USER_REQUEST>\nmade-up request body\n</USER_REQUEST>\n<ADDITIONAL_METADATA>\nfirst note\n</ADDITIONAL_METADATA>\n<ADDITIONAL_METADATA>\nsecond note\n</ADDITIONAL_METADATA>"
            }),
            json!({"status": "DONE", "additional_metadata": "first note"}),
        )],
    );
    let publication = extract_session_facts(&second_metadata, "antigravity");
    let block = coverage(&publication, "block_inventory").expect("block_inventory");
    assert_eq!(block.state, "partial", "{block:?}");
    assert!(
        block
            .reasons
            .iter()
            .any(|r| r == "agy_user_wrapper_unindexed"),
        "{block:?}"
    );
}

#[test]
fn antigravity_facts_raw_user_wrapper_unwrapped_content_is_fully_accounted() {
    // The lossless USER_INPUT shapes: an unwrapped prompt (the connector
    // falls back to the full raw content as the body) and a cleanly
    // wrapped turn whose body/settings/metadata lifts reconstruct it —
    // both certify the block inventory complete.
    let p = packet(
        "antigravity",
        json!({"source": "antigravity"}),
        vec![
            agy_raw_keyset_msg(
                0,
                "user",
                "made-up plain prompt without wrappers",
                json!({
                    "step_index": 0, "source": "USER_EXPLICIT",
                    "type": "USER_INPUT", "status": "DONE",
                    "created_at": "2026-06-11T20:14:42Z",
                    "content": "made-up plain prompt without wrappers"
                }),
                json!({"status": "DONE"}),
            ),
            agy_raw_keyset_msg(
                1,
                "user",
                "made-up wrapped request body",
                json!({
                    "step_index": 1, "source": "USER_EXPLICIT",
                    "type": "USER_INPUT", "status": "DONE",
                    "created_at": "2026-06-11T20:14:43Z",
                    "content": "<USER_REQUEST>\nmade-up wrapped request body\n</USER_REQUEST>\n<USER_SETTINGS_CHANGE>\nmade-up settings note\n</USER_SETTINGS_CHANGE>\n<ADDITIONAL_METADATA>\nmade-up local time note\n</ADDITIONAL_METADATA>"
                }),
                json!({
                    "status": "DONE",
                    "additional_metadata": "made-up local time note",
                    "settings_change": "made-up settings note"
                }),
            ),
        ],
    );
    let publication = extract_session_facts(&p, "antigravity");
    let block = coverage(&publication, "block_inventory").expect("block_inventory");
    assert_eq!(block.state, "complete", "{block:?}");
    assert!(block.reasons.is_empty(), "{block:?}");
}

#[test]
fn antigravity_facts_raw_user_wrapper_overlapping_blocks_mirror_connector_extraction() {
    // The connector extracts wrapper blocks PER TAG (FAD
    // `extract_tagged_blocks` scans each tag independently across the
    // whole content), so a block whose OPEN tag sits inside another
    // block's inner text is still that tag's FIRST block. The archived
    // real-record shape: a USER_REQUEST whose inner text mentions
    // `<ADDITIONAL_METADATA>` literally, a second open right after the
    // request close, one shared close tag, then the settings block. The
    // connector lifts the straddling first metadata block verbatim, and
    // every byte reaches an indexed surface (request body + the two
    // lifted wrapper regions) — the record is fully accounted. A
    // sequential earliest-open scan sees the SECOND open instead, derives
    // a different first-block text and taints the record with a false
    // `agy_user_wrapper_unindexed` even though the connector dropped
    // nothing.
    let raw_content = "<USER_REQUEST>\nplease review the <ADDITIONAL_METADATA> mention\n</USER_REQUEST>\n<ADDITIONAL_METADATA>\nmade-up metadata note\n</ADDITIONAL_METADATA>\n<USER_SETTINGS_CHANGE>\nmade-up settings note\n</USER_SETTINGS_CHANGE>";
    // The connector's per-tag first ADDITIONAL_METADATA block opens at
    // the tag inside the request body and runs to the shared close: its
    // lifted text carries the request tail, the request close tag and
    // the second open tag as literal content.
    let metadata_lift = "mention\n</USER_REQUEST>\n<ADDITIONAL_METADATA>\nmade-up metadata note";
    let settings_lift = "made-up settings note";
    let overlapping = packet(
        "antigravity",
        json!({"source": "antigravity"}),
        vec![agy_raw_keyset_msg(
            0,
            "user",
            "please review the <ADDITIONAL_METADATA> mention",
            json!({
                "step_index": 0, "source": "USER_EXPLICIT",
                "type": "USER_INPUT", "status": "DONE",
                "created_at": "2026-06-11T20:14:42Z",
                "content": raw_content
            }),
            json!({
                "status": "DONE",
                "additional_metadata": metadata_lift,
                "settings_change": settings_lift
            }),
        )],
    );
    let publication = extract_session_facts(&overlapping, "antigravity");
    // The current extractor retains the per-tag mirror and adds the ported
    // metadata/error accounting; the global version invalidates old receipts.
    assert_eq!(publication.extractor, "antigravity-facts-v8");
    let block = coverage(&publication, "block_inventory").expect("block_inventory");
    assert_eq!(block.state, "complete", "{block:?}");
    assert!(
        block
            .reasons
            .iter()
            .all(|r| r != "agy_user_wrapper_unindexed"),
        "the straddling metadata lift is accounted text, not a drop: {block:?}"
    );

    // The same shape with a metadata copy that diverges from the
    // connector's per-tag extraction (the text a sequential scan would
    // derive): the straddling block's full text reached no surface, so
    // the record stays partial — the lift verification is not weakened.
    let mislifted = packet(
        "antigravity",
        json!({"source": "antigravity"}),
        vec![agy_raw_keyset_msg(
            0,
            "user",
            "please review the <ADDITIONAL_METADATA> mention",
            json!({
                "step_index": 0, "source": "USER_EXPLICIT",
                "type": "USER_INPUT", "status": "DONE",
                "created_at": "2026-06-11T20:14:42Z",
                "content": raw_content
            }),
            json!({
                "status": "DONE",
                "additional_metadata": "made-up metadata note",
                "settings_change": settings_lift
            }),
        )],
    );
    let publication = extract_session_facts(&mislifted, "antigravity");
    let block = coverage(&publication, "block_inventory").expect("block_inventory");
    assert_eq!(block.state, "partial", "{block:?}");
    assert!(
        block
            .reasons
            .iter()
            .any(|r| r == "agy_user_wrapper_unindexed"),
        "a metadata copy diverging from the per-tag extraction is a real drop: {block:?}"
    );

    // The same shape without the metadata lift at all: the connector
    // lifted the straddling block, so its absence leaves the block's
    // text unindexed — still partial.
    let unlifted = packet(
        "antigravity",
        json!({"source": "antigravity"}),
        vec![agy_raw_keyset_msg(
            0,
            "user",
            "please review the <ADDITIONAL_METADATA> mention",
            json!({
                "step_index": 0, "source": "USER_EXPLICIT",
                "type": "USER_INPUT", "status": "DONE",
                "created_at": "2026-06-11T20:14:42Z",
                "content": raw_content
            }),
            json!({
                "status": "DONE",
                "settings_change": settings_lift
            }),
        )],
    );
    let publication = extract_session_facts(&unlifted, "antigravity");
    let block = coverage(&publication, "block_inventory").expect("block_inventory");
    assert_eq!(block.state, "partial", "{block:?}");
    assert!(
        block
            .reasons
            .iter()
            .any(|r| r == "agy_user_wrapper_unindexed"),
        "an absent metadata lift leaves the straddling block unindexed: {block:?}"
    );

    // The same overlapping shape plus loose residual text outside every
    // wrapper block: the residual reaches no surface — still partial.
    let residual = packet(
        "antigravity",
        json!({"source": "antigravity"}),
        vec![agy_raw_keyset_msg(
            0,
            "user",
            "please review the <ADDITIONAL_METADATA> mention",
            json!({
                "step_index": 0, "source": "USER_EXPLICIT",
                "type": "USER_INPUT", "status": "DONE",
                "created_at": "2026-06-11T20:14:42Z",
                "content": format!("{raw_content}\nmade-up loose trailing note"),
            }),
            json!({
                "status": "DONE",
                "additional_metadata": metadata_lift,
                "settings_change": settings_lift
            }),
        )],
    );
    let publication = extract_session_facts(&residual, "antigravity");
    let block = coverage(&publication, "block_inventory").expect("block_inventory");
    assert_eq!(block.state, "partial", "{block:?}");
    assert!(
        block
            .reasons
            .iter()
            .any(|r| r == "agy_user_wrapper_unindexed"),
        "loose residual text outside the wrapper blocks is a real drop: {block:?}"
    );
}

#[test]
fn antigravity_facts_raw_tool_calls_on_tool_role_keep_block_inventory_partial() {
    // Raw `tool_calls` on a role-`tool` record: the connector parses the
    // calls, but the tool-args region lane excludes role-`tool` records,
    // so the argument text would index nowhere — unaccounted, partial.
    // (Zero such records exist in the real archive today; the mark keeps
    // the gate honest if the source format ever grows one.)
    let p = packet(
        "antigravity",
        json!({"source": "antigravity"}),
        vec![
            msg(0, "user", "made-up request", json!({})),
            agy_raw_envelope_msg(
                1,
                "tool",
                "RUN_COMMAND",
                "made-up command output",
                json!({
                    "step_index": 1, "source": "MODEL", "type": "RUN_COMMAND",
                    "status": "DONE", "created_at": "2026-06-11T20:14:44Z",
                    "content": "made-up command output",
                    "tool_calls": [
                        {"name": "run_command", "args": {"command": "made-up --flag"}}
                    ]
                }),
                json!({
                    "status": "DONE",
                    "cass": {"invocations": [
                        {"kind": "tool", "name": "run_command", "call_id": null,
                         "arguments": {"command": "made-up --flag"}}
                    ]}
                }),
            ),
        ],
    );
    let publication = extract_session_facts(&p, "antigravity");
    let block = coverage(&publication, "block_inventory").expect("block_inventory");
    assert_eq!(block.state, "partial", "{block:?}");
    assert!(
        block
            .reasons
            .iter()
            .any(|r| r == "agy_raw_field_unaccounted"),
        "{block:?}"
    );
}

#[test]
fn antigravity_facts_raw_planner_calls_missing_lift_keep_block_inventory_partial() {
    // PLANNER_RESPONSE whose archived `tool_calls` item never reached
    // `cass.invocations` (a nameless item the connector drops, or a lift
    // the ingest seam did not archive): the call's argument text would
    // index nowhere — unaccounted, partial, never silently complete.
    let p = packet(
        "antigravity",
        json!({"source": "antigravity"}),
        vec![agy_raw_keyset_msg(
            0,
            "assistant",
            "made-up planner narration",
            json!({
                "step_index": 0, "source": "MODEL", "type": "PLANNER_RESPONSE",
                "status": "DONE", "created_at": "2026-06-11T20:14:43Z",
                "content": "made-up planner narration",
                "tool_calls": [
                    {"args": {"command": "made-up nameless call args"}}
                ]
            }),
            json!({"status": "DONE"}),
        )],
    );
    let publication = extract_session_facts(&p, "antigravity");
    let block = coverage(&publication, "block_inventory").expect("block_inventory");
    assert_eq!(block.state, "partial", "{block:?}");
    assert!(
        block
            .reasons
            .iter()
            .any(|r| r == "agy_raw_field_unaccounted"),
        "{block:?}"
    );
}

#[test]
fn antigravity_facts_raw_diverged_text_fields_keep_block_inventory_partial() {
    // A raw `thinking`/`error` whose packet copy (the lift that indexes as
    // a region) diverged from the archived record, and a raw `content` the
    // message text does not reproduce: the archived text cannot be proven
    // indexed — unaccounted, partial.
    let diverged = packet(
        "antigravity",
        json!({"source": "antigravity"}),
        vec![
            msg(0, "user", "made-up request", json!({})),
            agy_raw_envelope_msg(
                1,
                "tool",
                "GENERIC",
                "made-up step output",
                json!({
                    "step_index": 1, "source": "MODEL", "type": "GENERIC",
                    "status": "DONE", "created_at": "2026-06-11T20:14:44Z",
                    "content": "made-up step output",
                    "thinking": "made-up archived thinking",
                    "error": "made-up archived failure"
                }),
                json!({
                    "status": "DONE",
                    "thinking": "made-up DIVERGED thinking",
                    "error": "made-up DIVERGED failure"
                }),
            ),
        ],
    );
    let publication = extract_session_facts(&diverged, "antigravity");
    let block = coverage(&publication, "block_inventory").expect("block_inventory");
    assert_eq!(block.state, "partial", "{block:?}");
    assert!(
        block
            .reasons
            .iter()
            .any(|r| r == "agy_raw_field_unaccounted"),
        "{block:?}"
    );

    let content_diverged = packet(
        "antigravity",
        json!({"source": "antigravity"}),
        vec![
            msg(0, "user", "made-up request", json!({})),
            agy_raw_envelope_msg(
                1,
                "tool",
                "GENERIC",
                "made-up DIFFERENT step output",
                json!({
                    "step_index": 1, "source": "MODEL", "type": "GENERIC",
                    "status": "DONE", "created_at": "2026-06-11T20:14:44Z",
                    "content": "made-up step output"
                }),
                json!({"status": "DONE"}),
            ),
        ],
    );
    let publication = extract_session_facts(&content_diverged, "antigravity");
    let block = coverage(&publication, "block_inventory").expect("block_inventory");
    assert_eq!(block.state, "partial", "{block:?}");
    assert!(
        block
            .reasons
            .iter()
            .any(|r| r == "agy_raw_field_unaccounted"),
        "{block:?}"
    );
}

#[test]
fn antigravity_facts_raw_empty_user_content_with_media_accounts_blocks() {
    // F15 defensive accounting (req4 a): an attachment-only USER_INPUT turn
    // whose extracted body is empty but whose archived record carries media
    // refs. Media carries no text and the empty content indexes nothing, so
    // every archived field is accounted and the record stays a known
    // USER_INPUT shape — no false agy_raw_field_unaccounted / agy_record_unknown.
    let media = json!([{"mime_type": "image/png", "uri": "file:///tmp/made-up-attachment.png"}]);
    let p = packet(
        "antigravity",
        json!({"source": "antigravity"}),
        vec![
            // Keyset form: no agy_type envelope; media + agy_raw ride the
            // canonical USER_INPUT key set, archived content blank.
            agy_raw_keyset_msg(
                0,
                "user",
                "",
                json!({
                    "step_index": 0, "source": "USER_EXPLICIT",
                    "type": "USER_INPUT", "status": "DONE",
                    "created_at": "2026-06-11T20:14:42Z",
                    "content": "",
                    "media": media
                }),
                json!({"status": "DONE", "media": media}),
            ),
            // Envelope form with the archived content key ABSENT entirely.
            agy_raw_envelope_msg(
                1,
                "user",
                "USER_INPUT",
                "",
                json!({
                    "step_index": 1, "source": "USER_EXPLICIT",
                    "type": "USER_INPUT", "status": "DONE",
                    "created_at": "2026-06-11T20:14:43Z",
                    "media": media
                }),
                json!({"status": "DONE", "media": media}),
            ),
        ],
    );
    let publication = extract_session_facts(&p, "antigravity");
    assert!(
        !publication
            .coverage
            .iter()
            .any(|entry| entry.reasons.iter().any(|r| r == "agy_record_unknown")),
        "coverage: {:?}",
        publication.coverage
    );
    let block = coverage(&publication, "block_inventory").expect("block_inventory");
    assert_eq!(block.state, "complete", "{block:?}");
    assert!(block.reasons.is_empty(), "{block:?}");
}

#[test]
fn antigravity_facts_raw_error_lifted_to_content_accounts_blocks() {
    // F15 defensive accounting (req4 b): a tool-role MODEL step whose own
    // content is empty/absent and whose failure text was lifted into the
    // message content (the error-only fallback). The archived `error` text
    // IS the indexed message content, so it is accounted even when the
    // connector kept no separate `extra.error` copy — no false
    // agy_raw_field_unaccounted.
    let error_text = "made-up gyrocopter failure detail";
    let p = packet(
        "antigravity",
        json!({"source": "antigravity"}),
        vec![
            msg(0, "user", "made-up request", json!({"status": "DONE"})),
            // raw.content blank, error lifted to content, NO extra.error.
            agy_raw_envelope_msg(
                1,
                "tool",
                "GENERIC",
                error_text,
                json!({
                    "step_index": 1, "source": "MODEL", "type": "GENERIC",
                    "status": "ERROR", "created_at": "2026-06-11T20:14:44Z",
                    "content": "",
                    "error": error_text
                }),
                json!({"status": "ERROR"}),
            ),
            // raw.content ABSENT, error lifted to content, NO extra.error.
            agy_raw_envelope_msg(
                2,
                "tool",
                "GENERIC",
                error_text,
                json!({
                    "step_index": 2, "source": "MODEL", "type": "GENERIC",
                    "status": "ERROR", "created_at": "2026-06-11T20:14:45Z",
                    "error": error_text
                }),
                json!({"status": "ERROR"}),
            ),
        ],
    );
    let publication = extract_session_facts(&p, "antigravity");
    assert!(
        !publication
            .coverage
            .iter()
            .any(|entry| entry.reasons.iter().any(|r| r == "agy_record_unknown")),
        "coverage: {:?}",
        publication.coverage
    );
    let block = coverage(&publication, "block_inventory").expect("block_inventory");
    assert_eq!(block.state, "complete", "{block:?}");
    assert!(block.reasons.is_empty(), "{block:?}");
}

#[test]
fn antigravity_facts_raw_error_absent_from_content_and_extra_stays_partial() {
    // The error→content accounting must not over-accept: when the archived
    // failure text is neither the message content nor a passthrough copy it
    // genuinely vanished, so it keeps agy_raw_field_unaccounted (the strict
    // gate is preserved, not weakened).
    let p = packet(
        "antigravity",
        json!({"source": "antigravity"}),
        vec![
            msg(0, "user", "made-up request", json!({"status": "DONE"})),
            agy_raw_envelope_msg(
                1,
                "tool",
                "GENERIC",
                "made-up unrelated step output",
                json!({
                    "step_index": 1, "source": "MODEL", "type": "GENERIC",
                    "status": "ERROR", "created_at": "2026-06-11T20:14:44Z",
                    "content": "",
                    "error": "made-up vanished failure"
                }),
                json!({"status": "ERROR"}),
            ),
        ],
    );
    let publication = extract_session_facts(&p, "antigravity");
    let block = coverage(&publication, "block_inventory").expect("block_inventory");
    assert_eq!(block.state, "partial", "{block:?}");
    assert!(
        block
            .reasons
            .iter()
            .any(|r| r == "agy_raw_field_unaccounted"),
        "{block:?}"
    );
}

// ---------------------------------------------------------------------------
// Devin fixture: FAD sparse extras ({message_id, thinking, tool_call_id}) plus
// the oracle graph contract (kind/payload/node_id) — same raw call id under
// two graph roots must yield devin-call:* composite ids, never merged.
// ---------------------------------------------------------------------------

fn devin_packet() -> ConversationPacket {
    packet(
        "devin",
        json!({
            "source": "sqlite", "session_id": "bald-ketch", "model": "swe-1-7",
            "agent_mode": "bypass", "main_chain_id": 5, "main_chain_nodes": 5,
            "off_chain_nodes": 1
        }),
        vec![
            // Sparse FAD extras — the pinned connector's real output.
            msg(
                0,
                "user",
                "Fix the broken checks.",
                json!({"message_id": "m2", "is_user_input": true}),
            ),
            msg(
                1,
                "assistant",
                "Reading the file.\n[tool_call: read_file]",
                json!({"message_id": "m3", "thinking": "I should read it first."}),
            ),
            // Result with a recorded tool_call_id but no normalized call:
            // orphan result, never positionally linked.
            msg(
                2,
                "tool",
                "print(\"hello\")",
                json!({"message_id": "m4", "tool_call_id": "call_1"}),
            ),
            msg(
                3,
                "assistant",
                "The check passes now.",
                json!({"message_id": "m5"}),
            ),
            // Oracle contract arm: CLI-role record carrying payload.tool_calls.
            msg(
                4,
                "assistant",
                "",
                json!({"payload": {"role": "assistant", "content": "",
                        "tool_calls": [{"id": "cli_9", "name": "run_terminal_command",
                                        "arguments": {"command": "make check"}}]}}),
            ),
            // cli_tool result with explicit exit status pairs with cli_9.
            msg(
                5,
                "tool",
                "check failed",
                json!({"payload": {"role": "tool", "content": "check failed",
                        "tool_call_id": "cli_9", "exit_code": 3}}),
            ),
            // ACP tool_call under graph root 20: execute -> exec.
            msg(
                6,
                "assistant",
                "",
                json!({"kind": "tool_call", "node_id": 20, "parent_node_id": null,
                       "payload": {"content": {"kind": "execute", "title": "Ran ls",
                            "toolCallId": "dup_1", "rawInput": {"cmd": "ls"},
                            "rawOutput": "a.txt"}}}),
            ),
            // Same raw identifier under a second graph root -> composite ids.
            msg(
                7,
                "assistant",
                "",
                json!({"kind": "tool_call", "node_id": 30, "parent_node_id": null,
                       "payload": {"content": {"kind": "read", "toolCallId": "dup_1",
                            "rawInput": {"file_path": "/b.rs"}, "rawOutput": "b body"}}}),
            ),
            // cli_system boundary prefix: recorded compaction evidence.
            msg(
                8,
                "system",
                "You are continuing a previous Devin session",
                json!({"payload": {"role": "system", "content":
                        "You are continuing a previous Devin session"}}),
            ),
        ],
    )
}

#[test]
fn devin_facts_graph_linking_and_sparse_coverage() {
    let publication = extract_session_facts(&devin_packet(), "devin");

    // cli_9: payload.tool_calls call paired with its exit-coded result.
    let cli = publication
        .tools
        .iter()
        .find(|t| t.call_id == "cli_9")
        .expect("cli_9");
    assert_eq!(cli.raw_call_id, "cli_9");
    assert_eq!(cli.name, "run_terminal_command");
    assert!(cli.has_result);
    assert_eq!(cli.exit_code, Some(3));
    assert_eq!(cli.is_error, Some(true));

    // dup_1 under two graph roots: two composite ids, never merged.
    let composites: Vec<&coding_agent_search::viewer_extensions::facts::ToolCallFact> = publication
        .tools
        .iter()
        .filter(|t| t.raw_call_id == "dup_1")
        .collect();
    assert_eq!(composites.len(), 2, "tools: {:?}", publication.tools);
    assert!(
        composites
            .iter()
            .all(|t| t.call_id.starts_with("devin-call:") && t.call_id != "dup_1"),
        "multi-root raw ids must be composite: {composites:?}"
    );
    assert_ne!(composites[0].call_id, composites[1].call_id);
    let names: BTreeSet<&str> = composites.iter().map(|t| t.name.as_str()).collect();
    assert!(
        names.contains("exec") && names.contains("read"),
        "tool-name normalization: {names:?}"
    );
    assert!(composites.iter().all(|t| t.has_result));
    assert!(
        composites
            .iter()
            .any(|t| t.file_path.as_deref() == Some("/b.rs"))
    );

    // call_1: result recorded by the sparse arm but the call's args/ID were
    // dropped by normalization -> orphan result, absent from tools.
    assert!(
        !publication.tools.iter().any(|t| t.call_id == "call_1"),
        "orphan result must not fabricate a call: {:?}",
        publication.tools
    );
    let tools = coverage(&publication, "tools").expect("tools coverage");
    let reasons = tools.reasons.join(",");
    assert!(reasons.contains("orphan_tool_result"), "tools: {reasons}");

    assert_eq!(publication.tools.len(), 3);
    assert_eq!(publication.thinking_block_count, Some(1));
    assert_eq!(publication.tool_error_count, Some(1));
    assert_eq!(publication.tool_calls_with_exit_status, Some(1));
    // One compaction boundary record (cli_system prefix).
    assert_eq!(publication.compaction_count, Some(1));
    assert_eq!(
        publication.first_prompt.as_deref(),
        Some("Fix the broken checks.")
    );
    assert_eq!(publication.turn_count, Some(1));
    assert_eq!(publication.task_category.as_deref(), Some("debugging"));
    assert_eq!(publication.model_set, vec!["swe-1-7"]);
    assert_eq!(publication.is_subagent, None);
}

/// §5.3 (owner decision, 2026-11-10): the facts lane reads the archived
/// `cass.invocations` the region lane already reads. The FAD connector
/// normalizes devin's raw `tool_calls` into `extra.cass.invocations`
/// ({kind:"tool", name, call_id, arguments}) while the rendered message
/// content keeps only `[tool_call: name]` lines — the archived invocations
/// ARE the normalized call record (corpus census: 20,978 records carry
/// both, 27,002 invocation items, all with name+call_id), so collecting
/// them certifies the tools inventory and retires the
/// `devin_tool_calls_not_normalized` not-read gap for records whose
/// invocations produced a call.
fn devin_sparse_invocations_packet() -> ConversationPacket {
    packet(
        "devin",
        json!({"source": "sqlite", "session_id": "syn-invocations", "model": "swe-1-7"}),
        vec![
            msg(
                0,
                "user",
                "Fix the broken checks.",
                json!({"message_id": "m2", "is_user_input": true}),
            ),
            // Sparse cli_assistant record: rendered [tool_call:] line AND
            // the archived normalized invocations that carry the call.
            msg(
                1,
                "assistant",
                "Running the command.\n[tool_call: exec]",
                json!({
                    "message_id": "m3",
                    "cass": {"invocations": [
                        {"kind": "tool", "name": "exec", "call_id": "inv_1",
                         "arguments": {"command": "made-up check command"}}
                    ]}
                }),
            ),
            // Sparse cli_tool result pairing with inv_1.
            msg(
                2,
                "tool",
                "made-up command output",
                json!({"message_id": "m4", "tool_call_id": "inv_1"}),
            ),
        ],
    )
}

#[test]
fn devin_facts_archived_invocations_collect_calls_and_retire_the_not_normalized_mark() {
    let publication = extract_session_facts(&devin_sparse_invocations_packet(), "devin");

    // The archived invocation collected as a call with its recorded id and
    // normalized name, and paired with its cli_tool result.
    assert_eq!(publication.tools.len(), 1, "{:?}", publication.tools);
    let call = &publication.tools[0];
    assert_eq!(call.call_id, "inv_1");
    assert_eq!(call.raw_call_id, "inv_1");
    assert_eq!(call.name, "exec");
    assert!(call.has_result);

    // The tools scope certifies complete: the record's invocations produced
    // a call, so the `devin_tool_calls_not_normalized` not-read gap retires
    // (it stays for records whose calls exist only as rendered text).
    let tools = coverage(&publication, "tools").expect("tools");
    assert_eq!(tools.state, "complete", "{tools:?}");
    assert!(tools.reasons.is_empty(), "{tools:?}");
    assert!(
        !publication.coverage.iter().any(|entry| entry
            .reasons
            .iter()
            .any(|r| r == "devin_tool_calls_not_normalized")),
        "coverage: {:?}",
        publication.coverage
    );
    // The text scopes stay complete: collecting invocations never degrades
    // the chat/text verdicts.
    for field in ["chat", "text_inventory"] {
        let entry = coverage(&publication, field).unwrap_or_else(|| panic!("{field}"));
        assert_eq!(entry.state, "complete", "{field}: {entry:?}");
        assert!(entry.reasons.is_empty(), "{field}: {entry:?}");
    }
}

/// §5.3 residue honesty: an archived invocation whose cli_tool output
/// record is genuinely absent from the store keeps the not-read
/// `tool_result_missing` — no devin proof exists that the source text was
/// absent (unlike codex's interrupted calls), so the session keeps blocking
/// strict. A plain-string invocation argument (the archive's real shape:
/// 41 of 27,002 items; the region lane reads them verbatim too) is source
/// text, not JSON to decode — it never flips the `complete` flag, so the
/// chat/text scopes stay clean.
#[test]
fn devin_facts_unpaired_invocation_call_keeps_tool_result_missing() {
    let publication = extract_session_facts(
        &packet(
            "devin",
            json!({"source": "sqlite", "session_id": "syn-unpaired", "model": "swe-1-7"}),
            vec![
                msg(
                    0,
                    "user",
                    "Fix the broken checks.",
                    json!({"message_id": "m2", "is_user_input": true}),
                ),
                msg(
                    1,
                    "assistant",
                    "Running the search.\n[tool_call: web_search]",
                    json!({
                        "message_id": "m3",
                        "cass": {"invocations": [
                            {"kind": "tool", "name": "web_search", "call_id": "inv_solo",
                             "arguments": "made-up plain text argument"}
                        ]}
                    }),
                ),
            ],
        ),
        "devin",
    );

    assert_eq!(publication.tools.len(), 1, "{:?}", publication.tools);
    assert_eq!(publication.tools[0].call_id, "inv_solo");
    assert!(!publication.tools[0].has_result);

    // The call itself was collectable, so the not_normalized mark retires —
    // but the missing RESULT record is an honest not-read gap on the
    // default scopes (no devin-side proof of source absence exists).
    assert!(
        !publication.coverage.iter().any(|entry| entry
            .reasons
            .iter()
            .any(|r| r == "devin_tool_calls_not_normalized")),
        "coverage: {:?}",
        publication.coverage
    );
    let tools = coverage(&publication, "tools").expect("tools");
    assert_eq!(tools.state, "partial", "{tools:?}");
    assert!(
        tools.reasons.iter().any(|r| r == "tool_result_missing"),
        "{tools:?}"
    );
    let text = coverage(&publication, "text_inventory").expect("text_inventory");
    assert_eq!(text.state, "partial", "{text:?}");
    assert!(
        text.reasons.iter().any(|r| r == "tool_result_missing"),
        "{text:?}"
    );
    assert!(!is_source_absent_gap(text.state.as_str(), &text.reasons));

    // The plain-string argument is source text, never JSON to decode: the
    // `complete` flag never flips, so no source/graph degradation lands.
    let chat = coverage(&publication, "chat").expect("chat");
    assert_eq!(chat.state, "complete", "{chat:?}");
    assert!(
        !publication.coverage.iter().any(|entry| entry
            .reasons
            .iter()
            .any(|r| r == "devin_source_or_graph_incomplete")),
        "coverage: {:?}",
        publication.coverage
    );
}

/// §5.3 boundary: a record whose calls exist ONLY as rendered
/// `[tool_call:` content lines — no archived invocations (the pre-seam
/// packets and the 2 census text-only records) — keeps the honest
/// `devin_tool_calls_not_normalized` not-read gap exactly as before.
#[test]
fn devin_facts_rendered_only_tool_call_lines_keep_the_not_normalized_mark() {
    let publication = extract_session_facts(
        &packet(
            "devin",
            json!({"source": "sqlite", "session_id": "syn-textonly", "model": "swe-1-7"}),
            vec![msg(
                1,
                "assistant",
                "Reading the file.\n[tool_call: read_file]",
                json!({"message_id": "m3", "thinking": "I should read it first."}),
            )],
        ),
        "devin",
    );
    let tools = coverage(&publication, "tools").expect("tools");
    assert_eq!(tools.state, "partial", "{tools:?}");
    assert!(
        tools
            .reasons
            .iter()
            .any(|r| r == "devin_tool_calls_not_normalized"),
        "{tools:?}"
    );
    assert!(!is_source_absent_gap(tools.state.as_str(), &tools.reasons));
}

/// Two sparse cli_tool results under one identifier with different content:
/// the recorded evidence conflicts, so the pair never merges into one
/// verified link. Every chat message is still a local, indexed packet
/// message, so the conflict is a tool-verdict gap — the text verdicts stay
/// complete and the conflict stays visible on the tool scopes.
fn devin_conflicting_outputs_packet() -> ConversationPacket {
    packet(
        "devin",
        json!({"source": "sqlite", "session_id": "bald-ketch", "model": "swe-1-7"}),
        vec![
            msg(
                0,
                "user",
                "Fix the broken checks.",
                json!({"message_id": "m2", "is_user_input": true}),
            ),
            msg(
                1,
                "tool",
                "first made-up output",
                json!({"message_id": "m4", "tool_call_id": "call_dup_out"}),
            ),
            msg(
                2,
                "tool",
                "second made-up output",
                json!({"message_id": "m5", "tool_call_id": "call_dup_out"}),
            ),
        ],
    )
}

#[test]
fn devin_conflicting_outputs_keep_text_verdicts_complete() {
    let publication = extract_session_facts(&devin_conflicting_outputs_packet(), "devin");

    // The conflicting pair is excluded from the verified tool facts.
    assert!(
        !publication
            .tools
            .iter()
            .any(|t| t.raw_call_id == "call_dup_out"),
        "conflicting outputs must never merge: {:?}",
        publication.tools
    );
    // Tool verdicts keep the conflict.
    for field in ["tools", "tool_exit", "tool_error", "files", "mcp"] {
        let entry = coverage(&publication, field).expect(field);
        assert!(
            entry.reasons.iter().any(|r| r == "conflicting_event"),
            "{field} reasons: {:?}",
            entry.reasons
        );
    }
    // But both recorded outputs are local packet text: the session text is
    // fully indexed, so the text verdicts stay complete — the conflict is
    // visible on the tool scopes, never smuggled into a text claim.
    for field in ["chat", "block_inventory", "text_inventory"] {
        let entry = coverage(&publication, field).expect(field);
        assert_eq!(entry.state, "complete", "{field}: {entry:?}");
        assert!(
            !entry
                .reasons
                .iter()
                .any(|r| r == "conflicting_event" || r == "devin_source_or_graph_incomplete"),
            "{field} reasons: {:?}",
            entry.reasons
        );
    }
}

/// Two ACP tool_call records under one graph root with the same
/// `toolCallId` but different `rawInput`: conflicting call evidence —
/// never merged, tool scopes conflict, text verdicts stay complete.
fn devin_conflicting_calls_packet() -> ConversationPacket {
    packet(
        "devin",
        json!({"source": "sqlite", "session_id": "bald-ketch", "model": "swe-1-7"}),
        vec![
            msg(
                0,
                "user",
                "Fix the broken checks.",
                json!({"message_id": "m2", "is_user_input": true}),
            ),
            msg(
                1,
                "assistant",
                "",
                json!({"kind": "tool_call", "node_id": 20, "parent_node_id": null,
                       "payload": {"content": {"kind": "execute", "title": "Ran ls",
                            "toolCallId": "dup_in", "rawInput": {"cmd": "ls"},
                            "rawOutput": "a.txt"}}}),
            ),
            msg(
                2,
                "assistant",
                "",
                json!({"kind": "tool_call", "node_id": 20, "parent_node_id": null,
                       "payload": {"content": {"kind": "execute", "title": "Ran pwd",
                            "toolCallId": "dup_in", "rawInput": {"cmd": "pwd"},
                            "rawOutput": "a.txt"}}}),
            ),
        ],
    )
}

#[test]
fn devin_conflicting_calls_keep_text_verdicts_complete() {
    let publication = extract_session_facts(&devin_conflicting_calls_packet(), "devin");

    assert!(
        !publication.tools.iter().any(|t| t.raw_call_id == "dup_in"),
        "conflicting calls must never merge: {:?}",
        publication.tools
    );
    for field in ["tools", "tool_exit", "tool_error", "files", "mcp"] {
        let entry = coverage(&publication, field).expect(field);
        assert!(
            entry.reasons.iter().any(|r| r == "conflicting_event"),
            "{field} reasons: {:?}",
            entry.reasons
        );
    }
    for field in ["chat", "block_inventory", "text_inventory"] {
        let entry = coverage(&publication, field).expect(field);
        assert_eq!(entry.state, "complete", "{field}: {entry:?}");
        assert!(
            !entry
                .reasons
                .iter()
                .any(|r| r == "conflicting_event" || r == "devin_source_or_graph_incomplete"),
            "{field} reasons: {:?}",
            entry.reasons
        );
    }
}

// ---------------------------------------------------------------------------
// Cursor fixture: harvested bubble extras — toolFormerCalls with recorded
// callIds and inline outputs, allThinkingBlocks, no exit statuses ever,
// conflicting callIds never merged; the trailing empty-extra message is a
// no-record shape (see the no-record tests below).
// ---------------------------------------------------------------------------

fn cursor_packet() -> ConversationPacket {
    packet(
        "cursor",
        json!({"source": "cursor", "model": "claude-4.5"}),
        vec![
            msg(
                0,
                "user",
                "fix the failing test",
                json!({"type": 1, "rawText": "fix the failing test",
                       "bubbleId": "b1", "createdAt": "2026-01-01T00:00:00Z"}),
            ),
            msg(
                1,
                "assistant",
                "Working on it",
                json!({
                "type": 2, "bubbleId": "b2", "modelType": "claude-4.5",
                "allThinkingBlocks": [{"text": "plan a"}, {"text": "plan b"}],
                "toolFormerCalls": [
                    {"name": "read_file_v2", "callId": "c1",
                     "args": {"path": "/README.md"}, "output": "contents"},
                    {"name": "edit_file_v2", "callId": "c2",
                     "args": {"path": "/README.md"}, "output": "rejected",
                     "isError": true},
                    {"name": "run_terminal_command_v2", "callId": "c3",
                     "args": {"command": "cargo test"}, "result": "3 failed",
                     "rejected": true}
                ]}),
            ),
            msg(
                2,
                "assistant",
                "final check",
                json!({"type": 2, "bubbleId": "b3", "thinking": {"text": "final check"}}),
            ),
            // Conflicting recorded callId across bubbles: same id, different
            // args -> ambiguous, never merged.
            msg(
                3,
                "assistant",
                "dup",
                json!({"type": 2, "bubbleId": "b4",
                       "toolFormerCalls": [{"name": "grep_search", "callId": "c_dup",
                                            "args": {"q": "a"}, "output": "1"}]}),
            ),
            msg(
                4,
                "assistant",
                "dup",
                json!({"type": 2, "bubbleId": "b5",
                       "toolFormerCalls": [{"name": "grep_search", "callId": "c_dup",
                                            "args": {"q": "b"}, "output": "2"}]}),
            ),
            // Legacy path bubble with no extra evidence at all.
            msg(5, "assistant", "tail", json!({})),
        ],
    )
}

#[test]
fn cursor_facts_bubble_tools_thinking_and_coverage() {
    let publication = extract_session_facts(&cursor_packet(), "cursor");

    // Tool-name normalization (CURSOR_TOOL_NAME_MAP): read_file_v2 -> read_file,
    // edit_file_v2 -> edit_file, run_terminal_command_v2 -> bash.
    let read = publication
        .tools
        .iter()
        .find(|t| t.call_id == "c1")
        .expect("c1");
    assert_eq!(read.name, "read_file");
    assert!(read.has_result);
    assert_eq!(read.file_path.as_deref(), Some("/README.md"));

    let edit = publication
        .tools
        .iter()
        .find(|t| t.call_id == "c2")
        .expect("c2");
    assert_eq!(edit.name, "edit_file");
    assert_eq!(edit.is_error, Some(true));

    let bash = publication
        .tools
        .iter()
        .find(|t| t.call_id == "c3")
        .expect("c3");
    assert_eq!(bash.name, "bash");
    assert_eq!(bash.is_error, Some(true));

    // Cursor bubbles never record exit codes: unknown, not zero.
    assert_eq!(publication.tool_calls_with_exit_status, Some(0));
    assert_eq!(publication.tool_error_count, Some(2));
    assert_eq!(publication.file_fact_count, Some(2));

    // Conflicting callId records: c_dup is ambiguous and must not appear.
    assert!(
        !publication.tools.iter().any(|t| t.raw_call_id == "c_dup"),
        "conflicting call ids must not merge: {:?}",
        publication.tools
    );
    assert_eq!(publication.tools.len(), 3);

    // allThinkingBlocks + thinking.text = 3 thinking blocks.
    assert_eq!(publication.thinking_block_count, Some(3));

    assert_eq!(
        publication.first_prompt.as_deref(),
        Some("fix the failing test")
    );
    assert_eq!(publication.turn_count, Some(1));
    assert_eq!(publication.task_category.as_deref(), Some("testing"));
    assert_eq!(publication.model_set, vec!["claude-4.5"]);
    assert_eq!(publication.is_subagent, None);
    assert_eq!(publication.compaction_count, None);

    let tools = coverage(&publication, "tools").expect("tools coverage");
    assert!(
        tools.reasons.iter().any(|r| r == "conflicting_event"),
        "tools: {:?}",
        tools.reasons
    );
    let exit = coverage(&publication, "tool_exit").expect("tool_exit");
    assert_eq!(exit.state, "unavailable");
}

// ---------------------------------------------------------------------------
// Cursor no-record shapes: the pinned connector persists `extra = {}` for
// agent-transcript messages and composer draft fallback messages — no raw
// record — while delivering every text-bearing field into `content` and
// lifting every tool_use block into `invocations` (archived by the ingest
// merge under `cass.invocations`). Those events' text/block inventories
// are complete by construction; only thinking stays unverifiable (a
// dropped thinking block leaves no archive evidence). Unknown shapes — an
// empty extra WITHOUT content, or a non-object extra — keep the full
// four-scope mark.
// ---------------------------------------------------------------------------

#[test]
fn cursor_facts_no_record_shapes_text_inventory_complete() {
    let publication = extract_session_facts(
        &packet(
            "cursor",
            json!({"source": "cursor"}),
            vec![
                // Composer draft fallback: one user message, no bubble record.
                msg(
                    0,
                    "user",
                    "synthetic draft prompt about wiring tests",
                    json!({}),
                ),
                // Agent-transcript text message: flattened record text, no raw record.
                msg(1, "assistant", "synthetic transcript reply", json!({})),
                // Agent-transcript tool message: invocation archived under
                // cass.invocations, flattened rendering in content.
                msg(
                    2,
                    "assistant",
                    "[Tool: read_file - /tmp/synthetic.txt]",
                    json!({"cass": {"invocations": [
                        {"kind": "tool", "call_id": "call_synth_1", "name": "read_file",
                         "input": {"file_path": "/tmp/synthetic.txt"}}
                    ]}}),
                ),
            ],
        ),
        "cursor",
    );

    // The delivered text of every no-record event is fully in `content`,
    // and the projection derives its block inventory from content: the
    // text and block inventories are complete.
    for field in ["text_inventory", "block_inventory"] {
        let entry = coverage(&publication, field).expect(field);
        assert_eq!(entry.state, "complete", "{field}: {entry:?}");
    }

    // Thinking stays honestly unverifiable: the absent record could have
    // carried thinking blocks — per-event partial, session-level
    // unavailable, reason naming the absent record.
    let thinking = coverage(&publication, "thinking").expect("thinking");
    assert_eq!(thinking.state, "unavailable");
    assert!(
        thinking.reasons.iter().any(|r| r == "cursor_extra_absent"),
        "thinking reasons: {:?}",
        thinking.reasons
    );

    // No recorded tool records exist for these events (a `{}` extra means
    // the connector lifted no invocations; the cass-merged invocation is
    // archived structure, not recorded call/result evidence): tools is
    // complete the way a session without tools is.
    let tools = coverage(&publication, "tools").expect("tools");
    assert_eq!(tools.state, "complete", "tools: {tools:?}");
}

#[test]
fn cursor_facts_unknown_shapes_stay_fully_marked() {
    let publication = extract_session_facts(
        &packet(
            "cursor",
            json!({"source": "cursor"}),
            vec![
                // Not a known connector shape: every `{}` producer the
                // pinned connector has delivers non-empty content.
                msg(0, "assistant", "", json!({})),
                // Non-object extra: unknown entirely.
                msg(1, "assistant", "text beside a null extra", Value::Null),
            ],
        ),
        "cursor",
    );
    for field in ["tools", "block_inventory", "text_inventory"] {
        let entry = coverage(&publication, field).expect(field);
        assert_eq!(entry.state, "partial", "{field}: {entry:?}");
        assert!(
            entry.reasons.iter().any(|r| r == "cursor_extra_absent"),
            "{field}: {entry:?}"
        );
    }
    // Thinking still carries the per-event absent-record mark (visible in
    // the reason set) under the session-level unverifiable-thinking state.
    let thinking = coverage(&publication, "thinking").expect("thinking");
    assert_eq!(thinking.state, "unavailable", "thinking: {thinking:?}");
    assert!(
        thinking.reasons.iter().any(|r| r == "cursor_extra_absent"),
        "thinking: {thinking:?}"
    );
}

// ---------------------------------------------------------------------------
// Gemini facts: the pinned FAD connector archives the raw gemini record
// verbatim in `extra` (content parts, `thoughts`, `toolCalls` with inline
// results) and inlines every text-bearing field into the message content —
// tool args are the one text class that stays out of `content`, and they
// index as tool regions (search_regions.rs, REGION_VERSION 3). Real key
// structure from the pinned connector; synthetic text only.
// ---------------------------------------------------------------------------

fn gemini_messages() -> Vec<NormalizedMessage> {
    vec![
        // User record: raw content parts, all text delivered.
        msg(
            0,
            "user",
            "made-up prompt about widget calibration",
            json!({
                "type": "user", "id": "u1",
                "timestamp": "2026-01-01T00:00:00Z",
                "content": [
                    {"type": "text", "text": "made-up prompt about widget calibration"}
                ]
            }),
        ),
        // Assistant record: thoughts + toolCalls with inline results
        // (the connector renders `[Thinking] …`/`[Tool: …]`/
        // `[Tool result: …]` into the content it delivers).
        msg(
            1,
            "agent",
            "[Thinking] made-up thought subject made-up thought description\n\
                 [Tool: glob_widget_files]\n\
                 [Tool result: glob_widget_files] made-up glob output\n\
                 [Tool: write_widget]\n\
                 [Tool result: write_widget] [Error] made-up write failure",
            json!({
                "type": "gemini", "id": "m1",
                "timestamp": "2026-01-01T00:00:01Z",
                "model": "made-up-gemini-model",
                "tokens": {"input": 120, "output": 60},
                "thoughts": [
                    {"subject": "made-up thought subject",
                     "description": "made-up thought description",
                     "timestamp": "2026-01-01T00:00:01Z"}
                ],
                "toolCalls": [
                    {"id": "tc1", "name": "glob_widget_files",
                     "args": {"pattern": "**/*.widget"},
                     "status": "success",
                     "timestamp": "2026-01-01T00:00:01Z",
                     "description": "made-up description template",
                     "displayName": "made-up display name",
                     "resultDisplay": "made-up rendered display",
                     "renderOutputAsMarkdown": true,
                     "result": [
                         {"functionResponse": {"name": "glob_widget_files",
                                               "response": {"output": "made-up glob output"}}}
                     ]},
                    {"id": "tc2", "name": "write_widget",
                     "args": {"file_path": "/tmp/synthetic/widget.md",
                              "content": "made-up file body"},
                     "status": "error",
                     "timestamp": "2026-01-01T00:00:02Z",
                     "result": [
                         {"functionResponse": {"response":
                             {"error": "made-up write failure"}}}
                     ]}
                ],
                "cass": {"invocations": [
                    {"kind": "tool", "name": "glob_widget_files", "call_id": "tc1",
                     "arguments": {"pattern": "**/*.widget"}},
                    {"kind": "tool", "name": "write_widget", "call_id": "tc2",
                     "arguments": {"file_path": "/tmp/synthetic/widget.md",
                                    "content": "made-up file body"}}
                ]}
            }),
        ),
    ]
}

fn gemini_packet() -> ConversationPacket {
    packet("gemini", json!({"source": "gemini"}), gemini_messages())
}

#[test]
fn gemini_facts_raw_records_tools_thinking_and_coverage() {
    let publication = extract_session_facts(&gemini_packet(), "gemini");

    // Recorded calls pair with their inline results by call id.
    let glob = publication
        .tools
        .iter()
        .find(|t| t.call_id == "tc1")
        .expect("tc1");
    assert_eq!(glob.name, "glob_widget_files");
    assert!(glob.has_result);
    // status == "success" is the recorded success verdict; never an exit code.
    assert_eq!(glob.is_error, Some(false));
    assert_eq!(glob.exit_code, None);
    assert_eq!(glob.file_path, None);

    let write = publication
        .tools
        .iter()
        .find(|t| t.call_id == "tc2")
        .expect("tc2");
    assert_eq!(write.name, "write_widget");
    assert!(write.has_result);
    // response.error forces the error verdict.
    assert_eq!(write.is_error, Some(true));
    assert_eq!(write.file_path.as_deref(), Some("/tmp/synthetic/widget.md"));

    assert_eq!(publication.tools.len(), 2);
    assert_eq!(publication.tool_error_count, Some(1));
    assert_eq!(publication.tool_calls_with_exit_status, Some(0));
    assert_eq!(publication.file_fact_count, Some(1));
    assert_eq!(publication.thinking_block_count, Some(1));
    assert_eq!(publication.model_set, vec!["made-up-gemini-model"]);
    assert_eq!(
        publication.first_prompt.as_deref(),
        Some("made-up prompt about widget calibration")
    );
    assert_eq!(publication.turn_count, Some(1));
    assert_eq!(publication.step_count, Some(1));
    // The pinned gemini connector normalizes no compaction boundary records.
    assert_eq!(publication.compaction_count, None);

    // The raw record is archived verbatim, so the delivered text scopes
    // certify complete: content parts, thoughts and tool results are all
    // recorded, and the tool args index as regions (test below).
    for field in [
        "chat",
        "tools",
        "thinking",
        "tool_error",
        "files",
        "block_inventory",
        "text_inventory",
    ] {
        let entry = coverage(&publication, field).unwrap_or_else(|| panic!("{field}"));
        assert_eq!(entry.state, "complete", "{field}: {entry:?}");
        assert!(entry.reasons.is_empty(), "{field}: {entry:?}");
    }
    // Gemini records explicit status/error verdicts but never exit codes.
    let exit = coverage(&publication, "tool_exit").expect("tool_exit");
    assert_eq!(exit.state, "unavailable");
    assert!(
        exit.reasons.iter().any(|r| r == "tool_exit_not_recorded"),
        "tool_exit: {exit:?}"
    );
    // Boundary records are not normalized by this connector.
    let compaction = coverage(&publication, "compaction").expect("compaction");
    assert_eq!(compaction.state, "unavailable");
    assert!(
        compaction
            .reasons
            .iter()
            .any(|r| r == "boundary_records_not_normalized"),
        "compaction: {compaction:?}"
    );
}

#[test]
fn gemini_facts_unpaired_call_keeps_text_inventory_complete() {
    // A raw toolCalls entry with no `result` key: the record is archived
    // verbatim, so the absence proves no result ever existed at the source
    // (an interrupted call) — no session text is missing.
    let publication = extract_session_facts(
        &packet(
            "gemini",
            json!({"source": "gemini"}),
            vec![
                msg(
                    0,
                    "user",
                    "made-up prompt",
                    json!({
                        "type": "user", "id": "u1", "timestamp": "t0",
                        "content": [{"type": "text", "text": "made-up prompt"}]
                    }),
                ),
                msg(
                    1,
                    "agent",
                    "[Tool: read_widget]",
                    json!({
                        "type": "gemini", "id": "m1", "timestamp": "t1",
                        "toolCalls": [
                            {"id": "tc9", "name": "read_widget",
                             "args": {"file_path": "/tmp/synthetic/w.txt"},
                             "status": "success", "timestamp": "t1"}
                        ]
                    }),
                ),
            ],
        ),
        "gemini",
    );
    let read = publication
        .tools
        .iter()
        .find(|t| t.call_id == "tc9")
        .expect("tc9");
    assert!(!read.has_result);
    let tools = coverage(&publication, "tools").expect("tools");
    assert_eq!(tools.state, "partial");
    assert!(
        tools.reasons.iter().any(|r| r == "tool_result_missing"),
        "tools: {tools:?}"
    );
    let text = coverage(&publication, "text_inventory").expect("text_inventory");
    assert_eq!(text.state, "complete", "text_inventory: {text:?}");
}

#[test]
fn gemini_facts_compacted_extra_and_drift_shapes() {
    // compact_message_extra (>=32 MiB session files) replaces the raw record
    // with {model, tokens, attachments} before the ingest seam archives the
    // connector's invocations under cass.invocations: evidence survives,
    // the raw record does not — partial, not unknown.
    let compacted = extract_session_facts(
        &packet(
            "gemini",
            json!({"source": "gemini"}),
            vec![msg(
                0,
                "agent",
                "[Tool: read_widget]",
                json!({
                    "model": "made-up-gemini-model",
                    "tokens": {"input": 10, "output": 5},
                    "attachments": [{"path": "/tmp/synthetic/attach.bin"}],
                    "cass": {"invocations": [
                        {"kind": "tool", "name": "read_widget", "call_id": "tc7",
                         "arguments": {"file_path": "/tmp/synthetic/w.txt"}}
                    ]}
                }),
            )],
        ),
        "gemini",
    );
    let call = compacted
        .tools
        .iter()
        .find(|t| t.call_id == "tc7")
        .expect("tc7 from the archived invocation");
    assert_eq!(call.name, "read_widget");
    let tools = coverage(&compacted, "tools").expect("tools");
    assert_eq!(tools.state, "partial");
    assert!(
        tools.reasons.iter().any(|r| r == "extra_compacted"),
        "tools: {tools:?}"
    );
    assert!(
        compacted.model_set == vec!["made-up-gemini-model"],
        "models: {:?}",
        compacted.model_set
    );

    // A record with keys outside the connector's verified contract is
    // drift, never an unknown-shape guess.
    let drift = extract_session_facts(
        &packet(
            "gemini",
            json!({"source": "gemini"}),
            vec![msg(
                0,
                "user",
                "made-up prompt",
                json!({
                    "type": "user", "id": "u1", "timestamp": "t0",
                    "futureField": {"opaque": true},
                    "content": [{"type": "text", "text": "made-up prompt"}]
                }),
            )],
        ),
        "gemini",
    );
    let entry = coverage(&drift, "text_inventory").expect("text_inventory");
    assert_eq!(entry.state, "partial");
    assert!(
        entry.reasons.iter().any(|r| r == "gemini_record_unknown"),
        "text_inventory: {entry:?}"
    );

    // A non-object extra is unknown entirely.
    let missing = extract_session_facts(
        &packet(
            "gemini",
            json!({"source": "gemini"}),
            vec![msg(
                0,
                "user",
                "made-up text beside a null extra",
                Value::Null,
            )],
        ),
        "gemini",
    );
    let entry = coverage(&missing, "chat").expect("chat");
    assert_eq!(entry.state, "unavailable");
    assert!(
        entry.reasons.iter().any(|r| r == "gemini_extra_missing"),
        "chat: {entry:?}"
    );
}

#[test]
fn gemini_regions_index_toolcall_args_and_thoughts() {
    let p = gemini_packet();
    let publication = extract_session_facts(&p, "gemini");
    let structure = project_session_structure(&p, &publication);
    let regions = derive_message_regions(1, &p, &structure);

    // Tool args are the one text class the connector keeps out of content:
    // each raw toolCall indexes as a tools region carrying its args and its
    // inline result text, with the recorded error verdicts.
    let glob = regions
        .iter()
        .find(|r| r.region_key == "tool:0:tc1")
        .unwrap_or_else(|| panic!("tc1 tool region missing: {regions:?}"));
    assert_eq!(glob.scope, "tools");
    assert_eq!(glob.tool_name.as_deref(), Some("glob_widget_files"));
    assert_eq!(glob.has_error, Some(false), "{glob:?}");
    assert!(
        glob.indexed_text
            .as_deref()
            .is_some_and(|text| text.contains("**/*.widget")),
        "call args text: {glob:?}"
    );
    assert!(
        glob.indexed_text
            .as_deref()
            .is_some_and(|text| text.contains("made-up glob output")),
        "result text: {glob:?}"
    );

    let write = regions
        .iter()
        .find(|r| r.region_key == "tool:1:tc2")
        .unwrap_or_else(|| panic!("tc2 tool region missing: {regions:?}"));
    assert_eq!(write.tool_name.as_deref(), Some("write_widget"));
    assert_eq!(write.has_error, Some(true), "{write:?}");
    assert_eq!(write.file_path.as_deref(), Some("/tmp/synthetic/widget.md"));
    assert!(
        write
            .indexed_text
            .as_deref()
            .is_some_and(|text| text.contains("made-up write failure")),
        "error text: {write:?}"
    );

    // Thoughts index as a thinking region (the generic reader cannot see
    // them: they are neither content blocks nor an extra string).
    let thinking = regions
        .iter()
        .find(|r| r.region_key == "m1:thinking")
        .unwrap_or_else(|| panic!("m1:thinking region missing: {regions:?}"));
    assert_eq!(thinking.scope, "thinking");
    assert!(
        thinking
            .indexed_text
            .as_deref()
            .is_some_and(|text| text.contains("made-up thought subject")
                && text.contains("made-up thought description")),
        "{thinking:?}"
    );

    // The provider gate: the same shapes under a foreign slug must not
    // grow gemini tool regions (the raw-toolCalls contract is gemini's).
    // `junie` stays a stub extractor, so this exercises the region gate
    // alone.
    let foreign = packet("junie", json!({"source": "gemini"}), gemini_messages());
    let foreign_facts = extract_session_facts(&foreign, "junie");
    let foreign_structure = project_session_structure(&foreign, &foreign_facts);
    let foreign_regions = derive_message_regions(1, &foreign, &foreign_structure);
    assert!(
        !foreign_regions
            .iter()
            .any(|r| r.tool_name.as_deref() == Some("glob_widget_files")),
        "foreign slug must not derive gemini tool regions: {foreign_regions:?}"
    );
}

// ---------------------------------------------------------------------------
// Pi Agent facts: the pinned FAD connector archives every emitted tree
// entry verbatim in `extra` and inserts a `cass` provenance object
// ({entry_kind, source_role, entry_id, parent_id, source_line,
// on_active_branch, in_active_context, model?, provider?, invocations?}).
// Message content blocks are flattened into the delivered content
// (`[Thinking] …`/`[Tool: name] key=value…`; tool args stay out of the
// block facts and index as regions). Real key structure from the pinned
// connector; synthetic text only.
// ---------------------------------------------------------------------------

fn pi_messages() -> Vec<NormalizedMessage> {
    vec![
        // User entry: bare-string message content (simple user messages).
        msg(
            0,
            "user",
            "made-up pi prompt about widget calibration",
            json!({
                "type": "message", "id": "e1", "parentId": null,
                "timestamp": "2026-01-02T00:00:00Z",
                "message": {
                    "role": "user", "timestamp": "2026-01-02T00:00:00Z",
                    "content": "made-up pi prompt about widget calibration"
                },
                "cass": {
                    "entry_kind": "message", "source_role": "user",
                    "entry_id": "e1", "parent_id": null, "source_line": 1,
                    "on_active_branch": true, "in_active_context": true
                }
            }),
        ),
        // Assistant entry: text + thinking + toolCall blocks (the connector
        // flattens all three into the delivered content and lifts the
        // toolCall into cass.invocations).
        msg(
            1,
            "agent",
            "made-up pi answer\n[Thinking] made-up pi reasoning\n\
             [Tool: read_pi_widget] file_path=/tmp/synthetic/pi.txt",
            json!({
                "type": "message", "id": "e2", "parentId": "e1",
                "timestamp": "2026-01-02T00:00:01Z",
                "message": {
                    "role": "assistant", "model": "made-up-pi-model",
                    "provider": "made-up-pi-provider",
                    "timestamp": "2026-01-02T00:00:01Z",
                    "api": "made-up-api", "responseId": "made-up-resp-1",
                    "stopReason": "made-up-stop", "rawStopReason": "made-up-raw-stop",
                    "usage": {"input": 30, "output": 12},
                    "content": [
                        {"type": "text", "text": "made-up pi answer"},
                        {"type": "thinking", "thinking": "made-up pi reasoning",
                         "thinkingSignature": "made-up-signature"},
                        {"type": "toolCall", "id": "pc1", "name": "read_pi_widget",
                         "arguments": {"file_path": "/tmp/synthetic/pi.txt"}}
                    ]
                },
                "cass": {
                    "entry_kind": "message", "source_role": "assistant",
                    "entry_id": "e2", "parent_id": "e1", "source_line": 2,
                    "on_active_branch": true, "in_active_context": true,
                    "model": "made-up-pi-model", "provider": "made-up-pi-provider",
                    "invocations": [
                        {"kind": "tool", "name": "read_pi_widget", "call_id": "pc1",
                         "arguments": {"file_path": "/tmp/synthetic/pi.txt"}}
                    ]
                }
            }),
        ),
        // Tool result entry: raw role `toolResult` maps to packet role
        // `tool`; the message carries the correlation id and error flag.
        msg(
            2,
            "tool",
            "made-up pi tool output",
            json!({
                "type": "message", "id": "e3", "parentId": "e2",
                "timestamp": "2026-01-02T00:00:02Z",
                "message": {
                    "role": "toolResult", "timestamp": "2026-01-02T00:00:02Z",
                    "content": "made-up pi tool output",
                    "isError": false,
                    "toolCallId": "pc1", "toolName": "read_pi_widget"
                },
                "cass": {
                    "entry_kind": "message", "source_role": "toolResult",
                    "entry_id": "e3", "parent_id": "e2", "source_line": 3,
                    "on_active_branch": true, "in_active_context": true
                }
            }),
        ),
    ]
}

#[test]
fn pi_agent_facts_raw_entries_tools_thinking_and_coverage() {
    let publication = extract_session_facts(
        &packet("pi_agent", json!({"source": "pi_agent"}), pi_messages()),
        "pi_agent",
    );

    // The toolCall block pairs with its toolResult entry by toolCallId.
    let read = publication
        .tools
        .iter()
        .find(|t| t.call_id == "pc1")
        .expect("pc1");
    assert_eq!(read.name, "read_pi_widget");
    assert!(read.has_result);
    // `isError` is the recorded verdict; pi records no exit codes.
    assert_eq!(read.is_error, Some(false));
    assert_eq!(read.exit_code, None);
    assert_eq!(read.file_path.as_deref(), Some("/tmp/synthetic/pi.txt"));

    assert_eq!(publication.tools.len(), 1);
    assert_eq!(publication.tool_error_count, Some(0));
    assert_eq!(publication.tool_calls_with_exit_status, Some(0));
    assert_eq!(publication.file_fact_count, Some(1));
    assert_eq!(publication.thinking_block_count, Some(1));
    assert_eq!(publication.model_set, vec!["made-up-pi-model"]);
    assert_eq!(
        publication.first_prompt.as_deref(),
        Some("made-up pi prompt about widget calibration")
    );
    assert_eq!(publication.turn_count, Some(1));
    assert_eq!(publication.step_count, Some(2));
    // This session has no compaction entries, and a zero count cannot
    // certify absence (the connector drops empty-summary compactions).
    assert_eq!(publication.compaction_count, None);

    // Every emitted entry is archived verbatim with enumerable blocks, so
    // the delivered-text scopes certify complete.
    for field in [
        "chat",
        "tools",
        "thinking",
        "tool_error",
        "files",
        "block_inventory",
        "text_inventory",
    ] {
        let entry = coverage(&publication, field).unwrap_or_else(|| panic!("{field}"));
        assert_eq!(entry.state, "complete", "{field}: {entry:?}");
        assert!(entry.reasons.is_empty(), "{field}: {entry:?}");
    }
    // Pi records error verdicts (isError) but never exit codes.
    let exit = coverage(&publication, "tool_exit").expect("tool_exit");
    assert_eq!(exit.state, "unavailable");
    assert!(
        exit.reasons.iter().any(|r| r == "tool_exit_not_recorded"),
        "tool_exit: {exit:?}"
    );
    let compaction = coverage(&publication, "compaction").expect("compaction");
    assert_eq!(compaction.state, "unavailable");
    assert!(
        compaction
            .reasons
            .iter()
            .any(|r| r == "pi_compaction_count_unverifiable"),
        "compaction: {compaction:?}"
    );
}

#[test]
fn pi_agent_facts_error_result_and_unpaired_call() {
    // `isError: true` records the error verdict on the paired call.
    let publication = extract_session_facts(
        &packet(
            "pi_agent",
            json!({"source": "pi_agent"}),
            vec![
                msg(
                    0,
                    "user",
                    "made-up pi prompt",
                    json!({
                        "type": "message", "id": "e1", "parentId": null,
                        "timestamp": "t0",
                        "message": {"role": "user", "timestamp": "t0",
                                    "content": "made-up pi prompt"},
                        "cass": {"entry_kind": "message", "source_role": "user",
                                 "entry_id": "e1", "parent_id": null, "source_line": 1,
                                 "on_active_branch": true, "in_active_context": true}
                    }),
                ),
                msg(
                    1,
                    "agent",
                    "[Tool: write_pi_widget] file_path=/tmp/synthetic/pi.txt",
                    json!({
                        "type": "message", "id": "e2", "parentId": "e1",
                        "timestamp": "t1",
                        "message": {
                            "role": "assistant", "model": "made-up-pi-model",
                            "timestamp": "t1",
                            "content": [
                                {"type": "toolCall", "id": "pc2",
                                 "name": "write_pi_widget",
                                 "arguments": {"file_path": "/tmp/synthetic/pi.txt"}}
                            ]
                        },
                        "cass": {"entry_kind": "message", "source_role": "assistant",
                                 "entry_id": "e2", "parent_id": "e1", "source_line": 2,
                                 "on_active_branch": true, "in_active_context": true,
                                 "model": "made-up-pi-model"}
                    }),
                ),
                msg(
                    2,
                    "tool",
                    "made-up pi failure output",
                    json!({
                        "type": "message", "id": "e3", "parentId": "e2",
                        "timestamp": "t2",
                        "message": {"role": "toolResult", "timestamp": "t2",
                                    "content": "made-up pi failure output",
                                    "isError": true,
                                    "toolCallId": "pc2",
                                    "toolName": "write_pi_widget"},
                        "cass": {"entry_kind": "message", "source_role": "toolResult",
                                 "entry_id": "e3", "parent_id": "e2", "source_line": 3,
                                 "on_active_branch": true, "in_active_context": true}
                    }),
                ),
            ],
        ),
        "pi_agent",
    );
    let write = publication
        .tools
        .iter()
        .find(|t| t.call_id == "pc2")
        .expect("pc2");
    assert_eq!(write.is_error, Some(true));
    assert_eq!(publication.tool_error_count, Some(1));

    // An unpaired call keeps the text inventory complete: the connector
    // drops empty-content entries, so the missing result entry carried no
    // text (either it never existed or it was dropped for being empty).
    let unpaired = extract_session_facts(
        &packet(
            "pi_agent",
            json!({"source": "pi_agent"}),
            vec![
                msg(
                    0,
                    "user",
                    "made-up pi prompt",
                    json!({
                        "type": "message", "id": "e1", "parentId": null,
                        "timestamp": "t0",
                        "message": {"role": "user", "timestamp": "t0",
                                    "content": "made-up pi prompt"},
                        "cass": {"entry_kind": "message", "source_role": "user",
                                 "entry_id": "e1", "parent_id": null, "source_line": 1,
                                 "on_active_branch": true, "in_active_context": true}
                    }),
                ),
                msg(
                    1,
                    "agent",
                    "[Tool: read_pi_widget] file_path=/tmp/synthetic/pi.txt",
                    json!({
                        "type": "message", "id": "e2", "parentId": "e1",
                        "timestamp": "t1",
                        "message": {
                            "role": "assistant", "timestamp": "t1",
                            "content": [
                                {"type": "toolCall", "id": "pc3",
                                 "name": "read_pi_widget",
                                 "arguments": {"file_path": "/tmp/synthetic/pi.txt"}}
                            ]
                        },
                        "cass": {"entry_kind": "message", "source_role": "assistant",
                                 "entry_id": "e2", "parent_id": "e1", "source_line": 2,
                                 "on_active_branch": true, "in_active_context": true}
                    }),
                ),
            ],
        ),
        "pi_agent",
    );
    let read = unpaired
        .tools
        .iter()
        .find(|t| t.call_id == "pc3")
        .expect("pc3");
    assert!(!read.has_result);
    let tools = coverage(&unpaired, "tools").expect("tools");
    assert_eq!(tools.state, "partial");
    assert!(
        tools.reasons.iter().any(|r| r == "tool_result_missing"),
        "tools: {tools:?}"
    );
    let text = coverage(&unpaired, "text_inventory").expect("text_inventory");
    assert_eq!(text.state, "complete", "text_inventory: {text:?}");
}

#[test]
fn pi_agent_facts_compaction_branch_and_drift() {
    // Compaction entries are normalized (system role, "[compaction] …"
    // content, systemMessage stripped) and count; branch summaries are
    // boundary records that do not.
    let publication = extract_session_facts(
        &packet(
            "pi_agent",
            json!({"source": "pi_agent"}),
            vec![
                msg(
                    0,
                    "user",
                    "made-up pi prompt",
                    json!({
                        "type": "message", "id": "e1", "parentId": null,
                        "timestamp": "t0",
                        "message": {"role": "user", "timestamp": "t0",
                                    "content": "made-up pi prompt"},
                        "cass": {"entry_kind": "message", "source_role": "user",
                                 "entry_id": "e1", "parent_id": null, "source_line": 1,
                                 "on_active_branch": true, "in_active_context": true}
                    }),
                ),
                msg(
                    1,
                    "system",
                    "[compaction] made-up compaction summary",
                    json!({
                        "type": "compaction", "id": "e2", "parentId": "e1",
                        "timestamp": "t1",
                        "summary": "made-up compaction summary",
                        "firstKeptEntryId": "e3", "tokensBefore": 50000,
                        "fromHook": false,
                        "cass": {"entry_kind": "compaction",
                                 "source_role": "compaction",
                                 "entry_id": "e2", "parent_id": "e1", "source_line": 2,
                                 "on_active_branch": true, "in_active_context": true,
                                 "first_kept_entry_id": "e3",
                                 "tokens_before": 50000, "from_hook": false,
                                 "system_checkpoint": true}
                    }),
                ),
                msg(
                    2,
                    "system",
                    "[branch summary] made-up branch summary",
                    json!({
                        "type": "branch_summary", "id": "e3", "parentId": "e1",
                        "timestamp": "t2",
                        "summary": "made-up branch summary",
                        "fromId": "e0", "fromHook": true,
                        "cass": {"entry_kind": "branch_summary",
                                 "source_role": "branch_summary",
                                 "entry_id": "e3", "parent_id": "e1", "source_line": 3,
                                 "on_active_branch": false, "in_active_context": false,
                                 "from_id": "e0", "from_hook": true}
                    }),
                ),
            ],
        ),
        "pi_agent",
    );
    assert_eq!(publication.compaction_count, Some(1));
    // Like claude, an observed compaction reports through the count; the
    // coverage entry exists only when the field is degraded (the
    // zero-count case asserts the `pi_compaction_count_unverifiable`
    // unavailable entry in the first test).
    assert!(
        coverage(&publication, "compaction").is_none(),
        "compaction: {:?}",
        coverage(&publication, "compaction")
    );
    // Both boundary summaries are delivered as system-role content.
    let text = coverage(&publication, "text_inventory").expect("text_inventory");
    assert_eq!(text.state, "complete", "text_inventory: {text:?}");

    // pi's role union is open (extensions may add roles via declaration
    // merging): an unmapped role keeps its raw role and is drift, never a
    // shape guess.
    let drift = extract_session_facts(
        &packet(
            "pi_agent",
            json!({"source": "pi_agent"}),
            vec![msg(
                0,
                "extensionWidget",
                "made-up extension text",
                json!({
                    "type": "message", "id": "e1", "parentId": null,
                    "timestamp": "t0",
                    "message": {"role": "extensionWidget", "timestamp": "t0",
                                "content": [
                                    {"type": "text", "text": "made-up extension text"}
                                ]},
                    "cass": {"entry_kind": "message", "source_role": "extensionWidget",
                             "entry_id": "e1", "parent_id": null, "source_line": 1,
                             "on_active_branch": true, "in_active_context": true}
                }),
            )],
        ),
        "pi_agent",
    );
    let entry = coverage(&drift, "text_inventory").expect("text_inventory");
    assert_eq!(entry.state, "partial");
    assert!(
        entry.reasons.iter().any(|r| r == "pi_record_unknown"),
        "text_inventory: {entry:?}"
    );

    // An unknown content block type is block-inventory drift; image blocks
    // are known no-text blocks (the connector skips them when flattening).
    let blocks = extract_session_facts(
        &packet(
            "pi_agent",
            json!({"source": "pi_agent"}),
            vec![msg(
                0,
                "agent",
                "made-up pi answer",
                json!({
                    "type": "message", "id": "e1", "parentId": null,
                    "timestamp": "t0",
                    "message": {"role": "assistant", "timestamp": "t0",
                                "content": [
                                    {"type": "futureBlock", "opaque": true},
                                    {"type": "text", "text": "made-up pi answer"}
                                ]},
                    "cass": {"entry_kind": "message", "source_role": "assistant",
                             "entry_id": "e1", "parent_id": null, "source_line": 1,
                             "on_active_branch": true, "in_active_context": true}
                }),
            )],
        ),
        "pi_agent",
    );
    let inventory = coverage(&blocks, "block_inventory").expect("block_inventory");
    assert_eq!(inventory.state, "partial");
    assert!(
        inventory.reasons.iter().any(|r| r == "pi_block_unknown"),
        "block_inventory: {inventory:?}"
    );

    let image = extract_session_facts(
        &packet(
            "pi_agent",
            json!({"source": "pi_agent"}),
            vec![msg(
                0,
                "agent",
                "made-up pi answer",
                json!({
                    "type": "message", "id": "e1", "parentId": null,
                    "timestamp": "t0",
                    "message": {"role": "assistant", "timestamp": "t0",
                                "content": [
                                    {"type": "image", "source": "made-up-image"},
                                    {"type": "text", "text": "made-up pi answer"}
                                ]},
                    "cass": {"entry_kind": "message", "source_role": "assistant",
                             "entry_id": "e1", "parent_id": null, "source_line": 1,
                             "on_active_branch": true, "in_active_context": true}
                }),
            )],
        ),
        "pi_agent",
    );
    let inventory = coverage(&image, "block_inventory").expect("block_inventory");
    assert_eq!(
        inventory.state, "complete",
        "block_inventory: {inventory:?}"
    );

    // A non-object extra is unknown entirely.
    let missing = extract_session_facts(
        &packet(
            "pi_agent",
            json!({"source": "pi_agent"}),
            vec![msg(
                0,
                "user",
                "made-up text beside a null extra",
                Value::Null,
            )],
        ),
        "pi_agent",
    );
    let entry = coverage(&missing, "chat").expect("chat");
    assert_eq!(entry.state, "unavailable");
    assert!(
        entry.reasons.iter().any(|r| r == "pi_extra_missing"),
        "chat: {entry:?}"
    );
}

#[test]
fn pi_agent_regions_index_toolcall_blocks_and_results() {
    let p = packet("pi_agent", json!({"source": "pi_agent"}), pi_messages());
    let publication = extract_session_facts(&p, "pi_agent");
    let structure = project_session_structure(&p, &publication);
    let regions = derive_message_regions(1, &p, &structure);

    // The toolCall block indexes as a tool region carrying its arguments
    // and the paired toolResult content, with the recorded error verdict.
    let call = regions
        .iter()
        .find(|r| r.region_key == "tool:0:pc1")
        .unwrap_or_else(|| panic!("pc1 tool region missing: {regions:?}"));
    assert_eq!(call.scope, "tools");
    assert_eq!(call.tool_name.as_deref(), Some("read_pi_widget"));
    assert_eq!(call.file_path.as_deref(), Some("/tmp/synthetic/pi.txt"));
    assert_eq!(call.has_error, Some(false), "{call:?}");
    assert!(
        call.indexed_text
            .as_deref()
            .is_some_and(|text| text.contains("/tmp/synthetic/pi.txt")
                && text.contains("made-up pi tool output")),
        "region text: {call:?}"
    );

    // The generic thinking reader sees pi thinking blocks
    // (/message/content, type "thinking" with a "thinking" string).
    let thinking = regions
        .iter()
        .find(|r| r.region_key == "m1:thinking")
        .unwrap_or_else(|| panic!("m1:thinking region missing: {regions:?}"));
    assert_eq!(thinking.scope, "thinking");
    assert!(
        thinking
            .indexed_text
            .as_deref()
            .is_some_and(|text| text.contains("made-up pi reasoning")),
        "{thinking:?}"
    );

    // The paired toolResult record must not ALSO grow the role-fallback
    // name:"unknown" call region (its result is correlated with pc1).
    assert!(
        !regions
            .iter()
            .any(|r| r.tool_name.as_deref() == Some("unknown")),
        "role fallback must stay suppressed: {regions:?}"
    );

    // The provider gate: the same shapes under a foreign slug must not
    // grow pi tool regions — and the generic role fallback keeps the
    // tool-role content searchable there.
    let foreign = packet("junie", json!({"source": "pi_agent"}), pi_messages());
    let foreign_facts = extract_session_facts(&foreign, "junie");
    let foreign_structure = project_session_structure(&foreign, &foreign_facts);
    let foreign_regions = derive_message_regions(1, &foreign, &foreign_structure);
    assert!(
        !foreign_regions
            .iter()
            .any(|r| r.tool_name.as_deref() == Some("read_pi_widget")),
        "foreign slug must not derive pi tool regions: {foreign_regions:?}"
    );
    assert!(
        foreign_regions
            .iter()
            .any(|r| r.tool_name.as_deref() == Some("unknown")),
        "generic role fallback must keep the tool-role text: {foreign_regions:?}"
    );
}

// ---------------------------------------------------------------------------
// OpenCode: the pinned connector renders every session row into a flat
// content string (reasoning parts as "[Reasoning]\n{reasoning}", tool
// parts as "[Tool Output]\n{output}" plus a failed run's
// "[Tool Error]\n{error}") and archives the raw row identity keys
// ({message_id, session_id, type, seq}) — and, since FAD F14, the raw part
// records in extra["parts"] in delivery order (the v2 content items; the
// 1.x part rows/files), verbatim, including every tool part's id, name,
// input, status, results and error. Rows indexed before F14 keep their
// stored extras (no parts key) and fall back to the v1 marker heuristics.
// Message authors carry the model alias: the connector lifts data.model.id
// into the author slot for assistant and compaction rows.
// ---------------------------------------------------------------------------

#[test]
fn opencode_facts_tool_markers_and_thinking() {
    let mut user = msg(
        0,
        "user",
        "made-up opencode prompt",
        json!({
            "message_id": "om_u1", "session_id": "os_1", "type": "user", "seq": 1
        }),
    );
    user.author = Some("user".to_string());
    let mut first = msg(
        1,
        "agent",
        "[Reasoning]\nmade-up planning reasoning\n\n[Tool Output]\nmade-up tool output text",
        json!({"message_id": "om_a1", "session_id": "os_1",
               "type": "assistant", "seq": 2}),
    );
    first.author = Some("made-up-opencode-beam".to_string());
    let mut second = msg(
        2,
        "agent",
        "[Reasoning]\nmade-up follow-up reasoning",
        json!({"message_id": "om_a2", "session_id": "os_1",
               "type": "assistant", "seq": 3}),
    );
    second.author = Some("made-up-opencode-space".to_string());
    let publication = extract_session_facts(
        &packet(
            "opencode",
            json!({"source": "opencode"}),
            vec![user, first, second],
        ),
        "opencode",
    );

    // The "[Reasoning]" markers count the delivered reasoning parts, and
    // the authors are the model aliases the connector preserved.
    assert_eq!(publication.thinking_block_count, Some(2));
    assert_eq!(
        publication.model_set,
        vec!["made-up-opencode-beam", "made-up-opencode-space"]
    );
    assert_eq!(
        publication.first_prompt.as_deref(),
        Some("made-up opencode prompt")
    );
    assert_eq!(publication.turn_count, Some(1));
    assert_eq!(publication.step_count, Some(2));
    // No tool identity survives the connector, so no tool facts exist.
    assert!(publication.tools.is_empty());
    assert_eq!(publication.file_fact_count, None);

    for field in ["chat", "thinking"] {
        let entry = coverage(&publication, field).unwrap_or_else(|| panic!("{field}"));
        assert_eq!(entry.state, "complete", "{field}: {entry:?}");
        assert!(entry.reasons.is_empty(), "{field}: {entry:?}");
    }

    // Message 1 carries a "[Tool Output]" marker: a tool part provably
    // existed and its output text is delivered inline, but the part's
    // identity, input and state are dropped (partial). Message 2 has no
    // marker, so its tool-part presence is unverifiable — the union is
    // unavailable with both reasons.
    for field in ["tools", "text_inventory", "block_inventory", "files"] {
        let entry = coverage(&publication, field).unwrap_or_else(|| panic!("{field}"));
        assert_eq!(entry.state, "unavailable", "{field}: {entry:?}");
        assert!(
            entry
                .reasons
                .iter()
                .any(|r| r == "opencode_tool_part_dropped"),
            "{field}: {entry:?}"
        );
        assert!(
            entry
                .reasons
                .iter()
                .any(|r| r == "opencode_tool_part_unverifiable"),
            "{field}: {entry:?}"
        );
    }
    for field in ["tool_exit", "tool_error"] {
        let entry = coverage(&publication, field).unwrap_or_else(|| panic!("{field}"));
        assert_eq!(entry.state, "unavailable", "{field}: {entry:?}");
        assert!(
            entry
                .reasons
                .iter()
                .any(|r| r == "opencode_tool_state_dropped"),
            "{field}: {entry:?}"
        );
        assert!(
            entry
                .reasons
                .iter()
                .any(|r| r == "opencode_tool_part_unverifiable"),
            "{field}: {entry:?}"
        );
    }

    // Zero observed compactions cannot certify the source had none: the
    // connector drops non-completed compaction rows before the packet.
    let compaction = coverage(&publication, "compaction").expect("compaction");
    assert_eq!(compaction.state, "unavailable");
    assert!(
        compaction
            .reasons
            .iter()
            .any(|r| r == "opencode_compaction_pending_dropped"),
        "compaction: {compaction:?}"
    );
    assert_eq!(publication.compaction_count, None);
}

#[test]
fn opencode_facts_marker_only_session_partial() {
    // A session whose single assistant record DID render a tool part: the
    // four inventory fields degrade to partial (output delivered, identity
    // and state dropped) and the tool verdicts stay unavailable.
    let mut first = msg(
        1,
        "agent",
        "[Tool Output]\nmade-up tool output text",
        json!({"message_id": "om_a1", "session_id": "os_1",
               "type": "assistant", "seq": 2}),
    );
    first.author = Some("made-up-opencode-beam".to_string());
    let p = packet(
        "opencode",
        json!({"source": "opencode"}),
        vec![
            msg(
                0,
                "user",
                "made-up opencode prompt",
                json!({
                    "message_id": "om_u1", "session_id": "os_1",
                    "type": "user", "seq": 1
                }),
            ),
            first,
        ],
    );
    let publication = extract_session_facts(&p, "opencode");

    assert_eq!(publication.thinking_block_count, Some(0));
    for field in ["tools", "text_inventory", "block_inventory", "files"] {
        let entry = coverage(&publication, field).unwrap_or_else(|| panic!("{field}"));
        assert_eq!(entry.state, "partial", "{field}: {entry:?}");
        assert!(
            entry
                .reasons
                .iter()
                .any(|r| r == "opencode_tool_part_dropped"),
            "{field}: {entry:?}"
        );
        assert!(
            !entry
                .reasons
                .iter()
                .any(|r| r == "opencode_tool_part_unverifiable"),
            "{field}: {entry:?}"
        );
    }
    for field in ["tool_exit", "tool_error"] {
        let entry = coverage(&publication, field).unwrap_or_else(|| panic!("{field}"));
        assert_eq!(entry.state, "unavailable", "{field}: {entry:?}");
        assert!(
            entry
                .reasons
                .iter()
                .any(|r| r == "opencode_tool_state_dropped"),
            "{field}: {entry:?}"
        );
        assert!(
            !entry
                .reasons
                .iter()
                .any(|r| r == "opencode_tool_part_unverifiable"),
            "{field}: {entry:?}"
        );
    }

    // The delivered text — including the tool output — stays fully
    // searchable through the generic chat arm: the non-noise chat region
    // maps straight onto the message's own quill document (quill_idx ==
    // message idx, indexed_text empty by design), and the connector
    // archived no tool identity, so no tools-scope region exists.
    let structure = project_session_structure(&p, &publication);
    let regions = derive_message_regions(1, &p, &structure);
    let chat = regions
        .iter()
        .find(|r| r.region_key == "m1:chat")
        .unwrap_or_else(|| panic!("m1:chat region missing: {regions:?}"));
    assert_eq!(chat.quill_idx, 1, "{chat:?}");
    assert_eq!(chat.indexed_text, None, "{chat:?}");
    assert!(
        !regions.iter().any(|r| r.scope == "tools"),
        "no tools-scope region may exist: {regions:?}"
    );
}

#[test]
fn opencode_facts_compaction_and_non_assistant_types() {
    // Completed compactions render as assistant-role summary content
    // ("[Compaction Summary]\n{summary}") — the count is observed, and per
    // the claude precedent an observed count reports through
    // compaction_count with no coverage entry. system rows deliver their
    // whole data.text.
    let mut compacted = msg(
        1,
        "agent",
        "[Compaction Summary]\nmade-up compaction summary",
        json!({"message_id": "om_c1", "session_id": "os_1",
               "type": "compaction", "seq": 2}),
    );
    compacted.author = Some("made-up-opencode-beam".to_string());
    let publication = extract_session_facts(
        &packet(
            "opencode",
            json!({"source": "opencode"}),
            vec![
                msg(
                    0,
                    "user",
                    "made-up opencode prompt",
                    json!({
                        "message_id": "om_u1", "session_id": "os_1",
                        "type": "user", "seq": 1
                    }),
                ),
                compacted,
                msg(
                    2,
                    "system",
                    "made-up system note",
                    json!({
                        "message_id": "om_s1", "session_id": "os_1",
                        "type": "system", "seq": 3
                    }),
                ),
            ],
        ),
        "opencode",
    );
    assert_eq!(publication.compaction_count, Some(1));
    assert!(
        coverage(&publication, "compaction").is_none(),
        "observed compactions report through the count only"
    );
    assert_eq!(publication.model_set, vec!["made-up-opencode-beam"]);
    let chat = coverage(&publication, "chat").expect("chat");
    assert_eq!(chat.state, "complete", "chat: {chat:?}");

    // An unknown row type is a contract change: drift on the core fields,
    // never a shape guess.
    let drift = extract_session_facts(
        &packet(
            "opencode",
            json!({"source": "opencode"}),
            vec![msg(
                0,
                "agent",
                "made-up text from an unknown row type",
                json!({
                    "message_id": "om_x1", "session_id": "os_1",
                    "type": "futureWidget", "seq": 2
                }),
            )],
        ),
        "opencode",
    );
    let tools = coverage(&drift, "tools").expect("tools");
    assert_eq!(tools.state, "partial");
    assert!(
        tools.reasons.iter().any(|r| r == "opencode_record_unknown"),
        "tools: {tools:?}"
    );

    // A non-object extra is unknown entirely.
    let missing = extract_session_facts(
        &packet(
            "opencode",
            json!({"source": "opencode"}),
            vec![msg(
                0,
                "user",
                "made-up text beside a null extra",
                Value::Null,
            )],
        ),
        "opencode",
    );
    let entry = coverage(&missing, "chat").expect("chat");
    assert_eq!(entry.state, "unavailable");
    assert!(
        entry.reasons.iter().any(|r| r == "opencode_extra_missing"),
        "chat: {entry:?}"
    );
}

#[test]
fn opencode_facts_archived_parts_verified() {
    // Post-F16 rows archive the raw parts in extra["parts"]: every part is
    // checked against the render contract, each tool part verifies into a
    // call+result fact pair (an opencode part is both sides of one call),
    // and the inventories stay complete because the archive proves them —
    // the shape of the ses_e863… blocker after a re-scan. The error part's
    // state.error text now renders ("[Tool Error]") and counts as delivered
    // source text.
    let user_row = msg(
        0,
        "user",
        "made-up opencode prompt",
        json!({
            "message_id": "om_u1", "session_id": "os_1", "type": "user", "seq": 1
        }),
    );
    let mut tool_row = msg(
        1,
        "agent",
        "[Reasoning]\nmade-up planning reasoning\n\nrunning it now\n\n\
         [Tool Output]\nmade-up shell output\n\n[Tool Error]\nmade-up exit 1",
        json!({
            "message_id": "om_a1", "session_id": "os_1",
            "type": "assistant", "seq": 2,
            "parts": [
                {"type": "reasoning", "text": "made-up planning reasoning"},
                {"type": "text", "text": "running it now"},
                {"type": "tool", "id": "prt_1", "name": "shell", "executed": false,
                 "state": {"status": "completed", "input": {"command": "make check"},
                           "content": [{"type": "text", "text": "made-up shell output"}]}},
                {"type": "tool", "id": "prt_2", "name": "edit", "executed": false,
                 "state": {"status": "error",
                           "input": {"path": "b.rs", "oldString": "x", "newString": "y"},
                           "error": "made-up exit 1"}}
            ]
        }),
    );
    tool_row.author = Some("made-up-opencode-beam".to_string());
    let mut plain_row = msg(
        2,
        "agent",
        "[Reasoning]\nmade-up wrap-up reasoning\n\nall done",
        json!({
            "message_id": "om_a2", "session_id": "os_1",
            "type": "assistant", "seq": 3,
            "parts": [
                {"type": "reasoning", "text": "made-up wrap-up reasoning"},
                {"type": "text", "text": "all done"}
            ]
        }),
    );
    plain_row.author = Some("made-up-opencode-beam".to_string());
    let publication = extract_session_facts(
        &packet(
            "opencode",
            json!({"source": "opencode"}),
            vec![user_row, tool_row, plain_row],
        ),
        "opencode",
    );

    assert_eq!(publication.extractor, "opencode-facts-v2");
    assert_eq!(publication.extractor_version, FACTS_EXTRACTOR_VERSION);

    // Every assistant row is verified: the inventory fields stay complete
    // with no degradation reasons at all.
    for field in [
        "chat",
        "thinking",
        "tools",
        "tool_error",
        "block_inventory",
        "text_inventory",
        "files",
    ] {
        let entry = coverage(&publication, field).unwrap_or_else(|| panic!("{field}"));
        assert_eq!(entry.state, "complete", "{field}: {entry:?}");
        assert!(entry.reasons.is_empty(), "{field}: {entry:?}");
    }
    // opencode records no numeric exit codes — the state status is the only
    // exit evidence, so tool_exit degrades with the shared reason.
    let tool_exit = coverage(&publication, "tool_exit").expect("tool_exit");
    assert_eq!(tool_exit.state, "unavailable", "tool_exit: {tool_exit:?}");
    assert!(
        tool_exit
            .reasons
            .iter()
            .any(|r| r == "tool_exit_not_recorded"),
        "tool_exit: {tool_exit:?}"
    );

    // Two tool parts -> two call+result facts, in call-id order.
    assert_eq!(publication.tools.len(), 2);
    assert_eq!(publication.tools[0].call_id, "prt_1");
    assert_eq!(publication.tools[0].raw_call_id, "prt_1");
    assert_eq!(publication.tools[0].name, "shell");
    assert!(publication.tools[0].has_result);
    assert_eq!(publication.tools[0].is_error, Some(false));
    assert_eq!(publication.tools[0].exit_code, None);
    assert_eq!(publication.tools[0].file_path, None);
    assert_eq!(publication.tools[0].source_idx, 1);
    assert_eq!(publication.tools[1].call_id, "prt_2");
    assert_eq!(publication.tools[1].name, "edit");
    assert!(publication.tools[1].has_result);
    assert_eq!(publication.tools[1].is_error, Some(true));
    assert_eq!(publication.tools[1].file_path.as_deref(), Some("b.rs"));
    assert_eq!(publication.tools[1].source_idx, 1);

    // Reasoning parts count exactly from the archive (no marker collisions).
    assert_eq!(publication.thinking_block_count, Some(2));
    // File facts are exact: one input.path across the verified rows.
    assert_eq!(publication.file_fact_count, Some(1));
    assert_eq!(publication.tool_error_count, Some(1));
    assert_eq!(publication.tool_calls_with_exit_status, Some(0));
}

#[test]
fn opencode_facts_error_object_message_verified() {
    // The real failed-run shape: `state.error` is an OBJECT carrying the
    // failure text under `message` (measured shape `{message, type}`,
    // status `error`), not a plain string. The extractor verifies the
    // message as delivered failure text, so the inventories stay
    // complete instead of degrading on an unreadable error shape.
    let user_row = msg(
        0,
        "user",
        "made-up opencode prompt",
        json!({
            "message_id": "om_u1", "session_id": "os_1", "type": "user", "seq": 1
        }),
    );
    let assistant = msg(
        1,
        "agent",
        "trying now\n\n[Tool Error]\nmade-up boom: denied",
        json!({
            "message_id": "om_a1", "session_id": "os_1",
            "type": "assistant", "seq": 2,
            "parts": [
                {"type": "text", "text": "trying now"},
                {"type": "tool", "id": "prt_err", "name": "shell", "executed": false,
                 "state": {"status": "error", "input": {"command": "make check"},
                           "error": {"message": "made-up boom: denied", "type": "tool_error"}}}
            ]
        }),
    );
    let publication = extract_session_facts(
        &packet(
            "opencode",
            json!({"source": "opencode"}),
            vec![user_row, assistant],
        ),
        "opencode",
    );

    assert_eq!(publication.extractor, "opencode-facts-v2");
    for field in [
        "chat",
        "thinking",
        "tools",
        "tool_error",
        "block_inventory",
        "text_inventory",
        "files",
    ] {
        let entry = coverage(&publication, field).unwrap_or_else(|| panic!("{field}"));
        assert_eq!(entry.state, "complete", "{field}: {entry:?}");
        assert!(entry.reasons.is_empty(), "{field}: {entry:?}");
    }

    // The error part verifies into one call+result fact with the failure
    // recorded from the object's message and the status.
    assert_eq!(publication.tools.len(), 1);
    let tool = &publication.tools[0];
    assert_eq!(tool.call_id, "prt_err");
    assert_eq!(tool.raw_call_id, "prt_err");
    assert_eq!(tool.name, "shell");
    assert!(tool.has_result);
    assert_eq!(tool.is_error, Some(true));
    assert_eq!(tool.exit_code, None);
    assert_eq!(tool.file_path, None);
    assert_eq!(tool.source_idx, 1);
    assert_eq!(publication.tool_error_count, Some(1));
    assert_eq!(publication.file_fact_count, Some(0));
}

#[test]
fn opencode_facts_error_object_drift_shapes() {
    // An error object with no renderable message — the `message` key
    // absent, or not a string — may hold text the render contract cannot
    // read. That is drift on the text-bearing inventories, never a guess.
    let user_row = msg(
        0,
        "user",
        "made-up opencode prompt",
        json!({
            "message_id": "om_u1", "session_id": "os_1", "type": "user", "seq": 1
        }),
    );
    let assistant = msg(
        1,
        "agent",
        "trying now",
        json!({
            "message_id": "om_a1", "session_id": "os_1",
            "type": "assistant", "seq": 2,
            "parts": [
                {"type": "text", "text": "trying now"},
                {"type": "tool", "id": "prt_e1", "name": "shell", "executed": false,
                 "state": {"status": "error", "input": {"command": "make check"},
                           "error": {"type": "no_message"}}},
                {"type": "tool", "id": "prt_e2", "name": "read", "executed": false,
                 "state": {"status": "error", "input": {"path": "z.rs"},
                           "error": {"message": 7}}}
            ]
        }),
    );
    let publication = extract_session_facts(
        &packet(
            "opencode",
            json!({"source": "opencode"}),
            vec![user_row, assistant],
        ),
        "opencode",
    );

    assert_eq!(publication.extractor, "opencode-facts-v2");
    for field in ["text_inventory", "block_inventory"] {
        let entry = coverage(&publication, field).unwrap_or_else(|| panic!("{field}"));
        assert_eq!(entry.state, "partial", "{field}: {entry:?}");
        assert!(
            entry
                .reasons
                .iter()
                .any(|r| r == "opencode_error_text_unverifiable"),
            "{field}: {entry:?}"
        );
    }
    // The parts themselves verify: identity, name and state are intact and
    // the failure status still records error-ness.
    for field in ["tools", "tool_error"] {
        let entry = coverage(&publication, field).unwrap_or_else(|| panic!("{field}"));
        assert_eq!(entry.state, "complete", "{field}: {entry:?}");
        assert!(entry.reasons.is_empty(), "{field}: {entry:?}");
    }
    assert_eq!(publication.tools.len(), 2);
    assert_eq!(publication.tools[0].is_error, Some(true));
    assert_eq!(publication.tools[1].is_error, Some(true));
    assert_eq!(publication.tool_error_count, Some(2));
}

#[test]
fn opencode_facts_archived_parts_prove_absence() {
    // The ses_ebad… blocker shape: the single assistant row holds no tool
    // part at all. With the parts archived the absence is provable, so the
    // inventories complete with an empty tool inventory instead of
    // degrading unavailable as unverifiable.
    let mut assistant = msg(
        1,
        "agent",
        "[Reasoning]\nmade-up planning reasoning\n\nthe answer",
        json!({
            "message_id": "om_a1", "session_id": "os_1",
            "type": "assistant", "seq": 2,
            "parts": [
                {"type": "reasoning", "text": "made-up planning reasoning"},
                {"type": "text", "text": "the answer"}
            ]
        }),
    );
    assistant.author = Some("made-up-opencode-beam".to_string());
    let publication = extract_session_facts(
        &packet(
            "opencode",
            json!({"source": "opencode"}),
            vec![
                msg(
                    0,
                    "user",
                    "made-up opencode prompt",
                    json!({
                        "message_id": "om_u1", "session_id": "os_1",
                        "type": "user", "seq": 1
                    }),
                ),
                assistant,
            ],
        ),
        "opencode",
    );

    for field in [
        "chat",
        "thinking",
        "tools",
        "tool_exit",
        "tool_error",
        "block_inventory",
        "text_inventory",
        "files",
    ] {
        let entry = coverage(&publication, field).unwrap_or_else(|| panic!("{field}"));
        assert_eq!(entry.state, "complete", "{field}: {entry:?}");
        assert!(entry.reasons.is_empty(), "{field}: {entry:?}");
    }
    assert!(publication.tools.is_empty());
    // No tool calls -> no file facts derivable (shared publication rule).
    assert_eq!(publication.file_fact_count, None);
    assert_eq!(publication.thinking_block_count, Some(1));
}

#[test]
fn opencode_facts_legacy_rows_verified_by_role() {
    // 1.x rows carry no `type` key: they dispatch on the packet role here.
    // The user row renders its whole text; the assistant row's archived
    // parts follow the 1.x state shape (state.id/output/title/input), so
    // the row verifies — no `opencode_record_unknown` drift on legacy
    // data. A textless tool part keeps its message alive with empty
    // content (F13's codex rule) and still verifies.
    let user_row = msg(
        0,
        "user",
        "made-up opencode prompt",
        json!({"message_id": "om_u1", "session_id": "os_1"}),
    );
    let mut assistant = msg(
        1,
        "assistant",
        "checking\n\n[Tool Output]\nmade-up read output",
        json!({
            "message_id": "om_a1", "session_id": "os_1",
            "parts": [
                {"id": "p-lt-1", "order": 0, "type": "text", "text": "checking"},
                {"id": "p-lt-2", "order": 1, "type": "tool",
                 "state": {"id": "toolu_01", "status": "completed",
                           "input": {"path": "d.rs"},
                           "output": "made-up read output", "title": "Read"}},
                {"id": "p-lt-3", "order": 2, "type": "step-start"},
                {"id": "p-lt-4", "order": 3, "type": "patch",
                 "text": "made-up patch text"}
            ]
        }),
    );
    assistant.author = Some("made-up-opencode-beam".to_string());
    let quiet = msg(
        2,
        "assistant",
        "",
        json!({
            "message_id": "om_a2", "session_id": "os_1",
            "parts": [
                {"id": "p-lt-5", "order": 0, "type": "tool",
                 "state": {"id": "toolu_02", "status": "completed",
                           "input": {"command": "pwd"}, "title": "Bash"}}
            ]
        }),
    );
    let publication = extract_session_facts(
        &packet(
            "opencode",
            json!({"source": "opencode"}),
            vec![user_row, assistant, quiet],
        ),
        "opencode",
    );

    // No unknown-record drift anywhere: legacy rows are known shapes.
    for entry in &publication.coverage {
        assert!(
            !entry.reasons.iter().any(|r| r == "opencode_record_unknown"),
            "coverage drift: {entry:?}"
        );
    }
    for field in [
        "chat",
        "thinking",
        "tools",
        "tool_error",
        "block_inventory",
        "text_inventory",
        "files",
    ] {
        let entry = coverage(&publication, field).unwrap_or_else(|| panic!("{field}"));
        assert_eq!(entry.state, "complete", "{field}: {entry:?}");
        assert!(entry.reasons.is_empty(), "{field}: {entry:?}");
    }

    // The 1.x state id anchors the fact; the part id is the raw id.
    assert_eq!(publication.tools.len(), 2);
    assert_eq!(publication.tools[0].call_id, "toolu_01");
    assert_eq!(publication.tools[0].raw_call_id, "p-lt-2");
    assert_eq!(publication.tools[0].name, "Read");
    assert!(publication.tools[0].has_result);
    assert_eq!(publication.tools[0].is_error, Some(false));
    assert_eq!(publication.tools[0].file_path.as_deref(), Some("d.rs"));
    // The textless part's fact survives on the empty-content row.
    assert_eq!(publication.tools[1].call_id, "toolu_02");
    assert_eq!(publication.tools[1].raw_call_id, "p-lt-5");
    assert_eq!(publication.tools[1].name, "Bash");
    assert_eq!(publication.tools[1].source_idx, 2);

    assert_eq!(publication.thinking_block_count, Some(0));
    assert_eq!(publication.file_fact_count, Some(1));
}

#[test]
fn opencode_facts_archived_parts_drift() {
    // Contract drift inside the parts archive: an unknown part type, a
    // text part whose text is not a string, a control part carrying text,
    // and tool parts missing their name or call identity — each degrades
    // exactly the fields it leaves unverifiable, never a guess.
    let publication = extract_session_facts(
        &packet(
            "opencode",
            json!({"source": "opencode"}),
            vec![msg(
                1,
                "agent",
                "made-up rendered text",
                json!({
                    "message_id": "om_a1", "session_id": "os_1",
                    "type": "assistant", "seq": 2,
                    "parts": [
                        {"type": "text", "text": "made-up rendered text"},
                        {"type": "futurePart"},
                        {"type": "text", "text": 7},
                        {"type": "step-finish", "text": "made-up step note"},
                        {"type": "tool", "name": "shell",
                         "state": {"status": "completed", "content": []}},
                        {"type": "tool", "id": "prt_x",
                         "state": {"status": "completed", "content": []}},
                        {"type": "tool", "id": "prt_f", "name": "read",
                         "state": {"status": "completed", "input": {},
                                   "content": [
                                       {"type": "file", "uri": "file:///made-up.png",
                                        "mime": "image/png", "text": "made-up file caption"},
                                       {"type": "futureResult",
                                        "text": "made-up future result"}
                                   ]}}
                    ]
                }),
            )],
        ),
        "opencode",
    );

    let block = coverage(&publication, "block_inventory").expect("block_inventory");
    assert_eq!(block.state, "partial", "block_inventory: {block:?}");
    assert!(
        block.reasons.iter().any(|r| r == "opencode_part_unknown"),
        "block_inventory: {block:?}"
    );
    let text_inventory = coverage(&publication, "text_inventory").expect("text_inventory");
    assert_eq!(text_inventory.state, "partial", "text: {text_inventory:?}");
    for reason in [
        "opencode_part_unknown",
        "opencode_part_text_malformed",
        "opencode_control_part_text_dropped",
        "opencode_result_text_dropped",
        "opencode_result_unknown",
    ] {
        assert!(
            text_inventory.reasons.iter().any(|r| r == reason),
            "{reason}: {text_inventory:?}"
        );
    }
    let tools_entry = coverage(&publication, "tools").expect("tools");
    assert_eq!(tools_entry.state, "partial", "tools: {tools_entry:?}");
    for reason in [
        "opencode_tool_name_missing",
        "opencode_tool_call_identity_missing",
    ] {
        assert!(
            tools_entry.reasons.iter().any(|r| r == reason),
            "{reason}: {tools_entry:?}"
        );
    }
    // Only the fully-identified part yields a fact: its result is recorded
    // (has_result true) with no text — the file item's caption is dropped
    // and the unknown item is not collected. Nothing unverifiable is
    // recorded, and no input path means no file facts.
    assert_eq!(publication.tools.len(), 1);
    assert_eq!(publication.tools[0].call_id, "prt_f");
    assert_eq!(publication.tools[0].name, "read");
    assert!(publication.tools[0].has_result);
    assert_eq!(publication.tools[0].is_error, Some(false));
    assert_eq!(publication.file_fact_count, Some(0));
    assert_eq!(publication.thinking_block_count, Some(0));
}

// ---------------------------------------------------------------------------
// Copilot (VS Code): the pinned FAD connector builds the extras itself —
// {request_id} for user rows, {request_id, model_id, cass} for assistant
// rows where cass carries token accounting plus the ingest seam's archived
// invocations ({kind:"tool", name, call_id?, arguments}). The connector
// explicitly drops thinking parts and archives no raw response parts and
// no tool results.
// ---------------------------------------------------------------------------

fn copilot_messages() -> Vec<NormalizedMessage> {
    vec![
        msg(
            0,
            "user",
            "made-up copilot prompt",
            json!({"request_id": "cr1"}),
        ),
        msg(
            1,
            "agent",
            "made-up copilot answer",
            json!({
                "request_id": "cr1",
                "model_id": "made-up-copilot-model",
                "cass": {
                    "token_usage": {"input": 10, "output": 5},
                    "token_usage_scope": "turn",
                    "tool_call_count": 1,
                    "invocations": [
                        {"kind": "tool", "name": "read_copilot_widget",
                         "call_id": "cc1",
                         "arguments": {"file_path": "/tmp/synthetic/copilot.txt"}}
                    ]
                }
            }),
        ),
    ]
}

#[test]
fn copilot_facts_invocations_thinking_and_coverage() {
    let publication = extract_session_facts(
        &packet("copilot", json!({"source": "copilot"}), copilot_messages()),
        "copilot",
    );

    // The archived invocation is the only call record: named, paired with
    // nothing, its rawInput arguments carrying a file path.
    let read = publication
        .tools
        .iter()
        .find(|t| t.call_id == "cc1")
        .expect("cc1");
    assert_eq!(read.name, "read_copilot_widget");
    assert!(!read.has_result);
    assert_eq!(
        read.file_path.as_deref(),
        Some("/tmp/synthetic/copilot.txt")
    );
    assert_eq!(read.exit_code, None);
    assert_eq!(read.is_error, None);
    assert_eq!(publication.file_fact_count, Some(1));
    assert_eq!(publication.model_set, vec!["made-up-copilot-model"]);
    assert_eq!(
        publication.first_prompt.as_deref(),
        Some("made-up copilot prompt")
    );
    assert_eq!(publication.turn_count, Some(1));
    assert_eq!(publication.step_count, Some(1));

    // The delivered text certifies chat; the connector provably drops
    // thinking parts (an explicit comment in the pinned source), so
    // thinking is unavailable, and the raw response parts are not
    // archived, so the block inventory is partial.
    let chat = coverage(&publication, "chat").expect("chat");
    assert_eq!(chat.state, "complete", "chat: {chat:?}");
    let thinking = coverage(&publication, "thinking").expect("thinking");
    assert_eq!(thinking.state, "unavailable");
    assert!(
        thinking
            .reasons
            .iter()
            .any(|r| r == "copilot_thinking_dropped_by_connector"),
        "thinking: {thinking:?}"
    );
    // Dropped thinking blocks cannot be counted.
    assert_eq!(publication.thinking_block_count, None);
    let inventory = coverage(&publication, "block_inventory").expect("block_inventory");
    assert_eq!(inventory.state, "partial");
    assert!(
        inventory
            .reasons
            .iter()
            .any(|r| r == "copilot_response_parts_dropped"),
        "block_inventory: {inventory:?}"
    );

    // No tool result is ever archived, so every call is unpaired and the
    // missing result is user-visible text the connector dropped — the
    // default scopes keep text_inventory partial (never narrowed).
    let tools = coverage(&publication, "tools").expect("tools");
    assert_eq!(tools.state, "partial");
    assert!(
        tools.reasons.iter().any(|r| r == "tool_result_missing"),
        "tools: {tools:?}"
    );
    let text = coverage(&publication, "text_inventory").expect("text_inventory");
    assert_eq!(text.state, "partial", "text_inventory: {text:?}");
    assert!(
        text.reasons.iter().any(|r| r == "tool_result_missing"),
        "text_inventory: {text:?}"
    );
    assert!(
        text.reasons
            .iter()
            .any(|r| r == "copilot_response_parts_dropped"),
        "text_inventory: {text:?}"
    );
    for field in ["tool_exit", "tool_error"] {
        let entry = coverage(&publication, field).unwrap_or_else(|| panic!("{field}"));
        assert_eq!(entry.state, "unavailable", "{field}: {entry:?}");
        assert!(
            entry
                .reasons
                .iter()
                .any(|r| r == "tool_exit_not_recorded" || r == "tool_error_not_recorded"),
            "{field}: {entry:?}"
        );
    }

    // Copilot records no compaction boundaries.
    let compaction = coverage(&publication, "compaction").expect("compaction");
    assert_eq!(compaction.state, "unavailable");
    assert!(
        compaction
            .reasons
            .iter()
            .any(|r| r == "boundary_records_not_normalized"),
        "compaction: {compaction:?}"
    );
    assert_eq!(publication.compaction_count, None);
}

#[test]
fn copilot_facts_drift_and_missing_identity() {
    // An invocation without a name and one without a call id: the same
    // identity degradations the other providers record.
    let publication = extract_session_facts(
        &packet(
            "copilot",
            json!({"source": "copilot"}),
            vec![
                msg(
                    0,
                    "user",
                    "made-up copilot prompt",
                    json!({"request_id": "cr1"}),
                ),
                msg(
                    1,
                    "agent",
                    "made-up copilot answer",
                    json!({
                        "cass": {"invocations": [
                            {"kind": "tool", "call_id": "cc2",
                             "arguments": {"query": "made-up query"}},
                            {"kind": "tool", "name": "widget_without_id"}
                        ]}
                    }),
                ),
            ],
        ),
        "copilot",
    );
    let tools = coverage(&publication, "tools").expect("tools");
    assert!(
        tools
            .reasons
            .iter()
            .any(|r| r == "copilot_tool_name_missing"),
        "tools: {tools:?}"
    );
    assert!(
        tools
            .reasons
            .iter()
            .any(|r| r == "copilot_tool_call_identity_missing"),
        "tools: {tools:?}"
    );
    for field in ["tool_exit", "tool_error"] {
        let entry = coverage(&publication, field).unwrap_or_else(|| panic!("{field}"));
        assert!(
            entry
                .reasons
                .iter()
                .any(|r| r == "copilot_tool_call_identity_missing"),
            "{field}: {entry:?}"
        );
    }

    // Unknown top-level extra keys on either role are contract drift.
    let drift = extract_session_facts(
        &packet(
            "copilot",
            json!({"source": "copilot"}),
            vec![
                msg(
                    0,
                    "user",
                    "made-up text",
                    json!({
                        "request_id": "cr9", "futureKey": true
                    }),
                ),
                msg(
                    1,
                    "agent",
                    "made-up answer",
                    json!({
                        "request_id": "cr9", "model_id": "made-up-copilot-model",
                        "futureKey": true
                    }),
                ),
            ],
        ),
        "copilot",
    );
    for field in ["chat", "tools"] {
        let entry = coverage(&drift, field).unwrap_or_else(|| panic!("{field}"));
        assert!(
            entry.reasons.iter().any(|r| r == "copilot_record_unknown"),
            "{field}: {entry:?}"
        );
    }

    // A non-object extra is unknown entirely.
    let missing = extract_session_facts(
        &packet(
            "copilot",
            json!({"source": "copilot"}),
            vec![msg(
                0,
                "user",
                "made-up text beside a null extra",
                Value::Null,
            )],
        ),
        "copilot",
    );
    let entry = coverage(&missing, "chat").expect("chat");
    assert_eq!(entry.state, "unavailable");
    assert!(
        entry.reasons.iter().any(|r| r == "copilot_extra_missing"),
        "chat: {entry:?}"
    );
}

#[test]
fn copilot_regions_index_archived_invocations() {
    let p = packet("copilot", json!({"source": "copilot"}), copilot_messages());
    let publication = extract_session_facts(&p, "copilot");
    let structure = project_session_structure(&p, &publication);
    let regions = derive_message_regions(1, &p, &structure);

    let call = regions
        .iter()
        .find(|r| r.region_key == "tool:0:cc1")
        .unwrap_or_else(|| panic!("cc1 tool region missing: {regions:?}"));
    assert_eq!(call.scope, "tools");
    assert_eq!(call.tool_name.as_deref(), Some("read_copilot_widget"));
    assert_eq!(
        call.file_path.as_deref(),
        Some("/tmp/synthetic/copilot.txt")
    );
    assert!(
        call.indexed_text
            .as_deref()
            .is_some_and(|text| text.contains("/tmp/synthetic/copilot.txt")),
        "region text: {call:?}"
    );

    // The provider gate: the same shapes under a foreign slug must not
    // grow copilot tool regions.
    let foreign = packet("junie", json!({"source": "copilot"}), copilot_messages());
    let foreign_facts = extract_session_facts(&foreign, "junie");
    let foreign_structure = project_session_structure(&foreign, &foreign_facts);
    let foreign_regions = derive_message_regions(1, &foreign, &foreign_structure);
    assert!(
        !foreign_regions
            .iter()
            .any(|r| r.tool_name.as_deref() == Some("read_copilot_widget")),
        "foreign slug must not derive copilot tool regions: {foreign_regions:?}"
    );
}

/// The F14 connector shape: the assistant extra carries the raw response
/// part array verbatim under `copilot_response_parts` (plus the seam's
/// archived invocations, which the parts supersede). Every part kind the
/// census found in real sessions is represented — synthetic text.
fn copilot_parts_messages() -> Vec<NormalizedMessage> {
    vec![
        msg(
            0,
            "user",
            "made-up copilot prompt",
            json!({"request_id": "cr1"}),
        ),
        msg(
            1,
            "agent",
            "made-up copilot answer",
            json!({
                "request_id": "cr1",
                "model_id": "made-up-copilot-model",
                "copilot_response_parts": [
                    {"kind": "mcpServersStarting", "didStartServerIds": ["madeup-server"]},
                    {"kind": "thinking", "id": "m1", "value": "made-up reasoning",
                     "generatedTitle": "made-up title",
                     "metadata": {"stopReason": "done", "vscodeReasoningDone": true}},
                    {"kind": "thinking", "id": "m2", "value": ""},
                    {"kind": "toolInvocationSerialized", "toolId": "madeup_fetch",
                     "toolCallId": "call-77", "isComplete": true,
                     "invocationMessage": "Running made-up fetch",
                     "isConfirmed": {"type": 1}, "presentation": "inline",
                     "source": {"label": "made-up ext", "type": "extension"}},
                    {"kind": "toolInvocationSerialized", "toolId": "madeup_fetch_internal",
                     "toolCallId": "call-77", "isConfirmed": {"type": 1, "reason": "made-up approval"},
                     "pastTenseMessage": {"value": "Ran made-up fetch", "isTrusted": false,
                                           "supportAlertSyntax": true, "supportHtml": false,
                                           "supportThemeIcons": false},
                     "resultDetails": ["made-up result text",
                                       {"$mid": 1, "scheme": "https", "path": "/made-up"}],
                     "source": {"label": "made-up ext", "type": "extension"}},
                    {"value": "made-up copilot answer", "baseUri": {"$mid": 1, "scheme": "file", "path": "/made-up"},
                     "supportHtml": false, "supportThemeIcons": false}
                ],
                "cass": {
                    "token_usage": {"input": 10, "output": 5},
                    "token_usage_scope": "turn",
                    "tool_call_count": 2,
                    "invocations": [
                        {"kind": "tool", "name": "read_copilot_widget", "call_id": "cc9"}
                    ]
                }
            }),
        ),
    ]
}

#[test]
fn copilot_facts_archived_parts_complete_inventory() {
    let publication = extract_session_facts(
        &packet(
            "copilot",
            json!({"source": "copilot"}),
            copilot_parts_messages(),
        ),
        "copilot",
    );

    // The archived parts supersede the seam's invocations: exactly one
    // call for the delegation pair (both parts share one toolCallId), and
    // the stale `cc9` invocation is never recorded beside it.
    assert_eq!(publication.extractor, "copilot-facts-v2");
    assert_eq!(publication.tools.len(), 1, "tools: {:?}", publication.tools);
    let call = &publication.tools[0];
    assert_eq!(call.call_id, "call-77");
    // The group's name is the first part's toolId in source order.
    assert_eq!(call.name, "madeup_fetch");
    assert!(call.has_result, "call: {call:?}");
    assert_eq!(call.exit_code, None);
    assert_eq!(call.is_error, None);
    assert_eq!(publication.file_fact_count, Some(0));

    // Thinking parts are archived now: the text-bearing one counts, the
    // empty-value one is a known empty block.
    assert_eq!(publication.thinking_block_count, Some(1));
    let thinking = coverage(&publication, "thinking").expect("thinking");
    assert_eq!(thinking.state, "complete", "thinking: {thinking:?}");

    // Every part is classified: the inventories stay complete and the
    // connector-drop marks are gone.
    for field in [
        "chat",
        "block_inventory",
        "text_inventory",
        "tools",
        "files",
        "mcp",
    ] {
        let entry = coverage(&publication, field).unwrap_or_else(|| panic!("{field}"));
        assert_eq!(entry.state, "complete", "{field}: {entry:?}");
        assert!(
            !entry
                .reasons
                .iter()
                .any(|r| { r.starts_with("copilot_") || r == "conflicting_event" }),
            "{field}: {entry:?}"
        );
    }

    // The result carries no exit code or verdict at the source.
    for field in ["tool_exit", "tool_error"] {
        let entry = coverage(&publication, field).unwrap_or_else(|| panic!("{field}"));
        assert_eq!(entry.state, "unavailable", "{field}: {entry:?}");
        assert!(
            entry
                .reasons
                .iter()
                .any(|r| r == "tool_exit_not_recorded" || r == "tool_error_not_recorded"),
            "{field}: {entry:?}"
        );
    }
}

#[test]
fn copilot_facts_parts_unknown_shape_and_content_mismatch() {
    // A part kind outside the verified contract and a markdown value the
    // connector did not join into the content: both are honest gaps, never
    // shape guesses.
    let publication = extract_session_facts(
        &packet(
            "copilot",
            json!({"source": "copilot"}),
            vec![
                msg(
                    0,
                    "user",
                    "made-up copilot prompt",
                    json!({"request_id": "cr1"}),
                ),
                msg(
                    1,
                    "agent",
                    "made-up answer",
                    json!({
                        "request_id": "cr1",
                        "copilot_response_parts": [
                            {"kind": "futurePart", "payload": "made-up future text"},
                            {"value": "made-up unjoined value"},
                            {"kind": "thinking", "value": "made-up reasoning", "surprise": true}
                        ]
                    }),
                ),
            ],
        ),
        "copilot",
    );
    for field in ["block_inventory", "text_inventory"] {
        let entry = coverage(&publication, field).unwrap_or_else(|| panic!("{field}"));
        assert_eq!(entry.state, "partial", "{field}: {entry:?}");
        assert!(
            entry.reasons.iter().any(|r| r == "copilot_part_unknown"),
            "{field}: {entry:?}"
        );
        assert!(
            entry
                .reasons
                .iter()
                .any(|r| r == "copilot_part_text_not_in_content"),
            "{field}: {entry:?}"
        );
    }
}

#[test]
fn copilot_regions_index_parts_thinking_tools_and_mcp() {
    let p = packet(
        "copilot",
        json!({"source": "copilot"}),
        copilot_parts_messages(),
    );
    let publication = extract_session_facts(&p, "copilot");
    let structure = project_session_structure(&p, &publication);
    let regions = derive_message_regions(1, &p, &structure);

    // Thinking part text (value + generatedTitle) indexes as the message's
    // thinking region.
    let thinking = regions
        .iter()
        .find(|r| r.region_key == "m1:thinking")
        .unwrap_or_else(|| panic!("m1:thinking missing: {regions:?}"));
    assert_eq!(thinking.scope, "thinking");
    let text = thinking.indexed_text.as_deref().expect("indexed");
    assert!(text.contains("made-up reasoning"), "text: {text:?}");
    assert!(text.contains("made-up title"), "text: {text:?}");

    // One tool region for the delegation group: args + rendered call
    // messages + the confirmation reason, and the recorded result text.
    let call = regions
        .iter()
        .find(|r| r.region_key == "tool:0:call-77")
        .unwrap_or_else(|| panic!("call-77 tool region missing: {regions:?}"));
    assert_eq!(call.scope, "tools");
    assert_eq!(call.tool_name.as_deref(), Some("madeup_fetch"));
    let text = call.indexed_text.as_deref().expect("indexed");
    for expected in [
        "Running made-up fetch",
        "Ran made-up fetch",
        "made-up approval",
        "made-up result text",
    ] {
        assert!(text.contains(expected), "region text: {text:?}");
    }

    // The mcpServersStarting server ids index in the tools scope.
    let mcp = regions
        .iter()
        .find(|r| r.region_key == "m1:mcp")
        .unwrap_or_else(|| panic!("m1:mcp missing: {regions:?}"));
    assert_eq!(mcp.scope, "tools");
    assert!(
        mcp.indexed_text
            .as_deref()
            .is_some_and(|t| t.contains("madeup-server"))
    );

    // The seam's archived invocations must NOT add a second call region
    // when the parts array is present.
    assert!(
        !regions
            .iter()
            .any(|r| r.tool_name.as_deref() == Some("read_copilot_widget")),
        "invocations fallback ran beside the parts: {regions:?}"
    );

    // The provider gate: the same shapes under a foreign slug must not grow
    // copilot part regions.
    let foreign = packet(
        "junie",
        json!({"source": "copilot"}),
        copilot_parts_messages(),
    );
    let foreign_facts = extract_session_facts(&foreign, "junie");
    let foreign_structure = project_session_structure(&foreign, &foreign_facts);
    let foreign_regions = derive_message_regions(1, &foreign, &foreign_structure);
    assert!(
        !foreign_regions.iter().any(|r| r.region_key == "m1:thinking"
            || r.region_key == "m1:mcp"
            || r.tool_name.as_deref() == Some("madeup_fetch")),
        "foreign slug must not derive copilot part regions: {foreign_regions:?}"
    );
}

// ---------------------------------------------------------------------------
// Publication: idempotent upsert keyed on (extractor_version, source_revision)
// inside the canonical archive.
// ---------------------------------------------------------------------------

struct Db {
    _temp: tempfile::TempDir,
    storage: FrankenStorage,
    agent_id: i64,
}

fn db() -> Result<Db> {
    verdict_db("claude_code")
}

fn verdict_db(slug: &str) -> Result<Db> {
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("archive.db");
    let storage = FrankenStorage::open(&path)?;
    // Extension profile requires the canonical schema first.
    schema::ensure_schema(storage.raw())?;
    let agent_id = storage.ensure_agent(&Agent {
        id: None,
        slug: slug.into(),
        name: slug.into(),
        version: None,
        kind: AgentKind::Cli,
    })?;
    Ok(Db {
        _temp: temp,
        storage,
        agent_id,
    })
}

fn canonical_conversation(
    agent_slug: &str,
    external_id: &str,
    metadata: Value,
    messages: Vec<Message>,
) -> Conversation {
    Conversation {
        id: None,
        agent_slug: agent_slug.to_string(),
        workspace: None,
        external_id: Some(external_id.to_string()),
        title: Some("t".into()),
        source_path: format!("/tmp/{external_id}.jsonl").into(),
        started_at: Some(1),
        ended_at: Some(2),
        approx_tokens: None,
        metadata_json: metadata,
        source_id: "local".into(),
        origin_host: None,
        messages,
    }
}

fn can_msg(idx: i64, role: MessageRole, content: &str, extra: Value) -> Message {
    Message {
        id: None,
        idx,
        role,
        author: None,
        created_at: Some(idx),
        content: content.to_string(),
        extra_json: extra,
        snippets: Vec::new(),
    }
}

#[allow(clippy::type_complexity)]
fn fact_row(
    db: &Db,
    conversation_id: i64,
) -> Result<(
    i64,
    i64,
    String,
    Option<i64>,
    Option<i64>,
    Option<String>,
    Option<String>,
)> {
    let row = db.storage.raw().query_row(&format!(
        "SELECT extractor_version, source_revision, coverage_state, \
         parent_conversation_id, thinking_block_count, task_category, first_prompt \
         FROM viewer_session_facts WHERE conversation_id = {conversation_id}"
    ))?;
    Ok((
        row.get_typed(0)?,
        row.get_typed(1)?,
        row.get_typed(2)?,
        row.get_typed(3)?,
        row.get_typed(4)?,
        row.get_typed(5)?,
        row.get_typed(6)?,
    ))
}

#[test]
fn publish_is_idempotent_replace_and_resolves_parent() -> Result<()> {
    let db = db()?;

    // Parent session: external_id is the path-derived identity the Claude
    // connector emits (relative path under the projects root).
    let parent = canonical_conversation(
        "claude_code",
        "-work/proj/parent-sess.jsonl",
        json!({"source": "claude_code"}),
        vec![can_msg(0, MessageRole::User, "hi", json!({}))],
    );
    let parent_id = db
        .storage
        .insert_conversation_tree(db.agent_id, None, &parent)?
        .conversation_id;

    let packet = claude_packet();
    let publication = extract_session_facts(&packet, "claude_code");

    let child = canonical_conversation(
        "claude_code",
        "-work/proj/parent-sess/subagents/agent-1.jsonl",
        json!({"source": "claude_code", "sidechain": true, "parentSessionId": "parent-sess"}),
        packet
            .payload
            .messages
            .iter()
            .map(|m| {
                can_msg(
                    m.idx,
                    match m.role.as_str() {
                        "user" => MessageRole::User,
                        "tool" => MessageRole::Tool,
                        "system" => MessageRole::System,
                        _ => MessageRole::Agent,
                    },
                    &m.content,
                    m.extra_json.clone(),
                )
            })
            .collect(),
    );
    let child_id = db
        .storage
        .insert_conversation_tree(db.agent_id, None, &child)?
        .conversation_id;

    let outcome = publish_session_facts(db.storage.raw(), child_id, &publication)?;
    ensure!(outcome == FactPublishOutcome::Published, "first publish");

    let (version, revision, state, parent, thinking, category, prompt) = fact_row(&db, child_id)?;
    ensure!(version == FACTS_EXTRACTOR_VERSION, "extractor_version");
    ensure!(revision == publication.source_revision, "source_revision");
    ensure!(state == publication.coverage_state, "coverage_state");
    ensure!(
        parent == Some(parent_id),
        "parent resolved to {parent_id:?}, got {parent:?}"
    );
    ensure!(thinking == Some(1), "thinking_block_count");
    ensure!(category.as_deref() == Some("testing"), "task_category");
    ensure!(
        prompt.as_deref() == Some("please fix the flaky test"),
        "first_prompt"
    );

    // Unchanged content: skip, row untouched (same revision, no rewrite).
    let outcome = publish_session_facts(db.storage.raw(), child_id, &publication)?;
    ensure!(
        outcome == FactPublishOutcome::SkippedUnchanged,
        "unchanged skip"
    );

    // Changed content: deterministic replace with the new source revision.
    let mut changed = packet;
    changed.payload.messages.push(
        coding_agent_search::model::conversation_packet::ConversationPacketMessage {
            message_id: None,
            idx: 10,
            role: "user".to_string(),
            author: None,
            created_at: Some(1_700_000_000_010),
            content: "and reformat".to_string(),
            extra_json: json!({"type": "user", "uuid": "u9"}),
            snippets: Vec::new(),
        },
    );
    changed.hashes.semantic_hash = format!("f{}", &changed.hashes.semantic_hash[1..]);
    let changed_pub = extract_session_facts(&changed, "claude_code");
    ensure!(
        changed_pub.source_revision != publication.source_revision,
        "content change must move source_revision"
    );
    let outcome = publish_session_facts(db.storage.raw(), child_id, &changed_pub)?;
    ensure!(outcome == FactPublishOutcome::Published, "changed replace");
    let (_, new_revision, _, _, _, _, _) = fact_row(&db, child_id)?;
    ensure!(
        new_revision == changed_pub.source_revision,
        "replaced revision"
    );
    Ok(())
}

#[test]
fn provider_port_version_replaces_unchanged_baseline_facts() -> Result<()> {
    let db = db()?;
    let conv = canonical_conversation(
        "claude_code",
        "facts-version-upgrade",
        json!({}),
        vec![can_msg(0, MessageRole::User, "hi", json!({}))],
    );
    let id = db
        .storage
        .insert_conversation_tree(db.agent_id, None, &conv)?
        .conversation_id;
    let current = extract_session_facts(&claude_packet(), "claude_code");
    assert!(current.extractor_version > 14);
    let mut baseline = current.clone();
    baseline.extractor_version = 14;
    baseline.is_subagent = None;
    assert_eq!(
        publish_session_facts(db.storage.raw(), id, &baseline)?,
        FactPublishOutcome::Published
    );
    assert_eq!(
        publish_session_facts(db.storage.raw(), id, &current)?,
        FactPublishOutcome::Published,
        "unchanged packet bytes must not preserve facts from the previous extractor"
    );
    assert_eq!(fact_row(&db, id)?.0, FACTS_EXTRACTOR_VERSION);
    assert_eq!(
        publish_session_facts(db.storage.raw(), id, &current)?,
        FactPublishOutcome::SkippedUnchanged
    );
    Ok(())
}

#[test]
fn publish_reports_missing_extension_profile() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("bare.db");
    let storage = FrankenStorage::open(&path)?;
    let publication = extract_session_facts(&claude_packet(), "claude_code");
    let outcome = publish_session_facts(storage.raw(), 1, &publication)?;
    ensure!(
        outcome == FactPublishOutcome::ExtensionNotInstalled,
        "unextended archive must report, not fail"
    );
    Ok(())
}

// ---------------------------------------------------------------------------
// Task 8: stable steps/turns/tools projection anchored to canonical messages
// (spec decision 4: no duplicate whole-trajectory storage; structural records
// anchored to canonical messages with proven offsets).
// ---------------------------------------------------------------------------

use coding_agent_search::viewer_extensions::projection::{
    PROJECTION_VERSION, ProjectionPublishOutcome, project_session_structure,
    publish_session_structure, publish_structure_for_canonical_best_effort,
};

fn members(
    structure: &coding_agent_search::viewer_extensions::projection::StructuralPublication,
    step_index: i64,
) -> Vec<(i64, &str)> {
    structure
        .steps
        .iter()
        .filter(|l| l.step_index == step_index && matches!(l.scope.as_str(), "member" | "result"))
        .map(|l| (l.source_idx, l.scope.as_str()))
        .collect()
}

fn parts(
    structure: &coding_agent_search::viewer_extensions::projection::StructuralPublication,
    step_index: i64,
) -> Vec<(&str, Option<&str>, i64)> {
    structure
        .steps
        .iter()
        .filter(|l| l.step_index == step_index && !matches!(l.scope.as_str(), "member" | "result"))
        .map(|l| (l.scope.as_str(), l.call_id.as_deref(), l.source_idx))
        .collect()
}

#[test]
fn projection_claude_merges_stream_and_splits_blocks() {
    let packet = claude_packet();
    let facts = extract_session_facts(&packet, "claude_code");
    let structure = project_session_structure(&packet, &facts);

    // Two surviving steps: the user turn and ONE merged logical reply
    // (a1..a4 share requestId/message.id despite interleaved tool results).
    let step_indices: BTreeSet<i64> = structure.steps.iter().map(|l| l.step_index).collect();
    assert_eq!(
        step_indices,
        BTreeSet::from([1, 2]),
        "{:?}",
        structure.steps
    );

    // Step 1: uuid-dedup folds the identical u1 records — both physical
    // messages remain member provenance of the same step.
    let step1 = members(&structure, 1);
    assert_eq!(
        step1,
        vec![(0, "member"), (1, "member")],
        "merged uuid provenance: {step1:?}"
    );
    let step1_parts = parts(&structure, 1);
    assert_eq!(step1_parts, vec![("text", None, 0)], "{step1_parts:?}");

    // Step 2: merged reply — members 3,4,8,9 plus absorbed verified
    // results 5,6; the orphan result (idx 7) is never absorbed.
    let step2 = members(&structure, 2);
    assert_eq!(
        step2,
        vec![
            (3, "member"),
            (4, "member"),
            (8, "member"),
            (9, "member"),
            (5, "result"),
            (6, "result"),
        ],
        "merged step provenance: {step2:?}"
    );

    // Parts: thinking dedup'd once across the merge, tool_use dedup by id
    // (toolu_1 appears twice), the conflicting toolu_dup stays recorded
    // (unverified — no viewer_tool_calls row claims it).
    let step2_parts = parts(&structure, 2);
    let kinds: Vec<&str> = step2_parts.iter().map(|p| p.0).collect();
    assert_eq!(
        kinds,
        vec!["thinking", "tool_call", "tool_call", "tool_call"],
        "{step2_parts:?}"
    );
    let calls: Vec<Option<&str>> = step2_parts.iter().map(|p| p.1).collect();
    assert_eq!(
        calls,
        vec![None, Some("toolu_1"), Some("toolu_2"), Some("toolu_dup")]
    );

    // Conflicting uuid pair produced no step and is reported.
    assert!(
        structure
            .warnings
            .iter()
            .any(|w| w.contains("conflicting_event")),
        "warnings: {:?}",
        structure.warnings
    );

    // Verified links carry exact anchors: the call's recording message and
    // the claimed result record (never positional).
    let t1 = structure
        .tool_calls
        .iter()
        .find(|t| t.call_id == "toolu_1")
        .expect("toolu_1 link");
    assert_eq!(t1.step_index, Some(2));
    assert_eq!(t1.call_idx, 3);
    assert_eq!(t1.result_idx, Some(5));
    let t2 = structure
        .tool_calls
        .iter()
        .find(|t| t.call_id == "toolu_2")
        .expect("toolu_2 link");
    assert_eq!(t2.result_idx, Some(6));

    // Turns: user turn then one ai turn.
    let turn_kinds: Vec<&str> = structure
        .turns
        .iter()
        .map(|t| t.turn_kind.as_str())
        .collect();
    assert_eq!(turn_kinds, vec!["user", "ai"], "{:?}", structure.turns);
    assert_eq!(structure.turns[0].step_count, 1);
    assert_eq!(structure.turns[1].step_count, 1);

    // Stable across re-computation (reindex determinism).
    let again = project_session_structure(&packet, &facts);
    assert_eq!(structure.steps, again.steps);
    assert_eq!(structure.turns, again.turns);
    assert_eq!(structure.tool_calls, again.tool_calls);
}

#[test]
fn cursor_projection_cass_invocations_are_tool_call_parts() {
    // Cursor transcript tool messages archive their tool_use blocks under
    // `cass.invocations` (the connector lifts every block; the ingest merge
    // writes the envelope). For cursor that single-cass-key envelope is
    // NOT a compaction skeleton — the invocations are the recorded calls —
    // so the derived block inventory carries one tool_call part per
    // invocation, call ids preserved, instead of degrading the record to
    // its flattened text.
    let packet = packet(
        "cursor",
        json!({"source": "cursor"}),
        vec![
            msg(
                0,
                "user",
                "synthetic prompt",
                json!({"type": 1, "rawText": "synthetic prompt", "bubbleId": "b1"}),
            ),
            msg(
                1,
                "assistant",
                "[Tool: read_file - /tmp/synthetic.txt] [Tool: bash - ls /tmp]",
                json!({"cass": {"invocations": [
                    {"kind": "tool", "call_id": "call_synth_1", "name": "read_file",
                     "input": {"file_path": "/tmp/synthetic.txt"}},
                    {"kind": "tool", "call_id": "call_synth_2", "name": "bash",
                     "input": {"command": "ls /tmp"}},
                ]}}),
            ),
        ],
    );
    let facts = extract_session_facts(&packet, "cursor");
    let structure = project_session_structure(&packet, &facts);

    // Step 2 is the assistant turn: exactly one tool_call part per
    // invocation, in recorded order; the flattened content is not
    // double-counted as a text part beside them.
    assert_eq!(
        parts(&structure, 2),
        vec![
            ("tool_call", Some("call_synth_1"), 1),
            ("tool_call", Some("call_synth_2"), 1),
        ],
        "{:?}",
        structure.steps
    );
}

#[test]
fn codex_projection_compacted_skeleton_stays_text_only() {
    // Codex compaction skeletons keep the flattened-text-only projection:
    // for codex the single-cass-key envelope means the raw response record
    // was compacted away, so only the flattened text remains projectable.
    let packet = packet(
        "codex",
        json!({"source": "codex"}),
        vec![msg(
            0,
            "assistant",
            "synthetic compacted codex reply",
            json!({"cass": {"model": "synthetic-model"}}),
        )],
    );
    let facts = extract_session_facts(&packet, "codex");
    let structure = project_session_structure(&packet, &facts);

    assert_eq!(
        parts(&structure, 1),
        vec![("text", None, 0)],
        "{:?}",
        structure.steps
    );
}

#[test]
fn projection_codex_compaction_boundary_and_result_claims() {
    let packet = codex_packet();
    let facts = extract_session_facts(&packet, "codex");
    let structure = project_session_structure(&packet, &facts);

    // Steps: user@1, call@2, reasoning@4, boundary@5, call@6, reasoning@9.
    // session_meta(idx0) is noise; outputs idx3/7/8 produce no step;
    // encrypted reasoning idx10 produces no step.
    let steps: Vec<(i64, i64, &str)> = structure
        .steps
        .iter()
        .filter(|l| l.scope == "member")
        .map(|l| (l.step_index, l.source_idx, l.step_kind.as_str()))
        .collect();
    assert_eq!(
        steps,
        vec![
            (1, 1, "user_message"),
            (2, 2, "turn"),
            (3, 4, "turn"),
            (4, 5, "compact_boundary"),
            (5, 6, "turn"),
            (6, 9, "turn"),
        ],
        "{steps:?}"
    );

    // Turns: user / ai(steps 2-3) / boundary / ai(steps 5-6).
    let turns: Vec<(i64, &str, i64, i64)> = structure
        .turns
        .iter()
        .map(|t| {
            (
                t.turn_index,
                t.turn_kind.as_str(),
                t.first_step_index,
                t.step_count,
            )
        })
        .collect();
    assert_eq!(
        turns,
        vec![
            (0, "user", 1, 1),
            (1, "ai", 2, 2),
            (2, "compact_boundary", 4, 1),
            (3, "ai", 5, 2),
        ],
        "{turns:?}"
    );

    // The pre-boundary call claims idx3; the segment-qualified post call
    // claims idx7 — never the replayed identical result at idx8.
    let pre = structure
        .tool_calls
        .iter()
        .find(|t| t.call_id == "call_1")
        .expect("pre call");
    assert_eq!(pre.result_idx, Some(3));
    assert_eq!(pre.step_index, Some(2));
    let post = structure
        .tool_calls
        .iter()
        .find(|t| t.call_id.starts_with("codex-segment:"))
        .expect("post call");
    assert_eq!(
        post.result_idx,
        Some(7),
        "post result must be idx7 not the replay idx8"
    );
    assert_eq!(post.step_index, Some(5));
    assert_eq!(post.turn_index, Some(3));

    // Reasoning steps carry thinking parts; encrypted reasoning none.
    assert!(
        parts(&structure, 3).iter().any(|p| p.0 == "thinking"),
        "reasoning step part: {:?}",
        parts(&structure, 3)
    );
    assert!(
        parts(&structure, 6).iter().any(|p| p.0 == "thinking"),
        "agent_reasoning step part"
    );
}

#[test]
fn projection_sparse_index_and_opaque_remote_source() {
    let provenance = ConversationPacketProvenance {
        source_id: "mirror-1".to_string(),
        origin_kind: "remote".to_string(),
        origin_host: Some("builder".to_string()),
    };
    let conv = NormalizedConversation {
        agent_slug: "antigravity".to_string(),
        external_id: Some("remote-ext".to_string()),
        title: Some("r".to_string()),
        workspace: None,
        source_path: "/remote/sess.ag".into(),
        started_at: Some(1),
        ended_at: Some(2),
        metadata: json!({"source": "antigravity"}),
        messages: vec![
            msg(0, "user", "remote ask", json!({})),
            msg(40, "assistant", "remote reply", json!({"thinking": "t"})),
            msg(90, "assistant", "tail", json!({})),
        ],
    };
    let packet =
        coding_agent_search::connectors::packet_bridge::conversation_packet_from_normalized(
            &conv, provenance,
        );
    let facts = extract_session_facts(&packet, "antigravity");
    let structure = project_session_structure(&packet, &facts);

    // Sparse idx: steps stay sequential; anchors keep the recorded idx
    // and fall back to `i<idx>` source keys (no canonical ids in a
    // normalized packet).
    let steps: Vec<(i64, i64, &str)> = structure
        .steps
        .iter()
        .filter(|l| l.scope == "member")
        .map(|l| (l.step_index, l.source_idx, l.source_key.as_str()))
        .collect();
    assert_eq!(
        steps,
        vec![(1, 0, "i0"), (2, 40, "i40"), (3, 90, "i90")],
        "{steps:?}"
    );
    assert!(
        structure.steps.iter().all(|l| l.message_id.is_none()),
        "normalized packet carries no canonical ids"
    );
    let turn_kinds: Vec<&str> = structure
        .turns
        .iter()
        .map(|t| t.turn_kind.as_str())
        .collect();
    assert_eq!(turn_kinds, vec!["user", "ai"]);
}

#[test]
fn projection_publish_is_idempotent_replace_with_anchors() -> Result<()> {
    let db = db()?;
    let packet = claude_packet();
    let conv = canonical_conversation(
        "claude_code",
        "proj-ext",
        json!({"source": "claude_code", "sidechain": true, "parentSessionId": "p"}),
        packet
            .payload
            .messages
            .iter()
            .map(|m| {
                can_msg(
                    m.idx,
                    match m.role.as_str() {
                        "user" => MessageRole::User,
                        "tool" => MessageRole::Tool,
                        "system" => MessageRole::System,
                        _ => MessageRole::Agent,
                    },
                    &m.content,
                    m.extra_json.clone(),
                )
            })
            .collect(),
    );
    let conversation_id = db
        .storage
        .insert_conversation_tree(db.agent_id, None, &conv)?
        .conversation_id;

    let facts = extract_session_facts(&packet, "claude_code");
    let structure = project_session_structure(&packet, &facts);

    let db_size = |db: &Db| -> u64 {
        ["archive.db", "archive.db-wal", "archive.db-shm"]
            .iter()
            .map(|name| {
                std::fs::metadata(db._temp.path().join(name))
                    .map(|m| m.len())
                    .unwrap_or(0)
            })
            .sum()
    };
    let _ = db.storage.raw().execute("PRAGMA wal_checkpoint(TRUNCATE)");
    let size_before = db_size(&db);
    let outcome = publish_session_structure(db.storage.raw(), conversation_id, &structure)?;
    ensure!(
        outcome == ProjectionPublishOutcome::Published,
        "first publish"
    );
    let _ = db.storage.raw().execute("PRAGMA wal_checkpoint(TRUNCATE)");
    let size_after = db_size(&db);
    let body_bytes: usize = conv.messages.iter().map(|m| m.content.len()).sum();
    eprintln!(
        "projection disk overhead: {} link rows for {} messages \
         ({} message-body bytes): db+wal {} -> {} bytes (+{})",
        structure.steps.len() + structure.turns.len() + structure.tool_calls.len(),
        conv.messages.len(),
        body_bytes,
        size_before,
        size_after,
        size_after.saturating_sub(size_before)
    );

    // Anchors resolved through the canonical idx→id join; source_key
    // flips to `m<id>` form once ids exist.
    let rows = db.storage.raw().query(
        "SELECT step_index,scope,source_idx,message_id,source_key \
         FROM viewer_step_links WHERE conversation_id = 1 ORDER BY step_index, link_index",
    )?;
    ensure!(!rows.is_empty(), "step links persisted");
    let merged_members: Vec<i64> = rows
        .iter()
        .filter(|r| {
            r.get_typed::<i64>(0).unwrap() == 2 && r.get_typed::<String>(1).unwrap() == "member"
        })
        .map(|r| r.get_typed(2).unwrap())
        .collect();
    ensure!(
        merged_members == vec![3, 4, 8, 9],
        "merged member idxs: {merged_members:?}"
    );
    ensure!(
        rows.iter()
            .all(|r| r.get_typed::<Option<i64>>(3).unwrap().is_some()),
        "every link resolves a canonical message_id"
    );
    let key: String = rows[0].get_typed(4)?;
    ensure!(key.starts_with('m'), "resolved source_key: {key}");

    let tool_rows = db.storage.raw().query(
        "SELECT call_id,result_idx FROM viewer_tool_calls WHERE conversation_id = 1 ORDER BY ordinal",
    )?;
    let tool_map: Vec<(String, Option<i64>)> = tool_rows
        .iter()
        .map(|r| (r.get_typed(0).unwrap(), r.get_typed(1).unwrap()))
        .collect();
    ensure!(
        tool_map
            == vec![
                ("toolu_1".to_string(), Some(5)),
                ("toolu_2".to_string(), Some(6))
            ],
        "tool links: {tool_map:?}"
    );

    // Marker + logical projection revision.
    let marker = db.storage.raw().query_row(
        "SELECT projection_version, source_revision FROM viewer_session_projection \
         WHERE conversation_id = 1",
    )?;
    ensure!(
        marker.get_typed::<i64>(0)? == PROJECTION_VERSION,
        "projection_version"
    );
    let revision: i64 = db
        .storage
        .raw()
        .query_row("SELECT projection_revision FROM viewer_revisions WHERE id = 1")?
        .get_typed(0)?;
    ensure!(revision == 1, "projection_revision bumped once: {revision}");

    // Unchanged content: skip, no rewrite, no second bump.
    let outcome = publish_session_structure(db.storage.raw(), conversation_id, &structure)?;
    ensure!(outcome == ProjectionPublishOutcome::SkippedUnchanged);
    let revision: i64 = db
        .storage
        .raw()
        .query_row("SELECT projection_revision FROM viewer_revisions WHERE id = 1")?
        .get_typed(0)?;
    ensure!(revision == 1, "skip must not bump: {revision}");

    // Changed content: deterministic replace.
    let mut changed = packet;
    changed.payload.messages.push(
        coding_agent_search::model::conversation_packet::ConversationPacketMessage {
            message_id: None,
            idx: 11,
            role: "user".to_string(),
            author: None,
            created_at: Some(1_700_000_000_011),
            content: "and reformat".to_string(),
            extra_json: json!({"type": "user", "uuid": "u9"}),
            snippets: Vec::new(),
        },
    );
    changed.hashes.semantic_hash = format!("f{}", &changed.hashes.semantic_hash[1..]);
    let changed_facts = extract_session_facts(&changed, "claude_code");
    let changed_structure = project_session_structure(&changed, &changed_facts);
    let outcome = publish_session_structure(db.storage.raw(), conversation_id, &changed_structure)?;
    ensure!(outcome == ProjectionPublishOutcome::Published, "replace");
    let steps: Vec<i64> = db
        .storage
        .raw()
        .query("SELECT DISTINCT step_index FROM viewer_step_links WHERE conversation_id = 1 ORDER BY step_index")?
        .iter()
        .map(|r| r.get_typed(0).unwrap())
        .collect();
    ensure!(steps == vec![1, 2, 3], "replaced steps: {steps:?}");

    // Best-effort ingest path: builds packet + facts itself.
    publish_structure_for_canonical_best_effort(db.storage.raw(), &conv, conversation_id);
    let count: i64 = db
        .storage
        .raw()
        .query_row("SELECT COUNT(*) FROM viewer_step_links WHERE conversation_id = 1")?
        .get_typed(0)?;
    ensure!(count > 0, "best-effort publish persists links");
    Ok(())
}

#[test]
fn projection_publish_reports_missing_extension_profile() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("bare-projection.db");
    let storage = FrankenStorage::open(&path)?;
    let packet = claude_packet();
    let facts = extract_session_facts(&packet, "claude_code");
    let structure = project_session_structure(&packet, &facts);
    let outcome = publish_session_structure(storage.raw(), 1, &structure)?;
    ensure!(
        outcome == ProjectionPublishOutcome::ExtensionNotInstalled,
        "unextended archive must report, not fail"
    );
    Ok(())
}

// ---------------------------------------------------------------------------
// Codex subagent parent resolution: metadata.is_subagent / metadata.parent_id
// name the parent rollout thread UUID. Resolution is basename-exact, scoped to
// one provider/source cohort, and intentionally conservative when zero or
// several archive rows can satisfy the evidence. Synthetic fixtures only.
// ---------------------------------------------------------------------------

fn verdict_packet(slug: &str, metadata: Value) -> ConversationPacket {
    packet(slug, metadata, vec![msg(0, "user", "hello", json!({}))])
}

fn publish_verdict(db: &Db, slug: &str, external_id: &str, metadata: Value) -> Result<i64> {
    let conv = canonical_conversation(
        slug,
        external_id,
        metadata.clone(),
        vec![can_msg(0, MessageRole::User, "hello", json!({}))],
    );
    let conv_id = db
        .storage
        .insert_conversation_tree(db.agent_id, None, &conv)?
        .conversation_id;
    let publication = extract_session_facts(&verdict_packet(slug, metadata), slug);
    let outcome = publish_session_facts(db.storage.raw(), conv_id, &publication)?;
    ensure!(outcome == FactPublishOutcome::Published, "verdict publish");
    Ok(conv_id)
}

/// (is_subagent, parent_conversation_id, coverage manifest) for one session.
fn verdict_facts(db: &Db, conversation_id: i64) -> Result<(Option<i64>, Option<i64>, Value)> {
    let row = db.storage.raw().query_row(&format!(
        "SELECT is_subagent, parent_conversation_id, coverage_detail_json \
         FROM viewer_session_facts WHERE conversation_id = {conversation_id}"
    ))?;
    let detail: String = row.get_typed(2)?;
    Ok((
        row.get_typed(0)?,
        row.get_typed(1)?,
        serde_json::from_str(&detail)?,
    ))
}

const CODEX_THREAD_UUID: &str = "01a1d1b4-aaaa-bbbb-cccc-000000000001";
const CODEX_CONT_UUID: &str = "019c9999-dddd-eeee-ffff-000000000002";

fn codex_original_rollout() -> String {
    format!("2026-11-12/rollout-2026-11-12T22-40-18-{CODEX_THREAD_UUID}")
}

fn codex_continuation_rollout() -> String {
    format!("2026-11-12/rollout-2026-11-12T23-00-00-{CODEX_THREAD_UUID}_{CODEX_CONT_UUID}")
}

fn publish_codex_child(db: &Db) -> Result<i64> {
    publish_verdict(
        db,
        "codex",
        "child-thread-ext",
        json!({"is_subagent": true, "parent_id": CODEX_THREAD_UUID}),
    )
}

fn publish_codex_parent(db: &Db, external_id: &str) -> Result<i64> {
    publish_verdict(db, "codex", external_id, json!({"is_subagent": false}))
}

#[test]
fn subagent_verdict_codex_resolves_merged_paginated_thread_parent() -> Result<()> {
    let db = verdict_db("codex")?;
    // A merged paginated thread keeps the ORIGINAL segment's extensionless
    // external_id and records its segment provenance in metadata.
    let parent_ext = codex_original_rollout();
    let parent_id = publish_verdict(
        &db,
        "codex",
        &parent_ext,
        json!({
            "is_subagent": false,
            "thread_id": CODEX_THREAD_UUID,
            "segment_count": 2,
            "segments": [
                {"path": format!("/tmp/{parent_ext}.jsonl"), "kind": "original"},
                {"path": format!("/tmp/{}.jsonl", codex_continuation_rollout()), "kind": "continuation"}
            ]
        }),
    )?;
    let child_id = publish_codex_child(&db)?;
    let (is_sub, link, detail) = verdict_facts(&db, child_id)?;
    ensure!(is_sub == Some(1), "codex subagent verdict: {is_sub:?}");
    ensure!(
        link == Some(parent_id),
        "the merged thread's original external_id must resolve: {link:?}"
    );
    ensure!(detail["parent"]["resolution"] == "resolved", "{detail}");
    Ok(())
}

#[test]
fn subagent_verdict_codex_resolves_continuation_headed_parent() -> Result<()> {
    let db = verdict_db("codex")?;
    // Only the continuation segment survives: the external_id is headed
    // by the original thread UUID and suffixed with the continuation UUID.
    let parent_id = publish_codex_parent(&db, &codex_continuation_rollout())?;
    let child_id = publish_codex_child(&db)?;
    let (is_sub, link, detail) = verdict_facts(&db, child_id)?;
    ensure!(is_sub == Some(1));
    ensure!(
        link == Some(parent_id),
        "continuation-headed parent must resolve: {link:?}"
    );
    ensure!(detail["parent"]["resolution"] == "resolved", "{detail}");
    Ok(())
}

#[test]
fn subagent_verdict_codex_late_parent_resolved_by_fixup() -> Result<()> {
    let db = verdict_db("codex")?;
    let child_id = publish_codex_child(&db)?;
    let (_, link, detail) = verdict_facts(&db, child_id)?;
    ensure!(link.is_none(), "child before parent stays NULL: {link:?}");
    ensure!(detail["parent"]["resolution"] == "unresolved", "{detail}");

    let parent_ext = codex_original_rollout();
    let parent_id = publish_codex_parent(&db, &parent_ext)?;
    let claimed =
        fixup_pending_parent_links(db.storage.raw(), parent_id, "codex", "local", &parent_ext)?;
    ensure!(
        claimed == 1,
        "late codex parent must claim its child: {claimed}"
    );
    let (_, link, detail) = verdict_facts(&db, child_id)?;
    ensure!(link == Some(parent_id), "fixup must resolve: {link:?}");
    ensure!(detail["parent"]["resolution"] == "resolved", "{detail}");
    Ok(())
}

#[test]
fn subagent_verdict_codex_late_continuation_parent_resolved_by_fixup() -> Result<()> {
    let db = verdict_db("codex")?;
    let child_id = publish_codex_child(&db)?;
    let parent_ext = codex_continuation_rollout();
    let parent_id = publish_codex_parent(&db, &parent_ext)?;
    let claimed =
        fixup_pending_parent_links(db.storage.raw(), parent_id, "codex", "local", &parent_ext)?;
    ensure!(
        claimed == 1,
        "late continuation parent must claim: {claimed}"
    );
    let (_, link, detail) = verdict_facts(&db, child_id)?;
    ensure!(link == Some(parent_id));
    ensure!(detail["parent"]["resolution"] == "resolved", "{detail}");
    Ok(())
}

#[test]
fn subagent_verdict_codex_multiple_parents_stay_unknown_and_unclaimed() -> Result<()> {
    let db = verdict_db("codex")?;
    let first_ext = codex_original_rollout();
    let second_ext = format!("2026-11-13/rollout-2026-11-13T08-00-00-{CODEX_THREAD_UUID}");
    let first_parent = publish_codex_parent(&db, &first_ext)?;
    publish_codex_parent(&db, &second_ext)?;
    let child_id = publish_codex_child(&db)?;
    let (_, link, detail) = verdict_facts(&db, child_id)?;
    ensure!(
        link.is_none(),
        "two matching parents must stay NULL: {link:?}"
    );
    ensure!(detail["parent"]["resolution"] == "ambiguous", "{detail}");

    // The late-parent fixup must not overwrite a deliberate ambiguity with
    // whichever matching parent happens to invoke it.
    let claimed =
        fixup_pending_parent_links(db.storage.raw(), first_parent, "codex", "local", &first_ext)?;
    ensure!(
        claimed == 0,
        "ambiguous child must stay unclaimed: {claimed}"
    );
    let (_, link, detail) = verdict_facts(&db, child_id)?;
    ensure!(link.is_none());
    ensure!(detail["parent"]["resolution"] == "ambiguous", "{detail}");
    Ok(())
}

#[test]
fn subagent_verdict_codex_unresolved_then_two_parents_mark_ambiguous() -> Result<()> {
    let db = verdict_db("codex")?;
    // Child first, then two matching parents before fixup: the fixup
    // re-evaluates the current set instead of trusting its own parent row.
    let child_id = publish_codex_child(&db)?;
    let (_, link, detail) = verdict_facts(&db, child_id)?;
    ensure!(link.is_none());
    ensure!(detail["parent"]["resolution"] == "unresolved", "{detail}");

    let first_ext = codex_original_rollout();
    let first_parent = publish_codex_parent(&db, &first_ext)?;
    let second_ext = format!("2026-11-13/rollout-2026-11-13T08-00-00-{CODEX_THREAD_UUID}");
    publish_codex_parent(&db, &second_ext)?;
    let claimed =
        fixup_pending_parent_links(db.storage.raw(), first_parent, "codex", "local", &first_ext)?;
    ensure!(claimed == 0, "two current matches must not be claimed");
    let (_, link, detail) = verdict_facts(&db, child_id)?;
    ensure!(link.is_none());
    ensure!(detail["parent"]["resolution"] == "ambiguous", "{detail}");
    Ok(())
}

#[test]
fn subagent_verdict_codex_ancestor_directory_uuid_not_parent() -> Result<()> {
    let db = verdict_db("codex")?;
    // The ancestor directory carries UUID A while the final rollout filename
    // names thread B. Only the basename's thread component may match.
    let witness_ext =
        format!("copied-{CODEX_THREAD_UUID}_backup/rollout-2026-11-12T23-00-00-{CODEX_CONT_UUID}");
    let witness_id = publish_codex_parent(&db, &witness_ext)?;
    let child_id = publish_codex_child(&db)?;
    let (_, link, detail) = verdict_facts(&db, child_id)?;
    ensure!(
        link.is_none(),
        "a UUID in an ancestor directory is not the thread id: {link:?}"
    );
    ensure!(detail["parent"]["resolution"] == "unresolved", "{detail}");

    // A child of the basename's actual thread DOES resolve to it.
    let child_b = publish_verdict(
        &db,
        "codex",
        "child-thread-ext-b",
        json!({"is_subagent": true, "parent_id": CODEX_CONT_UUID}),
    )?;
    let (_, link, _) = verdict_facts(&db, child_b)?;
    ensure!(
        link == Some(witness_id),
        "basename thread resolves: {link:?}"
    );
    Ok(())
}

#[test]
fn subagent_verdict_codex_uuid_fragment_not_parent() -> Result<()> {
    let db = verdict_db("codex")?;
    // FAD keeps non-UUID parent evidence verbatim; a bare suffix fragment is
    // not literal equality with the full thread UUID component.
    publish_codex_parent(&db, &codex_original_rollout())?;
    let child_id = publish_verdict(
        &db,
        "codex",
        "child-thread-ext",
        json!({"is_subagent": true, "parent_id": "000000000001"}),
    )?;
    let (_, link, detail) = verdict_facts(&db, child_id)?;
    ensure!(
        link.is_none(),
        "a UUID fragment is not the thread component: {link:?}"
    );
    ensure!(detail["parent"]["resolution"] == "unresolved", "{detail}");
    Ok(())
}

#[test]
fn subagent_verdict_codex_duplicate_continuation_suffix_is_not_parent() -> Result<()> {
    let db = verdict_db("codex")?;
    // A double continuation is not a FAD rollout basename shape: the `_` tail
    // must be exactly one full UUID. It must not fall back to a loose suffix
    // match against the original thread UUID.
    let doubled = format!(
        "2026-11-12/rollout-2026-11-12T23-00-00-{CODEX_THREAD_UUID}_{CODEX_CONT_UUID}_{CODEX_THREAD_UUID}"
    );
    publish_codex_parent(&db, &doubled)?;
    let child_id = publish_codex_child(&db)?;
    let (_, link, detail) = verdict_facts(&db, child_id)?;
    ensure!(
        link.is_none(),
        "a duplicate continuation suffix names no thread: {link:?}"
    );
    ensure!(detail["parent"]["resolution"] == "unresolved", "{detail}");
    Ok(())
}

#[test]
fn subagent_verdict_codex_backslash_rollout_parent_resolves() -> Result<()> {
    let db = verdict_db("codex")?;
    // FAD preserves the producing platform's separators. A Windows-produced
    // rollout id is backslash-joined, but its basename is the same rollout id.
    let windows_ext = format!("2026\\11\\12\\rollout-2026-11-12T22-40-18-{CODEX_THREAD_UUID}");
    let parent_id = publish_codex_parent(&db, &windows_ext)?;
    let child_id = publish_codex_child(&db)?;
    let (_, link, detail) = verdict_facts(&db, child_id)?;
    ensure!(
        link == Some(parent_id),
        "a backslash-separated rollout id names the same thread: {link:?}"
    );
    ensure!(detail["parent"]["resolution"] == "resolved", "{detail}");
    Ok(())
}

#[test]
fn subagent_verdict_codex_backslash_continuation_parent_resolves() -> Result<()> {
    let db = verdict_db("codex")?;
    let windows_ext =
        format!("2026\\11\\12\\rollout-2026-11-12T23-00-00-{CODEX_THREAD_UUID}_{CODEX_CONT_UUID}");
    let parent_id = publish_codex_parent(&db, &windows_ext)?;
    let child_id = publish_codex_child(&db)?;
    let (_, link, detail) = verdict_facts(&db, child_id)?;
    ensure!(
        link == Some(parent_id),
        "a backslash-separated continuation id names the original thread: {link:?}"
    );
    ensure!(detail["parent"]["resolution"] == "resolved", "{detail}");
    Ok(())
}

#[test]
fn subagent_verdict_codex_late_backslash_parent_resolved_by_fixup() -> Result<()> {
    let db = verdict_db("codex")?;
    let child_id = publish_codex_child(&db)?;
    let windows_ext = format!("2026\\11\\12\\rollout-2026-11-12T22-40-18-{CODEX_THREAD_UUID}");
    let parent_id = publish_codex_parent(&db, &windows_ext)?;
    let claimed =
        fixup_pending_parent_links(db.storage.raw(), parent_id, "codex", "local", &windows_ext)?;
    ensure!(claimed == 1, "the Windows-shaped late parent must claim");
    let (_, link, detail) = verdict_facts(&db, child_id)?;
    ensure!(link == Some(parent_id));
    ensure!(detail["parent"]["resolution"] == "resolved", "{detail}");
    Ok(())
}

#[test]
fn subagent_verdict_antigravity_cli_ide_collision_marks_ambiguous() -> Result<()> {
    let db = verdict_db("antigravity")?;
    // A prior child followed by CLI and IDE conversations whose external
    // ids are `A` and `ide/A`: both match the evidence, so the fixup must
    // record ambiguity rather than pick whichever parent invoked it.
    let parent_uuid = "0b9c8d7e-6f5a-4321-9876-fedcba012345";
    let child_id = publish_verdict(
        &db,
        "antigravity",
        "child-brain-uuid",
        json!({"is_subagent": true, "parent_id": parent_uuid}),
    )?;
    let (_, link, detail) = verdict_facts(&db, child_id)?;
    ensure!(link.is_none());
    ensure!(detail["parent"]["resolution"] == "unresolved", "{detail}");

    let cli_parent = publish_verdict(
        &db,
        "antigravity",
        parent_uuid,
        json!({"is_subagent": false}),
    )?;
    publish_verdict(
        &db,
        "antigravity",
        &format!("ide/{parent_uuid}"),
        json!({"is_subagent": false}),
    )?;
    let claimed = fixup_pending_parent_links(
        db.storage.raw(),
        cli_parent,
        "antigravity",
        "local",
        parent_uuid,
    )?;
    ensure!(
        claimed == 0,
        "a CLI/IDE collision must not claim the child: {claimed}"
    );
    let (_, link, detail) = verdict_facts(&db, child_id)?;
    ensure!(link.is_none());
    ensure!(detail["parent"]["resolution"] == "ambiguous", "{detail}");
    Ok(())
}

#[test]
fn subagent_verdict_codex_no_evidence_stays_unknown() -> Result<()> {
    let db = verdict_db("codex")?;
    let conv_id = publish_verdict(
        &db,
        "codex",
        "2026-11-12/rollout-2026-11-12T22-40-18-unknown-thread",
        json!({}),
    )?;
    let (is_sub, link, detail) = verdict_facts(&db, conv_id)?;
    ensure!(is_sub.is_none(), "no evidence must stay NULL: {is_sub:?}");
    ensure!(link.is_none());
    ensure!(
        detail["fields"]["is_subagent"]["state"] == "unavailable",
        "{detail}"
    );
    ensure!(
        detail["fields"]["parent_relation"]["state"] == "unavailable",
        "{detail}"
    );
    ensure!(detail["parent"]["resolution"] == "no_evidence", "{detail}");
    Ok(())
}
