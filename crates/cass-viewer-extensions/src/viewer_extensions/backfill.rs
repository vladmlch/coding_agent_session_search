//! Task 14: extension backfill for archives indexed before the profile ran.
//!
//! `viewer_session_facts` and the structural projection are populated inside
//! the canonical ingest pass (the `persist_conversation`/batch hooks call
//! the best-effort publishers on the just-committed `Conversation`). An
//! archive indexed BEFORE `--init-extensions` ever ran never saw that pass,
//! so its extension tables stayed empty forever and `search_sessions`/
//! `list_sessions` honestly refused `facts_pending`/`data_unavailable`.
//!
//! This module is the repair lane: it replays committed canonical rows
//! through the SAME packet reconstruction the ingest hooks use —
//! `facts::facts_for_canonical` / `projection::structure_for_canonical`
//! build the `ConversationPacket` via
//! `ConversationPacket::from_canonical_replay`, so the only work here is
//! faithful hydration of the committed `Conversation` (messages AND
//! snippets: snippet fields feed `semantic_hash`, so skipping them would
//! key the backfilled rows on a different `source_revision` than ingest
//! would have produced). No source JSONL is re-parsed.
//!
//! Guarantees:
//! * Bounded: one explicit transaction per `batch_size` conversations;
//!   each conversation publishes under a SAVEPOINT so a single bad row
//!   neither aborts the batch nor commits half a publication.
//! * Extension-tables only: canonical tables are read, never written, so
//!   `canonical_revision` cannot move; `projection_revision` bumps only on
//!   a genuinely changed projection (the publish functions' own rule).
//! * Idempotent/resumable: the publishers' `(extractor_version |
//!   projection_version, source_revision)` keys make an interrupted run
//!   safe to re-run; the durable archive/contract-bound cursor resumes
//!   bounded passes, whose limit counts republication work rather than
//!   already-current rows scanned through.
//! * Honest: a conversation whose publish fails is rolled back to its
//!   savepoint, counted in [`BackfillStats::failures`], and re-derived on
//!   a later rotating pass (the failed receipt remains durable evidence).

use anyhow::{Context, Result, bail};
use crate::franken_sync::compat::{ParamValue, RowExt};
use crate::franken_sync::{Connection, TransactionBehavior};
use crate::model::types::Conversation;

use super::canonical::{
    list_conversation_page, list_conversations_by_ids, table_exists, tail_state_present,
};
use super::facts::{self, FactPublishOutcome};
use super::projection::{self, ProjectionPublishOutcome};

/// Conversations per backfill transaction. Matches the batching granularity
/// the serial ingest path already commits at, and bounds both the
/// transaction's WAL footprint and the work a crash has to redo.
pub const DEFAULT_BATCH_SIZE: usize = 256;

/// Which conversations a backfill run covers.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum BackfillSelection {
    /// Every conversation in the archive, ascending by canonical id (the
    /// `--backfill-viewer-extensions` default).
    #[default]
    All,
    /// Exactly these canonical ids (the incremental re-projection lane's
    /// stale set). Duplicated or unsorted ids are normalized on entry;
    /// ids absent from the archive hydrate to nothing and the run
    /// continues past them — a deleted-since-detection id must not
    /// truncate the pass.
    ConversationIds(Vec<i64>),
}

/// Per-run controls for [`backfill_viewer_extensions`].
#[derive(Debug, Clone)]
pub struct BackfillOptions {
    /// Maximum conversations hydrated + published per transaction.
    pub batch_size: usize,
    /// Optional cap on conversations scanned in this run (testing and
    /// operator control on very large archives). A capped run is fully
    /// resumable: committed rows keep their idempotence keys and the next
    /// run skips them as `SkippedUnchanged`.
    pub limit: Option<usize>,
    /// Which conversations this run covers (see [`BackfillSelection`]).
    pub selection: BackfillSelection,
}

impl Default for BackfillOptions {
    fn default() -> Self {
        Self {
            batch_size: DEFAULT_BATCH_SIZE,
            limit: None,
            selection: BackfillSelection::default(),
        }
    }
}

/// Outcome counters for one [`backfill_viewer_extensions`] run. A run that
/// published nothing new reports `*_skipped_unchanged` for every row — the
/// observable `SkippedUnchanged` semantics the re-run contract requires.
#[derive(Debug, Default)]
pub struct BackfillStats {
    /// Canonical conversations scanned (attempted), including failures.
    pub conversations_scanned: usize,
    /// Conversations whose coherent generation was (re)published this
    /// run — the full republish path (`publish_ingest_generation_in_tx`:
    /// facts/projection rows, search regions and the region mark, and the
    /// receipt all rewritten in one savepoint), regardless of whether the
    /// individual facts/projection row sets came out unchanged. The
    /// complement of the outer receipt+markers skip, which counts a
    /// conversation without republishing anything.
    pub generations_republished: usize,
    /// `viewer_session_facts` rows inserted or deterministically replaced.
    pub facts_published: usize,
    /// Facts rows skipped because `(extractor_version, source_revision)`
    /// already matched — the idempotent re-run marker.
    pub facts_skipped_unchanged: usize,
    /// Projection row-sets inserted or deterministically replaced.
    pub structure_published: usize,
    /// Projections skipped on `(projection_version, source_revision,
    /// extractor_version)`.
    pub structure_skipped_unchanged: usize,
    /// Conversations whose publication failed and was rolled back to its
    /// savepoint — each also carries a durable `failed` ingest receipt in
    /// `viewer_meta` (the exact reason) until a later run reconciles it.
    /// They are retried by the next run.
    pub failures: usize,
    /// Canonical ids of the failed conversations (for operator review).
    pub failed_conversation_ids: Vec<i64>,
    /// Sessions that carried a NON-`complete` ingest receipt (`pending`
    /// or `failed`) before this run and are now durably `complete` — the
    /// reconciliation signal for interrupted ingest publications. A hard
    /// ingest crash (kill before the generation commit) leaves no receipt
    /// at all, so those sessions converge as ordinary `published` work
    /// through the same revision-keyed scan.
    pub reconciled: usize,
    /// `limit` was reached mid-archive; more work remains for a later run.
    pub limit_reached: bool,
    /// Browse sort tie keys (`viewer_session_sort.tie_key`) the end-of-run
    /// convergence resolved to a verified public identity.
    pub sort_ties_resolved: usize,
    /// Tie rows whose identity recomputation refused — the refusal kind is
    /// persisted in `tie_error` so browse surfaces the same typed refusal
    /// the oracle would.
    pub sort_ties_refused: usize,
}

// ---------------------------------------------------------------------------
// Archive-bound bounded-scan cursor
// ---------------------------------------------------------------------------

/// `viewer_meta` key for the archive-wide bounded backfill cursor. The v1
/// value is JSON so a malformed or older shape fails closed to a full scan
/// instead of resuming at an unverifiable position.
pub const BACKFILL_CURSOR_KEY: &str = "viewer_backfill_cursor_v1";

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct BackfillCursor {
    archive_identity: String,
    facts_version: i64,
    projection_version: i64,
    region_version: i64,
    after_id: i64,
}

fn archive_identity(connection: &Connection) -> Result<String> {
    if let Some(identity) = connection
        .file_identity()
        .context("reading canonical archive file identity")?
    {
        return Ok(format!("inode:{}:{}", identity.device, identity.inode));
    }
    Ok(connection
        .path()
        .map(|path| format!("path:{}", path.display()))
        .unwrap_or_else(|| "memory".to_string()))
}

fn cursor_contract() -> (i64, i64, i64) {
    (
        facts::FACTS_EXTRACTOR_VERSION,
        projection::PROJECTION_VERSION,
        crate::viewer_extensions::search_regions::REGION_VERSION,
    )
}

fn read_backfill_cursor(db: &impl facts::FactsDb, archive: &str) -> Result<i64> {
    let rows = db.facts_query_map(
        "SELECT value FROM viewer_meta WHERE key = ?1 LIMIT 1",
        &[ParamValue::from(BACKFILL_CURSOR_KEY)],
        |row| row.get_typed::<String>(0),
    )?;
    let Some(text) = rows.into_iter().next() else {
        return Ok(0);
    };
    let Ok(cursor) = serde_json::from_str::<BackfillCursor>(&text) else {
        return Ok(0);
    };
    let (facts_version, projection_version, region_version) = cursor_contract();
    if cursor.archive_identity == archive
        && cursor.facts_version == facts_version
        && cursor.projection_version == projection_version
        && cursor.region_version == region_version
    {
        Ok(cursor.after_id.max(0))
    } else {
        Ok(0)
    }
}

fn write_backfill_cursor(db: &impl facts::FactsDb, archive: &str, after_id: i64) -> Result<()> {
    let (facts_version, projection_version, region_version) = cursor_contract();
    let value = serde_json::to_string(&BackfillCursor {
        archive_identity: archive.to_string(),
        facts_version,
        projection_version,
        region_version,
        after_id: after_id.max(0),
    })
    .context("serializing viewer backfill cursor")?;
    db.facts_execute(
        "INSERT OR REPLACE INTO viewer_meta (key, value) VALUES (?1, ?2)",
        &[
            ParamValue::from(BACKFILL_CURSOR_KEY),
            ParamValue::from(value),
        ],
    )?;
    Ok(())
}

fn has_conversation_after(db: &impl facts::FactsDb, after_id: i64) -> Result<bool> {
    Ok(!db
        .facts_query_map(
            "SELECT 1 FROM conversations WHERE id > ?1 LIMIT 1",
            &[ParamValue::from(after_id)],
            |_| Ok(()),
        )?
        .is_empty())
}

fn backfill_work_units(stats: &BackfillStats) -> usize {
    stats
        .generations_republished
        .saturating_add(stats.failures)
}

// ---------------------------------------------------------------------------
// Driver
// ---------------------------------------------------------------------------

const CONVERSATION_SAVEPOINT: &str = "cass_viewer_backfill_conv";

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or(0)
}

/// Publish one coherent extension generation for a hydrated canonical
/// conversation under a savepoint, through the SAME
/// `publish_ingest_generation_in_tx` body the ingest hooks run — one
/// shared replay, one `source_revision`, facts + structure + parent fixup
/// + the `complete` receipt inside the generation unit. A durable
///   `complete` receipt at this exact generation is the resumable skip key.
///
/// A failed conversation rolls back to its savepoint and leaves a DURABLE
/// `failed` ingest receipt (written outside the savepoint but inside the
/// batch transaction) with the exact reason — the pending/failed receipt
/// set the next run reconciles.
fn publish_one(
    tx: &crate::franken_sync::compat::Transaction<'_>,
    conv: &Conversation,
    conversation_id: i64,
    stats: &mut BackfillStats,
) -> Result<()> {
    // Outer-scope so a failure mark can bind what was actually attempted.
    let mut attempted_revision = 0_i64;
    let mut attempted_attempts = 1_i64;
    tx.execute(&format!("SAVEPOINT {CONVERSATION_SAVEPOINT}"))?;
    let result = (|| -> Result<()> {
        // One shared replay → the coherent (source_revision) pair.
        let generation = projection::generation_for_canonical(tx, conv, conversation_id)?;
        let source_revision = generation.facts.source_revision;
        attempted_revision = source_revision;

        let previous = facts::ingest_receipt_for(tx, conversation_id)?;
        attempted_attempts = previous
            .as_ref()
            .map(|receipt| receipt.attempts + 1)
            .unwrap_or(1);
        let was_incomplete = previous
            .as_ref()
            .is_some_and(|receipt| receipt.state != facts::RECEIPT_COMPLETE);
        if let Some(receipt) = &previous
            && receipt.state == facts::RECEIPT_COMPLETE
            && receipt.source_revision == source_revision
            && receipt.extractor_version == facts::FACTS_EXTRACTOR_VERSION
            && receipt.projection_version == projection::PROJECTION_VERSION
            // `complete` is only honest while both lane markers are durably
            // visible — a receipt over deleted/lost rows is divergence the
            // republish below repairs in the same commit.
            && projection::generation_markers_visible(tx, conversation_id, source_revision)?
        {
            stats.facts_skipped_unchanged += 1;
            stats.structure_skipped_unchanged += 1;
            return Ok(());
        }

        let mut receipt = facts::IngestReceipt {
            conversation_id,
            state: facts::RECEIPT_PENDING.to_string(),
            source_revision,
            extractor_version: facts::FACTS_EXTRACTOR_VERSION,
            projection_version: projection::PROJECTION_VERSION,
            reason: None,
            attempts: attempted_attempts,
            updated_at_ms: now_ms(),
        };
        // The pending mark rides the savepoint: it is only durable when
        // the rest of the generation is (a batch crash leaves no false
        // state behind — this conversation simply retries next run).
        facts::write_ingest_receipt(tx, &receipt)?;
        receipt.state = facts::RECEIPT_COMPLETE.to_string();
        let (facts_outcome, structure_outcome) = projection::publish_ingest_generation_in_tx(
            tx,
            conv,
            conversation_id,
            &generation,
            &receipt,
        )?;
        match facts_outcome {
            FactPublishOutcome::Published => stats.facts_published += 1,
            FactPublishOutcome::SkippedUnchanged => stats.facts_skipped_unchanged += 1,
            FactPublishOutcome::ExtensionNotInstalled => {
                bail!("viewer_session_facts missing inside an installed profile")
            }
        }
        match structure_outcome {
            ProjectionPublishOutcome::Published => stats.structure_published += 1,
            ProjectionPublishOutcome::SkippedUnchanged => stats.structure_skipped_unchanged += 1,
            ProjectionPublishOutcome::ExtensionNotInstalled => {
                bail!("viewer_session_projection missing inside an installed profile")
            }
        }
        stats.generations_republished += 1;
        if was_incomplete {
            stats.reconciled += 1;
        }
        Ok(())
    })();
    match result {
        Ok(()) => {
            tx.execute(&format!("RELEASE SAVEPOINT {CONVERSATION_SAVEPOINT}"))?;
            Ok(())
        }
        Err(error) => {
            // Roll the failed conversation back; the batch and its other
            // conversations still commit. Then leave a durable `failed`
            // receipt — outside the rolled-back savepoint, inside the
            // batch transaction — so the interruption is auditable and
            // the next run's incomplete-receipt set names it.
            let cleanup = tx.execute(&format!(
                "ROLLBACK TO SAVEPOINT {CONVERSATION_SAVEPOINT}; \
                 RELEASE SAVEPOINT {CONVERSATION_SAVEPOINT}"
            ));
            if let Err(rollback_error) = cleanup {
                return Err(error.context(format!(
                    "backfill savepoint rollback also failed: {rollback_error}"
                )));
            }
            let failed = facts::IngestReceipt {
                conversation_id,
                state: facts::RECEIPT_FAILED.to_string(),
                source_revision: attempted_revision,
                extractor_version: facts::FACTS_EXTRACTOR_VERSION,
                projection_version: projection::PROJECTION_VERSION,
                reason: Some(format!("{error:#}")),
                attempts: attempted_attempts,
                updated_at_ms: now_ms(),
            };
            if let Err(mark_error) = facts::write_ingest_receipt(tx, &failed) {
                return Err(error.context(format!(
                    "failed to record the publication failure durably: {mark_error}"
                )));
            }
            Err(error)
        }
    }
}

/// Replay committed canonical conversations through the ingest-time facts
/// and structure publications. Requires the `viewer_*` profile to be
/// installed already (the `--backfill-viewer-extensions` flag handler runs
/// `schema::ensure_schema` + `revisions::ensure_observers` first).
///
/// `progress` runs once per committed batch with the cumulative stats so a
/// long run reports incrementally. The end-of-run journal
/// `notify_committed_change` is the CALLER's job — one pass for the whole
/// run, not one per batch (a watching bridge sees a single coherent
/// publication).
pub fn backfill_viewer_extensions(
    connection: &Connection,
    options: &BackfillOptions,
    mut progress: impl FnMut(&BackfillStats),
) -> Result<BackfillStats> {
    for table in ["viewer_session_facts", "viewer_session_projection"] {
        if !table_exists(connection, table)? {
            bail!(
                "viewer extension profile is not installed ({table} missing); \
                 run --init-extensions first"
            );
        }
    }
    connection
        .execute("PRAGMA foreign_keys = ON")
        .context("enabling foreign key enforcement for extension backfill")?;
    let batch_size = options.batch_size.max(1);
    let tail_state = tail_state_present(connection)?;

    let mut stats = BackfillStats::default();
    let bounded_archive_scan = matches!(options.selection, BackfillSelection::All)
        && options.limit.is_some();
    let archive = archive_identity(connection)?;
    // Bounded archive scans resume at the durable cursor. Unbounded scans
    // deliberately remain a full census (their callers use them as the
    // convergence oracle) and clear the cursor after they complete.
    let mut after_id = if bounded_archive_scan {
        read_backfill_cursor(connection, &archive)?
    } else {
        0
    };
    // The exact-id flavor's normalized, ascending id list; the archive-wide
    // flavor leaves it empty and pages by keyset instead.
    let selection_ids: Vec<i64> = match options.selection {
        BackfillSelection::All => Vec::new(),
        BackfillSelection::ConversationIds(ref ids) => {
            let mut ids = ids.clone();
            ids.sort_unstable();
            ids.dedup();
            ids
        }
    };
    let mut ids_consumed = 0_usize;
    'outer: loop {
        let page: Vec<Conversation> = match options.selection {
            BackfillSelection::All => {
                // `--backfill-limit K` is a work budget: conversations that
                // already carry a complete current-generation receipt are
                // scanned through but do not consume K. Republished rows and
                // failed attempts do. This is what prevents an up-to-date
                // prefix from starving the tail while keeping the scan itself
                // bounded in `batch_size` pages.
                if options
                    .limit
                    .is_some_and(|limit| backfill_work_units(&stats) >= limit)
                {
                    stats.limit_reached = true;
                    break;
                }
                let page = list_conversation_page(
                    connection,
                    after_id,
                    batch_size as i64,
                    tail_state,
                )?;
                if page.is_empty() {
                    if bounded_archive_scan {
                        write_backfill_cursor(connection, &archive, 0)?;
                    }
                    break;
                }
                page
            }
            BackfillSelection::ConversationIds(_) => {
                if ids_consumed >= selection_ids.len() {
                    break;
                }
                let end = (ids_consumed + batch_size).min(selection_ids.len());
                let chunk = selection_ids[ids_consumed..end].to_vec();
                ids_consumed = end;
                // An all-deleted chunk hydrates to zero rows; that is not
                // the end of the pass — continue past it.
                list_conversations_by_ids(connection, &chunk, tail_state)?
            }
        };

        // The generation itself re-reads messages inside the write transaction's
        // canonical snapshot; carrying only the selected conversation headers
        // here avoids a second transcript-sized hydration outside it.
        let batch = page;

        let mut tx = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .context("opening extension backfill batch transaction")?;
        let mut last_processed = None::<i64>;
        let mut scan_complete = false;
        for (batch_index, conv) in batch.iter().enumerate() {
            if matches!(options.selection, BackfillSelection::All)
                && options
                    .limit
                    .is_some_and(|limit| backfill_work_units(&stats) >= limit)
            {
                break;
            }
            let conversation_id = conv.id.expect("paged rows carry canonical ids");
            if let Err(error) = publish_one(&tx, conv, conversation_id, &mut stats) {
                stats.failures += 1;
                stats.failed_conversation_ids.push(conversation_id);
                tracing::warn!(
                    target: "coding_agent_search::viewer_extensions::backfill",
                    conversation_id,
                    error = %error,
                    "extension backfill publication failed; the rotating cursor retries it on a later pass"
                );
            }
            stats.conversations_scanned += 1;
            last_processed = Some(conversation_id);
            if matches!(options.selection, BackfillSelection::All) {
                after_id = conversation_id;
            }
            if bounded_archive_scan {
                scan_complete = batch_index + 1 == batch.len()
                    && !has_conversation_after(&tx, conversation_id)?;
            }
        }
        if bounded_archive_scan && let Some(last_processed) = last_processed {
            // The cursor commits with the publication batch. A crash can
            // therefore repeat work, but it can never claim progress whose
            // rows rolled back. Reaching the archive tail wraps to zero so
            // dirty or newly inserted lower-id rows are revisited by later
            // bounded passes instead of starving forever.
            write_backfill_cursor(
                &tx,
                &archive,
                if scan_complete { 0 } else { last_processed },
            )?;
        }
        tx.commit()
            .context("committing extension backfill batch transaction")?;
        progress(&stats);
        if scan_complete {
            break 'outer;
        }
    }
    if matches!(options.selection, BackfillSelection::All) && options.limit.is_none() {
        // A completed full census is the convergence oracle: the next bounded
        // run starts a fresh rotation instead of trusting progress certified
        // before unbounded repair work may have changed lower rows.
        write_backfill_cursor(connection, &archive, 0)?;
    }
    // The publication loop republishes facts/structure only — browse sort
    // mirrors are maintained by the schema-v5 triggers, but the public tie
    // key needs the identity recomputation the triggers cannot express.
    // Converge every NULL remainder here so a completed backfill leaves no
    // `facts_pending`/`identity_conflict` browse refusals undiagnosed.
    let sort =
        super::sort::repair_sort_keys(connection).context("converging browse sort tie keys")?;
    stats.sort_ties_resolved = sort.resolved;
    stats.sort_ties_refused = sort.refused;
    Ok(stats)
}
