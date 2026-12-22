//! Canonical SQLite hydration for viewer-extension replay.
//!
//! Every projection input in this module is reconstructed from committed
//! canonical rows — conversation dimensions, metadata, messages in canonical
//! `idx` order (with their durable `messages.id`) and snippets — never from
//! the pre-reconciliation packet an ingest caller happened to hold. When the
//! caller supplies a transaction as the `FactsDb`, all of these reads share
//! that transaction's consistent SQLite snapshot.

use std::collections::HashMap;
use std::path::PathBuf;

use anyhow::{Context, Result};
use serde_json::Value;

use crate::franken_sync::compat::ParamValue;
use crate::franken_sync::{Row, compat::RowExt};
use crate::model::types::{Conversation, Message, MessageRole, Snippet};

use super::facts::FactsDb;

// ---------------------------------------------------------------------------
// Canonical hydration: rebuild the `Conversation` the ingest commit wrote,
// column-for-column with `FrankenStorage::list_conversations` +
// `fetch_messages`, plus the `snippets` child rows the packet hash needs.
// ---------------------------------------------------------------------------

/// `conversation_tail_state` is a later-schema additive table; archives
/// migrated from pre-v15 may not have it. Probe once per run (mirrors
/// `FrankenStorage::conversation_tail_state_table_present`).
pub(crate) fn tail_state_present(db: &impl FactsDb) -> Result<bool> {
    Ok(!db
        .facts_query_map(
            "SELECT 1 FROM sqlite_master WHERE type='table' \
             AND name='conversation_tail_state' LIMIT 1",
            &[],
            |_| Ok(()),
        )?
        .is_empty())
}

pub(crate) fn table_exists(db: &impl FactsDb, name: &str) -> Result<bool> {
    Ok(!db
        .facts_query_map(
            "SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1 LIMIT 1",
            &[ParamValue::from(name)],
            |_| Ok(()),
        )?
        .is_empty())
}

/// `deserialize_msgpack_to_json` semantics from cass-storage: non-empty
/// binary payloads either decode or yield `None` so callers can fall back to
/// their JSON shadow column. Empty payloads are not fabricated metadata here;
/// the callers' JSON-shadow fallback owns the compatibility default.
fn try_msgpack_to_json(bytes: &[u8]) -> Option<Value> {
    if bytes.is_empty() {
        return None;
    }
    rmp_serde::from_slice(bytes)
        .map_err(|error| {
            tracing::debug!(
                target: "coding_agent_search::viewer_extensions::backfill",
                error = %error,
                bytes_len = bytes.len(),
                "extension backfill: msgpack decode failed; trying JSON shadow"
            );
            error
        })
        .ok()
}

/// `franken_read_metadata_compat`: prefer a decodable `metadata_bin`, fall
/// back to the `metadata_json` text column when the binary payload is absent,
/// empty or corrupt, else an empty object.
fn read_metadata(row: &Row, json_idx: usize, bin_idx: usize) -> Value {
    if let Ok(Some(bytes)) = row.get_typed::<Option<Vec<u8>>>(bin_idx)
        && let Some(value) = try_msgpack_to_json(&bytes)
    {
        return value;
    }
    if let Ok(Some(text)) = row.get_typed::<Option<String>>(json_idx) {
        return serde_json::from_str(&text)
            .unwrap_or_else(|_| Value::Object(serde_json::Map::new()));
    }
    Value::Object(serde_json::Map::new())
}

/// `franken_read_message_extra_compat`: prefer a decodable `extra_bin`, fall
/// back to `extra_json` when the binary payload is absent, empty or corrupt,
/// else NULL.
fn read_extra(row: &Row, json_idx: usize, bin_idx: usize) -> Value {
    if let Ok(Some(bytes)) = row.get_typed::<Option<Vec<u8>>>(bin_idx)
        && let Some(value) = try_msgpack_to_json(&bytes)
    {
        return value;
    }
    if let Ok(Some(text)) = row.get_typed::<Option<String>>(json_idx) {
        return serde_json::from_str(&text).unwrap_or(Value::Null);
    }
    Value::Null
}

/// The `map_to_internal` provenance derivation (`indexer::extract_
/// provenance`): `metadata.cass.origin.{source_id,kind,host}` normalized
/// through the shared index rules. Re-deriving from the COMMITTED metadata
/// reproduces exactly the `(source_id, origin_host)` pair the ingest-time
/// `Conversation` carried — including the local-source-with-host edge the
/// storage-normalized `conversations.source_id`/`origin_host` columns do
/// not retain verbatim.
fn provenance_from_metadata(metadata: &Value) -> (String, Option<String>) {
    let cass_origin = metadata.get("cass").and_then(|cass| cass.get("origin"));
    let raw_source_id = cass_origin
        .and_then(|origin| origin.get("source_id"))
        .and_then(Value::as_str);
    let raw_origin_kind = cass_origin
        .and_then(|origin| origin.get("kind"))
        .and_then(Value::as_str);
    let origin_host = crate::model::origin_identity::normalized_index_origin_host(
        cass_origin
            .and_then(|origin| origin.get("host"))
            .and_then(Value::as_str),
    );
    let source_id = crate::model::origin_identity::normalized_index_source_id(
        raw_source_id,
        raw_origin_kind,
        origin_host.as_deref(),
    );
    (source_id, origin_host)
}

/// `role_from_str` (storage/sqlite.rs): the committed role text decodes
/// back to the same `MessageRole` `map_role` produced at ingest.
fn role_from_str(role: &str) -> MessageRole {
    match role {
        "user" => MessageRole::User,
        "agent" | "assistant" => MessageRole::Agent,
        "tool" => MessageRole::Tool,
        "system" => MessageRole::System,
        other => MessageRole::Other(other.to_string()),
    }
}

/// The canonical conversation SELECT shared by both paging flavors — same
/// column mapping as `FrankenStorage::list_conversations` (correlated
/// dimension lookups instead of a JOIN, tail-state-preferred `ended_at`,
/// `unknown` agent sentinel). Callers append their `WHERE`/`ORDER BY`.
fn conversation_select(tail_state: bool) -> String {
    let ended_at_projection = if tail_state {
        "COALESCE(\
             (SELECT ts.ended_at FROM conversation_tail_state ts \
              WHERE ts.conversation_id = c.id),\
             c.ended_at\
         )"
    } else {
        "c.ended_at"
    };
    format!(
        "SELECT c.id, \
             COALESCE((SELECT a.slug FROM agents a WHERE a.id = c.agent_id), 'unknown'), \
             (SELECT w.path FROM workspaces w WHERE w.id = c.workspace_id), \
             c.external_id, c.title, c.source_path, c.started_at, \
             {ended_at_projection}, c.approx_tokens, \
             c.metadata_json, c.source_id, c.origin_host, c.metadata_bin \
         FROM conversations c"
    )
}

/// The row mapper for [`conversation_select`] — column indexes are the
/// SELECT's, identical in both paging flavors.
fn map_conversation_row(row: &Row) -> Result<Conversation, crate::franken_sync::FrankenError> {
    let workspace_path: Option<String> = row.get_typed(2)?;
    let source_path: String = row.get_typed(5)?;
    let metadata_json = read_metadata(row, 9, 12);
    let (source_id, origin_host) = provenance_from_metadata(&metadata_json);
    Ok(Conversation {
        id: Some(row.get_typed(0)?),
        agent_slug: row.get_typed(1)?,
        workspace: workspace_path.map(PathBuf::from),
        external_id: row.get_typed(3)?,
        title: row.get_typed(4)?,
        source_path: PathBuf::from(source_path),
        started_at: row.get_typed(6)?,
        ended_at: row.get_typed(7)?,
        approx_tokens: row.get_typed(8)?,
        metadata_json,
        messages: Vec::new(),
        source_id,
        origin_host,
    })
}

/// Keyset-paged canonical conversation rows — ordered by `id` so bounded
/// batches page through the archive without OFFSET.
pub(crate) fn list_conversation_page(
    db: &impl FactsDb,
    after_id: i64,
    limit: i64,
    tail_state: bool,
) -> Result<Vec<Conversation>> {
    db.facts_query_map(
        &format!(
            "{} WHERE c.id > ?1 ORDER BY c.id LIMIT ?2",
            conversation_select(tail_state)
        ),
        &[ParamValue::from(after_id), ParamValue::from(limit)],
        map_conversation_row,
    )
    .context("listing canonical conversations for extension backfill")
}

/// The exact-id paging flavor ([`BackfillSelection::ConversationIds`]):
/// one bounded `IN` query per chunk, ascending, so the driver's batch
/// shape stays identical to the archive-wide flavor. Ids absent from the
/// archive hydrate to nothing here; the caller continues past the chunk.
pub(crate) fn list_conversations_by_ids(
    db: &impl FactsDb,
    ids: &[i64],
    tail_state: bool,
) -> Result<Vec<Conversation>> {
    debug_assert!(!ids.is_empty(), "id chunks are never empty");
    let placeholders = (1..=ids.len())
        .map(|ordinal| format!("?{ordinal}"))
        .collect::<Vec<_>>()
        .join(", ");
    let params: Vec<ParamValue> = ids.iter().map(|id| ParamValue::from(*id)).collect();
    db.facts_query_map(
        &format!(
            "{} WHERE c.id IN ({placeholders}) ORDER BY c.id",
            conversation_select(tail_state)
        ),
        &params,
        map_conversation_row,
    )
    .with_context(|| {
        format!(
            "listing {} conversations by id for extension backfill",
            ids.len()
        )
    })
}

/// Committed messages for one conversation — the `fetch_messages` column
/// set (`id, idx, role, author, created_at, content, extra_json,
/// extra_bin`) in canonical `idx` order — joined with the `snippets`
/// child rows so the replayed packet hashes identically to the ingest one.
pub(crate) fn hydrate_messages(db: &impl FactsDb, conversation_id: i64) -> Result<Vec<Message>> {
    let mut messages = db.facts_query_map(
        "SELECT id, idx, role, author, created_at, content, extra_json, extra_bin \
         FROM messages WHERE conversation_id = ?1 ORDER BY idx",
        &[ParamValue::from(conversation_id)],
        |row| {
            Ok(Message {
                id: Some(row.get_typed(0)?),
                idx: row.get_typed(1)?,
                role: role_from_str(&row.get_typed::<String>(2)?),
                author: row.get_typed(3)?,
                created_at: row.get_typed(4)?,
                content: row.get_typed(5)?,
                extra_json: read_extra(row, 6, 7),
                snippets: Vec::new(),
            })
        },
    )?;
    if messages.is_empty() || !table_exists(db, "snippets")? {
        return Ok(messages);
    }
    let mut snippets_by_message: HashMap<i64, Vec<Snippet>> = HashMap::new();
    for row in db.facts_query_map(
        "SELECT s.message_id, s.id, s.file_path, s.start_line, s.end_line, \
                s.language, s.snippet_text \
         FROM snippets s JOIN messages m ON m.id = s.message_id \
         WHERE m.conversation_id = ?1 \
         ORDER BY s.message_id, s.id",
        &[ParamValue::from(conversation_id)],
        |row| {
            Ok((
                row.get_typed::<i64>(0)?,
                Snippet {
                    id: Some(row.get_typed(1)?),
                    file_path: row.get_typed::<Option<String>>(2)?.map(PathBuf::from),
                    start_line: row.get_typed(3)?,
                    end_line: row.get_typed(4)?,
                    language: row.get_typed(5)?,
                    snippet_text: row.get_typed(6)?,
                },
            ))
        },
    )? {
        snippets_by_message.entry(row.0).or_default().push(row.1);
    }
    for message in &mut messages {
        if let Some(id) = message.id
            && let Some(snippets) = snippets_by_message.remove(&id)
        {
            message.snippets = snippets;
        }
    }
    Ok(messages)
}

/// Hydrate one committed canonical conversation, including its canonical
/// messages and snippets. `None` means the conversation id is absent (for
/// example it was deleted between selection and replay); callers must treat
/// that as unavailable canonical input rather than falling back to a stale
/// in-memory packet.
pub(crate) fn canonical_conversation(
    db: &impl FactsDb,
    conversation_id: i64,
) -> Result<Option<Conversation>> {
    let tail_state = tail_state_present(db)?;
    let mut rows = list_conversations_by_ids(db, &[conversation_id], tail_state)?;
    let Some(mut conversation) = rows.pop() else {
        return Ok(None);
    };
    conversation.messages = hydrate_messages(db, conversation_id).with_context(|| {
        format!("hydrating canonical messages for conversation {conversation_id}")
    })?;
    Ok(Some(conversation))
}
