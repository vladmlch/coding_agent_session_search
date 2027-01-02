//! Provider-specific session facts persisted at ingest (spec decisions 4/5).
//!
//! `extract_session_facts` projects a [`ConversationPacket`] into a typed,
//! nullable [`FactPublication`]; `publish_session_facts` upserts it into
//! `viewer_session_facts` idempotently on `(extractor_version,
//! source_revision)`: identical inputs skip the write, changed content is a
//! deterministic `INSERT OR REPLACE`. Unrecorded evidence stays NULL and the
//! per-scope coverage manifest records the exact reason — never a fabricated
//! zero.
//!
//! The behavioral oracle is the Viewer's `viewer/backends/cass/facts/*.py`;
//! this is a ported implementation over the normalized CASS packet, not a
//! re-parse of source journals (no JSONL rescan, no second parser).

use std::collections::BTreeSet;

use anyhow::{Context, Result};
use serde_json::{Value, json};

use crate::franken_sync::compat::{ConnectionExt, ParamValue, RowExt, Transaction};
use crate::franken_sync::{Connection, FrankenError, Row, TransactionBehavior};
use crate::model::conversation_packet::{ConversationPacket, ConversationPacketProvenance};
use crate::model::types::Conversation;

use super::providers;

// The quality bundle is a public field of [`FactPublication`], so its type
// must be nameable outside `providers`.
pub use providers::classification::SessionQualityMetrics;

/// Bump when any provider extraction semantics change so persisted rows
/// re-derive on the next ingest pass instead of silently going stale.
///
/// v2: antigravity record classification re-verified against the pinned
/// connector's real output (known USER_INPUT/PLANNER_RESPONSE/MODEL-step
/// shapes, narrowed envelope taint, connector-contract marks for dropped
/// source text and status).
/// v3: cursor no-record shapes (`extra == {}` with delivered content) no
/// longer mark `text_inventory`/`block_inventory` partial — the connector
/// delivers their whole text into `content` and lifts tool_use blocks into
/// invocations; only thinking stays unverifiable for them.
/// v4 (branch-only, never on main): antigravity F10 verdicts without the
/// cursor v3 change.
/// v5: v3 plus antigravity F10 — precise per-session verdicts from the
/// passthrough signals (`agy_source_truncated` is text absent at the
/// source), and `extra.error` text (distinct from the record content)
/// indexed as an `m{idx}:error` region (search_regions.rs, REGION_VERSION
/// 2), so the retired `agy_error_field_not_indexed` mark is gone.
/// v6: claude residual shapes — the Desktop sidecar metadata envelope is a
/// known shape whose culled body carries the explicit
/// `claude_sidecar_body_culled` source marker, the `{}` compaction product
/// is `extra_compacted` (never `claude_shape_unknown`), and
/// `isReplay`-marked audit pairs with envelope-stripped-identical content
/// dedup to the live record (providers/claude.rs, claude-facts-v2; the
/// sidecar `initialMessage` and the compacted/normalized invocation
/// arguments index as regions, search_regions.rs, REGION_VERSION 3).
/// v7: v6 plus the gemini extractor (raw-record extras: thoughts, toolCalls
/// with inline results and recorded status verdicts; compacted extras
/// partial) plus gemini regions — `thoughts` as `m{idx}:thinking` and
/// tool args/results as tool regions (search_regions.rs, REGION_VERSION
/// 4) — plus the pi_agent extractor (raw tree entries: toolCall blocks
/// paired with toolResult records by toolCallId, thinking blocks,
/// compaction/branch boundaries) and the opencode extractor (v2 row
/// extras: `"[Reasoning]"`/`"[Tool Output]"` markers count delivered
/// reasoning parts and prove tool parts whose identity/state the
/// connector drops; authors carry the model alias), and the copilot
/// extractor (connector-built extras: seam-archived invocations as the
/// only call evidence, thinking parts dropped by the connector, no
/// tool results archived — plus copilot tool regions from
/// `cass.invocations`).
/// v8: v7 plus the last-eight shapes — a replay-marked claude audit pair whose
/// envelope-stripped content DIFFERS is an audit REWRITE, never corruption:
/// both versions are local, region-indexed messages, so the live record
/// stays in the facts lane and the rewrite is recorded on the dedicated
/// `replay_conflict` scope (`claude_rewritten_replay`, partial; no strict
/// gate maps to it) while text verdicts stay complete
/// (providers/claude.rs, claude-facts-v3); unmarked different-content uuid
/// groups keep the all-core `conflicting_event`. Devin conflicting
/// call/output evidence narrows to the tool-verdict scopes and no longer
/// flips the oracle `complete` flag (providers/devin.rs, devin-facts-v2),
/// so chat/`block_inventory`/`text_inventory` stay complete. Codex calls
/// whose missing result is PROVEN interrupted at the source (the call is
/// the rollout's last record, or a later user message cuts the pending
/// turn) mark `tool_output_interrupted` — a source-absent reason — instead
/// of the not-read `tool_result_missing` (providers/codex.rs + mod.rs,
/// codex-facts-v2). Codex `image_url` tool-output parts (the OpenAI image
/// shape FAD emits with empty content for image-only outputs) are known
/// non-text in `recorded_text`, so an image-only output pairs its call with
/// no marks — never a `tool_output_not_recorded` claim about a record that
/// exists (providers/mod.rs, mirrored in the viewer-bridge
/// `get_tool_output` oracle).
/// v9: v8 plus copilot F14 — assistant rows whose extra carries the
/// verbatim `copilot_response_parts` array classify every part against
/// the verified VS Code shapes: joined markdown values are verified
/// against the delivered content (`copilot_part_text_not_in_content` on
/// a miss), `thinking` values plus `generatedTitle` count as thinking
/// blocks and index as `m{idx}:thinking` regions,
/// `toolInvocationSerialized` parts GROUP on `toolCallId` (one call per
/// invocation identity, named by the first part's `toolId`, its
/// `resultDetails` the recorded result) so delegation pairs can never
/// taint `conflicting_event`, and `mcpServersStarting` parts are the MCP
/// evidence (search_regions.rs, REGION_VERSION 5; providers/copilot.rs,
/// copilot-facts-v2). An unknown part shape keeps its not-read marks
/// (`copilot_part_unknown`); pre-F14 rows keep the drop marks and the
/// seam-invocation fallback.
/// v10: v9 plus the antigravity raw-record archive (FAD F15) — the antigravity connector archives the full raw
/// source record per message under `extra.agy_raw`, and the antigravity
/// extractor VERIFIES the block inventory from it (agy_raw_unverified /
/// agy_raw_field_unaccounted / agy_user_wrapper_unindexed) instead of
/// tainting every `agy_type` envelope record with the unverifiable
/// `agy_canonical_envelope` (providers/antigravity.rs,
/// antigravity-facts-v5). Pre-F15 packets keep the v8 verdicts unchanged.
/// v11: v10 plus the opencode parts archive (FAD F16) — opencode-facts-v2
/// verifies every assistant row's raw parts from `extra["parts"]` (each
/// tool part is both sides of one call, so it yields a call+result fact
/// pair; a part that renders no text still verifies; 1.x rows without a
/// row `type` dispatch on the packet role), completing the
/// tools/text/block/files inventories from proven data — including the
/// provably empty inventory — while pre-F16 rows keep the v1 marker
/// heuristics (providers/opencode.rs). A failed run's error record
/// verifies in both its shapes: a plain string, or the measured real
/// object form `{message, type}` whose `message` is the delivered failure
/// text (an error object with no readable message drifts
/// `opencode_error_text_unverifiable` unless provably textless).
/// v12: v11 plus the antigravity wrapper-scan mirror — the antigravity
/// extractor's USER_INPUT raw-record accounting scans wrapper blocks PER
/// TAG, exactly as the connector's `extract_tagged_blocks` does, so a
/// settings/metadata block whose open tag sits inside another block's
/// inner text is still its tag's first block and its lifted text
/// verifies; the false `agy_user_wrapper_unindexed` partial on the real
/// archive's overlapping-wrapper record retires, while text the
/// connector actually drops keeps the partial
/// (providers/antigravity.rs, antigravity-facts-v6). Pre-v12 rows keep
/// the v5 verdicts unchanged.
/// v13: v12 plus the tool-coverage fixes (owner decision, 2026-11-10,
/// §5.1–§5.5a): antigravity's name-only invocations synthesize stable
/// `agy-anon:{event}:{n}` pairing ids so `tool:`/`file:` answer (the
/// identity reason narrows to the exit/error scopes), the devin facts
/// lane reads the archived `cass.invocations` verbatim (retiring
/// `devin_tool_calls_not_normalized` where the calls are carried), and
/// codex calls whose record type is corpus-proven to never carry exit
/// status swap the not-read verdict for the allowlisted
/// `codex_tool_status_absent_at_source`. REGION_VERSION stays 6;
/// `cass index --full` converges pre-existing rows onto v13.
/// v14: v13 with the §5.5a exit rule narrowed per NAME (owner
/// follow-up, 2026-11-11): only census-proven zero-rendering names keep
/// the source-absent swap, and the renderer names (`exec_command`,
/// `write_stdin`) parse the `Process exited with code N` trailer into
/// recorded exit/error verdicts (facts + regions; REGION_VERSION moves
/// to 7); `cass index --full` converges pre-existing rows onto v14.
/// v15: v14 plus pinned-FAD subagent metadata for Cursor, Antigravity and
/// Devin, and Antigravity raw error text lifted into message content. The
/// generation receipt must re-extract unchanged packets after these ports;
/// changing only the provider's descriptive revision would leave old facts.
/// v16: route the already-registered Qoder connector's Claude-compatible
/// packets into facts, including its runtime model metadata fallback.
/// v17: resolve Codex subagent parent UUIDs against rollout basenames —
/// original and continuation-headed rollout ids, with Windows backslash
/// separators — while ambiguity, ancestor-directory UUIDs, UUID fragments
/// and stale late-parent fixups keep the parent unknown.
pub const FACTS_EXTRACTOR_VERSION: i64 = 17;

// ---------------------------------------------------------------------------
// Ingest publication receipts (durable generation state)
// ---------------------------------------------------------------------------

/// `viewer_meta` key prefix for per-session ingest publication receipts.
/// The full key is `{INGEST_RECEIPT_KEY_PREFIX}{conversation_id}`; the
/// suffix-only shape keeps receipts out of the `viewer_change_log_*`
/// journal bookkeeping namespace.
pub const INGEST_RECEIPT_KEY_PREFIX: &str = "ingest_receipt:";

/// Receipt `state` values — a generation is only ever `complete` when the
/// SAME transaction committed both `viewer_session_facts` and the
/// `viewer_session_projection` marker + link rows for this
/// `source_revision`. Anything else is honest unfinished work.
pub const RECEIPT_PENDING: &str = "pending";
pub const RECEIPT_COMPLETE: &str = "complete";
pub const RECEIPT_FAILED: &str = "failed";

/// Durable per-session publication receipt persisted in `viewer_meta`.
///
/// Lifecycle: the ingest orchestrator writes `complete` INSIDE the
/// generation transaction — the receipt becomes durable with the rows it
/// certifies and can never claim coverage they do not have, at a cost of
/// ONE durable commit per published conversation. A crash before that
/// commit leaves the pre-attempt state (no receipt, or the prior
/// receipt — possibly a `complete` at an older revision, honest for
/// that revision); the next ingest's revision-keyed skip check and the
/// backfill lane's full conversation scan both repair it. `failed` is
/// committed after the rollback with the exact error.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct IngestReceipt {
    pub conversation_id: i64,
    /// `pending|complete|failed` — see the `RECEIPT_*` constants.
    pub state: String,
    /// Content-addressed canonical marker (`semantic_hash` first 64 bits)
    /// this receipt binds — the generation's revision key.
    pub source_revision: i64,
    pub extractor_version: i64,
    pub projection_version: i64,
    /// Exact failure reason for `failed`; `null` otherwise.
    pub reason: Option<String>,
    /// Number of publication attempts for this conversation that reached a
    /// durable verdict (`complete` or `failed`). A hard crash before the
    /// generation commit leaves no trace in this count — the repair story
    /// is revision-keyed, not attempts-keyed.
    pub attempts: i64,
    pub updated_at_ms: i64,
}

/// The durable receipt for one session, or `None` when none was ever
/// written (a pre-profile session or a generation that was never
/// attempted — both discoverable as unattempted work).
pub fn ingest_receipt_for(
    db: &impl FactsDb,
    conversation_id: i64,
) -> Result<Option<IngestReceipt>> {
    if db
        .facts_query_map(
            "SELECT 1 FROM sqlite_master WHERE type='table' AND name='viewer_meta' LIMIT 1",
            &[],
            |_| Ok(()),
        )?
        .is_empty()
    {
        return Ok(None);
    }
    let rows = db.facts_query_map(
        "SELECT value FROM viewer_meta WHERE key = ?1 LIMIT 1",
        &[ParamValue::from(format!(
            "{INGEST_RECEIPT_KEY_PREFIX}{conversation_id}"
        ))],
        |row| row.get_typed::<String>(0),
    )?;
    let Some(text) = rows.into_iter().next() else {
        return Ok(None);
    };
    let receipt: IngestReceipt = serde_json::from_str(&text)
        .with_context(|| format!("viewer_meta ingest receipt for {conversation_id} is not JSON"))?;
    Ok(Some(receipt))
}

/// Write one receipt inside the caller's transaction boundary (a bare
/// `&Connection` commits immediately; inside the generation transaction
/// the write commits with the rows it certifies).
pub fn write_ingest_receipt(db: &impl FactsDb, receipt: &IngestReceipt) -> Result<()> {
    let value = serde_json::to_string(receipt).context("serializing ingest receipt")?;
    db.facts_execute(
        "INSERT OR REPLACE INTO viewer_meta (key, value) VALUES (?1, ?2)",
        &[
            ParamValue::from(format!(
                "{INGEST_RECEIPT_KEY_PREFIX}{}",
                receipt.conversation_id
            )),
            ParamValue::from(value),
        ],
    )?;
    Ok(())
}

/// Every receipt that is NOT `complete` — the durable set the explicit
/// resumable backfill reconciles. Sessions with no receipt at all are
/// covered by the backfill's conversation scan, not this list.
pub fn list_incomplete_ingest_receipts(db: &impl FactsDb) -> Result<Vec<IngestReceipt>> {
    if db
        .facts_query_map(
            "SELECT 1 FROM sqlite_master WHERE type='table' AND name='viewer_meta' LIMIT 1",
            &[],
            |_| Ok(()),
        )?
        .is_empty()
    {
        return Ok(Vec::new());
    }
    let mut receipts = Vec::new();
    for text in db.facts_query_map(
        "SELECT value FROM viewer_meta WHERE key LIKE ?1 ORDER BY key",
        &[ParamValue::from(format!("{INGEST_RECEIPT_KEY_PREFIX}%"))],
        |row| row.get_typed::<String>(0),
    )? {
        match serde_json::from_str::<IngestReceipt>(&text) {
            Ok(receipt) if receipt.state != RECEIPT_COMPLETE => receipts.push(receipt),
            Ok(_) => {}
            Err(error) => {
                tracing::warn!(
                    target: "coding_agent_search::viewer_extensions::facts",
                    error = %error,
                    "ignoring undecodable ingest receipt in viewer_meta"
                );
            }
        }
    }
    Ok(receipts)
}

/// Per-scope coverage record: `state` is one of
/// `complete|partial|unavailable|pending`, `reasons` are exact evidence
/// reasons — the manifest consumers print instead of trusting a blanket
/// `complete`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CoverageEntry {
    pub field: String,
    pub state: String,
    pub reasons: Vec<String>,
}

/// The closed allowlist of coverage `reason` codes that prove missing text
/// is ABSENT AT THE SOURCE — it never existed in any local record, so no
/// read of any local artifact could ever recover it (owner decision,
/// 2026-11-07). A gap whose reasons are ALL on this list is exact
/// evidence: strict search over the text that does exist stays strict.
/// Everything else — unknown shapes, parser/connector gaps, facts
/// pending, unrecorded tool output, dropped markers — is a NOT-READ gap
/// and keeps blocking strict search exactly as before.
///
/// Members:
/// - `agent_message_encrypted`: a provider-encrypted codex `agent_message`
///   handoff. The model hands the inter-agent payload over already
///   encrypted, so the rollout never held the plaintext — the sibling
///   `input_text` envelope header is the only readable part (pinned by
///   `codex_agent_message_encrypted_payload_is_known_unreadable`).
/// - `reasoning_encrypted` (owner follow-up, 2026-11-07): a codex
///   reasoning item carrying `encrypted_content`. `fn reasoning()` in
///   `providers/codex.rs` emits the code only for that payload — never
///   for a parse failure or unknown shape (those use
///   `reasoning_not_recorded` / `reasoning_part_unknown`). The provider
///   hands the reasoning over already encrypted, so no plaintext ever
///   existed locally.
/// - `thinking_redacted` (owner follow-up, 2026-11-07): a claude
///   `redacted_thinking` block. `fn part()` in `providers/claude.rs`
///   emits the code only for that explicit block type — never for an
///   unknown or malformed shape (those use `claude_content_unknown` /
///   `claude_content_malformed`). Anthropic returns redacted thinking
///   only encrypted, so no plaintext ever existed locally.
/// - `agy_source_truncated` (owner follow-up, 2026-11-08): the antigravity
///   `truncated_fields` passthrough marker (FAD F10). The source
///   application cut the named fields BEFORE persisting the record, so
///   the cut text never existed in any local record. `fn
///   source_truncation()` in `providers/antigravity.rs` emits the code
///   only for that explicit source marker — never for a parse failure or
///   unknown shape (a malformed marker keeps
///   `agy_truncated_fields_malformed`, a not-read gap).
/// - `tool_output_interrupted` (owner decision, 2026-11-08): a codex call
///   whose output record provably never existed in the append-only rollout.
///   `extract()` in `providers/codex.rs` emits the code only under one of
///   two proofs, evaluated over ALL packet events so any later record
///   (compacted or not) disqualifies: (a) the call is the packet's LAST
///   event — an append-only rollout ending on the call never wrote the
///   output record; (b) a user-role message follows the call — codex never
///   takes user input mid-turn, so the pending turn was cut. Any other
///   unpaired call keeps the not-read `tool_result_missing`.
/// - `claude_sidecar_body_culled` (owner follow-up, 2026-11-08): the Claude
///   Desktop sidecar envelope's explicit `cass.body_available == false`
///   marker (FAD `desktop_sidecar_metadata_message`). The Desktop app
///   states the CLI conversation body was culled before the sidecar was
///   written, so the missing body text never existed in any local record
///   (the sidecar's own metadata lines and `raw.initialMessage` DO exist
///   and index normally). `extract()` in `providers/claude.rs` emits the
///   code only for that explicit envelope with
///   `/cass/source == "claude_code_desktop_sidecar"` AND
///   `body_available == false` — a sidecar without the marker, or any
///   other unknown shape, keeps `claude_shape_unknown`, a not-read gap.
/// - `codex_tool_status_absent_at_source` (owner decision, 2026-11-10,
///   §5.5a; per-NAME narrowing 2026-11-11): a codex call whose NAME is
///   census-proven to never carry exit status in ANY shape (fields,
///   `Process exited with code N`, `Exit code: N`, `exit_code` inside a
///   JSON string — zero renderings across all 2,521 local rollouts), so
///   the missing `tool_exit`/`tool_error` verdict never existed in any
///   local record. `proven_no_exit` in `providers/codex.rs` checks the
///   per-kind name lists (custom `exec`: 0 of 63,546 outputs; every
///   zero-rendering `function_call` name, e.g. `wait` 0 of 3,041,
///   `wait_agent` 0 of 1,385). The renderer names `exec_command`
///   (9,785 of 10,622 outputs render the trailer; 9,839 carry a
///   rendering of some shape) and `write_stdin` (633
///   of 1,329) are NOT absent-proven — their trailer-bearing outputs
///   record the verdict from the rendered text, and their trailer-less
///   outputs keep the not-read verdict. `apply_patch` (692 of 710 custom
///   outputs carry status), the thin-evidence names the census observed
///   WITH a rendering (`read_file`, `mcp__glean__search`,
///   `_search_issues`, `_fetch_issue`) and every uncensused name stay
///   not-read. The mark fires only when the call's recorded verdict
///   really is missing, so a later record carrying status overrides it
///   per record.
///
/// NOT here on purpose:
/// - `agy_status_dropped_by_connector` / `agy_status_unpaired`: tool
///   verdict gaps, not text gaps — text-absence semantics do not apply.
/// - `agy_tool_call_identity_missing` / `agy_tool_result_identity_missing`
///   (§5.2): verdict gaps naming the missing call identity — the tool
///   name inventory and the output text are unaffected, so they are not
///   text absences.
/// - Any unknown/new reason code: defaults to NOT-READ. Adding a member
///   is an owner decision, never an inference from a state string.
pub const SOURCE_TEXT_ABSENT_REASONS: &[&str] = &[
    "agent_message_encrypted",
    "reasoning_encrypted",
    "thinking_redacted",
    "agy_source_truncated",
    "claude_sidecar_body_culled",
    "tool_output_interrupted",
    "codex_tool_status_absent_at_source",
];

/// `true` when a coverage entry's gap is provably text absent at the
/// source (owner decision, 2026-11-07): a `partial`/`unavailable` state
/// whose every reason is on the [`SOURCE_TEXT_ABSENT_REASONS`]
/// allowlist. Empty reason lists, `complete`/`pending` states and any
/// reason off the allowlist (alone or mixed in) are NOT source-absent —
/// they are not-read gaps and keep their strict-blocking semantics.
pub fn is_source_absent_gap(state: &str, reasons: &[String]) -> bool {
    matches!(state, "partial" | "unavailable")
        && !reasons.is_empty()
        && reasons
            .iter()
            .all(|reason| SOURCE_TEXT_ABSENT_REASONS.contains(&reason.as_str()))
}

/// One verified call→result link. Persisted columns carry only the counts
/// today (`viewer_step_links`/`viewer_tool_calls` land with Task 8); the full
/// link stays in-memory so tests pin exact call IDs and scoping.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolCallFact {
    /// Call ID after provider scoping (e.g. Codex compaction segments).
    pub call_id: String,
    /// Provider-recorded ID, byte-for-byte, before scoping.
    pub raw_call_id: String,
    pub name: String,
    pub has_result: bool,
    pub exit_code: Option<i64>,
    pub is_error: Option<bool>,
    pub file_path: Option<String>,
    /// Source anchor: canonical `idx` of the message that recorded the call.
    pub source_idx: i64,
    /// Canonical `messages.id` when the packet came from a canonical replay.
    pub source_message_id: Option<i64>,
}

/// One session's derived facts, every column nullable.
#[derive(Debug, Clone)]
pub struct FactPublication {
    /// Extractor revision label, e.g. `claude-facts-v1`, `extractor_unavailable`.
    pub extractor: String,
    pub extractor_version: i64,
    /// Content-addressed marker of the canonical input (`semantic_hash`).
    pub source_revision: i64,
    pub provider: String,
    pub source_id: String,
    pub coverage: Vec<CoverageEntry>,
    /// Worst-severity rollup of `coverage`; `unknown` for unavailable extractors.
    pub coverage_state: String,
    pub is_subagent: Option<bool>,
    /// Provider-level parent evidence (metadata `parentSessionId`/`parent_id`
    /// or Codex `session_meta` ids), resolved to `parent_conversation_id` at
    /// publish time against canonical rows.
    pub parent_external_id: Option<String>,
    pub task_category: Option<String>,
    pub turn_count: Option<i64>,
    pub step_count: Option<i64>,
    pub thinking_block_count: Option<i64>,
    pub artifact_count: Option<i64>,
    pub subagent_count: Option<i64>,
    pub tool_error_count: Option<i64>,
    pub tool_calls_with_exit_status: Option<i64>,
    pub file_fact_count: Option<i64>,
    pub compaction_count: Option<i64>,
    pub model_set: Vec<String>,
    /// First user prompt text, persisted in `viewer_session_facts.first_prompt`.
    pub first_prompt: Option<String>,
    /// Verified call→result links (in-memory; counts persisted).
    pub tools: Vec<ToolCallFact>,
    /// `SessionMetricsCalculator` bundle persisted to
    /// `viewer_session_metrics` (Task 10). `None` only for
    /// `extractor_unavailable`.
    pub quality: Option<providers::classification::SessionQualityMetrics>,
    /// Per-session health inputs computed from tool evidence + canonical
    /// totals in `facts_for_canonical`; `None` = unmeasured (packet-only
    /// extraction has no canonical totals). Persisted to
    /// `viewer_session_metrics`.
    pub health: Option<SessionHealth>,
}

/// Per-session health summary persisted to `viewer_session_metrics`: the
/// trajectory-evidence half of `summarize_session_health` (junk-folder
/// reads + elevated tool failure rate). Rules-file/memory findings are a
/// dynamic resource boundary and are NEVER folded in here — the
/// `health(scope)` RPC reports them separately.
#[derive(Debug, Clone)]
pub struct SessionHealth {
    pub score: i64,
    pub grade: String,
    pub issues_count: i64,
    pub potential_waste_tokens: i64,
    pub potential_savings_usd: f64,
}

/// Outcome of one publication attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FactPublishOutcome {
    /// Row inserted or deterministically replaced.
    Published,
    /// `(extractor_version, source_revision)` unchanged — write skipped.
    SkippedUnchanged,
    /// The `viewer_*` profile is not installed in this archive.
    ExtensionNotInstalled,
}

/// Minimal SQL surface shared by a bare writer [`Connection`] and an open
/// [`Transaction`] so facts can publish either inside the canonical ingest
/// transaction or in an explicitly atomic adjacent one.
pub trait FactsDb {
    fn facts_query_map<T, F>(
        &self,
        sql: &str,
        params: &[ParamValue],
        f: F,
    ) -> Result<Vec<T>, FrankenError>
    where
        F: FnMut(&Row) -> Result<T, FrankenError>;
    fn facts_execute(&self, sql: &str, params: &[ParamValue]) -> Result<usize, FrankenError>;
}

impl FactsDb for Connection {
    fn facts_query_map<T, F>(
        &self,
        sql: &str,
        params: &[ParamValue],
        f: F,
    ) -> Result<Vec<T>, FrankenError>
    where
        F: FnMut(&Row) -> Result<T, FrankenError>,
    {
        self.query_map_collect(sql, params, f)
    }

    fn facts_execute(&self, sql: &str, params: &[ParamValue]) -> Result<usize, FrankenError> {
        self.execute_compat(sql, params)
    }
}

impl FactsDb for Transaction<'_> {
    fn facts_query_map<T, F>(
        &self,
        sql: &str,
        params: &[ParamValue],
        f: F,
    ) -> Result<Vec<T>, FrankenError>
    where
        F: FnMut(&Row) -> Result<T, FrankenError>,
    {
        self.query_map_collect(sql, params, f)
    }

    fn facts_execute(&self, sql: &str, params: &[ParamValue]) -> Result<usize, FrankenError> {
        self.execute_compat(sql, params)
    }
}

/// Content-addressed source revision: the packet `semantic_hash` already
/// digests identity, metadata, timestamps, roles, content, extras and
/// snippets, so its first 64 bits are a deterministic committed marker.
fn source_revision(packet: &ConversationPacket) -> i64 {
    let hash = &packet.hashes.semantic_hash;
    let take = hash.len().min(16);
    u64::from_str_radix(&hash[..take], 16).unwrap_or(0) as i64
}

/// Extract provider-specific facts from a normalized/canonical packet.
///
/// `provider` is the canonical `agent_slug` (`claude_code`, `codex`, …);
/// unknown slugs produce an `extractor_unavailable` publication.
pub fn extract_session_facts(packet: &ConversationPacket, provider: &str) -> FactPublication {
    let mut publication = providers::extract(packet, provider).into_publication(packet, provider);
    publication.source_revision = source_revision(packet);
    publication
}

/// Idempotent upsert of `publication` into `viewer_session_facts`, keyed on
/// `(extractor_version, source_revision)`. Callable inside the caller's open
/// transaction (`&Transaction`) or on a bare writer `&Connection` (the
/// statements then run in autocommit — prefer wrapping in an explicit
/// transaction at the hook site).
pub fn publish_session_facts(
    db: &impl FactsDb,
    conversation_id: i64,
    publication: &FactPublication,
) -> Result<FactPublishOutcome> {
    if db
        .facts_query_map(
            "SELECT 1 FROM sqlite_master WHERE type='table' AND name='viewer_session_facts' LIMIT 1",
            &[],
            |_| Ok(()),
        )?
        .is_empty()
    {
        return Ok(FactPublishOutcome::ExtensionNotInstalled);
    }

    let existing = db.facts_query_map(
        "SELECT extractor_version, source_revision FROM viewer_session_facts WHERE conversation_id = ?1",
        &[ParamValue::from(conversation_id)],
        |row| {
            Ok((
                row.get_typed::<i64>(0)?,
                row.get_typed::<i64>(1)?,
            ))
        },
    )?;
    if existing.first().is_some_and(|&(version, revision)| {
        version == publication.extractor_version && revision == publication.source_revision
    }) {
        return Ok(FactPublishOutcome::SkippedUnchanged);
    }
    // The Task-10 metric table is facts-owned (kept out of schema.rs so the
    // projection/schema wave stays additive); created lazily inside the
    // same transaction as the facts upsert so both rows commit atomically.
    ensure_metrics_schema(db)?;

    let (parent_id, parent_resolution) =
        resolve_parent_conversation(db, publication, conversation_id)?;
    let detail = coverage_detail_json(publication, parent_resolution);
    let parent_key = publication
        .parent_external_id
        .as_deref()
        .map(parent_lookup_key);

    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or(0);
    let model_set_json = (!publication.model_set.is_empty())
        .then(|| serde_json::to_string(&publication.model_set).unwrap_or_default());
    db.facts_execute(
        "INSERT OR REPLACE INTO viewer_session_facts (\
            conversation_id, extractor_version, source_revision, coverage_state, \
            coverage_detail_json, is_subagent, parent_conversation_id, \
            parent_external_id, parent_lookup_key, \
            task_category, turn_count, step_count, thinking_block_count, \
            artifact_count, subagent_count, tool_error_count, \
            tool_calls_with_exit_status, file_fact_count, compaction_count, \
            model_set_json, first_prompt, extracted_at_ms\
         ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,?21,?22)",
        &[
            ParamValue::from(conversation_id),
            ParamValue::from(publication.extractor_version),
            ParamValue::from(publication.source_revision),
            ParamValue::from(publication.coverage_state.as_str()),
            ParamValue::from(detail),
            ParamValue::from(publication.is_subagent.map(i64::from)),
            ParamValue::from(parent_id),
            ParamValue::from(publication.parent_external_id.as_deref()),
            // REPLACE rewrites the whole row, so the derived key must ride
            // the same INSERT or a republication would NULL it.
            ParamValue::from(parent_key),
            ParamValue::from(publication.task_category.as_deref()),
            ParamValue::from(publication.turn_count),
            ParamValue::from(publication.step_count),
            ParamValue::from(publication.thinking_block_count),
            ParamValue::from(publication.artifact_count),
            ParamValue::from(publication.subagent_count),
            ParamValue::from(publication.tool_error_count),
            ParamValue::from(publication.tool_calls_with_exit_status),
            ParamValue::from(publication.file_fact_count),
            ParamValue::from(publication.compaction_count),
            ParamValue::from(model_set_json),
            ParamValue::from(publication.first_prompt.as_deref()),
            ParamValue::from(now_ms),
        ],
    )?;
    publish_session_metrics(db, conversation_id, publication, now_ms)?;
    Ok(FactPublishOutcome::Published)
}

/// Facts-owned additive metric table (Task 10). Lives next to
/// `viewer_session_facts` — never inside schema.rs, so the projection/
/// schema wave stays additive. Every metric column is nullable: an
/// unmeasured axis stays NULL, never a fabricated zero.
const METRICS_SCHEMA: &str = "\
CREATE TABLE IF NOT EXISTS viewer_session_metrics (\
    conversation_id INTEGER PRIMARY KEY \
        REFERENCES conversations(id) ON DELETE CASCADE, \
    extractor_version INTEGER NOT NULL, \
    source_revision INTEGER NOT NULL DEFAULT 0, \
    ttfe_seconds REAL, \
    one_shot_rate REAL, \
    retries_count INTEGER, \
    self_corrections_count INTEGER, \
    user_corrections_count INTEGER, \
    task_breakdown_json TEXT, \
    tools_used_json TEXT, \
    health_score INTEGER, \
    health_grade TEXT, \
    health_issues_count INTEGER, \
    potential_waste_tokens INTEGER, \
    potential_savings_usd REAL, \
    computed_at_ms INTEGER\
)";

/// Idempotent `viewer_session_metrics` install on any writer lane — a bare
/// `Connection`, an open transaction, or an authorized `--init-extensions`
/// pass. `true` when the table now exists.
pub fn ensure_metrics_schema(db: &impl FactsDb) -> Result<bool> {
    let present = !db
        .facts_query_map(
            "SELECT 1 FROM sqlite_master WHERE type='table' \
             AND name='viewer_session_metrics' LIMIT 1",
            &[],
            |_| Ok(()),
        )?
        .is_empty();
    if present {
        return Ok(true);
    }
    db.facts_execute(METRICS_SCHEMA, &[])?;
    Ok(true)
}

/// Upsert the quality/health half of the publication into
/// `viewer_session_metrics`, keyed on the same
/// `(extractor_version, source_revision)` idempotence the facts row uses
/// (the caller runs this only when the facts row actually changed).
fn publish_session_metrics(
    db: &impl FactsDb,
    conversation_id: i64,
    publication: &FactPublication,
    now_ms: i64,
) -> Result<()> {
    let quality = publication.quality.as_ref();
    let (breakdown_json, tools_used_json) = match quality {
        Some(quality) => {
            // Native `task_breakdown` = category_distribution + a nested
            // `reworked_files` object (metrics.py:111-114).
            let mut breakdown = serde_json::Map::new();
            for (category, turns) in &quality.category_distribution {
                breakdown.insert(category.clone(), json!(turns));
            }
            breakdown.insert(
                "reworked_files".to_string(),
                serde_json::to_value(&quality.reworked_files).unwrap_or_default(),
            );
            let tools: Vec<&str> = quality
                .tools_frequency
                .iter()
                .map(|(name, _)| name.as_str())
                .collect();
            (
                Some(serde_json::to_string(&breakdown).unwrap_or_default()),
                Some(serde_json::to_string(&tools).unwrap_or_default()),
            )
        }
        None => (None, None),
    };
    let health = publication.health.as_ref();
    db.facts_execute(
        "INSERT OR REPLACE INTO viewer_session_metrics (\
            conversation_id, extractor_version, source_revision, \
            ttfe_seconds, one_shot_rate, retries_count, \
            self_corrections_count, user_corrections_count, \
            task_breakdown_json, tools_used_json, \
            health_score, health_grade, health_issues_count, \
            potential_waste_tokens, potential_savings_usd, computed_at_ms\
         ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16)",
        &[
            ParamValue::from(conversation_id),
            ParamValue::from(publication.extractor_version),
            ParamValue::from(publication.source_revision),
            ParamValue::from(quality.and_then(|q| q.ttfe_seconds)),
            ParamValue::from(quality.and_then(|q| q.one_shot_rate)),
            ParamValue::from(quality.map(|q| q.retries_count)),
            ParamValue::from(quality.map(|q| q.self_corrections_count)),
            ParamValue::from(quality.map(|q| q.user_corrections_count)),
            ParamValue::from(breakdown_json),
            ParamValue::from(tools_used_json),
            ParamValue::from(health.map(|h| h.score)),
            ParamValue::from(health.map(|h| h.grade.as_str())),
            ParamValue::from(health.map(|h| h.issues_count)),
            ParamValue::from(health.map(|h| h.potential_waste_tokens)),
            ParamValue::from(health.map(|h| h.potential_savings_usd)),
            ParamValue::from(now_ms),
        ],
    )?;
    Ok(())
}

/// `viewer/health_rules.py::JUNK_FOLDERS` — build/cache dirs a read hit is
/// wasted context on.
const JUNK_FOLDERS: &[&str] = &[
    "node_modules",
    "dist",
    "build",
    ".git",
    ".next",
    "__pycache__",
    ".venv",
    "venv",
    ".turbo",
    "target",
    ".nuxt",
    ".cache",
    ".output",
    "out",
];

/// Oracle `is_junk_path`: any lowercase path component in `JUNK_FOLDERS`.
fn is_junk_path(path: &str) -> bool {
    path.replace('\\', "/")
        .split('/')
        .filter(|component| !component.is_empty())
        .any(|component| JUNK_FOLDERS.contains(&component.to_lowercase().as_str()))
}

/// Oracle `score_to_grade` (per-session banding — includes `A+`).
fn score_to_grade(score: i64) -> &'static str {
    match score {
        95.. => "A+",
        90..=94 => "A",
        80..=89 => "B",
        70..=79 => "C",
        60..=69 => "D",
        _ => "F",
    }
}

/// Per-session health from tool evidence and canonical totals — the
/// `audit_session` rules that are NOT dynamic: junk-folder reads (tool file
/// paths) and elevated tool failure rate (recorded results + canonical
/// token/cost totals). The rules-file/memory-layer finding is a dynamic
/// resource boundary reported by the `health` RPC, never persisted here.
///
/// Returns `None` when no tool evidence exists at all AND the extractor
/// did not establish tool coverage as `complete` — a session with
/// unverifiable tools keeps its health unknown rather than reading as a
/// fabricated 100/A+.
fn session_health_inputs(
    publication: &FactPublication,
    total_tokens: Option<i64>,
    cost_usd: Option<f64>,
) -> Option<SessionHealth> {
    let tools_known = publication
        .coverage
        .iter()
        .any(|entry| entry.field == "tools" && entry.state == "complete");
    if publication.tools.is_empty() && !tools_known {
        return None;
    }
    let mut penalty = 0_i64;
    let mut issues = 0_i64;
    let mut waste = 0_i64;
    let mut savings = 0.0_f64;

    // _audit_junk_reads: unique junk paths, count * 3000 tokens, priced at
    // claude-3-7-sonnet input ($3.00/1M) via calculate_call_cost.
    let junk: std::collections::BTreeSet<&str> = publication
        .tools
        .iter()
        .filter_map(|tool| tool.file_path.as_deref())
        .filter(|path| is_junk_path(path))
        .collect();
    if !junk.is_empty() {
        issues += 1;
        penalty += 15; // severity high
        let tokens = (junk.len() as i64) * 3_000;
        waste += tokens;
        savings += (tokens as f64 * 3.0 / 1_000_000.0 * 10_000.0).round() / 10_000.0;
    }

    // _audit_tool_failure_rate: >5 recorded calls AND >30% errors.
    let tool_call_count = publication.tools.len() as i64;
    let error_count = publication
        .tools
        .iter()
        .filter(|tool| tool.is_error == Some(true))
        .count() as i64;
    if tool_call_count > 5 && (error_count as f64 / tool_call_count as f64) > 0.3 {
        issues += 1;
        penalty += 15; // severity high
        waste += total_tokens.unwrap_or(0).max(0) / 4;
        savings += (cost_usd.unwrap_or(0.0).max(0.0) * 0.25 * 10_000.0).round() / 10_000.0;
    }

    let score = (100 - penalty).clamp(0, 100);
    Some(SessionHealth {
        score,
        grade: score_to_grade(score).to_string(),
        issues_count: issues,
        potential_waste_tokens: waste,
        potential_savings_usd: (savings * 10_000.0).round() / 10_000.0,
    })
}

/// Byte-shape of a 36-char UUID (`8-4-4-4-12` hex+dash) — the exact shape
/// the FAD codex connector's `is_uuid` accepts for rollout thread ids.
fn is_rollout_uuid_shape(text: &str) -> bool {
    let bytes = text.as_bytes();
    bytes.len() == 36
        && bytes.iter().enumerate().all(|(index, byte)| match index {
            8 | 13 | 18 | 23 => *byte == b'-',
            _ => byte.is_ascii_hexdigit(),
        })
}

/// The thread UUID a codex rollout `external_id` names, parsed from the
/// FINAL path segment exactly like the FAD connector's `SegmentName::of`
/// (`rollout-<ts>-<uuid>` or `rollout-<ts>-<uuid>_<cont>` with `<cont>` a
/// second full UUID): a `rollout-` basename prefix, a nonempty `<ts>`,
/// and a literal `-` before the thread UUID. A UUID inside an ancestor
/// directory, a non-rollout basename, a non-UUID `_` tail or a double
/// continuation names no thread — the evidence must equal THIS
/// component, never merely suffix-match somewhere in the path.
///
/// FAD keeps the producing platform's separators in the stored
/// external_id (`Path::to_str`, never normalized), so the final segment
/// starts after the last `/` OR `\` — the same file_name semantics
/// `Path` applies on the Windows host that wrote a backslash-joined id.
/// Rollout filenames are machine-named and can never carry a literal
/// `\`, so treating it as a separator here widens nothing.
fn codex_rollout_thread_id(external_id: &str) -> Option<&str> {
    let name = external_id.rsplit(['/', '\\']).next()?;
    let rest = name.strip_prefix("rollout-")?;
    let head = match rest.rsplit_once('_') {
        Some((head, rollout_id)) if is_rollout_uuid_shape(rollout_id) => head,
        _ => rest,
    };
    let split = head.len().checked_sub(36)?;
    if split == 0 || head.as_bytes()[split - 1] != b'-' {
        return None;
    }
    let thread_id = head.get(split..)?;
    is_rollout_uuid_shape(thread_id).then_some(thread_id)
}

/// Every `conversations.id` the parent evidence currently matches under
/// the forward rule — the single predicate shared by
/// [`resolve_parent_conversation`] and the late-parent fixup's
/// sole-match recheck. Provider + source scoped, self-excluded. The
/// generic arms are `external_id` equality or the `/{id}` /
/// `{id}.jsonl` suffix LIKEs (Claude `parentSessionId` names the
/// parent's session directory, not its full relative-path external id).
/// For codex only, the evidence must additionally equal the thread UUID
/// the FAD connector parses out of the rollout id's FINAL path segment —
/// `rollout-<ts>-<uuid>` (merged paginated threads keep the original
/// segment's id) or `rollout-<ts>-<uuid>_<cont>` — never a UUID inside
/// an ancestor directory, a UUID suffix fragment, or a non-UUID `_`
/// tail. The relaxed dash LIKEs only FETCH the superset of candidates;
/// [`codex_rollout_thread_id`] decides the match.
fn matching_parent_ids(
    db: &impl FactsDb,
    provider: &str,
    source_id: &str,
    self_id: i64,
    evidence: &str,
) -> Result<Vec<i64>> {
    let mut ids = db.facts_query_map(
        "SELECT c.id FROM conversations c JOIN agents a ON a.id = c.agent_id \
         WHERE a.slug = ?1 AND c.source_id = ?2 AND c.id != ?3 AND (\
             c.external_id = ?4 OR c.external_id LIKE ?5 OR c.external_id LIKE ?6)",
        &[
            ParamValue::from(provider),
            ParamValue::from(source_id),
            ParamValue::from(self_id),
            ParamValue::from(evidence),
            ParamValue::from(format!("%/{evidence}")),
            ParamValue::from(format!("%{evidence}.jsonl")),
        ],
        |row| row.get_typed::<i64>(0),
    )?;
    if provider == "codex" && is_rollout_uuid_shape(evidence) {
        let candidates = db.facts_query_map(
            "SELECT c.id, c.external_id FROM conversations c \
             JOIN agents a ON a.id = c.agent_id \
             WHERE a.slug = ?1 AND c.source_id = ?2 AND c.id != ?3 AND (\
                 c.external_id LIKE ?4 OR c.external_id LIKE ?5 ESCAPE '\\')",
            &[
                ParamValue::from(provider),
                ParamValue::from(source_id),
                ParamValue::from(self_id),
                ParamValue::from(format!("%-{evidence}")),
                ParamValue::from(format!("%-{evidence}\\_%")),
            ],
            |row| Ok((row.get_typed::<i64>(0)?, row.get_typed::<String>(1)?)),
        )?;
        ids.extend(
            candidates
                .into_iter()
                .filter(|(_, external_id)| {
                    codex_rollout_thread_id(external_id)
                        .is_some_and(|thread| thread.eq_ignore_ascii_case(evidence))
                })
                .map(|(id, _)| id),
        );
    }
    ids.sort_unstable();
    ids.dedup();
    Ok(ids)
}

/// Resolve `parent_external_id` to a canonical `conversations.id` using
/// the same exactly-one-match rule the oracle applies: zero matches or
/// several stay NULL, exactly one resolves.
fn resolve_parent_conversation(
    db: &impl FactsDb,
    publication: &FactPublication,
    conversation_id: i64,
) -> Result<(Option<i64>, &'static str)> {
    let Some(external) = publication.parent_external_id.as_deref() else {
        return Ok((None, "no_evidence"));
    };
    let ids = matching_parent_ids(
        db,
        &publication.provider,
        &publication.source_id,
        conversation_id,
        external,
    )?;
    match ids.as_slice() {
        [id] => Ok((Some(*id), "resolved")),
        [] => Ok((None, "unresolved")),
        _ => Ok((None, "ambiguous")),
    }
}

/// The constant `parent_lookup_key` for evidence bearing a `LIKE`
/// wildcard (`%`/`_`): such evidence is a pattern, not a literal, so it
/// cannot be enumerated from a parent id's suffixes — every such row
/// shares this one key, the fixup fetches them through a single sentinel
/// probe and the engine's own `LIKE` (run per fetched row) decides the
/// match. `\u{1}` cannot occur in real provider evidence (UUID-shaped
/// `parentSessionId`/`parent_id` values, session file names).
pub const PARENT_LOOKUP_WILDCARD_SENTINEL: &str = "\u{1}";

/// The normalized form of `parent_external_id` the fixup probes by
/// equality: ASCII-lowercased evidence, or the wildcard sentinel for
/// evidence containing `%`/`_` (a `LIKE` wildcard acts as a pattern
/// character, not a literal, so a plain lowercase key could never be
/// derived from a parent id's suffixes). NULL evidence keeps its NULL
/// key — an equality probe never fetches it.
///
/// The SQL backfill in `migrate_facts_parent_lookup_key` mirrors this
/// derivation exactly (`lower`/`char(1)`/`LIKE ... ESCAPE` are pinned to
/// the Rust forms by the schema-migration test).
pub fn parent_lookup_key(evidence: &str) -> String {
    if evidence.contains('%') || evidence.contains('_') {
        PARENT_LOOKUP_WILDCARD_SENTINEL.to_owned()
    } else {
        evidence.to_ascii_lowercase()
    }
}

/// Every `parent_lookup_key` a parent's `external_id` can possibly claim,
/// derived once per fixup call. For wildcard-free evidence the arms
/// of the fixup's match predicate reduce to key equality (the engine's
/// `LIKE` is ASCII-case-insensitive and its `lower` folds exactly the
/// ASCII range, so `X LIKE E ⟺ ascii_lower(X) == ascii_lower(E)`):
/// * arm A (`parent = evidence`, byte-exact): probe the id itself,
///   lowercased;
/// * arm B (`parent LIKE '%/' || evidence`): probe every suffix that
///   follows a `/`;
/// * arm C (`parent LIKE '%' || evidence || '.jsonl'`): when the id ends
///   with `.jsonl` (ASCII-ci), probe every suffix of the id minus that
///   extension.
/// * arm D (codex `parent LIKE '%-' || evidence`): probe every suffix
///   that follows a `-`;
/// * arm E (codex `parent LIKE '%-' || evidence || '\_%' ESCAPE '\'`):
///   probe the span from each `-` to the next `_`.
///
/// The dash arms are codex-scoped at match time — and the match itself
/// is the basename thread-UUID equality of
/// `codex_rollout_thread_id`, decided in Rust over the relaxed LIKE
/// fetch — while their keys ride every provider's probe set as a proven
/// superset (extra fetched candidates are rejected by the predicate, a
/// missed key would change linking).
///
/// Wildcard-bearing evidence always keys to the sentinel, so the sentinel
/// rides every probe set. Empty keys are dropped: they could only ever
/// fetch empty-evidence rows, which the candidacy filter excludes anyway.
/// A probe fetching a superset is fine — the engine's own predicate runs
/// per fetched row — but a MISSED key would silently change linking, so
/// this set must stay a proven superset (the differential test pins that
/// property directly against the engine).
pub fn parent_fixup_probe_keys(parent_external_id: &str) -> Vec<String> {
    // ASCII-lowering is per-byte, so every probe key is a slice of one
    // lowered copy of the id taken at the same char boundaries. The set
    // dedups borrowed slices; the keys materialize once, after dedup, so
    // a repeated suffix never allocates twice.
    let lowered = parent_external_id.to_ascii_lowercase();
    let mut keys = BTreeSet::new();
    // Arm A.
    keys.insert(lowered.as_str());
    // Arm B: each suffix after a '/'.
    for (idx, ch) in parent_external_id.char_indices() {
        if ch == '/' {
            keys.insert(&lowered[idx + 1..]);
        }
    }
    // Arm C: each suffix of the id with a trailing `.jsonl` extension
    // stripped. The extension bytes are ASCII, so the strip point is a
    // char boundary of `lowered`.
    let bytes = parent_external_id.as_bytes();
    if bytes.len() >= 6 && bytes[bytes.len() - 6..].eq_ignore_ascii_case(b".jsonl") {
        let core_len = bytes.len() - 6;
        for (idx, _) in lowered
            .char_indices()
            .take_while(|&(idx, _)| idx <= core_len)
        {
            keys.insert(&lowered[idx..core_len]);
        }
    }
    // Arms D/E (codex rollout dash suffixes): every suffix after a '-',
    // and the span from each '-' to the next '_'. The match predicate
    // applies these arms only for the codex provider; the keys ride
    // every probe set as a superset — extra fetched candidates are
    // rejected by the engine predicate, but a missed key would silently
    // change linking.
    for (idx, ch) in parent_external_id.char_indices() {
        if ch == '-' {
            let tail = &lowered[idx + 1..];
            keys.insert(tail);
            if let Some(end) = tail.find('_') {
                keys.insert(&tail[..end]);
            }
        }
    }
    keys.retain(|key| !key.is_empty());
    // Wildcard-bearing evidence keys to the sentinel, whatever the parent
    // id looks like.
    keys.insert(PARENT_LOOKUP_WILDCARD_SENTINEL);
    keys.into_iter().map(str::to_owned).collect()
}

/// One probe-fetched candidate row awaiting the Rust-side candidacy
/// filters: its conversation, coverage manifest, recorded evidence and
/// the parent link it already carries (if any).
struct FixupCandidate {
    conversation_id: i64,
    detail: Option<String>,
    evidence: Option<String>,
    existing_parent: Option<i64>,
}

/// Targeted child-before-parent fixup (schema v3, sargable since v9):
/// sessions whose durable `parent_external_id` evidence matches the
/// JUST-PUBLISHED parent gain a resolved `parent_conversation_id` inside
/// the parent's own publication transaction — the child never needs a
/// republish and the work stays scoped to rows that recorded this exact
/// evidence, never a catalog rescan.
///
/// Candidates are fetched through `parent_lookup_key` (schema v9): one
/// equality probe per key in [`parent_fixup_probe_keys`] — nothing but the
/// index term in the WHERE, so the engine seeks
/// `idx_viewer_session_facts_parent_lookup` instead of running the old
/// suffix-`LIKE` scan across the whole archive once per published
/// conversation. Every condition the old query filtered in SQL is then
/// re-applied per fetched row: the unresolved/no-self/empty-evidence
/// checks in Rust, the live provider + `source_id` scope in
/// `parent_scope_matches` (a join inside the probe would break the
/// index seek, and scope is mutable on canonical rows, so it is verified
/// per candidate instead of denormalized), and the match itself in
/// `matching_parent_ids` — the SAME forward rule
/// `resolve_parent_conversation` runs, re-evaluated against the
/// CURRENT archive rather than trusting that the just-published parent
/// is the only match. The forward rule's self-exclusion is kept too so
/// a corrupt row can never self-parent.
///
/// The claim is made only when the just-published parent is the sole
/// current match. If the child's evidence currently matches several
/// parents (both arrived between the child's publish and this fixup —
/// canonical conversations land before their extension generations, so
/// two parents can already coexist), the link stays NULL and the
/// manifest is updated to `ambiguous`: exactly the record the forward
/// pass would have written had the parents been present then.
///
/// One recorded resolution is NOT claimable here: children the forward
/// pass deliberately left `ambiguous` (their evidence matched several
/// parents at publish time) must stay NULL rather than be linked to
/// whichever matching parent arrives later. `no_evidence` rows are
/// already excluded: a NULL key is never fetched by an equality probe.
///
/// Each resolved child's `coverage_detail_json` manifest is refreshed
/// honestly (`parent.resolution` → `resolved`), so the persisted record
/// stops claiming `unresolved` once the link is real.
pub fn fixup_pending_parent_links(
    db: &impl FactsDb,
    parent_conversation_id: i64,
    parent_provider: &str,
    parent_source_id: &str,
    parent_external_id: &str,
) -> Result<usize> {
    // One index probe per derived key; candidates land in id order below,
    // exactly the old query's ORDER BY.
    let mut candidates: Vec<FixupCandidate> = Vec::new();
    for key in parent_fixup_probe_keys(parent_external_id) {
        let probed = db.facts_query_map(
            "SELECT conversation_id, coverage_detail_json, parent_external_id, \
                    parent_conversation_id \
             FROM viewer_session_facts \
             WHERE parent_lookup_key = ?1",
            &[ParamValue::from(key)],
            |row| {
                Ok(FixupCandidate {
                    conversation_id: row.get_typed(0)?,
                    detail: row.get_typed(1)?,
                    evidence: row.get_typed(2)?,
                    existing_parent: row.get_typed(3)?,
                })
            },
        )?;
        candidates.extend(probed);
    }
    // A row carries exactly one key value and probe keys are unique, so a
    // row surfaces at most once; the dedup is defense-in-depth for the
    // corner where a clean evidence key equals the sentinel string.
    candidates.sort_by_key(|row| row.conversation_id);
    candidates.dedup_by_key(|row| row.conversation_id);

    let mut resolved = 0_usize;
    for FixupCandidate {
        conversation_id: child_id,
        detail,
        evidence,
        existing_parent,
    } in candidates
    {
        // The old query's row filters, re-applied in Rust so the probe
        // stays a pure index seek. A non-NULL key implies non-NULL
        // evidence; the Option read keeps a corrupt row (key set,
        // evidence NULL) skipped exactly like the old `IS NOT NULL`
        // filter instead of erroring the publication transaction.
        let Some(evidence) = evidence else { continue };
        if existing_parent.is_some() || evidence.is_empty() {
            continue;
        }
        if child_id == parent_conversation_id {
            continue;
        }
        if !parent_scope_matches(db, child_id, parent_provider, parent_source_id)? {
            continue;
        }
        let parsed = detail
            .as_deref()
            .and_then(|text| serde_json::from_str::<Value>(text).ok());
        if parsed
            .as_ref()
            .and_then(|value| value.pointer("/parent/resolution"))
            .and_then(Value::as_str)
            == Some("ambiguous")
        {
            // The forward pass refused to guess among multiple matching
            // parents; a later arrival must not claim the child either.
            continue;
        }
        // The just-published parent is claimable only as the SOLE
        // current match — the same forward rule, the same archive it
        // will be read back from. Fetching by probe key can land rows
        // this parent does not match at all, and a second parent may
        // already exist (canonical conversations land before their
        // extension generations), so neither the probe nor this call's
        // own argument proves uniqueness.
        let matches =
            matching_parent_ids(db, parent_provider, parent_source_id, child_id, &evidence)?;
        let patch_manifest = |resolution: &str| match (detail.clone(), parsed.clone()) {
            (Some(text), Some(mut value)) => {
                if let Some(slot) = value.pointer_mut("/parent/resolution") {
                    *slot = json!(resolution);
                }
                Some(serde_json::to_string(&value).unwrap_or(text))
            }
            _ => None,
        };
        match matches.as_slice() {
            [sole] if *sole == parent_conversation_id => {
                resolved += 1;
                match patch_manifest("resolved") {
                    Some(detail) => db.facts_execute(
                        "UPDATE viewer_session_facts \
                         SET parent_conversation_id = ?1, coverage_detail_json = ?2 \
                         WHERE conversation_id = ?3",
                        &[
                            ParamValue::from(parent_conversation_id),
                            ParamValue::from(detail),
                            ParamValue::from(child_id),
                        ],
                    )?,
                    None => db.facts_execute(
                        "UPDATE viewer_session_facts \
                         SET parent_conversation_id = ?1 \
                         WHERE conversation_id = ?2",
                        &[
                            ParamValue::from(parent_conversation_id),
                            ParamValue::from(child_id),
                        ],
                    )?,
                };
            }
            // This parent is one of several current matches: record the
            // ambiguity the forward pass would have written, link stays
            // NULL.
            _ if matches.contains(&parent_conversation_id) => {
                if let Some(detail) = patch_manifest("ambiguous") {
                    db.facts_execute(
                        "UPDATE viewer_session_facts \
                         SET coverage_detail_json = ?1 \
                         WHERE conversation_id = ?2",
                        &[ParamValue::from(detail), ParamValue::from(child_id)],
                    )?;
                }
            }
            // No current match, or matches that do not include this
            // parent (a probe-fetched row its evidence does not name):
            // not this publication's row to touch — leave it pending.
            _ => {}
        }
    }
    Ok(resolved)
}

/// Live scope check for one fetched candidate (the old query's
/// `conversations`/`agents` join): the child's conversation must exist,
/// still carry the parent's `source_id`, and its agent row must still
/// slug to the parent's provider. Kept out of the probe query (a join
/// there would break the index seek) and evaluated per row, so a scope
/// reassigned between ingest passes can never link through stale scope.
fn parent_scope_matches(
    db: &impl FactsDb,
    child_conversation_id: i64,
    parent_provider: &str,
    parent_source_id: &str,
) -> Result<bool> {
    let matched = db.facts_query_map(
        "SELECT 1 FROM conversations c \
         JOIN agents a ON a.id = c.agent_id \
         WHERE c.id = ?1 AND c.source_id = ?2 AND a.slug = ?3 \
         LIMIT 1",
        &[
            ParamValue::from(child_conversation_id),
            ParamValue::from(parent_source_id),
            ParamValue::from(parent_provider),
        ],
        |row| row.get_typed::<i64>(0),
    )?;
    Ok(!matched.is_empty())
}

/// Per-scope coverage manifest persisted in `coverage_detail_json`: every
/// field carries its state plus exact reasons, so review can enumerate
/// unknown/partial fields per provider instead of a blanket `complete`.
fn coverage_detail_json(publication: &FactPublication, parent_resolution: &str) -> String {
    let mut fields = serde_json::Map::new();
    for entry in &publication.coverage {
        fields.insert(
            entry.field.clone(),
            json!({"state": entry.state, "reasons": entry.reasons}),
        );
    }
    serde_json::to_string(&json!({
        "extractor": publication.extractor,
        "extractor_version": publication.extractor_version,
        "provider": publication.provider,
        "fields": fields,
        "counts": {
            "tool_calls": publication.tools.len(),
            "paired_calls": publication.tools.iter().filter(|t| t.has_result).count(),
        },
        "parent": {
            "evidence": publication.parent_external_id,
            "resolution": parent_resolution,
        },
    }))
    .unwrap_or_default()
}

fn provenance_of(conv: &Conversation) -> ConversationPacketProvenance {
    let origin_kind = conv
        .metadata_json
        .pointer("/cass/origin/kind")
        .and_then(Value::as_str)
        .unwrap_or("local")
        .to_string();
    ConversationPacketProvenance {
        source_id: conv.source_id.clone(),
        origin_kind,
        origin_host: conv.origin_host.clone(),
    }
}

/// Extract facts for an internal (storage-mapped, redacted) canonical
/// `Conversation` — the same payload bytes that were committed.
pub fn facts_for_canonical(conv: &Conversation) -> FactPublication {
    let packet = ConversationPacket::from_canonical_replay(conv, provenance_of(conv));
    // `health` stays None here: canonical token/cost totals live on the
    // conversations row, never the packet — `publish_facts_for_canonical`
    // reads them and fills the inputs before the row is written.
    extract_session_facts(&packet, &conv.agent_slug)
}

/// Canonical health inputs: `grand_total_tokens`/`estimated_cost_usd` live
/// on the `conversations` row, never the packet. Both the ingest hook and
/// the coherent-generation publisher fill `publication.health` through
/// this so the tool-failure finding's waste/savings stay measured
/// (unknown totals stay NULL, never zeroed).
pub fn fill_canonical_health(
    db: &impl FactsDb,
    conversation_id: i64,
    publication: &mut FactPublication,
) -> Result<()> {
    let totals = db.facts_query_map(
        "SELECT grand_total_tokens, estimated_cost_usd \
         FROM conversations WHERE id = ?1",
        &[ParamValue::from(conversation_id)],
        |row| {
            Ok((
                row.get_typed::<Option<i64>>(0)?,
                row.get_typed::<Option<f64>>(1)?,
            ))
        },
    )?;
    let (total_tokens, cost_usd) = totals.first().copied().unwrap_or((None, None));
    publication.health = session_health_inputs(publication, total_tokens, cost_usd);
    Ok(())
}

/// `publish_session_facts` convenience for ingest call sites holding the
/// canonical `Conversation` instead of a packet.
pub fn publish_facts_for_canonical(
    db: &impl FactsDb,
    conv: &Conversation,
    conversation_id: i64,
) -> Result<FactPublishOutcome> {
    let mut publication = facts_for_canonical(conv);
    fill_canonical_health(db, conversation_id, &mut publication)?;
    publish_session_facts(db, conversation_id, &publication)
}

/// Adjacent-transaction publication used by the ingest hook: one explicit
/// transaction on the writer connection, idempotent on
/// `(extractor_version, source_revision)`. Errors are logged, never fatal —
/// a missing facts row reads as `unknown` coverage rather than aborting the
/// canonical ingest commit that already succeeded.
pub fn publish_facts_for_canonical_best_effort(
    connection: &Connection,
    conv: &Conversation,
    conversation_id: i64,
) {
    let result = (|| -> Result<FactPublishOutcome> {
        let mut tx = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .context("opening viewer session facts transaction")?;
        let outcome = publish_facts_for_canonical(&tx, conv, conversation_id)?;
        tx.commit()
            .context("committing viewer session facts transaction")?;
        Ok(outcome)
    })();
    if let Err(error) = result {
        tracing::warn!(
            target: "coding_agent_search::viewer_extensions::facts",
            conversation_id,
            error = %error,
            "viewer session facts publication failed; session facts remain unknown"
        );
    }
}

/// Batched sibling of [`publish_facts_for_canonical_best_effort`]: one
/// adjacent transaction covers every `(conversation, conversation_id)` pair
/// so the serial ingest path pays a single commit.
pub fn publish_facts_for_canonical_batch_best_effort<'a>(
    connection: &Connection,
    pairs: impl IntoIterator<Item = (&'a Conversation, i64)>,
) {
    let result = (|| -> Result<()> {
        let mut tx = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .context("opening viewer session facts batch transaction")?;
        for (conv, conversation_id) in pairs {
            publish_facts_for_canonical(&tx, conv, conversation_id)?;
        }
        tx.commit()
            .context("committing viewer session facts batch transaction")?;
        Ok(())
    })();
    if let Err(error) = result {
        tracing::warn!(
            target: "coding_agent_search::viewer_extensions::facts",
            error = %error,
            "viewer session facts batch publication failed; session facts remain unknown"
        );
    }
}

#[cfg(test)]
mod source_absent_tests {
    use super::*;

    fn reasons(codes: &[&str]) -> Vec<String> {
        codes.iter().map(|code| code.to_string()).collect()
    }

    #[test]
    fn allowlisted_gap_is_source_absent_in_both_partial_and_unavailable_states() {
        // The real codex shape: `chat` degrades to partial (the readable
        // envelope header is evidence), `text_inventory` stays unavailable.
        assert!(is_source_absent_gap(
            "partial",
            &reasons(&["agent_message_encrypted"])
        ));
        assert!(is_source_absent_gap(
            "unavailable",
            &reasons(&["agent_message_encrypted"])
        ));
        // Owner follow-up (2026-11-07): provider-encrypted reasoning and
        // redacted thinking never had local plaintext either. Both
        // extractors mark `thinking` + `text_inventory` unavailable; a
        // readable thinking sibling would degrade `thinking` to partial
        // with the same reason.
        assert!(is_source_absent_gap(
            "unavailable",
            &reasons(&["reasoning_encrypted"])
        ));
        assert!(is_source_absent_gap(
            "partial",
            &reasons(&["reasoning_encrypted"])
        ));
        assert!(is_source_absent_gap(
            "unavailable",
            &reasons(&["thinking_redacted"])
        ));
        assert!(is_source_absent_gap(
            "partial",
            &reasons(&["thinking_redacted"])
        ));
    }

    #[test]
    fn complete_and_pending_states_are_never_source_absent() {
        // `complete` is not a gap at all; `pending` is query-time honest
        // work-in-progress (docs not converged, facts not published) that
        // a later read CAN settle — both keep blocking.
        assert!(!is_source_absent_gap(
            "complete",
            &reasons(&["agent_message_encrypted"])
        ));
        assert!(!is_source_absent_gap("pending", &[]));
        assert!(!is_source_absent_gap(
            "pending",
            &reasons(&["agent_message_encrypted"])
        ));
    }

    #[test]
    fn empty_or_unlisted_reasons_default_to_not_read() {
        // A state without reasons cannot prove WHERE the text went.
        assert!(!is_source_absent_gap("unavailable", &[]));
        // Known not-read gaps stay not-read.
        assert!(!is_source_absent_gap(
            "partial",
            &reasons(&["tool_output_not_recorded"])
        ));
        assert!(!is_source_absent_gap(
            "partial",
            &reasons(&["agy_status_dropped_by_connector"])
        ));
        // A brand-new reason code is not-read by default.
        assert!(!is_source_absent_gap(
            "unavailable",
            &reasons(&["brand_new_gap_code"])
        ));
    }

    #[test]
    fn mixed_reason_sets_are_never_source_absent() {
        // One unlisted member alone breaks the proof: the session might
        // still be missing text a read could recover.
        assert!(!is_source_absent_gap(
            "unavailable",
            &reasons(&["agent_message_encrypted", "brand_new_gap_code"])
        ));
        assert!(!is_source_absent_gap(
            "partial",
            &reasons(&["agent_message_encrypted", "tool_output_not_recorded"])
        ));
    }

    #[test]
    fn agy_source_truncated_marker_is_source_absent() {
        // The antigravity `truncated_fields` passthrough marker (owner
        // decision, 2026-11-08): the source application cut the named
        // fields before persisting, so the cut text never existed in any
        // local record. The marker is emitted only for that explicit
        // source signal — never for parse failures or unknown shapes
        // (those keep `agy_truncated_fields_malformed`, a not-read gap).
        assert!(is_source_absent_gap(
            "partial",
            &reasons(&["agy_source_truncated"])
        ));
        assert!(is_source_absent_gap(
            "unavailable",
            &reasons(&["agy_source_truncated"])
        ));
        // Mixed with any not-read reason the proof breaks.
        assert!(!is_source_absent_gap(
            "partial",
            &reasons(&["agy_source_truncated", "agy_tool_name_missing"])
        ));
        // The malformed-marker variant stays not-read.
        assert!(!is_source_absent_gap(
            "partial",
            &reasons(&["agy_truncated_fields_malformed"])
        ));
    }

    #[test]
    fn claude_sidecar_cull_marker_is_source_absent() {
        // The Claude Desktop sidecar body-cull marker (owner decision,
        // 2026-11-08): the sidecar's own `cass.body_available == false`
        // envelope is the Desktop app stating the CLI conversation body was
        // culled before the sidecar was written, so the missing body text
        // never existed in any local record. The claude extractor emits the
        // code only for that explicit envelope — a sidecar without the
        // marker keeps `claude_shape_unknown`, a not-read gap.
        assert!(is_source_absent_gap(
            "partial",
            &reasons(&["claude_sidecar_body_culled"])
        ));
        assert!(is_source_absent_gap(
            "unavailable",
            &reasons(&["claude_sidecar_body_culled"])
        ));
        // Mixed with any not-read reason the proof breaks.
        assert!(!is_source_absent_gap(
            "unavailable",
            &reasons(&["claude_sidecar_body_culled", "claude_shape_unknown"])
        ));
        // The marker-less variant stays not-read.
        assert!(!is_source_absent_gap(
            "unavailable",
            &reasons(&["claude_shape_unknown"])
        ));
    }

    #[test]
    fn codex_interrupted_tool_output_marker_is_source_absent() {
        // The codex interrupted-call proof (owner decision, 2026-11-08): the
        // rollout provably ended mid-call (the call is the packet's last
        // event) or the pending turn was cut by the next task's user
        // message (codex never accepts user input mid-turn). Rollouts are
        // append-only, so no output record for the call id was ever
        // written — the result text never existed in any local record.
        // `extract()` in `providers/codex.rs` emits the code only for
        // those two packet-visible proof shapes; a mid-turn unpaired call
        // keeps `tool_result_missing`, a not-read gap.
        assert!(is_source_absent_gap(
            "partial",
            &reasons(&["tool_output_interrupted"])
        ));
        assert!(is_source_absent_gap(
            "unavailable",
            &reasons(&["tool_output_interrupted"])
        ));
        // Mixed with any not-read reason the proof breaks.
        assert!(!is_source_absent_gap(
            "partial",
            &reasons(&["tool_output_interrupted", "tool_result_missing"])
        ));
        assert!(!is_source_absent_gap(
            "partial",
            &reasons(&["tool_output_interrupted", "tool_output_not_recorded"])
        ));
        // The unproven variant stays not-read.
        assert!(!is_source_absent_gap(
            "partial",
            &reasons(&["tool_result_missing"])
        ));
    }

    #[test]
    fn codex_proven_no_exit_status_marker_is_source_absent() {
        // The codex proven-never-exit names (owner decision, 2026-11-10;
        // per-NAME narrowing 2026-11-11): the rollout corpus (2,521
        // files, every output classified by exit-rendering SHAPE) proves
        // named tools — custom `exec` (63,546 outputs), `wait` (3,041),
        // `wait_agent` (1,385), … every name with zero renderings of any
        // shape — NEVER carry exit status in any local record. For such a
        // call the missing exit/error status never existed. `call()` in
        // `providers/codex.rs` notes the qualified call id only when the
        // recorded name is on the per-kind proven lists — the renderer
        // names (`exec_command`, `write_stdin`, whose outputs render
        // `Process exited with code N`), names observed WITH a rendering
        // (`apply_patch`: 692 of 710 outputs carry status; `read_file`,
        // `mcp__glean__search`, `_search_issues`, `_fetch_issue`) and
        // unknown names keep `tool_exit_not_recorded`/
        // `tool_error_not_recorded`, not-read gaps.
        assert!(is_source_absent_gap(
            "partial",
            &reasons(&["codex_tool_status_absent_at_source"])
        ));
        assert!(is_source_absent_gap(
            "unavailable",
            &reasons(&["codex_tool_status_absent_at_source"])
        ));
        // Mixed with any not-read reason the proof breaks.
        assert!(!is_source_absent_gap(
            "partial",
            &reasons(&[
                "codex_tool_status_absent_at_source",
                "tool_exit_not_recorded"
            ])
        ));
        // The unproven per-call verdict stays not-read.
        assert!(!is_source_absent_gap(
            "unavailable",
            &reasons(&["tool_exit_not_recorded"])
        ));
    }
}

#[cfg(test)]
mod n96_probe_oracles {
    use super::parent_fixup_probe_keys;

    #[test]
    fn n96_cass_105_parent_probe_includes_explicit_dash_aliases() {
        let keys = parent_fixup_probe_keys("PREFIX-token_qualifier");
        assert!(keys.iter().any(|key| key == "token_qualifier"));
        assert!(keys.iter().any(|key| key == "token"));
        assert!(keys.iter().any(|key| key == "prefix-token_qualifier"));
        assert!(!keys.iter().any(|key| key == "refix-token_qualifier"));
    }
}
