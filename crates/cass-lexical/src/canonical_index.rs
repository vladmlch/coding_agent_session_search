use std::collections::HashSet;

use anyhow::Result;
use cass_model::model::conversation_packet::{ConversationPacket, ConversationPacketProvenance};
use cass_model::model::origin_identity::{
    normalized_index_origin_host, normalized_index_origin_kind, normalized_index_source_id,
};
use cass_model::model::types::{Conversation, Message};
use cass_storage::franken_sync::compat::{ConnectionExt, ParamValue, RowExt};
use cass_storage::storage::sqlite::FrankenStorage;

use crate::index_writer::TantivyIndex;

const CANONICAL_LEXICAL_REPLAY_CHUNK_BYTES: usize = 64 * 1024 * 1024;

/// Hydrate the bounded envelope used to replay canonical rows into Quill.
pub fn canonical_lexical_conversation(
    storage: &FrankenStorage,
    conversation_id: i64,
) -> Result<Conversation> {
    let mut canonical = storage.raw().query_row_map(
        "SELECT COALESCE(a.slug, 'unknown'), c.external_id, c.title, c.source_path,
                c.started_at, c.ended_at, c.source_id, c.origin_host, w.path
         FROM conversations c
         LEFT JOIN agents a ON a.id = c.agent_id
         LEFT JOIN workspaces w ON w.id = c.workspace_id
         WHERE c.id = ?1",
        &[ParamValue::from(conversation_id)],
        |row| {
            let raw_source_id: Option<String> = row.get_typed(6)?;
            let raw_origin_host: Option<String> = row.get_typed(7)?;
            let source_id = normalized_index_source_id(
                raw_source_id.as_deref(),
                None,
                raw_origin_host.as_deref(),
            );
            let origin_host = if source_id == "local" {
                None
            } else {
                normalized_index_origin_host(raw_origin_host.as_deref())
            };
            Ok(Conversation {
                id: Some(conversation_id),
                agent_slug: row.get_typed(0)?,
                external_id: row.get_typed(1)?,
                title: row.get_typed(2)?,
                source_path: row.get_typed::<String>(3)?.into(),
                started_at: row.get_typed(4)?,
                ended_at: row.get_typed(5)?,
                workspace: row.get_typed::<Option<String>>(8)?.map(Into::into),
                approx_tokens: None,
                metadata_json: serde_json::Value::Null,
                messages: Vec::new(),
                source_id,
                origin_host,
            })
        },
    )?;
    let registered_kind = storage.get_source(&canonical.source_id)?.map(|source| source.kind);
    let origin_kind = normalized_index_origin_kind(
        &canonical.source_id,
        registered_kind.as_ref().map(|kind| kind.as_str()),
    );
    canonical.metadata_json = serde_json::json!({
        "cass": { "origin": {
            "source_id": &canonical.source_id,
            "kind": origin_kind,
            "host": &canonical.origin_host,
        }}
    });
    Ok(canonical)
}

pub fn canonical_lexical_packet(
    conversation: &Conversation,
    messages: Vec<Message>,
) -> ConversationPacket {
    let provenance = ConversationPacketProvenance {
        source_id: conversation.source_id.clone(),
        origin_kind: normalized_index_origin_kind(
            &conversation.source_id,
            conversation.metadata_json.pointer("/cass/origin/kind").and_then(serde_json::Value::as_str),
        ),
        origin_host: conversation.origin_host.clone(),
    };
    let mut canonical = conversation.clone();
    canonical.messages = messages;
    ConversationPacket::from_canonical_replay_owned(canonical, provenance)
}

/// Read the stored variants of just the message indices changed by persistence.
pub fn lexical_packet_for_changed_messages(
    storage: &FrankenStorage,
    conversation_id: i64,
    changed_indices: &[i64],
) -> Result<ConversationPacket> {
    let conversation = canonical_lexical_conversation(storage, conversation_id)?;
    let wanted: HashSet<i64> = changed_indices.iter().copied().collect();
    let mut messages = Vec::with_capacity(wanted.len());
    if let (Some(&first), Some(&last)) = (wanted.iter().min(), wanted.iter().max()) {
        storage.for_each_lexical_rebuild_message(
            conversation_id,
            Some((first, last)),
            |message| {
                if wanted.contains(&message.idx) {
                    messages.push(message);
                }
                Ok(true)
            },
        )?;
    }
    Ok(canonical_lexical_packet(&conversation, messages))
}

/// Split ordered message footprints into inclusive, bounded idx ranges.
pub fn lexical_rebuild_conversation_chunks(
    footprints: &[(i64, usize)],
    chunk_bytes: usize,
) -> Vec<(i64, i64)> {
    let mut chunks = Vec::new();
    let mut current: Option<(i64, i64, usize)> = None;
    for &(idx, bytes) in footprints {
        match current.as_mut() {
            Some((_, last, used)) if used.saturating_add(bytes) <= chunk_bytes => {
                *last = idx;
                *used = used.saturating_add(bytes);
            }
            _ => {
                if let Some((first, last, _)) = current.take() {
                    chunks.push((first, last));
                }
                current = Some((idx, idx, bytes));
            }
        }
    }
    if let Some((first, last, _)) = current {
        chunks.push((first, last));
    }
    chunks
}

pub fn replay_canonical_conversation_for_rebuild(
    storage: &FrankenStorage,
    index: &mut TantivyIndex,
    conversation_id: i64,
) -> Result<()> {
    replay_canonical_conversation_in_chunks(
        storage, index, conversation_id, CANONICAL_LEXICAL_REPLAY_CHUNK_BYTES,
    )
}

/// Reconcile bounded batches under stable document identities.
pub fn replay_canonical_conversation_in_chunks(
    storage: &FrankenStorage,
    index: &mut TantivyIndex,
    conversation_id: i64,
    chunk_bytes: usize,
) -> Result<()> {
    let conversation = canonical_lexical_conversation(storage, conversation_id)?;
    let footprints = storage.lexical_rebuild_message_footprints(conversation_id)?;
    for (first_idx, last_idx) in lexical_rebuild_conversation_chunks(&footprints, chunk_bytes) {
        let messages = storage.fetch_messages_for_lexical_rebuild_idx_range(
            conversation_id, first_idx, last_idx,
        )?;
        let packet = canonical_lexical_packet(&conversation, messages);
        let positions: Vec<_> = (0..packet.payload.messages.len()).collect();
        index.reconcile_messages_from_packet(&packet, &positions, Some(conversation_id))?;
    }
    Ok(())
}
