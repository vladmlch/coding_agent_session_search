use super::*;
use crate::franken_sync::compat::{ConnectionExt as FrankenConnectionExt, RowExt as FrankenRowExt};
use tempfile::TempDir;

#[test]
fn native_id_fallback_skips_every_non_string_and_blank_json_candidate() {
    for invalid in [
        serde_json::Value::Null,
        serde_json::json!(true),
        serde_json::json!(42),
        serde_json::json!(""),
        serde_json::json!(" \t\n"),
        serde_json::json!([]),
        serde_json::json!({}),
    ] {
        let extra = serde_json::json!({
            "payload": {
                "call_id": invalid,
                "id": "payload-fallback"
            }
        });
        assert_eq!(
            native_id_from_extra(&extra).as_deref(),
            Some("payload-fallback")
        );
    }
}

#[test]
fn native_id_fallback_validates_each_chain_link_before_choosing_it() {
    let cases = [
        (
            serde_json::json!({
                "payload": {"call_id": null, "id": "payload-id"}
            }),
            "payload-id",
        ),
        (
            serde_json::json!({
                "payload": {"id": " "},
                "tool_call_id": "tool-id"
            }),
            "tool-id",
        ),
        (
            serde_json::json!({
                "tool_call_id": 7,
                "cass": {"invocations": [{"call_id": "cass-id"}]}
            }),
            "cass-id",
        ),
    ];

    for (extra, expected) in cases {
        assert_eq!(native_id_from_extra(&extra).as_deref(), Some(expected));
    }

    let whitespace_padded = serde_json::json!({
        "payload": {"call_id": "  call-id  "}
    });
    assert_eq!(
        native_id_from_extra(&whitespace_padded).as_deref(),
        Some("call-id")
    );
}

#[test]
fn insert_conversation_tree_merges_replay_equivalent_messages_with_shifted_idx() {
    use crate::model::types::{Agent, AgentKind, Conversation, Message, MessageRole};
    use std::path::PathBuf;

    let dir = TempDir::new().unwrap();
    let db_path = dir.path().join("test.db");
    let storage = SqliteStorage::open(&db_path).unwrap();

    let agent = Agent {
        id: None,
        slug: "codex".into(),
        name: "Codex".into(),
        version: Some("0.2.3".into()),
        kind: AgentKind::Cli,
    };
    let agent_id = storage.ensure_agent(&agent).unwrap();

    let make_conv = |started_at: i64, messages: Vec<Message>| Conversation {
        id: None,
        agent_slug: "codex".into(),
        workspace: Some(PathBuf::from("/tmp/workspace")),
        external_id: None,
        title: Some("Shifted replay".into()),
        source_path: PathBuf::from("/tmp/replay-session.jsonl"),
        started_at: Some(started_at),
        ended_at: Some(started_at + 500),
        approx_tokens: None,
        metadata_json: serde_json::Value::Null,
        messages,
        source_id: "local".into(),
        origin_host: None,
    };

    let first = storage
        .insert_conversation_tree(
            agent_id,
            None,
            &make_conv(
                1_700_000_000_000,
                vec![
                    Message {
                        id: None,
                        idx: 0,
                        role: MessageRole::User,
                        author: None,
                        created_at: Some(1_700_000_000_000),
                        content: "first".into(),
                        extra_json: serde_json::Value::Null,
                        snippets: Vec::new(),
                    },
                    Message {
                        id: None,
                        idx: 1,
                        role: MessageRole::Agent,
                        author: None,
                        created_at: Some(1_700_000_000_100),
                        content: "second".into(),
                        extra_json: serde_json::Value::Null,
                        snippets: Vec::new(),
                    },
                ],
            ),
        )
        .unwrap();

    let second = storage
        .insert_conversation_tree(
            agent_id,
            None,
            &make_conv(
                1_700_000_900_000,
                vec![
                    Message {
                        id: None,
                        idx: 10,
                        role: MessageRole::User,
                        author: None,
                        created_at: Some(1_700_000_000_000),
                        content: "first".into(),
                        extra_json: serde_json::Value::Null,
                        snippets: Vec::new(),
                    },
                    Message {
                        id: None,
                        idx: 11,
                        role: MessageRole::Agent,
                        author: None,
                        created_at: Some(1_700_000_000_100),
                        content: "second".into(),
                        extra_json: serde_json::Value::Null,
                        snippets: Vec::new(),
                    },
                    Message {
                        id: None,
                        idx: 12,
                        role: MessageRole::User,
                        author: None,
                        created_at: Some(1_700_000_000_200),
                        content: "third".into(),
                        extra_json: serde_json::Value::Null,
                        snippets: Vec::new(),
                    },
                ],
            ),
        )
        .unwrap();

    assert_eq!(first.conversation_id, second.conversation_id);
    assert_eq!(second.inserted_indices, vec![12]);

    let stored_indices: Vec<i64> = storage
        .conn
        .query_map_collect(
            "SELECT idx FROM messages WHERE conversation_id = ?1 ORDER BY idx",
            fparams![first.conversation_id],
            |row| row.get_typed(0),
        )
        .unwrap();
    assert_eq!(stored_indices, vec![0, 1, 12]);
}

#[test]
fn insert_conversation_tree_keeps_both_tool_outputs_when_only_call_id_differs() {
    use crate::model::types::{Agent, AgentKind, Conversation, Message, MessageRole};
    use std::path::PathBuf;

    let dir = TempDir::new().unwrap();
    let db_path = dir.path().join("test.db");
    let storage = SqliteStorage::open(&db_path).unwrap();

    let agent = Agent {
        id: None,
        slug: "codex".into(),
        name: "Codex".into(),
        version: Some("0.2.3".into()),
        kind: AgentKind::Cli,
    };
    let agent_id = storage.ensure_agent(&agent).unwrap();

    let make_conv = |messages: Vec<Message>| Conversation {
        id: None,
        agent_slug: "codex".into(),
        workspace: Some(PathBuf::from("/tmp/workspace")),
        external_id: None,
        title: Some("Codex twin tool outputs".into()),
        source_path: PathBuf::from("/tmp/codex-twin-tool-outputs.jsonl"),
        started_at: Some(1_700_000_000_000),
        ended_at: Some(1_700_000_000_999),
        approx_tokens: None,
        metadata_json: serde_json::Value::Null,
        messages,
        source_id: "local".into(),
        origin_host: None,
    };

    // Two codex `function_call_output` records whose raw JSONL envelopes are
    // archived whole in `extra`. They collide on the replay fingerprint
    // (same millisecond created_at, role, author and content); only the
    // native `payload.call_id` distinguishes them.
    let tool_output = |idx: i64, call_id: &str| Message {
        id: None,
        idx,
        role: MessageRole::Tool,
        author: None,
        created_at: Some(1_700_000_000_000),
        content: "0 files changed\n".into(),
        extra_json: serde_json::json!({
            "type": "response_item",
            "payload": {
                "type": "function_call_output",
                "call_id": call_id,
                "output": "0 files changed\n"
            }
        }),
        snippets: Vec::new(),
    };

    let outcome = storage
        .insert_conversation_tree(
            agent_id,
            None,
            &make_conv(vec![
                tool_output(0, "call_apply_patch"),
                tool_output(1, "call_read_file"),
            ]),
        )
        .unwrap();

    assert_eq!(outcome.inserted_indices, vec![0, 1]);
    let stored_call_ids: Vec<String> = storage
        .conn
        .query_map_collect(
            "SELECT extra_json, extra_bin
             FROM messages
             WHERE conversation_id = ?1
             ORDER BY idx",
            fparams![outcome.conversation_id],
            |row| {
                let extra = franken_read_message_extra_compat(row, 0, 1);
                Ok(extra
                    .pointer("/payload/call_id")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or_default()
                    .to_string())
            },
        )
        .unwrap();
    assert_eq!(
        stored_call_ids,
        vec!["call_apply_patch".to_string(), "call_read_file".to_string(),]
    );
}

#[test]
fn insert_conversation_tree_appends_tool_outputs_when_only_call_id_differs() {
    use crate::model::types::{Agent, AgentKind, Conversation, Message, MessageRole};
    use std::path::PathBuf;

    let dir = TempDir::new().unwrap();
    let db_path = dir.path().join("test.db");
    let storage = SqliteStorage::open(&db_path).unwrap();

    let agent = Agent {
        id: None,
        slug: "codex".into(),
        name: "Codex".into(),
        version: Some("0.2.3".into()),
        kind: AgentKind::Cli,
    };
    let agent_id = storage.ensure_agent(&agent).unwrap();

    let make_conv = |messages: Vec<Message>| Conversation {
        id: None,
        agent_slug: "codex".into(),
        workspace: Some(PathBuf::from("/tmp/workspace")),
        external_id: None,
        title: Some("Codex twin tool outputs".into()),
        source_path: PathBuf::from("/tmp/codex-twin-tool-outputs.jsonl"),
        started_at: Some(1_700_000_000_000),
        ended_at: Some(1_700_000_000_999),
        approx_tokens: None,
        metadata_json: serde_json::Value::Null,
        messages,
        source_id: "local".into(),
        origin_host: None,
    };

    let tool_output = |idx: i64, call_id: &str| Message {
        id: None,
        idx,
        role: MessageRole::Tool,
        author: None,
        created_at: Some(1_700_000_000_000),
        content: "0 files changed\n".into(),
        extra_json: serde_json::json!({
            "type": "response_item",
            "payload": {
                "type": "function_call_output",
                "call_id": call_id,
                "output": "0 files changed\n"
            }
        }),
        snippets: Vec::new(),
    };

    let first = storage
        .insert_conversation_tree(
            agent_id,
            None,
            &make_conv(vec![tool_output(0, "call_apply_patch")]),
        )
        .unwrap();

    // Re-scan of the same session file that now carries two further tool
    // outputs sharing the stored record's millisecond timestamp and
    // content; only their native call ids differ.
    let second = storage
        .insert_conversation_tree(
            agent_id,
            None,
            &make_conv(vec![
                tool_output(0, "call_apply_patch"),
                tool_output(1, "call_read_file"),
                tool_output(2, "call_shell"),
            ]),
        )
        .unwrap();

    assert_eq!(first.conversation_id, second.conversation_id);
    assert_eq!(second.inserted_indices, vec![1, 2]);
    let stored_call_ids: Vec<String> = storage
        .conn
        .query_map_collect(
            "SELECT extra_json, extra_bin
             FROM messages
             WHERE conversation_id = ?1
             ORDER BY idx",
            fparams![first.conversation_id],
            |row| {
                let extra = franken_read_message_extra_compat(row, 0, 1);
                Ok(extra
                    .pointer("/payload/call_id")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or_default()
                    .to_string())
            },
        )
        .unwrap();
    assert_eq!(
        stored_call_ids,
        vec![
            "call_apply_patch".to_string(),
            "call_read_file".to_string(),
            "call_shell".to_string(),
        ]
    );
}

#[test]
fn insert_conversation_tree_reingests_tool_outputs_with_native_ids_once() {
    use crate::model::types::{Agent, AgentKind, Conversation, Message, MessageRole};
    use std::path::PathBuf;

    let dir = TempDir::new().unwrap();
    let db_path = dir.path().join("test.db");
    let storage = SqliteStorage::open(&db_path).unwrap();

    let agent = Agent {
        id: None,
        slug: "codex".into(),
        name: "Codex".into(),
        version: Some("0.2.3".into()),
        kind: AgentKind::Cli,
    };
    let agent_id = storage.ensure_agent(&agent).unwrap();

    let make_conv = |messages: Vec<Message>| Conversation {
        id: None,
        agent_slug: "codex".into(),
        workspace: Some(PathBuf::from("/tmp/workspace")),
        external_id: None,
        title: Some("Codex twin tool outputs".into()),
        source_path: PathBuf::from("/tmp/codex-twin-tool-outputs.jsonl"),
        started_at: Some(1_700_000_000_000),
        ended_at: Some(1_700_000_000_999),
        approx_tokens: None,
        metadata_json: serde_json::Value::Null,
        messages,
        source_id: "local".into(),
        origin_host: None,
    };

    let tool_output = |idx: i64, call_id: &str| Message {
        id: None,
        idx,
        role: MessageRole::Tool,
        author: None,
        created_at: Some(1_700_000_000_000),
        content: "0 files changed\n".into(),
        extra_json: serde_json::json!({
            "type": "response_item",
            "payload": {
                "type": "function_call_output",
                "call_id": call_id,
                "output": "0 files changed\n"
            }
        }),
        snippets: Vec::new(),
    };

    fn stored_message_count(storage: &SqliteStorage, conversation_id: i64) -> i64 {
        storage
            .conn
            .query_row_map(
                "SELECT COUNT(*) FROM messages WHERE conversation_id = ?1",
                fparams![conversation_id],
                |row| row.get_typed(0),
            )
            .unwrap()
    }

    // Two native-identified tool outputs sharing a replay core.
    let first = storage
        .insert_conversation_tree(
            agent_id,
            None,
            &make_conv(vec![
                tool_output(0, "call_apply_patch"),
                tool_output(1, "call_read_file"),
            ]),
        )
        .unwrap();
    assert_eq!(first.inserted_indices, vec![0, 1]);

    // Identical re-ingest: every message must be stored exactly once.
    let second = storage
        .insert_conversation_tree(
            agent_id,
            None,
            &make_conv(vec![
                tool_output(0, "call_apply_patch"),
                tool_output(1, "call_read_file"),
            ]),
        )
        .unwrap();
    assert!(second.inserted_indices.is_empty());
    assert_eq!(stored_message_count(&storage, first.conversation_id), 2);

    // Re-ingest of renumbered source records: the replay guard must match
    // through the native call ids rather than re-insert the messages.
    let third = storage
        .insert_conversation_tree(
            agent_id,
            None,
            &make_conv(vec![
                tool_output(10, "call_apply_patch"),
                tool_output(11, "call_read_file"),
            ]),
        )
        .unwrap();
    assert!(third.inserted_indices.is_empty());
    assert_eq!(stored_message_count(&storage, first.conversation_id), 2);

    // Re-ingest whose extras lost the native id (franken-agent-detection
    // compacts codex records for >=32 MiB sessions): the unknown id must
    // still replay the stored copies instead of duplicating them.
    let compacted_tool_output = |idx: i64| Message {
        id: None,
        idx,
        role: MessageRole::Tool,
        author: None,
        created_at: Some(1_700_000_000_000),
        content: "0 files changed\n".into(),
        extra_json: serde_json::json!({"cass": {}}),
        snippets: Vec::new(),
    };
    let fourth = storage
        .insert_conversation_tree(
            agent_id,
            None,
            &make_conv(vec![compacted_tool_output(20), compacted_tool_output(21)]),
        )
        .unwrap();
    assert!(fourth.inserted_indices.is_empty());
    assert_eq!(stored_message_count(&storage, first.conversation_id), 2);
}

#[test]
fn insert_conversation_tree_preserves_distinct_native_ids_in_every_none_permutation() {
    use crate::model::types::{Agent, AgentKind, Conversation, Message, MessageRole};
    use std::path::PathBuf;

    let dir = TempDir::new().unwrap();
    let db_path = dir.path().join("test.db");
    let storage = SqliteStorage::open(&db_path).unwrap();

    let agent = Agent {
        id: None,
        slug: "codex".into(),
        name: "Codex".into(),
        version: Some("0.2.3".into()),
        kind: AgentKind::Cli,
    };
    let agent_id = storage.ensure_agent(&agent).unwrap();

    #[derive(Clone, Copy)]
    enum ReplayIdentity {
        None,
        A,
        B,
    }

    let make_conv = |external_id: String, messages: Vec<Message>| Conversation {
        id: None,
        agent_slug: "codex".into(),
        workspace: Some(PathBuf::from("/tmp/workspace")),
        external_id: Some(external_id),
        title: Some("Codex native-id permutation".into()),
        source_path: PathBuf::from("/tmp/codex-native-id-permutation.jsonl"),
        started_at: Some(1_700_000_000_000),
        ended_at: Some(1_700_000_000_999),
        approx_tokens: None,
        metadata_json: serde_json::Value::Null,
        messages,
        source_id: "local".into(),
        origin_host: None,
    };

    let replay_message = |idx: i64, identity: ReplayIdentity| Message {
        id: None,
        idx,
        role: MessageRole::Tool,
        author: None,
        created_at: Some(1_700_000_000_000),
        content: "0 files changed\n".into(),
        extra_json: match identity {
            ReplayIdentity::None => serde_json::json!({"cass": {}}),
            ReplayIdentity::A => serde_json::json!({
                "payload": {"call_id": "native-id-a"}
            }),
            ReplayIdentity::B => serde_json::json!({
                "payload": {"call_id": "native-id-b"}
            }),
        },
        snippets: Vec::new(),
    };

    let permutations = [
        [ReplayIdentity::None, ReplayIdentity::A, ReplayIdentity::B],
        [ReplayIdentity::None, ReplayIdentity::B, ReplayIdentity::A],
        [ReplayIdentity::A, ReplayIdentity::None, ReplayIdentity::B],
        [ReplayIdentity::A, ReplayIdentity::B, ReplayIdentity::None],
        [ReplayIdentity::B, ReplayIdentity::None, ReplayIdentity::A],
        [ReplayIdentity::B, ReplayIdentity::A, ReplayIdentity::None],
    ];

    for (permutation_index, permutation) in permutations.iter().enumerate() {
        let external_id = format!("native-id-permutation-{permutation_index}");
        let mut conversation_id = None;
        for (idx, identity) in permutation.iter().enumerate() {
            let outcome = storage
                .insert_conversation_tree(
                    agent_id,
                    None,
                    &make_conv(
                        external_id.clone(),
                        vec![replay_message(idx as i64, *identity)],
                    ),
                )
                .unwrap();
            conversation_id = Some(outcome.conversation_id);
        }
        let conversation_id = conversation_id.unwrap();
        let stored_native_ids: Vec<String> = storage
            .conn
            .query_map_collect(
                "SELECT extra_json, extra_bin
                 FROM messages
                 WHERE conversation_id = ?1
                 ORDER BY idx",
                fparams![conversation_id],
                |row| {
                    let extra = franken_read_message_extra_compat(row, 0, 1);
                    Ok(native_id_from_extra(&extra).unwrap_or_default())
                },
            )
            .unwrap();

        assert_eq!(
            stored_native_ids
                .iter()
                .filter(|id| id.as_str() == "native-id-a")
                .count(),
            1,
            "permutation {permutation_index} lost or duplicated native-id-a: {stored_native_ids:?}"
        );
        assert_eq!(
            stored_native_ids
                .iter()
                .filter(|id| id.as_str() == "native-id-b")
                .count(),
            1,
            "permutation {permutation_index} lost or duplicated native-id-b: {stored_native_ids:?}"
        );
        assert!(
            stored_native_ids.len() <= 3,
            "permutation {permutation_index} duplicated beyond the offered records: {stored_native_ids:?}"
        );
    }
}

#[test]
fn insert_conversation_tree_keeps_distinct_untimestamped_messages_sharing_text() {
    use crate::model::types::{Agent, AgentKind, Conversation, Message, MessageRole};
    use std::path::PathBuf;

    let dir = TempDir::new().unwrap();
    let db_path = dir.path().join("test.db");
    let storage = SqliteStorage::open(&db_path).unwrap();

    let agent = Agent {
        id: None,
        slug: "cursor".into(),
        name: "Cursor".into(),
        version: None,
        kind: AgentKind::VsCode,
    };
    let agent_id = storage.ensure_agent(&agent).unwrap();

    // Cursor transcript rows carry no per-message timestamp (created_at
    // NULL), and distinct tool calls flatten to the same placeholder text:
    // only the archived `cass.invocations` arguments distinguish them.
    // Plain assistant texts repeat as well. Every row below is a distinct
    // record of one merged Cursor conversation (dense idx).
    let cursor_row = |idx: i64, content: &str, path: Option<&str>| Message {
        id: None,
        idx,
        role: MessageRole::Agent,
        author: None,
        created_at: None,
        content: content.into(),
        extra_json: match path {
            Some(path) => serde_json::json!({
                "cass": {"invocations": [{
                    "kind": "tool", "name": "Read",
                    "arguments": {"path": path}
                }]}
            }),
            None => serde_json::json!({}),
        },
        snippets: Vec::new(),
    };

    let conv = Conversation {
        id: None,
        agent_slug: "cursor".into(),
        workspace: Some(PathBuf::from("/tmp/workspace")),
        external_id: Some("a8831300-8e86-46af-851a-b6b2080466f1".into()),
        title: Some("Cursor twin tool calls".into()),
        source_path: PathBuf::from("/tmp/cursor-state.vscdb"),
        started_at: None,
        ended_at: None,
        approx_tokens: None,
        metadata_json: serde_json::Value::Null,
        messages: vec![
            cursor_row(0, "[Tool: Read]", Some("/repo/src/lib.rs")),
            cursor_row(1, "[Tool: Read]", Some("/repo/src/main.rs")),
            cursor_row(2, "Working on it", None),
            cursor_row(3, "Working on it", None),
        ],
        source_id: "local".into(),
        origin_host: None,
    };

    let outcome = storage
        .insert_conversation_tree(agent_id, None, &conv)
        .unwrap();
    assert_eq!(outcome.inserted_indices, vec![0, 1, 2, 3]);

    let rows: Vec<(i64, String)> = storage
        .conn
        .query_map_collect(
            "SELECT idx, content FROM messages WHERE conversation_id = ?1 ORDER BY idx",
            fparams![outcome.conversation_id],
            |row| Ok((row.get_typed(0)?, row.get_typed(1)?)),
        )
        .unwrap();
    assert_eq!(
        rows,
        vec![
            (0, "[Tool: Read]".to_string()),
            (1, "[Tool: Read]".to_string()),
            (2, "Working on it".to_string()),
            (3, "Working on it".to_string()),
        ]
    );
}

#[test]
fn insert_conversation_tree_appends_distinct_untimestamped_messages_matching_stored_text() {
    use crate::model::types::{Agent, AgentKind, Conversation, Message, MessageRole};
    use std::path::PathBuf;

    let dir = TempDir::new().unwrap();
    let db_path = dir.path().join("test.db");
    let storage = SqliteStorage::open(&db_path).unwrap();

    let agent = Agent {
        id: None,
        slug: "cursor".into(),
        name: "Cursor".into(),
        version: None,
        kind: AgentKind::VsCode,
    };
    let agent_id = storage.ensure_agent(&agent).unwrap();

    let make_conv = |messages: Vec<Message>| Conversation {
        id: None,
        agent_slug: "cursor".into(),
        workspace: Some(PathBuf::from("/tmp/workspace")),
        external_id: Some("a8831300-8e86-46af-851a-b6b2080466f1".into()),
        title: Some("Cursor twin tool calls".into()),
        source_path: PathBuf::from("/tmp/cursor-state.vscdb"),
        started_at: None,
        ended_at: None,
        approx_tokens: None,
        metadata_json: serde_json::Value::Null,
        messages,
        source_id: "local".into(),
        origin_host: None,
    };

    let cursor_row = |idx: i64, content: &str, path: &str| Message {
        id: None,
        idx,
        role: MessageRole::Agent,
        author: None,
        created_at: None,
        content: content.into(),
        extra_json: serde_json::json!({
            "cass": {"invocations": [{
                "kind": "tool", "name": "Read",
                "arguments": {"path": path}
            }]}
        }),
        snippets: Vec::new(),
    };

    let first = storage
        .insert_conversation_tree(
            agent_id,
            None,
            &make_conv(vec![
                cursor_row(0, "[Tool: Read]", "/repo/src/lib.rs"),
                cursor_row(1, "Reviewing the diff", "/repo/src/main.rs"),
            ]),
        )
        .unwrap();
    assert_eq!(first.inserted_indices, vec![0, 1]);

    // A later scan of the same conversation appends a new tool call that
    // flattens to the same "[Tool: Read]" placeholder text as the stored
    // row; its arguments are distinct, so it is a new record.
    let second = storage
        .insert_conversation_tree(
            agent_id,
            None,
            &make_conv(vec![
                cursor_row(0, "[Tool: Read]", "/repo/src/lib.rs"),
                cursor_row(1, "Reviewing the diff", "/repo/src/main.rs"),
                cursor_row(2, "[Tool: Read]", "/repo/tests/api.rs"),
            ]),
        )
        .unwrap();

    assert_eq!(first.conversation_id, second.conversation_id);
    assert_eq!(second.inserted_indices, vec![2]);
    let count: i64 = storage
        .conn
        .query_row_map(
            "SELECT COUNT(*) FROM messages WHERE conversation_id = ?1",
            fparams![first.conversation_id],
            |row| row.get_typed(0),
        )
        .unwrap();
    assert_eq!(count, 3);
}

#[test]
fn insert_conversation_tree_replays_untimestamped_messages_only_through_shared_native_ids() {
    use crate::model::types::{Agent, AgentKind, Conversation, Message, MessageRole};
    use std::path::PathBuf;

    let dir = TempDir::new().unwrap();
    let db_path = dir.path().join("test.db");
    let storage = SqliteStorage::open(&db_path).unwrap();

    let agent = Agent {
        id: None,
        slug: "cursor".into(),
        name: "Cursor".into(),
        version: None,
        kind: AgentKind::VsCode,
    };
    let agent_id = storage.ensure_agent(&agent).unwrap();

    let make_conv = |messages: Vec<Message>| Conversation {
        id: None,
        agent_slug: "cursor".into(),
        workspace: Some(PathBuf::from("/tmp/workspace")),
        external_id: Some("a8831300-8e86-46af-851a-b6b2080466f1".into()),
        title: Some("Cursor twin tool calls".into()),
        source_path: PathBuf::from("/tmp/cursor-state.vscdb"),
        started_at: None,
        ended_at: None,
        approx_tokens: None,
        metadata_json: serde_json::Value::Null,
        messages,
        source_id: "local".into(),
        origin_host: None,
    };

    // Untimestamped rows that do carry a native record id keep native-id
    // replay semantics: the same id re-emitted at a shifted idx is a
    // replay, a different id is a distinct record.
    let cursor_row = |idx: i64, call_id: &str| Message {
        id: None,
        idx,
        role: MessageRole::Agent,
        author: None,
        created_at: None,
        content: "[Tool: Read]".into(),
        extra_json: serde_json::json!({
            "cass": {"invocations": [{
                "kind": "tool", "name": "Read", "call_id": call_id,
                "arguments": {"path": "/repo/src/lib.rs"}
            }]}
        }),
        snippets: Vec::new(),
    };

    fn stored_message_count(storage: &SqliteStorage, conversation_id: i64) -> i64 {
        storage
            .conn
            .query_row_map(
                "SELECT COUNT(*) FROM messages WHERE conversation_id = ?1",
                fparams![conversation_id],
                |row| row.get_typed(0),
            )
            .unwrap()
    }

    let first = storage
        .insert_conversation_tree(
            agent_id,
            None,
            &make_conv(vec![
                cursor_row(0, "call_read_lib"),
                cursor_row(1, "call_read_main"),
            ]),
        )
        .unwrap();
    assert_eq!(first.inserted_indices, vec![0, 1]);

    // Re-emission of both records at shifted idx: same native ids, so both
    // are replays and nothing is re-inserted.
    let second = storage
        .insert_conversation_tree(
            agent_id,
            None,
            &make_conv(vec![
                cursor_row(10, "call_read_lib"),
                cursor_row(11, "call_read_main"),
            ]),
        )
        .unwrap();
    assert!(second.inserted_indices.is_empty());
    assert_eq!(stored_message_count(&storage, first.conversation_id), 2);

    // A distinct native id is a distinct record even at shifted idx.
    let third = storage
        .insert_conversation_tree(
            agent_id,
            None,
            &make_conv(vec![cursor_row(12, "call_read_tests")]),
        )
        .unwrap();
    assert_eq!(third.inserted_indices, vec![12]);
    assert_eq!(stored_message_count(&storage, first.conversation_id), 3);
}

#[test]
fn insert_conversation_tree_keeps_distinct_timestamped_tool_results_with_distinct_tool_call_ids() {
    use crate::model::types::{Agent, AgentKind, Conversation, Message, MessageRole};
    use std::path::PathBuf;

    let dir = TempDir::new().unwrap();
    let db_path = dir.path().join("test.db");
    let storage = SqliteStorage::open(&db_path).unwrap();

    let agent = Agent {
        id: None,
        slug: "devin".into(),
        name: "Devin".into(),
        version: None,
        kind: AgentKind::Cli,
    };
    let agent_id = storage.ensure_agent(&agent).unwrap();

    // Devin's sparse tool rows carry their call identity ONLY as a
    // top-level `tool_call_id` in extras, and every row of one turn
    // shares the turn's `created_at` (second-granularity node
    // timestamps). Two identical reads in one turn therefore share the
    // whole replay core; their distinct ids are the only native
    // identity the records carry, so the native-id resolution must
    // read the top-level key — or every duplicate-text result after
    // the first is silently dropped at ingest (62 devin sessions, 507
    // unpaired calls on the owner archive).
    let make_conv = |messages: Vec<Message>| Conversation {
        id: None,
        agent_slug: "devin".into(),
        workspace: None,
        external_id: Some("devin-session-285".into()),
        title: Some("Devin duplicate reads".into()),
        source_path: PathBuf::from("/tmp/devin-sessions.db"),
        started_at: Some(1_700_000_000_000),
        ended_at: Some(1_700_000_000_000),
        approx_tokens: None,
        metadata_json: serde_json::Value::Null,
        messages,
        source_id: "local".into(),
        origin_host: None,
    };
    let turn_ts = 1_700_000_000_000i64;
    let user_prompt = Message {
        id: None,
        idx: 0,
        role: MessageRole::User,
        author: None,
        created_at: Some(turn_ts),
        content: "check both configs".into(),
        extra_json: serde_json::json!({"message_id": "m0", "is_user_input": true}),
        snippets: Vec::new(),
    };
    let assistant_call = Message {
        id: None,
        idx: 1,
        role: MessageRole::Agent,
        author: None,
        created_at: Some(turn_ts),
        content: "[tool_call: read_file]\n[tool_call: read_file]".into(),
        extra_json: serde_json::json!({
            "message_id": "m1",
            "cass": {"invocations": [
                {"kind": "tool", "name": "read_file", "call_id": "tc_a",
                 "arguments": {"path": "/repo/a.toml"}},
                {"kind": "tool", "name": "read_file", "call_id": "tc_b",
                 "arguments": {"path": "/repo/b.toml"}}]}
        }),
        snippets: Vec::new(),
    };
    let tool_result = |idx: i64, call_id: &str| Message {
        id: None,
        idx,
        role: MessageRole::Tool,
        author: None,
        created_at: Some(turn_ts),
        content: "0 matches\n".into(),
        extra_json: serde_json::json!({
            "message_id": format!("m{idx}"),
            "tool_call_id": call_id
        }),
        snippets: Vec::new(),
    };

    fn stored_message_count(storage: &SqliteStorage, conversation_id: i64) -> i64 {
        storage
            .conn
            .query_row_map(
                "SELECT COUNT(*) FROM messages WHERE conversation_id = ?1",
                fparams![conversation_id],
                |row| row.get_typed(0),
            )
            .unwrap()
    }

    // First ingest: both duplicate-text results persist as distinct
    // records because their top-level ids are distinct identities.
    let first = storage
        .insert_conversation_tree(
            agent_id,
            None,
            &make_conv(vec![
                user_prompt.clone(),
                assistant_call.clone(),
                tool_result(2, "tc_a"),
                tool_result(3, "tc_b"),
            ]),
        )
        .unwrap();
    assert_eq!(first.inserted_indices, vec![0, 1, 2, 3]);
    assert_eq!(stored_message_count(&storage, first.conversation_id), 4);

    // Identical re-ingest: every record still stored exactly once.
    let second = storage
        .insert_conversation_tree(
            agent_id,
            None,
            &make_conv(vec![
                user_prompt,
                assistant_call,
                tool_result(2, "tc_a"),
                tool_result(3, "tc_b"),
            ]),
        )
        .unwrap();
    assert!(second.inserted_indices.is_empty());
    assert_eq!(stored_message_count(&storage, first.conversation_id), 4);
}

#[test]
fn insert_conversation_tree_replays_timestamped_tool_results_through_shared_tool_call_ids() {
    use crate::model::types::{Agent, AgentKind, Conversation, Message, MessageRole};
    use std::path::PathBuf;

    let dir = TempDir::new().unwrap();
    let db_path = dir.path().join("test.db");
    let storage = SqliteStorage::open(&db_path).unwrap();

    let agent = Agent {
        id: None,
        slug: "devin".into(),
        name: "Devin".into(),
        version: None,
        kind: AgentKind::Cli,
    };
    let agent_id = storage.ensure_agent(&agent).unwrap();

    let make_conv = |messages: Vec<Message>| Conversation {
        id: None,
        agent_slug: "devin".into(),
        workspace: None,
        external_id: Some("devin-session-286".into()),
        title: Some("Devin same-id replay".into()),
        source_path: PathBuf::from("/tmp/devin-sessions.db"),
        started_at: Some(1_700_000_000_000),
        ended_at: Some(1_700_000_000_000),
        approx_tokens: None,
        metadata_json: serde_json::Value::Null,
        messages,
        source_id: "local".into(),
        origin_host: None,
    };
    let turn_ts = 1_700_000_000_000i64;
    let tool_result = |idx: i64, call_id: &str| Message {
        id: None,
        idx,
        role: MessageRole::Tool,
        author: None,
        created_at: Some(turn_ts),
        content: "0 matches\n".into(),
        extra_json: serde_json::json!({
            "message_id": format!("m{idx}"),
            "tool_call_id": call_id
        }),
        snippets: Vec::new(),
    };

    fn stored_message_count(storage: &SqliteStorage, conversation_id: i64) -> i64 {
        storage
            .conn
            .query_row_map(
                "SELECT COUNT(*) FROM messages WHERE conversation_id = ?1",
                fparams![conversation_id],
                |row| row.get_typed(0),
            )
            .unwrap()
    }

    // Two timestamped rows sharing the core AND the top-level id: the
    // second is a genuine replay of the first, never a second record.
    let first = storage
        .insert_conversation_tree(
            agent_id,
            None,
            &make_conv(vec![tool_result(0, "tc_same"), tool_result(1, "tc_same")]),
        )
        .unwrap();
    assert_eq!(first.inserted_indices, vec![0]);
    assert_eq!(stored_message_count(&storage, first.conversation_id), 1);

    // Re-ingest at a shifted idx with the same id: still one row.
    let second = storage
        .insert_conversation_tree(agent_id, None, &make_conv(vec![tool_result(10, "tc_same")]))
        .unwrap();
    assert!(second.inserted_indices.is_empty());
    assert_eq!(stored_message_count(&storage, first.conversation_id), 1);

    // A distinct top-level id is a distinct record, even at a shifted
    // idx with an identical (created_at, role, content) core.
    let third = storage
        .insert_conversation_tree(
            agent_id,
            None,
            &make_conv(vec![tool_result(11, "tc_other")]),
        )
        .unwrap();
    assert_eq!(third.inserted_indices, vec![11]);
    assert_eq!(stored_message_count(&storage, first.conversation_id), 2);
}

#[test]
fn insert_conversation_tree_refills_holes_left_by_the_legacy_timestamped_replay_skip() {
    use crate::model::types::{Agent, AgentKind, Conversation, Message, MessageRole};
    use std::path::PathBuf;

    let dir = TempDir::new().unwrap();
    let db_path = dir.path().join("test.db");
    let storage = SqliteStorage::open(&db_path).unwrap();

    let agent = Agent {
        id: None,
        slug: "devin".into(),
        name: "Devin".into(),
        version: None,
        kind: AgentKind::Cli,
    };
    let agent_id = storage.ensure_agent(&agent).unwrap();

    // An archive written before the top-level `tool_call_id` was read
    // carries only the first row of a duplicate-text burst (the legacy
    // wildcard replay skip collapsed the rest). A re-parse from source
    // re-offers the full tree; the holes must refill because the stored
    // sibling's id no longer anchors a record with a distinct id.
    let make_conv = |messages: Vec<Message>| Conversation {
        id: None,
        agent_slug: "devin".into(),
        workspace: None,
        external_id: Some("devin-session-278".into()),
        title: Some("Devin burst heal".into()),
        source_path: PathBuf::from("/tmp/devin-sessions.db"),
        started_at: Some(1_700_000_000_000),
        ended_at: Some(1_700_000_000_000),
        approx_tokens: None,
        metadata_json: serde_json::Value::Null,
        messages,
        source_id: "local".into(),
        origin_host: None,
    };
    let turn_ts = 1_700_000_000_000i64;
    let tool_result = |idx: i64, call_id: &str| Message {
        id: None,
        idx,
        role: MessageRole::Tool,
        author: None,
        created_at: Some(turn_ts),
        content: "0 matches\n".into(),
        extra_json: serde_json::json!({
            "message_id": format!("m{idx}"),
            "tool_call_id": call_id
        }),
        snippets: Vec::new(),
    };

    // The legacy-archive shape: the burst collapsed to its first row.
    let first = storage
        .insert_conversation_tree(agent_id, None, &make_conv(vec![tool_result(2, "tc_a")]))
        .unwrap();
    assert_eq!(first.inserted_indices, vec![2]);

    // The re-parse offers the full burst at the source's idx values.
    let second = storage
        .insert_conversation_tree(
            agent_id,
            None,
            &make_conv(vec![
                tool_result(2, "tc_a"),
                tool_result(3, "tc_b"),
                tool_result(4, "tc_c"),
            ]),
        )
        .unwrap();
    assert_eq!(second.inserted_indices, vec![3, 4]);
    let stored: Vec<i64> = storage
        .conn
        .query_map_collect(
            "SELECT idx FROM messages WHERE conversation_id = ?1 ORDER BY idx",
            fparams![first.conversation_id],
            |row| row.get_typed(0),
        )
        .unwrap();
    assert_eq!(stored, vec![2, 3, 4]);
}

fn ignored_insert_tail_conversation(
    created_at: i64,
    ended_at: Option<i64>,
    content: &str,
) -> Conversation {
    Conversation {
        id: None,
        agent_slug: "codex".into(),
        workspace: None,
        external_id: Some("ignored-insert-tail".into()),
        title: Some("Ignored insert tail".into()),
        source_path: PathBuf::from("/tmp/ignored-insert-tail.jsonl"),
        started_at: Some(1_700_000_000_000),
        ended_at,
        approx_tokens: None,
        metadata_json: serde_json::Value::Null,
        messages: vec![Message {
            id: None,
            idx: 5,
            role: MessageRole::User,
            author: None,
            created_at: Some(created_at),
            content: content.into(),
            extra_json: serde_json::Value::Null,
            snippets: Vec::new(),
        }],
        source_id: LOCAL_SOURCE_ID.into(),
        origin_host: None,
    }
}

fn open_ignored_insert_tail_fixture() -> (TempDir, SqliteStorage, i64, i64, String) {
    let dir = TempDir::new().unwrap();
    let db_path = dir.path().join("ignored-insert-tail.db");
    let storage = SqliteStorage::open(&db_path).unwrap();
    let agent_id = storage
        .ensure_agent(&Agent {
            id: None,
            slug: "codex".into(),
            name: "Codex".into(),
            version: None,
            kind: AgentKind::Cli,
        })
        .unwrap();
    let initial = ignored_insert_tail_conversation(100, None, "persisted tail row");
    let inserted = storage
        .insert_conversation_tree(agent_id, None, &initial)
        .unwrap();
    let conversation_id = inserted.conversation_id;
    let lookup_key = conversation_external_lookup_key(
        &initial.source_id,
        agent_id,
        initial.external_id.as_deref().unwrap(),
    );

    for sql in [
        "UPDATE conversations
         SET last_message_idx = 4, last_message_created_at = 0
         WHERE id = ?1",
        "UPDATE conversation_tail_state
         SET last_message_idx = 4, last_message_created_at = 0
         WHERE conversation_id = ?1",
    ] {
        storage
            .conn
            .execute_compat(sql, fparams![conversation_id])
            .unwrap();
    }
    storage
        .conn
        .execute_compat(
            "UPDATE conversation_external_tail_lookup
             SET last_message_idx = 4, last_message_created_at = 0
             WHERE lookup_key = ?1",
            fparams![lookup_key.as_str()],
        )
        .unwrap();

    (dir, storage, agent_id, conversation_id, lookup_key)
}

type IgnoredInsertTailState = (Option<i64>, Option<i64>, Option<i64>);

fn ignored_insert_tail_states(
    storage: &SqliteStorage,
    conversation_id: i64,
    lookup_key: &str,
) -> (IgnoredInsertTailState, IgnoredInsertTailState) {
    let conversation_tail = storage
        .conn
        .query_row_map(
            "SELECT ended_at, last_message_idx, last_message_created_at
             FROM conversation_tail_state
             WHERE conversation_id = ?1",
            fparams![conversation_id],
            |row| Ok((row.get_typed(0)?, row.get_typed(1)?, row.get_typed(2)?)),
        )
        .unwrap();
    let external_tail = storage
        .conn
        .query_row_map(
            "SELECT ended_at, last_message_idx, last_message_created_at
             FROM conversation_external_tail_lookup
             WHERE lookup_key = ?1",
            fparams![lookup_key],
            |row| Ok((row.get_typed(0)?, row.get_typed(1)?, row.get_typed(2)?)),
        )
        .unwrap();
    (conversation_tail, external_tail)
}

fn assert_ignored_insert_tail_state(
    storage: &SqliteStorage,
    conversation_id: i64,
    lookup_key: &str,
    expected_tail: IgnoredInsertTailState,
) {
    let (conversation_tail, external_tail) =
        ignored_insert_tail_states(storage, conversation_id, lookup_key);
    assert_eq!(
        conversation_tail, expected_tail,
        "conversation tail must use only verified-inserted message positions"
    );
    assert_eq!(
        external_tail, expected_tail,
        "external lookup tail must use the same verified-insertion scope"
    );
}

fn assert_ignored_insert_tail_not_advanced(
    storage: &SqliteStorage,
    conversation_id: i64,
    lookup_key: &str,
) {
    assert_ignored_insert_tail_state(
        storage,
        conversation_id,
        lookup_key,
        (Some(250), Some(4), Some(0)),
    );

    let stored: (i64, String) = storage
        .conn
        .query_row_map(
            "SELECT idx, content FROM messages WHERE conversation_id = ?1",
            fparams![conversation_id],
            |row| Ok((row.get_typed(0)?, row.get_typed(1)?)),
        )
        .unwrap();
    assert_eq!(stored, (5, "persisted tail row".to_string()));
}

#[test]
fn insert_conversation_tree_tail_ignores_messages_insert_or_ignore_dropped() {
    let (_dir, storage, agent_id, conversation_id, lookup_key) = open_ignored_insert_tail_fixture();
    let incoming = ignored_insert_tail_conversation(200, Some(250), "ignored conflicting row");

    let outcome = storage
        .insert_conversation_tree(agent_id, None, &incoming)
        .unwrap();

    assert!(
        outcome.inserted_indices.is_empty(),
        "the stale-low tail fixture makes INSERT OR IGNORE drop the planned row"
    );
    assert_ignored_insert_tail_not_advanced(&storage, conversation_id, &lookup_key);
}

#[test]
fn batched_insert_tail_ignores_messages_insert_or_ignore_dropped() {
    let (_dir, storage, agent_id, conversation_id, lookup_key) = open_ignored_insert_tail_fixture();
    let incoming = ignored_insert_tail_conversation(200, Some(250), "ignored conflicting row");

    let outcomes = storage
        .insert_conversations_batched(&[(agent_id, None, &incoming)])
        .unwrap();

    assert_eq!(outcomes.len(), 1);
    assert!(
        outcomes[0].inserted_indices.is_empty(),
        "the stale-low tail fixture makes INSERT OR IGNORE drop the planned row"
    );
    assert_ignored_insert_tail_not_advanced(&storage, conversation_id, &lookup_key);
}

fn mixed_ignored_and_inserted_tail_conversation() -> Conversation {
    let mut conv = ignored_insert_tail_conversation(300, None, "ignored conflicting row");
    conv.messages.push(Message {
        id: None,
        idx: 6,
        role: MessageRole::Agent,
        author: None,
        created_at: Some(200),
        content: "admitted tail row".into(),
        extra_json: serde_json::Value::Null,
        snippets: Vec::new(),
    });
    conv
}

fn assert_mixed_insert_tail_state(storage: &SqliteStorage, conversation_id: i64, lookup_key: &str) {
    assert_ignored_insert_tail_state(
        storage,
        conversation_id,
        lookup_key,
        (Some(200), Some(6), Some(200)),
    );
}

#[test]
fn insert_conversation_tree_tail_uses_inserted_rows_when_insert_or_ignore_drops_one() {
    let (_dir, storage, agent_id, conversation_id, lookup_key) = open_ignored_insert_tail_fixture();
    let incoming = mixed_ignored_and_inserted_tail_conversation();

    let outcome = storage
        .insert_conversation_tree(agent_id, None, &incoming)
        .unwrap();

    assert_eq!(outcome.inserted_indices, vec![6]);
    assert_mixed_insert_tail_state(&storage, conversation_id, &lookup_key);
}

#[test]
fn batched_insert_tail_uses_inserted_rows_when_insert_or_ignore_drops_one() {
    let (_dir, storage, agent_id, conversation_id, lookup_key) = open_ignored_insert_tail_fixture();
    let incoming = mixed_ignored_and_inserted_tail_conversation();

    let outcomes = storage
        .insert_conversations_batched(&[(agent_id, None, &incoming)])
        .unwrap();

    assert_eq!(outcomes.len(), 1);
    assert_eq!(outcomes[0].inserted_indices, vec![6]);
    assert_mixed_insert_tail_state(&storage, conversation_id, &lookup_key);
}

fn cass004_tail_message(idx: i64, created_at: i64, content: &str) -> Message {
    Message {
        id: None,
        idx,
        role: MessageRole::User,
        author: None,
        created_at: Some(created_at),
        content: content.into(),
        extra_json: serde_json::Value::Null,
        snippets: Vec::new(),
    }
}

#[test]
fn batched_insert_dropped_tail_row_does_not_poison_shifted_idx_replay_in_same_batch() {
    let (_dir, storage, agent_id, conversation_id, _lookup_key) =
        open_ignored_insert_tail_fixture();

    // Packet 1 takes the append-only tail fast path: idx = 5 collides with the persisted
    // row and is dropped by INSERT OR IGNORE, while idx = 7 inserts and advances the tail
    // created_at past the dropped row so packet 2 must plan through the general path.
    let mut packet1 = ignored_insert_tail_conversation(200, None, "new message M");
    packet1
        .messages
        .push(cass004_tail_message(7, 300, "tail advancing row"));

    // Packet 2 in the SAME batch carries the identical replay-core (same created_at, role,
    // author, content) shifted to idx = 6.
    let mut packet2 = ignored_insert_tail_conversation(200, None, "new message M");
    packet2.messages[0].idx = 6;

    let outcomes = storage
        .insert_conversations_batched(&[(agent_id, None, &packet1), (agent_id, None, &packet2)])
        .unwrap();

    assert_eq!(outcomes.len(), 2);
    assert_eq!(
        outcomes[0].inserted_indices,
        vec![7],
        "idx = 5 must be dropped by INSERT OR IGNORE while idx = 7 inserts"
    );
    assert_eq!(
        outcomes[1].inserted_indices,
        vec![6],
        "a shifted-idx replay of a row that was never inserted must not be suppressed \
         by poisoned pending replay fingerprints (CASS-004)"
    );

    let stored: Vec<(i64, String)> = storage
        .conn
        .query_map_collect(
            "SELECT idx, content FROM messages WHERE conversation_id = ?1 ORDER BY idx",
            fparams![conversation_id],
            |row| Ok((row.get_typed(0)?, row.get_typed(1)?)),
        )
        .unwrap();
    assert_eq!(
        stored,
        vec![
            (5, "persisted tail row".to_string()),
            (6, "new message M".to_string()),
            (7, "tail advancing row".to_string()),
        ],
        "the persisted row must keep its content while the shifted replay lands at idx = 6"
    );
}

fn cass004_base_conversation() -> Conversation {
    Conversation {
        id: None,
        agent_slug: "codex".into(),
        workspace: None,
        external_id: Some("cass004-raise-ignore".into()),
        title: Some("CASS-004 raise ignore".into()),
        source_path: PathBuf::from("/tmp/cass004-raise-ignore.jsonl"),
        started_at: Some(1_700_000_000_000),
        ended_at: None,
        approx_tokens: None,
        metadata_json: serde_json::Value::Null,
        messages: vec![cass004_tail_message(0, 100, "base row")],
        source_id: LOCAL_SOURCE_ID.into(),
        origin_host: None,
    }
}

#[test]
fn batched_insert_raise_ignore_drop_does_not_poison_shifted_idx_replay_in_same_batch() {
    let dir = TempDir::new().unwrap();
    let db_path = dir.path().join("cass004-raise-ignore.db");
    let storage = SqliteStorage::open(&db_path).unwrap();
    let agent_id = storage
        .ensure_agent(&Agent {
            id: None,
            slug: "codex".into(),
            name: "Codex".into(),
            version: None,
            kind: AgentKind::Cli,
        })
        .unwrap();
    let initial = cass004_base_conversation();
    let inserted = storage
        .insert_conversation_tree(agent_id, None, &initial)
        .unwrap();
    let conversation_id = inserted.conversation_id;
    assert_eq!(inserted.inserted_indices, vec![0]);

    // Trigger: silently drop every insert at idx = 1 (RAISE(IGNORE)), so packet 1's
    // planned idx = 1 row never reaches the messages table.
    storage
        .conn
        .execute_compat(
            "CREATE TRIGGER cass004_ignore_idx1 BEFORE INSERT ON messages
             WHEN NEW.idx = 1 BEGIN SELECT RAISE(IGNORE); END",
            fparams![],
        )
        .unwrap();

    // Both packets are full snapshots including the persisted base row, forcing the
    // general collect_new_messages_for_existing_conversation path. Packet 1 plans the
    // replay-core at idx = 1 (dropped by the trigger); packet 2 in the SAME batch
    // carries the identical replay-core shifted to idx = 2.
    let mut packet1 = cass004_base_conversation();
    packet1
        .messages
        .push(cass004_tail_message(1, 200, "ignored message M"));
    let mut packet2 = cass004_base_conversation();
    packet2
        .messages
        .push(cass004_tail_message(2, 200, "ignored message M"));

    let outcomes = storage
        .insert_conversations_batched(&[(agent_id, None, &packet1), (agent_id, None, &packet2)])
        .unwrap();

    assert_eq!(outcomes.len(), 2);
    assert!(
        outcomes[0].inserted_indices.is_empty(),
        "the trigger must drop the planned idx = 1 row"
    );
    assert_eq!(
        outcomes[1].inserted_indices,
        vec![2],
        "a shifted-idx replay of a trigger-dropped row must insert, not be suppressed \
         by poisoned pending replay fingerprints (CASS-004)"
    );

    let stored: Vec<(i64, String)> = storage
        .conn
        .query_map_collect(
            "SELECT idx, content FROM messages WHERE conversation_id = ?1 ORDER BY idx",
            fparams![conversation_id],
            |row| Ok((row.get_typed(0)?, row.get_typed(1)?)),
        )
        .unwrap();
    assert_eq!(
        stored,
        vec![
            (0, "base row".to_string()),
            (2, "ignored message M".to_string()),
        ],
        "idx = 1 must never be persisted while the shifted replay lands at idx = 2"
    );

    let tail: (Option<i64>, Option<i64>) = storage
        .conn
        .query_row_map(
            "SELECT last_message_idx, last_message_created_at
             FROM conversation_tail_state WHERE conversation_id = ?1",
            fparams![conversation_id],
            |row| Ok((row.get_typed(0)?, row.get_typed(1)?)),
        )
        .unwrap();
    assert_eq!(
        tail,
        (Some(2), Some(200)),
        "tail state must reflect the verified inserted row at idx = 2"
    );
}
