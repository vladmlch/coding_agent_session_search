use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt::Write as _;
use std::path::Path;
#[cfg(test)]
use std::time::Duration;

use anyhow::Result;

use crate::indexer::LexicalPopulationStrategy;
#[cfg(test)]
use crate::indexer::WatchLexicalTestFault;
use crate::indexer::semantic::{
    EmbeddingInput, packet_embedding_inputs_from_storage_for_message_ids,
};
use cass_connectors::connectors::NormalizedConversation;
use cass_model::model::conversation_packet::ConversationPacket;
pub(super) use cass_lexical::canonical_index::lexical_packet_for_changed_messages;
#[cfg(test)]
pub(super) use cass_lexical::canonical_index::{
    canonical_lexical_conversation, canonical_lexical_packet, replay_canonical_conversation_in_chunks,
};
pub(super) use cass_lexical::canonical_index::replay_canonical_conversation_for_rebuild;
use cass_lexical::index_writer::TantivyIndex;
use cass_storage::franken_sync::compat::{ConnectionExt, ParamValue, RowExt};
use cass_storage::storage::sqlite::{FrankenStorage, InsertOutcome};

/// Map `outcome.inserted_indices` (message idx values from
/// `InsertOutcome`) onto positional indices into the packet's
/// messages Vec. Preserves source ordering so the lexical sink
/// emits docs in the same order the legacy filter produced.
pub(super) fn positional_indices_for_inserted(
    packet: &ConversationPacket,
    inserted_indices: &[i64],
) -> Vec<usize> {
    if inserted_indices.is_empty() {
        return Vec::new();
    }
    // Small linear-search lookup is fine here: a single conversation's
    // inserted_indices is bounded by message count (typically <100,
    // rarely >>10k) and we only run this once per persist outcome.
    let inserted: HashSet<i64> = inserted_indices.iter().copied().collect();
    packet
        .payload
        .messages
        .iter()
        .enumerate()
        .filter(|(_, message)| inserted.contains(&message.idx))
        .map(|(position, _)| position)
        .collect()
}

pub(super) fn changed_message_indices(outcome: &InsertOutcome) -> Vec<i64> {
    outcome
        .inserted_indices
        .iter()
        .chain(&outcome.updated_indices)
        .copied()
        .collect()
}

/// Stage one persisted session's region documents on the lexical lane's
/// writer. Only `IncrementalInline` writes into the live snapshot, so only
/// it may skip a session whose region documents are already published.
/// The rebuild lanes (`InlineRebuildFromScan`, `DeferredAuthoritativeDbRebuild`)
/// populate a fresh snapshot that holds no region documents, so every
/// persisted session must re-materialize there.
pub(super) fn stage_persisted_region_docs(
    index: &mut TantivyIndex,
    db: &impl cass_viewer_extensions::viewer_extensions::facts::FactsDb,
    conversation_id: i64,
    lexical_strategy: LexicalPopulationStrategy,
) -> Result<usize> {
    if lexical_strategy == LexicalPopulationStrategy::IncrementalInline {
        index.stage_search_region_docs_unless_published(db, conversation_id)
    } else {
        index.stage_search_region_docs(db, conversation_id)
    }
}

/// Whole-archive republish deferral threshold: once MORE sessions than
/// this carry stale-version region marks, per-batch region-doc
/// convergence costs one Quill segment publish per persist batch — the
/// streaming batch limits make every oversized agent session its own
/// batch, so a REGION_VERSION republish of thousands of sessions
/// publishes thousands of successor segments and re-validates the whole
/// archive that many times (measured 2026-11-10 on the owner's
/// 6,107-session archive: the incumbent lane spent ~3 s per session and
/// was heading past six hours). Above the threshold the lane defers
/// convergence to its final commit. Below it, convergence keeps riding
/// each batch's prelude so ordinary incremental runs, watch events and
/// crash leftovers converge with their batch exactly as before. Eight
/// streaming batches (64 conversations each) is far past any ordinary
/// incremental run's dirty set and small enough that a deferral never
/// delays a small run's first region search.
pub(in crate::indexer) const REGION_DOC_REPUBLISH_DEFER_MIN_STALE_SESSIONS: i64 = 512;

/// Latch whole-archive republish deferral onto the run's lexical writer
/// when the stale-version marks a REGION_VERSION bump leaves exceed
/// [`REGION_DOC_REPUBLISH_DEFER_MIN_STALE_SESSIONS`]. The non-watch
/// incremental lane calls this before its first persist batch (the scan
/// entry and the streaming consumer's prologue, each behind the scan
/// entry's lane gate `!opts.watch && opts.watch_once_paths.is_none()` —
/// the watch contract lives at the call sites, not in this helper);
/// the per-batch
/// region-doc prelude then stages nothing and the lane drains the
/// accumulated pending set with one bounded
/// [`TantivyIndex::converge_pending_search_region_docs`] pass right
/// before its final commit. Marks stay honestly `pending` in between —
/// a crash mid-run leaves exactly the state the next run's sweep
/// re-converges. Watch never latches (its chunks converge per event,
/// and a watch run has no final drain), and neither do the rebuild
/// lanes (a fresh snapshot re-materializes every session; additive
/// upserts do not republish). Idempotent: a second call on an already
/// latched writer is a no-op.
pub(in crate::indexer) fn maybe_defer_region_doc_convergence_for_republish(
    db: &impl cass_viewer_extensions::viewer_extensions::facts::FactsDb,
    index: &mut TantivyIndex,
) -> Result<()> {
    if index.region_doc_convergence_deferred_to_final_drain() {
        return Ok(());
    }
    let stale_sessions =
        cass_viewer_extensions::viewer_extensions::search_regions::stale_region_version_session_count(db)?;
    if stale_sessions > REGION_DOC_REPUBLISH_DEFER_MIN_STALE_SESSIONS {
        index.defer_region_doc_convergence_to_final_drain();
        tracing::info!(target: "coding_agent_search::indexer::persist::canonical_replay",
            stale_sessions,
            threshold = REGION_DOC_REPUBLISH_DEFER_MIN_STALE_SESSIONS,
            "region-doc republish set exceeds the deferral threshold; converging region documents once at this run's final commit instead of per persist batch"
        );
    }
    Ok(())
}

pub(super) fn publish_changed_packet_messages(
    index: &mut TantivyIndex,
    packet: &ConversationPacket,
    positional: &[usize],
    conversation_id: i64,
    has_revisions: bool,
) -> Result<()> {
    if has_revisions {
        index.reconcile_messages_from_packet(packet, positional, Some(conversation_id))
    } else {
        index.add_messages_from_packet(packet, Some(positional), Some(conversation_id), |_| Ok(()))
    }
}

pub(in crate::indexer) fn replay_watch_canonical_conversation(
    storage: &FrankenStorage,
    index: &mut TantivyIndex,
    conversation_id: i64,
) -> Result<()> {
    if should_inject_incremental_lexical_update_oom() {
        anyhow::bail!("out of memory");
    }
    replay_canonical_conversation_for_rebuild(storage, index, conversation_id)
}

#[cfg(test)]
#[derive(Debug, Clone, Default)]
pub(super) struct PersistConversationPerfProfile {
    pub(super) invocations: usize,
    pub(super) messages: usize,
    pub(super) inserted_messages: usize,
    pub(super) total_duration: Duration,
    pub(super) db_duration: Duration,
    pub(super) packet_duration: Duration,
    pub(super) positional_duration: Duration,
    pub(super) tantivy_add_duration: Duration,
}

#[cfg(test)]
impl PersistConversationPerfProfile {
    fn millis(duration: Duration) -> f64 {
        duration.as_secs_f64() * 1000.0
    }

    pub(super) fn log_summary(&self, label: &str) {
        let calls = self.invocations.max(1) as f64;
        let accounted_duration = self.db_duration
            + self.packet_duration
            + self.positional_duration
            + self.tantivy_add_duration;
        let residual_duration = self.total_duration.saturating_sub(accounted_duration);
        eprintln!(
            concat!(
                "CASS_PERSIST_STAGE_PROFILE ",
                "label={} calls={} messages={} inserted_messages={} ",
                "total_ms={:.3} db_ms={:.3} packet_ms={:.3} positional_ms={:.3} ",
                "tantivy_add_ms={:.3} residual_ms={:.3} ",
                "avg_total_ms={:.3} avg_db_ms={:.3} avg_packet_ms={:.3} ",
                "avg_positional_ms={:.3} avg_tantivy_add_ms={:.3}"
            ),
            label,
            self.invocations,
            self.messages,
            self.inserted_messages,
            Self::millis(self.total_duration),
            Self::millis(self.db_duration),
            Self::millis(self.packet_duration),
            Self::millis(self.positional_duration),
            Self::millis(self.tantivy_add_duration),
            Self::millis(residual_duration),
            Self::millis(self.total_duration) / calls,
            Self::millis(self.db_duration) / calls,
            Self::millis(self.packet_duration) / calls,
            Self::millis(self.positional_duration) / calls,
            Self::millis(self.tantivy_add_duration) / calls,
        );
    }
}

#[derive(Debug, Clone, Default)]
pub(in crate::indexer) struct PersistBatchOutcome {
    /// All successfully persisted identities, including unchanged replay.
    /// Watch recovery cannot infer this set from inserted/revised counts.
    pub canonical_conversation_ids: BTreeSet<i64>,
    pub inserted_conversations: usize,
    pub inserted_messages: usize,
    pub updated_messages: usize,
    pub workspace_changes: usize,
    pub semantic_delta_max_message_id: Option<i64>,
    pub semantic_delta_inputs: Vec<EmbeddingInput>,
    pub lexical_update_deferred: bool,
    pub lexical_update_error: Option<String>,
}

impl PersistBatchOutcome {
    pub(super) fn record_insert_outcome(&mut self, outcome: &InsertOutcome) {
        self.canonical_conversation_ids
            .insert(outcome.conversation_id);
        self.inserted_conversations = self
            .inserted_conversations
            .saturating_add(usize::from(outcome.conversation_inserted));
        self.inserted_messages = self
            .inserted_messages
            .saturating_add(outcome.inserted_indices.len());
        self.updated_messages = self
            .updated_messages
            .saturating_add(outcome.updated_indices.len());
        if outcome.workspace_changed {
            self.workspace_changes = self.workspace_changes.saturating_add(1);
            self.lexical_update_deferred = true;
            self.lexical_update_error =
                Some("canonical provider title or workspace changed".to_string());
        }
    }

    pub(super) fn extend_semantic_delta(
        &mut self,
        inputs: Vec<EmbeddingInput>,
        max_message_id: Option<i64>,
    ) {
        self.semantic_delta_inputs.extend(inputs);
        if let Some(max_message_id) = max_message_id {
            self.semantic_delta_max_message_id = Some(
                self.semantic_delta_max_message_id
                    .map_or(max_message_id, |current| current.max(max_message_id)),
            );
        }
    }

    pub(in crate::indexer) fn record_deferred_lexical_update(&mut self, error: &anyhow::Error) {
        self.lexical_update_deferred = true;
        if self.lexical_update_error.is_none() {
            self.lexical_update_error = Some(error.to_string());
        }
    }

    pub(in crate::indexer) fn merge(&mut self, other: Self) {
        self.canonical_conversation_ids
            .extend(other.canonical_conversation_ids);
        self.updated_messages = self.updated_messages.saturating_add(other.updated_messages);
        self.workspace_changes = self
            .workspace_changes
            .saturating_add(other.workspace_changes);
        self.inserted_conversations = self
            .inserted_conversations
            .saturating_add(other.inserted_conversations);
        self.inserted_messages = self
            .inserted_messages
            .saturating_add(other.inserted_messages);
        self.extend_semantic_delta(
            other.semantic_delta_inputs,
            other.semantic_delta_max_message_id,
        );
        if other.lexical_update_deferred {
            self.lexical_update_deferred = true;
            if self.lexical_update_error.is_none() {
                self.lexical_update_error = other.lexical_update_error;
            }
        }
    }
}

pub(super) fn should_defer_incremental_lexical_update_after_error(error: &anyhow::Error) -> bool {
    crate::indexer::error_is_out_of_memory(error)
}

#[cfg(test)]
pub(super) fn should_inject_incremental_lexical_update_oom() -> bool {
    crate::indexer::WATCH_LEXICAL_TEST_FAULT.with(|fault| match fault.get() {
        Some(WatchLexicalTestFault::PublicationAfter(0)) => true,
        Some(WatchLexicalTestFault::PublicationAfter(remaining)) => {
            fault.set(Some(WatchLexicalTestFault::PublicationAfter(remaining - 1)));
            false
        }
        _ => crate::indexer::INCREMENTAL_LEXICAL_UPDATE_TEST_OOM.with(std::cell::Cell::get),
    })
}

#[cfg(not(test))]
pub(super) fn should_inject_incremental_lexical_update_oom() -> bool {
    false
}

pub(super) fn load_inserted_message_ids_by_idx(
    storage: &FrankenStorage,
    conversation_id: i64,
    inserted_indices: &[i64],
) -> Result<HashMap<i64, i64>> {
    if inserted_indices.is_empty() {
        return Ok(HashMap::new());
    }

    let mut sql = String::from(
        "SELECT id, idx
         FROM messages
         WHERE conversation_id = ?1
           AND idx IN (",
    );
    let mut params = Vec::with_capacity(inserted_indices.len() + 1);
    params.push(ParamValue::from(conversation_id));
    for (offset, idx) in inserted_indices.iter().enumerate() {
        if offset > 0 {
            sql.push_str(", ");
        }
        let _ = write!(sql, "?{}", offset + 2);
        params.push(ParamValue::from(*idx));
    }
    sql.push_str(") ORDER BY id ASC");

    let rows: Vec<(i64, i64)> = storage.raw().query_map_collect(&sql, &params, |row| {
        Ok((row.get_typed(0)?, row.get_typed(1)?))
    })?;
    Ok(rows.into_iter().map(|(id, idx)| (idx, id)).collect())
}

pub(super) fn packet_semantic_delta_for_outcome(
    storage: &FrankenStorage,
    outcome: &InsertOutcome,
) -> Result<(Vec<EmbeddingInput>, Option<i64>)> {
    let changed_indices = changed_message_indices(outcome);
    if changed_indices.is_empty() {
        return Ok((Vec::new(), None));
    }

    let message_ids_by_idx =
        load_inserted_message_ids_by_idx(storage, outcome.conversation_id, &changed_indices)?;
    if message_ids_by_idx.len() != changed_indices.len() {
        tracing::warn!(target: "coding_agent_search::indexer::persist::canonical_replay",
            conversation_id = outcome.conversation_id,
            expected_changed_indices = changed_indices.len(),
            resolved_canonical_message_ids = message_ids_by_idx.len(),
            "skipping packet semantic delta rows without persisted canonical ids"
        );
    }
    let inserted_message_ids: HashSet<i64> = message_ids_by_idx.values().copied().collect();
    let max_message_id = inserted_message_ids.iter().copied().max();

    let inputs = packet_embedding_inputs_from_storage_for_message_ids(
        storage,
        &[outcome.conversation_id],
        &inserted_message_ids,
    )?;
    Ok((inputs, max_message_id))
}

fn raw_mirror_manifest_relative_path(conv: &NormalizedConversation) -> Option<&str> {
    conv.metadata
        .get("cass")
        .and_then(|cass| cass.get("raw_mirror"))
        .and_then(|raw_mirror| raw_mirror.get("manifest_relative_path"))
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

fn persisted_raw_mirror_db_link(
    conv: &NormalizedConversation,
    outcome: &InsertOutcome,
) -> cass_storage::raw_mirror::RawMirrorDbLink {
    cass_storage::raw_mirror::RawMirrorDbLink {
        conversation_id: Some(outcome.conversation_id),
        message_count: Some(conv.messages.len()),
        source_path: Some(conv.source_path.display().to_string()),
        started_at_ms: conv.started_at,
    }
}

pub(super) fn record_persisted_raw_mirror_db_link_groups<'a>(
    data_dir: &Path,
    conversations_and_outcomes: impl IntoIterator<
        Item = (&'a NormalizedConversation, &'a InsertOutcome),
    >,
) {
    let mut links_by_manifest: BTreeMap<String, Vec<cass_storage::raw_mirror::RawMirrorDbLink>> =
        BTreeMap::new();
    for (conv, outcome) in conversations_and_outcomes {
        let Some(manifest_relative_path) = raw_mirror_manifest_relative_path(conv) else {
            continue;
        };
        links_by_manifest
            .entry(manifest_relative_path.to_string())
            .or_default()
            .push(persisted_raw_mirror_db_link(conv, outcome));
    }

    for (manifest_relative_path, links) in links_by_manifest {
        if let Err(error) = cass_storage::raw_mirror::merge_manifest_db_links(
            data_dir,
            &manifest_relative_path,
            &links,
        ) {
            tracing::warn!(target: "coding_agent_search::indexer::persist::canonical_replay",
                link_count = links.len(),
                manifest_relative_path,
                error = %error,
                "failed to record persisted raw mirror conversation links"
            );
        }
    }
}

pub(super) fn record_persisted_raw_mirror_db_links(
    data_dir: Option<&Path>,
    convs: &[NormalizedConversation],
    outcomes: &[InsertOutcome],
) {
    let Some(data_dir) = data_dir else {
        return;
    };
    record_persisted_raw_mirror_db_link_groups(data_dir, convs.iter().zip(outcomes.iter()));
}

/// The single raw-mirror link for a conversation persisted in slices,
/// carrying the whole parsed conversation's message count. Per-slice links
/// would each add a distinct (and misleading) message count to the
/// manifest and re-verify the mirror blob once per slice.
pub(super) fn record_sliced_raw_mirror_db_link(
    data_dir: Option<&Path>,
    conv: &NormalizedConversation,
    conversation_id: i64,
) {
    let (Some(data_dir), Some(manifest_relative_path)) =
        (data_dir, raw_mirror_manifest_relative_path(conv))
    else {
        return;
    };
    let link = cass_storage::raw_mirror::RawMirrorDbLink {
        conversation_id: Some(conversation_id),
        message_count: Some(conv.messages.len()),
        source_path: Some(conv.source_path.display().to_string()),
        started_at_ms: conv.started_at,
    };
    if let Err(error) =
        cass_storage::raw_mirror::merge_manifest_db_links(data_dir, manifest_relative_path, &[link])
    {
        tracing::warn!(target: "coding_agent_search::indexer::persist::canonical_replay",
            manifest_relative_path,
            error = %error,
            "failed to record the raw mirror link of a conversation persisted in slices"
        );
    }
}
