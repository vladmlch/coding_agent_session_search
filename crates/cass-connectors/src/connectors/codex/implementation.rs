mod exclusions;
mod source_budget;

#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub use source_budget::over_budget_scan_error;
pub use source_budget::over_budget_sources;

use std::collections::HashMap;
use std::fs::File;
use std::io::{self, BufRead, BufReader, Read};

use anyhow::{Context, Result};
use franken_agent_detection::connectors::codex as codex_rollouts;
use serde_json::Value;
use tracing::warn;

use super::{
    Connector, DetectionResult, DiscoveredSourceFile, NormalizedConversation, NormalizedMessage,
    ScanContext, parse_timestamp, reindex_messages,
};

const MAX_INDEXED_TOOL_OUTPUT_CHARS: usize = 128 * 1024;

pub struct CodexConnector {
    inner: franken_agent_detection::CodexConnector,
}

impl Default for CodexConnector {
    fn default() -> Self {
        Self::new()
    }
}

impl CodexConnector {
    #[must_use]
    pub fn new() -> Self {
        Self {
            inner: franken_agent_detection::CodexConnector::new(),
        }
    }
}

impl Connector for CodexConnector {
    fn supports_source_boundaries(&self) -> bool {
        self.inner.supports_source_boundaries()
    }

    fn scan_with_source_boundaries(
        &self,
        ctx: &ScanContext,
        hooks: &mut franken_agent_detection::connectors::SourceScanHooks<'_>,
        on_conversation: &mut dyn FnMut(NormalizedConversation) -> Result<()>,
    ) -> Result<()> {
        source_budget::scan(&self.inner, ctx, hooks, on_conversation, |conversation| {
            augment_modern_codex_messages(conversation, ctx.progress_tick.as_deref())
        })
    }

    fn detect(&self) -> DetectionResult {
        self.inner.detect()
    }

    fn scan(&self, ctx: &ScanContext) -> Result<Vec<NormalizedConversation>> {
        let mut conversations = Vec::new();
        self.scan_with_callback(ctx, &mut |conversation| {
            conversations.push(conversation);
            Ok(())
        })?;
        // This legacy all-or-error API must not label a partial vector complete.
        // Streaming/batch collectors retain delivered conversations separately.
        Ok(conversations)
    }

    fn supports_streaming_scan(&self) -> bool {
        self.inner.supports_streaming_scan()
    }

    fn discover_source_files(&self, ctx: &ScanContext) -> Result<Vec<DiscoveredSourceFile>> {
        super::archives::discover(ctx)
    }

    fn scan_with_callback(
        &self,
        ctx: &ScanContext,
        on_conversation: &mut dyn FnMut(NormalizedConversation) -> Result<()>,
    ) -> Result<()> {
        self.scan_with_source_boundaries(
            ctx,
            &mut franken_agent_detection::connectors::SourceScanHooks::default(),
            on_conversation,
        )
    }
}

/// gh373/oeu5a: heartbeat stride for the rollout line loop below. One
/// owning [`ScanContext`] progress tick per this many lines keeps the stall
/// watchdog fed while this second pass re-parses a giant rollout (~40k lines,
/// minutes).
const AUGMENT_HEARTBEAT_LINE_STRIDE: usize = 1024;

/// Bound the enrichment pass independently of the upstream scan. In particular,
/// a growing source must not turn the second pass into an unbounded stream.
const MAX_AUGMENT_ROLLOUT_BYTES: u64 = 100 * 1024 * 1024;

/// Authoritative position of one raw record within the ordered segments of a
/// merged Codex thread. `segment` is the caller's thread-path ordinal; `line`
/// is the one-based JSONL line inside that segment.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct RawStreamPosition {
    segment: usize,
    line: usize,
}

/// Cross-pass ordering evidence for one merged-thread enrichment. Messages are
/// keyed by the raw-record bytes they carry rather than by vector index: the
/// ordering permutation below intentionally makes those indices unstable.
#[derive(Debug, Default)]
struct AugmentOrdering {
    positions: HashMap<[u8; 32], RawStreamPosition>,
    message_positions: HashMap<ModernCodexMessageSignature, RawStreamPosition>,
}

impl AugmentOrdering {
    fn record_position(&mut self, raw_signature: [u8; 32], segment: usize, line: usize) {
        let position = RawStreamPosition { segment, line };
        self.positions
            .entry(raw_signature)
            .and_modify(|existing| {
                if position < *existing {
                    *existing = position;
                }
            })
            .or_insert(position);
    }

    fn record_message_position(
        &mut self,
        signature: &ModernCodexMessageSignature,
        segment: usize,
        line: usize,
    ) {
        let position = RawStreamPosition { segment, line };
        self.message_positions
            .entry(signature.clone())
            .and_modify(|existing| {
                if position < *existing {
                    *existing = position;
                }
            })
            .or_insert(position);
    }

    fn position_for(&self, message: &NormalizedMessage) -> Option<RawStreamPosition> {
        self.positions
            .get(&modern_codex_raw_signature(&message.extra))
            .copied()
            .or_else(|| {
                self.message_positions
                    .get(&modern_codex_message_signature(message))
                    .copied()
            })
    }
}

/// One total-order key. `subslot` anchors an unpositioned message beside the
/// positioned record it followed (or, at the front, the record it preceded);
/// `input_index` is the final unique tie-breaker. Because every message maps
/// into this single tuple space, `sort_by_key` cannot observe the cyclic
/// mixed-`Some`/`None` comparator that driftsort rejects.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct AugmentOrderKey {
    segment: usize,
    line: usize,
    subslot: i128,
    input_index: usize,
}

fn augment_order_key(
    position: RawStreamPosition,
    subslot: i128,
    input_index: usize,
) -> AugmentOrderKey {
    AugmentOrderKey {
        segment: position.segment,
        line: position.line,
        subslot,
        input_index,
    }
}

fn unattached_order_key(input_index: usize) -> AugmentOrderKey {
    AugmentOrderKey {
        segment: usize::MAX,
        line: usize::MAX,
        subslot: 0,
        input_index,
    }
}

fn order_offset(offset: usize) -> i128 {
    i128::try_from(offset).unwrap_or(i128::MAX)
}

fn augmentation_order_keys(
    messages: &[NormalizedMessage],
    ordering: &AugmentOrdering,
) -> Vec<AugmentOrderKey> {
    let positions = messages
        .iter()
        .map(|message| ordering.position_for(message))
        .collect::<Vec<_>>();
    let Some(first_anchor) = positions.iter().position(Option::is_some) else {
        return (0..messages.len()).map(unattached_order_key).collect();
    };

    let mut keys = vec![None; messages.len()];
    let first_position = positions[first_anchor].expect("first anchor exists");
    for index in 0..first_anchor {
        keys[index] = Some(augment_order_key(
            first_position,
            -order_offset(first_anchor - index),
            index,
        ));
    }

    let mut last_anchor = None;
    for index in first_anchor..messages.len() {
        if let Some(position) = positions[index] {
            keys[index] = Some(augment_order_key(position, 0, index));
            last_anchor = Some((index, position));
        } else if let Some((anchor_index, position)) = last_anchor {
            keys[index] = Some(augment_order_key(
                position,
                order_offset(index - anchor_index),
                index,
            ));
        }
    }
    keys.into_iter()
        .map(|key| key.expect("every message receives an order key"))
        .collect()
}

fn order_conversation_messages(messages: &mut Vec<NormalizedMessage>, ordering: &AugmentOrdering) {
    let keys = augmentation_order_keys(messages, ordering);
    let mut order = (0..messages.len()).collect::<Vec<_>>();
    order.sort_by_key(|index| keys[*index]);
    let mut message_slots = messages.drain(..).map(Some).collect::<Vec<_>>();
    messages.extend(order.into_iter().map(|index| {
        message_slots[index]
            .take()
            .expect("each message permutation index is consumed once")
    }));
    reindex_messages(messages);
}

// TODO(gh373/oeu5a follow-up): this function is a full second parse of every
// rollout — `franken_agent_detection`'s scan already read and parsed the same
// file to produce `conversation`. Merging this enrichment into FAD's primary
// parse (single-pass) would roughly halve producer CPU/IO on the codex
// corpus, but the parse lives in the pinned external FAD crate
// (Cargo.toml rev pin), so the merge must land there first with cass-side
// plumbing behind a feature/rev bump. Deferred deliberately; do not attempt
// by duplicating FAD parse internals here.
fn augment_modern_codex_messages(
    conversation: &mut NormalizedConversation,
    progress_tick: Option<&(dyn Fn() + Send + Sync)>,
) -> Result<()> {
    let path = conversation.source_path.clone();
    augment_modern_codex_source(conversation, &path, progress_tick)
}

/// Enrich one rollout file's bytes into the conversation. A merged Codex thread
/// calls this once per segment so continuation records (linked textless tool
/// outputs, raw-record archives, token usage) are enriched too, not only the
/// identity segment's. The observable-snapshot guards are per file.
fn augment_modern_codex_source(
    conversation: &mut NormalizedConversation,
    path: &std::path::Path,
    progress_tick: Option<&(dyn Fn() + Send + Sync)>,
) -> Result<()> {
    let mut ordering = AugmentOrdering::default();
    augment_modern_codex_source_with_ordering(conversation, path, progress_tick, &mut ordering, 0)
}

/// Shared-position form used by merged threads. The segment ordinal is part of
/// every ordering key, so line numbers that restart at one in each file cannot
/// interleave records across segment boundaries.
fn augment_modern_codex_source_with_ordering(
    conversation: &mut NormalizedConversation,
    path: &std::path::Path,
    progress_tick: Option<&(dyn Fn() + Send + Sync)>,
    ordering: &mut AugmentOrdering,
    segment_index: usize,
) -> Result<()> {
    let compressed = codex_rollouts::is_compressed_rollout(path);
    if !compressed
        && path
            .extension()
            .and_then(|ext| ext.to_str())
            .is_none_or(|ext| !ext.eq_ignore_ascii_case("jsonl"))
    {
        return Ok(());
    }

    let file = File::open(path)
        .with_context(|| format!("open Codex enrichment source {}", path.display()))?;
    let before = file.metadata().context("inspect Codex enrichment source")?;
    if !before.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Codex enrichment source is not a regular file",
        )
        .into());
    }
    if compressed {
        // GH #513: FAD decoded this text under its rollout budget, which the
        // source policy sets, so the same budget holds here. The decoder ends
        // cleanly only after the whole opened prefix; a cut-short read fails.
        let mut reader = codex_rollouts::decompressed_rollout(
            (&file).take(before.len()),
            codex_rollouts::codex_rollout_byte_budget(),
        )
        .context("decode compressed Codex enrichment source")?;
        augment_modern_codex_reader_with_ordering(
            conversation,
            progress_tick,
            &mut reader,
            ordering,
            segment_index,
        )?;
    } else {
        if before.len() > MAX_AUGMENT_ROLLOUT_BYTES {
            return Err(source_budget::EnrichmentBudgetExceeded {
                observed_bytes: before.len(),
            }
            .into());
        }

        // The first pass belongs to FAD; this pass owns only the opened prefix.
        // Never follow appends indefinitely. Consumers receive the conversation
        // only after enrichment and these observable-snapshot checks succeed.
        let mut reader = BufReader::new((&file).take(before.len()));
        let bytes_read = augment_modern_codex_reader_with_ordering(
            conversation,
            progress_tick,
            &mut reader,
            ordering,
            segment_index,
        )?;
        if bytes_read != before.len() {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "Codex enrichment source was truncated while reading; retry this source",
            )
            .into());
        }
    }
    let after = file
        .metadata()
        .context("recheck opened Codex enrichment source")?;
    let named = std::fs::metadata(path).context("recheck Codex enrichment source path")?;
    if !same_rollout_snapshot(&before, &after)? || !same_rollout_snapshot(&before, &named)? {
        return Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "Codex enrichment source changed while reading; retry this source",
        )
        .into());
    }
    Ok(())
}

/// Detect observable rewrites/replacements, not malicious timestamp-preserving
/// edits. On Unix, inode/device checks also catch same-size path replacement.
fn same_rollout_snapshot(
    before: &std::fs::Metadata,
    after: &std::fs::Metadata,
) -> io::Result<bool> {
    let same =
        after.is_file() && before.len() == after.len() && before.modified()? == after.modified()?;
    #[cfg(unix)]
    let same = {
        use std::os::unix::fs::MetadataExt;
        same && before.dev() == after.dev() && before.ino() == after.ino()
    };
    Ok(same)
}

/// An error may leave this private in-memory conversation partially enriched.
/// Each public scan route propagates the error before publishing it; do not
/// clone whole rollouts just to implement an in-memory rollback.
#[cfg(test)]
fn augment_modern_codex_reader(
    conversation: &mut NormalizedConversation,
    progress_tick: Option<&(dyn Fn() + Send + Sync)>,
    reader: &mut impl BufRead,
) -> Result<u64> {
    let mut ordering = AugmentOrdering::default();
    augment_modern_codex_reader_with_ordering(conversation, progress_tick, reader, &mut ordering, 0)
}

fn augment_modern_codex_reader_with_ordering(
    conversation: &mut NormalizedConversation,
    progress_tick: Option<&(dyn Fn() + Send + Sync)>,
    reader: &mut impl BufRead,
    ordering: &mut AugmentOrdering,
    segment_index: usize,
) -> Result<u64> {
    let mut message_indices_by_signature: HashMap<ModernCodexMessageSignature, usize> =
        conversation
            .messages
            .iter()
            .enumerate()
            .map(|(index, message)| (modern_codex_message_signature(message), index))
            .collect();
    let mut message_indices_by_call_id: HashMap<String, usize> = conversation
        .messages
        .iter()
        .enumerate()
        .flat_map(|(index, message)| {
            modern_codex_message_call_ids(message).map(move |call_id| (call_id, index))
        })
        .collect();
    let mut message_indices_by_raw_entry: HashMap<[u8; 32], usize> = conversation
        .messages
        .iter()
        .enumerate()
        .map(|(index, message)| (modern_codex_raw_signature(&message.extra), index))
        .collect();
    let mut tool_output_indices_by_call_id: HashMap<String, usize> = conversation
        .messages
        .iter()
        .enumerate()
        .filter_map(|(index, message)| {
            modern_codex_tool_output_call_id(message).map(|call_id| (call_id, index))
        })
        .collect();
    let mut message_indices_by_role_content: HashMap<(String, [u8; 32]), Vec<usize>> =
        HashMap::new();
    for (index, message) in conversation.messages.iter().enumerate() {
        message_indices_by_role_content
            .entry(modern_codex_role_content_key(message))
            .or_default()
            .push(index);
    }
    // `idx` is a compacted transcript position, not evidence about this raw
    // rollout. Cross-pass evidence in `ordering` ties every matched or
    // recovered message to its `(segment, line)` raw position. The final
    // permutation is a tuple-key sort over that evidence, never a comparator
    // that mixes positioned and unpositioned messages pairwise.
    let mut line = String::new();
    let mut bytes_read = 0_u64;
    let mut line_no = 0_usize;
    loop {
        tick_augment_progress(progress_tick, line_no);
        line.clear();
        // Do not turn I/O errors or invalid UTF-8 into successful EOF.
        let count = reader
            .read_line(&mut line)
            .with_context(|| format!("read Codex enrichment line {}", line_no + 1))?;
        if count == 0 {
            break;
        }
        bytes_read += count as u64;
        line_no += 1;
        let terminated = line.ends_with('\n');
        let line = if line_no == 1 {
            line.trim_start_matches('\u{feff}').trim()
        } else {
            line.trim()
        };
        if line.is_empty() {
            continue;
        }
        let raw = match serde_json::from_str::<Value>(line) {
            Ok(value) => value,
            Err(parse_err) if !terminated && parse_err.is_eof() => {
                // An active writer's unfinished last record is not malformed
                // historical data. Refuse completion so it can be read again.
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    format!(
                        "incomplete Codex enrichment record at line {line_no}; retry this source"
                    ),
                )
                .into());
            }
            Err(parse_err) => {
                // Per gauntlet finding CONF-cass-003: surface malformed JSONL lines
                // to tracing so operators can correlate `cass diag` reports against
                // unreadable Codex rollout entries. The line is still dropped to
                // preserve resilience; the warning is purely diagnostic.
                warn!(
                    target: "coding_agent_search::connectors::codex::implementation",
                    source_path = %conversation.source_path.display(),
                    line_no = line_no,
                    error = %parse_err,
                    "codex rollout JSONL line failed to parse; skipping",
                );
                continue;
            }
        };
        let raw_signature = modern_codex_raw_signature(&raw);
        let Some(message) = modern_codex_message(&raw) else {
            continue;
        };
        let message_signature = modern_codex_message_signature(&message);
        let mut message = message;
        message.idx = i64::try_from(line_no).unwrap_or(i64::MAX);
        let role_content_key = modern_codex_role_content_key(&message);
        let existing_index = message_indices_by_raw_entry
            .get(&raw_signature)
            .copied()
            .or_else(|| {
                modern_codex_message_call_ids(&message)
                    .find_map(|call_id| message_indices_by_call_id.get(&call_id).copied())
            })
            .or_else(|| {
                modern_codex_tool_output_call_id(&message)
                    .and_then(|call_id| tool_output_indices_by_call_id.get(&call_id).copied())
            })
            .or_else(|| {
                message_indices_by_signature
                    .get(&message_signature)
                    .copied()
                    .filter(|index| {
                        compatible_tool_call_identity(&conversation.messages[*index], &message)
                    })
            })
            .or_else(|| {
                message_indices_by_role_content
                    .get(&role_content_key)
                    .and_then(|indices| {
                        indices.iter().copied().find(|index| {
                            let existing = &conversation.messages[*index];
                            compatible_tool_call_identity(existing, &message)
                                && timestamps_within_dedup_window(
                                    existing.created_at,
                                    message.created_at,
                                )
                        })
                    })
            });

        if let Some(existing_index) = existing_index {
            let prior_message_signature =
                modern_codex_message_signature(&conversation.messages[existing_index]);
            let existing = &mut conversation.messages[existing_index];
            if merge_modern_codex_tool_call(existing, &message) {
                message_indices_by_signature
                    .insert(modern_codex_message_signature(existing), existing_index);
                message_indices_by_call_id.extend(
                    modern_codex_message_call_ids(existing)
                        .map(|call_id| (call_id, existing_index)),
                );
            }
            let merged_message_signature = modern_codex_message_signature(existing);
            message_indices_by_raw_entry.insert(raw_signature, existing_index);
            ordering.record_position(raw_signature, segment_index, line_no);
            // Compacted historical rows may carry a skeleton in `extra` rather
            // than this exact raw record. Bind both the pre-merge and enriched
            // message identities to the same position so the next merged
            // segment keeps the authoritative rank established here.
            ordering.record_message_position(&prior_message_signature, segment_index, line_no);
            ordering.record_message_position(&merged_message_signature, segment_index, line_no);
            continue;
        }

        ordering.record_position(raw_signature, segment_index, line_no);
        ordering.record_message_position(&message_signature, segment_index, line_no);
        let message_index = conversation.messages.len();
        conversation.messages.push(message);
        let stored = &conversation.messages[message_index];
        message_indices_by_signature.insert(message_signature, message_index);
        message_indices_by_call_id
            .extend(modern_codex_message_call_ids(stored).map(|call_id| (call_id, message_index)));
        message_indices_by_raw_entry.insert(raw_signature, message_index);
        if let Some(call_id) = modern_codex_tool_output_call_id(stored) {
            tool_output_indices_by_call_id.insert(call_id, message_index);
        }
        message_indices_by_role_content
            .entry(role_content_key)
            .or_default()
            .push(message_index);
    }

    if conversation.messages.len() > 1
        && conversation
            .messages
            .iter()
            .any(|message| ordering.position_for(message).is_some())
    {
        order_conversation_messages(&mut conversation.messages, ordering);
    }
    Ok(bytes_read)
}

fn tick_augment_progress(progress_tick: Option<&(dyn Fn() + Send + Sync)>, line_no_zero: usize) {
    if line_no_zero.is_multiple_of(AUGMENT_HEARTBEAT_LINE_STRIDE)
        && let Some(tick) = progress_tick
    {
        tick();
    }
}

pub fn modern_codex_message(raw: &Value) -> Option<NormalizedMessage> {
    let entry_type = raw.get("type").and_then(Value::as_str)?;
    let payload = raw.get("payload")?;
    let created_at = raw.get("timestamp").and_then(parse_timestamp);

    match entry_type {
        "response_item" => response_item_message(payload, created_at, raw),
        "event_msg" => event_message(payload, created_at, raw),
        _ => None,
    }
}

fn response_item_message(
    payload: &Value,
    created_at: Option<i64>,
    raw: &Value,
) -> Option<NormalizedMessage> {
    match payload.get("type").and_then(Value::as_str) {
        Some("message") | None => {
            let content = payload.get("content").and_then(flatten_modern_content)?;
            let role = payload
                .get("role")
                .and_then(Value::as_str)
                .unwrap_or("agent")
                .to_string();
            Some(normalized_message(
                role,
                None,
                created_at,
                content,
                raw.clone(),
                payload.get("content").map_or_else(
                    Vec::new,
                    franken_agent_detection::extract_invocations_from_content_blocks,
                ),
            ))
        }
        Some("function_call" | "custom_tool_call") => {
            let freeform = payload.get("type").and_then(Value::as_str) == Some("custom_tool_call");
            let tool_name = payload
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            // Custom tools (notably apply_patch) carry literal `input`, not
            // JSON-encoded `arguments`. Preserve even JSON-looking freeform
            // input as a string; the invocation and searchable body must not
            // silently change its type or whitespace.
            let arguments = if freeform {
                Some(Value::String(payload.get("input")?.as_str()?.to_string()))
            } else {
                payload.get("arguments").cloned()
            };
            let content = if freeform {
                let input = arguments.as_ref()?.as_str()?;
                if input.is_empty() {
                    format!("[Tool: {tool_name}]")
                } else {
                    format!("[Tool: {tool_name}]\n{input}")
                }
            } else {
                tool_call_content(tool_name, arguments.as_ref())
            };
            let call_id = payload
                .get("call_id")
                .or_else(|| payload.get("id"))
                .and_then(Value::as_str)
                .map(str::to_string);
            Some(normalized_message(
                "assistant".to_string(),
                None,
                created_at,
                content,
                raw.clone(),
                vec![franken_agent_detection::NormalizedInvocation {
                    kind: "tool".to_string(),
                    name: tool_name.to_string(),
                    raw_name: None,
                    call_id,
                    arguments: if freeform {
                        arguments
                    } else {
                        arguments.and_then(normalize_invocation_arguments)
                    },
                }],
            ))
        }
        Some("function_call_output") => {
            let output = payload.get("output").and_then(Value::as_str)?;
            let call_id = payload.get("call_id").and_then(Value::as_str);
            Some(normalized_message(
                "tool".to_string(),
                None,
                created_at,
                tool_output_content(call_id, output),
                raw.clone(),
                Vec::new(),
            ))
        }
        _ => None,
    }
}

fn event_message(
    payload: &Value,
    created_at: Option<i64>,
    raw: &Value,
) -> Option<NormalizedMessage> {
    match payload.get("type").and_then(Value::as_str) {
        Some("agent_message") => {
            let content = payload
                .get("message")
                .or_else(|| payload.get("text"))
                .and_then(Value::as_str)?
                .trim()
                .to_string();
            non_empty_message("assistant".to_string(), None, created_at, content, raw)
        }
        Some("tool_result") => {
            let output = payload
                .get("output")
                .or_else(|| payload.get("result"))
                .and_then(Value::as_str)?;
            let call_id = payload
                .get("call_id")
                .or_else(|| payload.get("id"))
                .and_then(Value::as_str);
            Some(normalized_message(
                "tool".to_string(),
                None,
                created_at,
                tool_output_content(call_id, output),
                raw.clone(),
                Vec::new(),
            ))
        }
        _ => None,
    }
}

fn normalized_message(
    role: String,
    author: Option<String>,
    created_at: Option<i64>,
    content: String,
    extra: Value,
    invocations: Vec<franken_agent_detection::NormalizedInvocation>,
) -> NormalizedMessage {
    NormalizedMessage {
        idx: 0,
        role,
        author,
        created_at,
        content,
        extra,
        invocations,
        snippets: Vec::new(),
    }
}

fn non_empty_message(
    role: String,
    author: Option<String>,
    created_at: Option<i64>,
    content: String,
    raw: &Value,
) -> Option<NormalizedMessage> {
    (!content.trim().is_empty())
        .then(|| normalized_message(role, author, created_at, content, raw.clone(), Vec::new()))
}

fn flatten_modern_content(content: &Value) -> Option<String> {
    if let Some(text) = content
        .as_str()
        .map(str::trim)
        .filter(|text| !text.is_empty())
    {
        return Some(text.to_string());
    }

    let mut parts = Vec::new();
    for item in content.as_array()? {
        let text = modern_content_part_text(item);

        let text = text.trim();
        if !text.is_empty() {
            parts.push(text.to_string());
        }
    }

    (!parts.is_empty()).then(|| parts.join("\n"))
}

fn modern_content_part_text(item: &Value) -> String {
    if let Some(text) = item.as_str() {
        return text.to_string();
    }

    let item_type = item.get("type").and_then(Value::as_str);
    if matches!(
        item_type,
        None | Some("text") | Some("input_text") | Some("output_text")
    ) {
        return item
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
    }

    if item_type == Some("tool_use") {
        let tool_name = item
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        let detail = item
            .get("input")
            .and_then(|input| {
                input
                    .get("description")
                    .or_else(|| input.get("file_path"))
                    .or_else(|| input.get("path"))
                    .or_else(|| input.get("command"))
            })
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        return if detail.is_empty() {
            format!("[Tool: {tool_name}]")
        } else {
            format!("[Tool: {tool_name} - {detail}]")
        };
    }

    String::new()
}

fn tool_call_content(tool_name: &str, arguments: Option<&Value>) -> String {
    let mut content = format!("[Tool: {tool_name}]");
    if let Some(arguments) = arguments.and_then(argument_text) {
        content.push('\n');
        content.push_str(&arguments);
    }
    content
}

fn tool_output_content(call_id: Option<&str>, output: &str) -> String {
    let label = call_id.map_or_else(
        || "[Tool output]".to_string(),
        |id| format!("[Tool output: {id}]"),
    );
    let output = truncate_tool_output(output.trim());
    if output.is_empty() {
        label
    } else {
        format!("{label}\n{output}")
    }
}

fn argument_text(arguments: &Value) -> Option<String> {
    let text = match arguments {
        Value::String(text) => text.trim().to_string(),
        other => serde_json::to_string(other).ok()?,
    };
    (!text.is_empty()).then_some(text)
}

fn normalize_invocation_arguments(arguments: Value) -> Option<Value> {
    match arguments {
        Value::String(text) => serde_json::from_str(&text)
            .ok()
            .or_else(|| (!text.trim().is_empty()).then_some(Value::String(text))),
        Value::Null => None,
        other => Some(other),
    }
}

fn truncate_tool_output(output: &str) -> String {
    let mut truncated = String::new();
    let mut chars = output.chars();
    for _ in 0..MAX_INDEXED_TOOL_OUTPUT_CHARS {
        let Some(ch) = chars.next() else {
            return output.to_string();
        };
        truncated.push(ch);
    }
    let omitted = chars.count();
    if omitted == 0 {
        return truncated;
    }
    truncated.push_str(&format!(
        "\n[truncated {omitted} additional chars from tool output]"
    ));
    truncated
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct ModernCodexMessageSignature {
    role: String,
    author: Option<String>,
    created_at: Option<i64>,
    content_hash: [u8; 32],
}

fn normalized_dedup_content<'a>(role: &str, content: &'a str) -> &'a str {
    let trimmed = content.trim();
    if role == "tool" && trimmed.starts_with("[Tool output") {
        if let Some(nl) = trimmed.find('\n') {
            return trimmed[nl + 1..].trim();
        }
    }
    trimmed
}

fn modern_codex_role_content_key(message: &NormalizedMessage) -> (String, [u8; 32]) {
    let norm = normalized_dedup_content(&message.role, &message.content);
    (message.role.clone(), *blake3::hash(norm.as_bytes()).as_bytes())
}

fn modern_codex_tool_output_call_id(message: &NormalizedMessage) -> Option<String> {
    if message.role != "tool" {
        return None;
    }
    for ptr in ["/payload/call_id", "/call_id", "/item/id", "/payload/item/id"] {
        if let Some(id) = message.extra.pointer(ptr).and_then(Value::as_str) {
            let id = id.trim();
            if !id.is_empty() {
                return Some(id.to_string());
            }
        }
    }
    let trimmed = message.content.trim_start();
    if let Some(rest) = trimmed.strip_prefix("[Tool output: ") {
        if let Some(end) = rest.find(']') {
            let id = rest[..end].trim();
            if !id.is_empty() {
                return Some(id.to_string());
            }
        }
    }
    None
}

fn timestamps_within_dedup_window(a: Option<i64>, b: Option<i64>) -> bool {
    match (a, b) {
        (Some(ta), Some(tb)) => ta.abs_diff(tb) <= 5_000,
        (None, None) => true,
        _ => false,
    }
}

fn modern_codex_message_signature(message: &NormalizedMessage) -> ModernCodexMessageSignature {
    let norm = normalized_dedup_content(&message.role, &message.content);
    ModernCodexMessageSignature {
        role: message.role.clone(),
        author: message.author.clone(),
        created_at: message.created_at,
        content_hash: *blake3::hash(norm.as_bytes()).as_bytes(),
    }
}

fn modern_codex_raw_signature(raw: &Value) -> [u8; 32] {
    let mut bytes = Vec::new();
    if serde_json::to_writer(&mut bytes, raw).is_err() {
        bytes.extend_from_slice(raw.to_string().as_bytes());
    }
    *blake3::hash(&bytes).as_bytes()
}

fn modern_codex_message_call_ids(message: &NormalizedMessage) -> impl Iterator<Item = String> + '_ {
    message
        .invocations
        .iter()
        .filter_map(|invocation| invocation.call_id.clone())
}

/// Identical tool text is not identical tool activity. Prefer native call IDs
/// over the text fallback, and never merge distinct native IDs just because
/// their timestamps, tool names, and arguments happen to match.
fn compatible_tool_call_identity(
    existing: &NormalizedMessage,
    candidate: &NormalizedMessage,
) -> bool {
    if let (Some(existing_out_id), Some(candidate_out_id)) = (
        modern_codex_tool_output_call_id(existing),
        modern_codex_tool_output_call_id(candidate),
    ) {
        if existing_out_id != candidate_out_id {
            return false;
        }
    }
    let existing_has_id = existing
        .invocations
        .iter()
        .any(|call| call.call_id.is_some());
    let candidate_has_id = candidate
        .invocations
        .iter()
        .any(|call| call.call_id.is_some());
    !existing_has_id
        || !candidate_has_id
        || candidate.invocations.iter().any(|candidate_call| {
            candidate_call.call_id.as_ref().is_some_and(|candidate_id| {
                existing
                    .invocations
                    .iter()
                    .any(|call| call.call_id.as_ref() == Some(candidate_id))
            })
        })
}

fn merge_modern_codex_tool_call(
    existing: &mut NormalizedMessage,
    candidate: &NormalizedMessage,
) -> bool {
    let mut changed = false;
    let mut matched_invocation = false;
    let mut upgraded_unknown_call_id = None;

    for candidate_invocation in &candidate.invocations {
        let existing_invocation = existing.invocations.iter_mut().find(|invocation| {
            match (
                invocation.call_id.as_deref(),
                candidate_invocation.call_id.as_deref(),
            ) {
                (Some(existing_id), Some(candidate_id)) => existing_id == candidate_id,
                (None, None) => {
                    invocation.kind == candidate_invocation.kind
                        && invocation.name == candidate_invocation.name
                }
                _ => false,
            }
        });

        if let Some(existing_invocation) = existing_invocation {
            matched_invocation = true;
            let matched_call_id = existing_invocation.call_id.is_some()
                && existing_invocation.call_id == candidate_invocation.call_id;
            let literal_custom_input = matched_call_id
                && candidate
                    .extra
                    .pointer("/payload/type")
                    .and_then(Value::as_str)
                    == Some("custom_tool_call")
                && candidate_invocation
                    .arguments
                    .as_ref()
                    .is_some_and(Value::is_string);
            if (existing_invocation.arguments.is_none() || literal_custom_input)
                && candidate_invocation.arguments.is_some()
                && existing_invocation.arguments != candidate_invocation.arguments
            {
                existing_invocation
                    .arguments
                    .clone_from(&candidate_invocation.arguments);
                changed = true;
            }
            if existing_invocation.raw_name.is_none() && candidate_invocation.raw_name.is_some() {
                existing_invocation
                    .raw_name
                    .clone_from(&candidate_invocation.raw_name);
                changed = true;
            }
            if existing_invocation.name == "unknown" && candidate_invocation.name != "unknown" {
                if matched_call_id {
                    upgraded_unknown_call_id.clone_from(&existing_invocation.call_id);
                }
                existing_invocation
                    .name
                    .clone_from(&candidate_invocation.name);
                changed = true;
            }
        } else {
            existing.invocations.push(candidate_invocation.clone());
            matched_invocation = true;
            changed = true;
        }
    }

    let resolves_unknown_placeholder = upgraded_unknown_call_id.as_deref().is_some_and(|call_id| {
        existing.content == "[Tool: unknown]"
            && candidate.invocations.iter().any(|invocation| {
                invocation.call_id.as_deref() == Some(call_id)
                    && invocation.name != "unknown"
                    && tool_call_content_has_name(&candidate.content, &invocation.name)
            })
    });
    if matched_invocation
        && candidate.content.len() > existing.content.len()
        && (candidate.content.starts_with(&existing.content) || resolves_unknown_placeholder)
    {
        existing.content.clone_from(&candidate.content);
        changed = true;
    }

    changed
}

fn tool_call_content_has_name(content: &str, tool_name: &str) -> bool {
    let prefix = format!("[Tool: {tool_name}]");
    content == prefix
        || content
            .strip_prefix(&prefix)
            .is_some_and(|rest| rest.starts_with('\n'))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn message(content: &str, call_id: Option<&str>) -> NormalizedMessage {
        NormalizedMessage {
            idx: 0,
            role: "assistant".to_string(),
            author: None,
            created_at: Some(1_700_000_000_000),
            content: content.to_string(),
            extra: Value::Null,
            invocations: call_id
                .map(|call_id| {
                    vec![franken_agent_detection::NormalizedInvocation {
                        kind: "tool".to_string(),
                        name: "shell".to_string(),
                        raw_name: None,
                        call_id: Some(call_id.to_string()),
                        arguments: None,
                    }]
                })
                .unwrap_or_default(),
            snippets: Vec::new(),
        }
    }

    #[test]
    fn modern_codex_tool_call_merge_enriches_content_without_duplication() {
        let mut existing = message("[Tool: shell]", Some("call-1"));
        existing.idx = 7;
        existing.author = Some("codex".to_string());
        existing.invocations[0].arguments = Some(serde_json::json!({"cmd": "git status"}));
        existing.extra = serde_json::json!({"canonical": true});
        let mut candidate = message("[Tool: shell]\n{\"cmd\":\"git status\"}", Some("call-1"));
        candidate.invocations[0].arguments = Some(serde_json::json!({"cmd": "git status"}));
        let stable_identity = (
            existing.idx,
            existing.role.clone(),
            existing.author.clone(),
            existing.created_at,
            existing.extra.clone(),
        );

        assert!(merge_modern_codex_tool_call(&mut existing, &candidate));
        assert_eq!(existing.content, "[Tool: shell]\n{\"cmd\":\"git status\"}");
        assert_eq!(
            (
                existing.idx,
                existing.role.clone(),
                existing.author.clone(),
                existing.created_at,
                existing.extra.clone(),
            ),
            stable_identity,
            "enrichment must not replace the canonical message identity"
        );
        assert_eq!(existing.invocations.len(), 1);
        assert!(!merge_modern_codex_tool_call(&mut existing, &candidate));

        let mut missing_invocation = message("[Tool: shell]", None);
        assert!(merge_modern_codex_tool_call(
            &mut missing_invocation,
            &candidate
        ));
        assert_eq!(missing_invocation.invocations, candidate.invocations);
        assert_eq!(missing_invocation.content, candidate.content);
    }

    #[test]
    fn modern_codex_tool_call_merge_resolves_same_call_unknown_placeholder() {
        let mut existing = message("[Tool: unknown]", Some("call-1"));
        existing.invocations[0].name = "unknown".to_string();
        let mut candidate = message(
            "[Tool: exec_command]\n{\"cmd\":\"git status\"}",
            Some("call-1"),
        );
        candidate.invocations[0].name = "exec_command".to_string();
        candidate.invocations[0].arguments = Some(serde_json::json!({"cmd": "git status"}));

        assert!(merge_modern_codex_tool_call(&mut existing, &candidate));
        assert_eq!(existing.invocations.len(), 1);
        assert_eq!(existing.invocations[0].name, "exec_command");
        assert_eq!(
            existing.invocations[0].arguments,
            candidate.invocations[0].arguments
        );
        assert_eq!(existing.content, candidate.content);
        assert!(!merge_modern_codex_tool_call(&mut existing, &candidate));
    }

    #[test]
    fn modern_codex_tool_call_merge_rejects_unrelated_content_replacement() {
        let mut existing = message("canonical response", Some("call-1"));
        let candidate = message("unrelated replacement", Some("call-1"));

        assert!(!merge_modern_codex_tool_call(&mut existing, &candidate));
        assert_eq!(existing.content, "canonical response");
        assert_eq!(existing.invocations.len(), 1);
    }

    #[test]
    fn codex_dedup_preserves_distinct_call_id_identical_tool_outputs() {
        let mut tool_a = message("ok", None);
        tool_a.role = "tool".to_string();
        tool_a.invocations.clear();
        tool_a.created_at = Some(1_700_000_000_000);
        tool_a.extra = serde_json::json!({"payload": {"call_id": "call_A"}});

        let mut tool_b = message("ok", None);
        tool_b.role = "tool".to_string();
        tool_b.invocations.clear();
        tool_b.created_at = Some(1_700_000_000_100);
        tool_b.extra = serde_json::json!({"payload": {"call_id": "call_B"}});

        assert!(!compatible_tool_call_identity(&tool_a, &tool_b));

        // Empty tool outputs with distinct call_ids must also never collapse
        tool_a.content.clear();
        tool_b.content.clear();
        assert!(!compatible_tool_call_identity(&tool_a, &tool_b));

        // Same call_id tool outputs remain compatible for dedup
        tool_b.extra = serde_json::json!({"payload": {"call_id": "call_A"}});
        assert!(compatible_tool_call_identity(&tool_a, &tool_b));
    }

    #[test]
    fn codex_dedup_timestamp_skew_boundaries_0_1_4999_5000_5001_ms() {
        let base = 1_700_000_000_000_i64;
        assert!(timestamps_within_dedup_window(Some(base), Some(base)));
        assert!(timestamps_within_dedup_window(Some(base), Some(base + 1)));
        assert!(timestamps_within_dedup_window(Some(base), Some(base + 4_999)));
        assert!(timestamps_within_dedup_window(Some(base), Some(base + 5_000)));
        assert!(!timestamps_within_dedup_window(Some(base), Some(base + 5_001)));
        assert!(!timestamps_within_dedup_window(Some(base + 5_001), Some(base)));
    }

    #[test]
    fn augment_progress_ticks_only_the_owning_scan_context_at_stride() {
        let owner_ticks = AtomicUsize::new(0);
        let unrelated_ticks = AtomicUsize::new(0);
        let owner = || {
            owner_ticks.fetch_add(1, Ordering::Relaxed);
        };
        let unrelated = || {
            unrelated_ticks.fetch_add(1, Ordering::Relaxed);
        };

        tick_augment_progress(Some(&owner), 0);
        tick_augment_progress(Some(&owner), AUGMENT_HEARTBEAT_LINE_STRIDE - 1);
        tick_augment_progress(Some(&owner), AUGMENT_HEARTBEAT_LINE_STRIDE);
        tick_augment_progress(None, AUGMENT_HEARTBEAT_LINE_STRIDE * 2);

        assert_eq!(owner_ticks.load(Ordering::Relaxed), 2);
        assert_eq!(unrelated_ticks.load(Ordering::Relaxed), 0);
        let _ = unrelated;
    }

    fn response(payload: Value) -> Value {
        serde_json::json!({
            "type": "response_item",
            "timestamp": "2026-06-28T10:00:05.000Z",
            "payload": payload
        })
    }

    fn custom_call(call_id: &str, input: &str) -> Value {
        response(serde_json::json!({
            "type": "custom_tool_call", "name": "apply_patch",
            "call_id": call_id, "input": input
        }))
    }

    fn transcript_message_record(content: &str, timestamp: Option<&str>) -> Value {
        let mut record = serde_json::json!({
            "type": "response_item",
            "payload": {"type": "message", "role": "user", "content": content}
        });
        if let Some(timestamp) = timestamp {
            record["timestamp"] = Value::String(timestamp.to_string());
        }
        record
    }

    fn conversation_at(path: &std::path::Path) -> NormalizedConversation {
        NormalizedConversation {
            agent_slug: "codex".to_string(),
            external_id: Some("freeform-test".to_string()),
            title: Some("freeform patch history".to_string()),
            workspace: None,
            source_path: path.to_path_buf(),
            started_at: None,
            ended_at: None,
            metadata: Value::Null,
            messages: Vec::new(),
        }
    }

    #[test]
    fn connector_warn_keeps_legacy_target_after_extraction() -> Result<()> {
        #[derive(Clone)]
        struct Capture(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);
        impl std::io::Write for Capture {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        for filter in [
            "warn",
            "coding_agent_search::connectors::codex::implementation=warn",
        ] {
            let bytes = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
            let writer = bytes.clone();
            let subscriber = tracing_subscriber::fmt()
                .with_env_filter(filter)
                .with_ansi(false)
                .json()
                .with_writer(move || Capture(writer.clone()))
                .finish();
            let mut conversation = conversation_at(std::path::Path::new("rollout-log.jsonl"));
            tracing::subscriber::with_default(subscriber, || {
                augment_modern_codex_reader(
                    &mut conversation,
                    None,
                    &mut std::io::Cursor::new(
                        b"not-json
",
                    ),
                )
            })?;
            let output = String::from_utf8(bytes.lock().unwrap().clone())?;
            let events = output
                .lines()
                .map(serde_json::from_str::<serde_json::Value>)
                .collect::<std::result::Result<Vec<_>, _>>()?;
            assert_eq!(events.len(), 1, "{filter}: {output}");
            assert_eq!(events[0]["level"], "WARN");
            assert_eq!(
                events[0]["target"],
                "coding_agent_search::connectors::codex::implementation"
            );
            assert_eq!(
                events[0]["fields"]["message"],
                "codex rollout JSONL line failed to parse; skipping"
            );
        }
        Ok(())
    }

    #[test]
    fn custom_tool_input_is_searchable_without_reinterpreting_freeform_bytes() {
        for input in [
            "*** Begin Patch\n*** Add File: 日本語.rs\n+scope_marker\n*** End Patch\n",
            " {\"cmd\":\"not a function argument\"} \n",
            "123",
            "",
        ] {
            let raw = custom_call("patch-1", input);
            let parsed = modern_codex_message(&raw).expect("custom tool message");
            assert_eq!(parsed.role, "assistant");
            assert_eq!(parsed.extra, raw);
            assert_eq!(parsed.invocations.len(), 1);
            assert_eq!(parsed.invocations[0].call_id.as_deref(), Some("patch-1"));
            assert_eq!(parsed.invocations[0].name, "apply_patch");
            assert_eq!(
                parsed.invocations[0].arguments,
                Some(Value::String(input.to_string()))
            );
            let expected = if input.is_empty() {
                "[Tool: apply_patch]".to_string()
            } else {
                format!("[Tool: apply_patch]\n{input}")
            };
            assert_eq!(parsed.content, expected);
        }
    }

    #[test]
    fn malformed_custom_input_is_not_invented_or_read_from_arguments() {
        for input in [
            Value::Null,
            serde_json::json!(123),
            serde_json::json!({"cmd": "x"}),
        ] {
            let raw = response(serde_json::json!({
                "type": "custom_tool_call", "name": "apply_patch",
                "call_id": "patch-1", "input": input, "arguments": "wrong field"
            }));
            assert!(modern_codex_message(&raw).is_none());
        }
        let function = response(serde_json::json!({
            "type": "function_call", "name": "exec_command", "call_id": "shell-1",
            "arguments": "{\"cmd\":\"git status\"}"
        }));
        let parsed = modern_codex_message(&function).expect("function call");
        assert_eq!(
            parsed.invocations[0].arguments,
            Some(serde_json::json!({"cmd": "git status"}))
        );
        assert_eq!(
            parsed.content,
            "[Tool: exec_command]\n{\"cmd\":\"git status\"}"
        );
    }

    #[test]
    fn freeform_enrichment_keeps_distinct_native_calls_and_is_replay_stable() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("rollout-freeform.jsonl");
        let input = "*** Begin Patch\n+same_input_distinct_calls\n*** End Patch\n";
        let first = custom_call("patch-1", input);
        let second = custom_call("patch-2", input);
        let output = response(serde_json::json!({
            "type": "function_call_output", "call_id": "patch-1", "output": "patch applied"
        }));
        std::fs::write(&path, format!("{first}\n{second}\n{output}\n"))?;
        let before = std::fs::read(&path)?;
        let mut conversation = conversation_at(&path);
        augment_modern_codex_messages(&mut conversation, None)?;
        assert_eq!(conversation.messages.len(), 3);
        for (index, expected) in ["patch-1", "patch-2"].into_iter().enumerate() {
            let call = &conversation.messages[index];
            assert_eq!(call.invocations.len(), 1);
            assert_eq!(call.invocations[0].call_id.as_deref(), Some(expected));
            assert!(call.content.contains("same_input_distinct_calls"));
        }
        assert_eq!(conversation.messages[2].role, "tool");
        let snapshot = serde_json::to_value(&conversation)?;
        augment_modern_codex_messages(&mut conversation, None)?;
        assert_eq!(serde_json::to_value(&conversation)?, snapshot);
        assert_eq!(std::fs::read(&path)?, before);
        Ok(())
    }

    #[test]
    fn freeform_enrichment_updates_fad_placeholders_in_place() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("rollout-placeholders.jsonl");
        let first = custom_call("patch-1", "same patch bytes");
        let second = custom_call("patch-2", "same patch bytes");
        std::fs::write(&path, format!("{first}\n{second}\n"))?;
        let mut conversation = conversation_at(&path);
        for (idx, raw) in [&first, &second].into_iter().enumerate() {
            let mut canonical = modern_codex_message(raw).expect("canonical call");
            canonical.idx = idx as i64;
            canonical.content = "[Tool: apply_patch]".to_string();
            // Extras can diverge from the raw record (archives indexed while
            // the former FAD/cass large-rollout extra compaction was live
            // still carry its skeletons), so raw-record matching cannot be
            // the only way to find this canonical message.
            canonical.extra = serde_json::json!({"compacted": true, "slot": idx});
            conversation.messages.push(canonical);
        }
        let identity = conversation
            .messages
            .iter()
            .map(|message| {
                (
                    message.idx,
                    message.created_at,
                    message.extra.clone(),
                    message.invocations.clone(),
                )
            })
            .collect::<Vec<_>>();
        augment_modern_codex_messages(&mut conversation, None)?;
        assert_eq!(conversation.messages.len(), 2);
        for (message, expected) in conversation.messages.iter().zip(identity) {
            assert_eq!(message.content, "[Tool: apply_patch]\nsame patch bytes");
            assert_eq!(
                (
                    message.idx,
                    message.created_at,
                    message.extra.clone(),
                    message.invocations.clone()
                ),
                expected
            );
        }
        Ok(())
    }

    #[test]
    fn freeform_enrichment_repairs_json_looking_input_without_replacing_identity() {
        let raw = custom_call("patch-1", " 123 \n");
        let candidate = modern_codex_message(&raw).expect("literal custom input");
        let mut canonical = candidate.clone();
        canonical.idx = 12;
        canonical.content = "[Tool: apply_patch]".to_string();
        canonical.extra = serde_json::json!({"compacted": true});
        canonical.invocations[0].arguments = Some(serde_json::json!(123));
        assert!(merge_modern_codex_tool_call(&mut canonical, &candidate));
        assert_eq!(
            canonical.invocations[0].arguments,
            Some(Value::String(" 123 \n".to_string()))
        );
        assert_eq!(canonical.idx, 12);
        assert_eq!(canonical.extra, serde_json::json!({"compacted": true}));
        assert_eq!(canonical.created_at, candidate.created_at);
        assert!(!merge_modern_codex_tool_call(&mut canonical, &candidate));
    }

    #[test]
    fn augmentation_preserves_raw_order_for_equal_timestamps_and_insertions() -> Result<()> {
        let first = transcript_message_record("first", Some("2026-06-28T10:00:05.000Z"));
        let inserted = transcript_message_record("inserted", Some("2026-06-28T10:00:05.000Z"));
        let third = transcript_message_record("third", Some("2026-06-28T10:00:05.000Z"));
        let mut conversation = conversation_at(std::path::Path::new("rollout-order.jsonl"));
        for (idx, raw) in [(1, &first), (2, &third)] {
            let mut existing = modern_codex_message(raw).expect("fixture message");
            existing.idx = idx;
            conversation.messages.push(existing);
        }
        let bytes = [&first, &inserted, &third]
            .into_iter()
            .map(|record| serde_json::to_string(record).expect("fixture JSON"))
            .collect::<Vec<_>>()
            .join("\n");
        augment_modern_codex_reader(
            &mut conversation,
            None,
            &mut io::Cursor::new(format!("{bytes}\n")),
        )?;
        assert_eq!(
            conversation
                .messages
                .iter()
                .map(|message| message.content.as_str())
                .collect::<Vec<_>>(),
            vec!["first", "inserted", "third"],
            "a recovered equal-timestamp record must keep its raw stream position"
        );
        assert_eq!(
            conversation
                .messages
                .iter()
                .map(|message| message.idx)
                .collect::<Vec<_>>(),
            vec![0, 1, 2]
        );
        Ok(())
    }

    #[test]
    fn augmentation_keeps_none_timestamp_in_raw_stream_position() -> Result<()> {
        let first =
            transcript_message_record("timestamped-first", Some("2026-06-28T10:00:05.000Z"));
        let without_timestamp = transcript_message_record("raw-second-without-timestamp", None);
        let mut conversation = conversation_at(std::path::Path::new("rollout-none-order.jsonl"));
        let mut existing = modern_codex_message(&first).expect("fixture message");
        existing.idx = 7;
        conversation.messages.push(existing);
        let bytes = [&first, &without_timestamp]
            .into_iter()
            .map(|record| serde_json::to_string(record).expect("fixture JSON"))
            .collect::<Vec<_>>()
            .join("\n");
        augment_modern_codex_reader(
            &mut conversation,
            None,
            &mut io::Cursor::new(format!("{bytes}\n")),
        )?;
        assert_eq!(
            conversation
                .messages
                .iter()
                .map(|message| message.content.as_str())
                .collect::<Vec<_>>(),
            vec!["timestamped-first", "raw-second-without-timestamp"],
            "a missing timestamp must not jump ahead of the raw record that precedes it"
        );
        assert_eq!(conversation.messages[1].created_at, None);
        Ok(())
    }

    #[test]
    fn augmentation_total_order_accepts_the_mixed_position_counterexample() {
        let raw_a = transcript_message_record("counterexample-a", Some("2026-06-28T10:00:09.000Z"));
        let raw_b = transcript_message_record("counterexample-b", Some("2026-06-28T10:00:05.000Z"));
        let raw_c = transcript_message_record("counterexample-c", Some("2026-06-28T10:00:06.000Z"));
        let mut ordering = AugmentOrdering::default();
        ordering.record_position(modern_codex_raw_signature(&raw_a), 0, 5);
        ordering.record_position(modern_codex_raw_signature(&raw_b), 0, 9);
        let message_a = modern_codex_message(&raw_a).expect("message a");
        let message_b = modern_codex_message(&raw_b).expect("message b");
        let message_c = modern_codex_message(&raw_c).expect("message c");
        let mut messages = vec![message_a, message_b, message_c];

        let keys = augmentation_order_keys(&messages, &ordering);
        assert!(keys[0] < keys[1], "raw line 5 precedes raw line 9");
        assert!(
            keys[1] < keys[2],
            "the unpositioned message anchors after its predecessor"
        );
        assert!(keys[0] < keys[2]);
        order_conversation_messages(&mut messages, &ordering);
        assert_eq!(
            messages
                .iter()
                .map(|message| message.content.as_str())
                .collect::<Vec<_>>(),
            vec!["counterexample-a", "counterexample-b", "counterexample-c"]
        );
    }

    #[test]
    fn augmentation_order_key_comparison_is_transitive_for_mixed_positions() {
        let timestamps = [
            None,
            Some("2026-06-28T10:00:05.000Z"),
            Some("2026-06-28T10:00:06.000Z"),
            Some("2026-06-28T10:00:09.000Z"),
        ];
        // Exhaustively cover every positioned/unpositioned combination for
        // three messages and every combination of absent/tied/inverted
        // timestamps. The message timestamp is deliberately irrelevant to the
        // key; this matrix proves mixed evidence can no longer form the
        // A < B < C < A cycle rejected by driftsort.
        for position_mask in 0_u8..8 {
            for timestamp_case in 0..64_usize {
                let timestamp_at =
                    |index| timestamps[(timestamp_case / 4_usize.pow(index as u32)) % 4];
                let raws = [
                    transcript_message_record("transitivity-a", timestamp_at(0)),
                    transcript_message_record("transitivity-b", timestamp_at(1)),
                    transcript_message_record("transitivity-c", timestamp_at(2)),
                ];
                let mut ordering = AugmentOrdering::default();
                for (index, raw) in raws.iter().enumerate() {
                    if position_mask & (1 << index) != 0 {
                        ordering.record_position(
                            modern_codex_raw_signature(raw),
                            usize::from(index == 2),
                            [5, 9, 7][index],
                        );
                    }
                }
                let messages = raws
                    .iter()
                    .map(|raw| modern_codex_message(raw).expect("fixture message"))
                    .collect::<Vec<_>>();
                let keys = augmentation_order_keys(&messages, &ordering);

                for a in 0..3 {
                    assert_eq!(keys[a].cmp(&keys[a]), std::cmp::Ordering::Equal);
                    for b in 0..3 {
                        if a != b {
                            assert_ne!(keys[a], keys[b], "input indexes make every key unique");
                        }
                        let ab = keys[a].cmp(&keys[b]);
                        assert_eq!(keys[b].cmp(&keys[a]), ab.reverse());
                        for c in 0..3 {
                            let bc = keys[b].cmp(&keys[c]);
                            let ac = keys[a].cmp(&keys[c]);
                            if ab == bc {
                                assert_eq!(
                                    ac, ab,
                                    "transitivity failed for mask {position_mask} case {timestamp_case}: {keys:?}"
                                );
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn augmentation_multi_segment_positions_survive_later_passes() -> Result<()> {
        let first =
            transcript_message_record("segment-one-first", Some("2026-06-28T10:00:10.000Z"));
        let second_without_timestamp = transcript_message_record("segment-one-second", None);
        let segment_two_new = transcript_message_record(
            "segment-two-new-even-though-timestamp-is-earlier",
            Some("2026-06-28T10:00:01.000Z"),
        );
        let mut conversation = conversation_at(std::path::Path::new("merged-thread.jsonl"));
        // Simulate the primary merged-thread parse providing both segment-one
        // messages in the wrong order. Enrichment must correct them by raw
        // stream position even though neither record is newly inserted there.
        for raw in [&second_without_timestamp, &first] {
            conversation
                .messages
                .push(modern_codex_message(raw).expect("fixture message"));
        }
        reindex_messages(&mut conversation.messages);

        let serialize = |records: &[&Value]| {
            records
                .iter()
                .map(|record| serde_json::to_string(record).expect("fixture JSON"))
                .collect::<Vec<_>>()
                .join("\n")
                + "\n"
        };
        let mut ordering = AugmentOrdering::default();
        augment_modern_codex_reader_with_ordering(
            &mut conversation,
            None,
            &mut io::Cursor::new(serialize(&[&first, &second_without_timestamp])),
            &mut ordering,
            0,
        )?;
        assert_eq!(
            conversation
                .messages
                .iter()
                .map(|message| message.content.as_str())
                .collect::<Vec<_>>(),
            vec!["segment-one-first", "segment-one-second"],
            "segment zero raw order must beat timestamp absence and the incoming compacted order"
        );

        augment_modern_codex_reader_with_ordering(
            &mut conversation,
            None,
            &mut io::Cursor::new(serialize(&[&segment_two_new])),
            &mut ordering,
            1,
        )?;
        assert_eq!(
            conversation
                .messages
                .iter()
                .map(|message| message.content.as_str())
                .collect::<Vec<_>>(),
            vec![
                "segment-one-first",
                "segment-one-second",
                "segment-two-new-even-though-timestamp-is-earlier",
            ],
            "the second segment must append after retained segment-zero ranks, not reorder by timestamps"
        );
        assert_eq!(
            conversation
                .messages
                .iter()
                .map(|message| message.idx)
                .collect::<Vec<_>>(),
            vec![0, 1, 2]
        );
        Ok(())
    }

    #[test]
    fn enrichment_missing_source_fails_instead_of_certifying_incomplete_history() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut conversation = conversation_at(&dir.path().join("rollout-missing.jsonl"));
        let error = augment_modern_codex_messages(&mut conversation, None).unwrap_err();
        assert_eq!(
            error.downcast_ref::<io::Error>().map(io::Error::kind),
            Some(io::ErrorKind::NotFound)
        );
        assert!(conversation.messages.is_empty());
        Ok(())
    }

    #[test]
    fn enrichment_invalid_utf8_is_not_successful_eof() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut conversation = conversation_at(&dir.path().join("rollout-utf8.jsonl"));
        let mut reader = io::Cursor::new(b"\xff\n");
        let error = augment_modern_codex_reader(&mut conversation, None, &mut reader).unwrap_err();
        assert_eq!(
            error.downcast_ref::<io::Error>().map(io::Error::kind),
            Some(io::ErrorKind::InvalidData)
        );
        Ok(())
    }

    #[test]
    fn enrichment_propagates_read_failure_after_valid_records() -> Result<()> {
        struct FailingRead(io::Cursor<Vec<u8>>);
        impl Read for FailingRead {
            fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
                if self.0.position() == self.0.get_ref().len() as u64 {
                    Err(io::Error::other("injected source read failure"))
                } else {
                    self.0.read(bytes)
                }
            }
        }
        let dir = tempfile::tempdir()?;
        let raw = custom_call("patch-1", "read_failure_prefix");
        let mut conversation = conversation_at(&dir.path().join("rollout-fault.jsonl"));
        let mut reader = BufReader::new(FailingRead(io::Cursor::new(
            format!("{raw}\n").into_bytes(),
        )));
        let error = augment_modern_codex_reader(&mut conversation, None, &mut reader).unwrap_err();
        assert!(
            error
                .chain()
                .any(|cause| cause.to_string().contains("injected source read failure"))
        );
        assert_eq!(
            conversation.messages.len(),
            1,
            "test actually consumed a prefix before the fault"
        );
        Ok(())
    }

    #[test]
    fn enrichment_accepts_bom_malformed_historical_lines_and_complete_eof_record() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("rollout-bom.jsonl");
        let first = custom_call("patch-1", "first_patch");
        let second = custom_call("patch-2", "last_patch_without_newline");
        let bytes = format!("\u{feff}{first}\nnot-json\n\n{second}");
        std::fs::write(&path, &bytes)?;
        let mut conversation = conversation_at(&path);
        augment_modern_codex_messages(&mut conversation, None)?;
        assert_eq!(conversation.messages.len(), 2);
        assert!(conversation.messages[0].content.contains("first_patch"));
        assert!(
            conversation.messages[1]
                .content
                .contains("last_patch_without_newline")
        );
        assert_eq!(std::fs::read_to_string(&path)?, bytes);
        Ok(())
    }

    #[test]
    fn incomplete_last_record_fails_then_retry_reads_the_completed_append() -> Result<()> {
        use std::io::Write;
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("rollout-active.jsonl");
        let first = custom_call("patch-1", "complete_prefix");
        let second = custom_call("patch-2", "completed_tail").to_string();
        let split = second.len() - 1;
        std::fs::write(&path, format!("{first}\n{}", &second[..split]))?;
        let mut partial = conversation_at(&path);
        let error = augment_modern_codex_messages(&mut partial, None).unwrap_err();
        assert_eq!(
            error.downcast_ref::<io::Error>().map(io::Error::kind),
            Some(io::ErrorKind::UnexpectedEof)
        );
        let mut writer = std::fs::OpenOptions::new().append(true).open(&path)?;
        writer.write_all(&second.as_bytes()[split..])?;
        writer.flush()?;
        let before_retry = std::fs::read(&path)?;
        let mut retry = conversation_at(&path);
        augment_modern_codex_messages(&mut retry, None)?;
        assert_eq!(retry.messages.len(), 2);
        assert!(retry.messages[1].content.contains("completed_tail"));
        assert_eq!(std::fs::read(&path)?, before_retry);
        Ok(())
    }

    #[test]
    fn enrichment_detects_appends_without_chasing_the_growing_file() -> Result<()> {
        use std::io::Write;
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("rollout-growing.jsonl");
        let raw = custom_call("patch-1", "opened_prefix");
        std::fs::write(&path, format!("{raw}\n"))?;
        let ticks = AtomicUsize::new(0);
        let append = || {
            if ticks.fetch_add(1, Ordering::Relaxed) == 0 {
                let mut file = std::fs::OpenOptions::new()
                    .append(true)
                    .open(&path)
                    .unwrap();
                writeln!(file, "{}", custom_call("patch-2", "later_append")).unwrap();
            }
        };
        let mut conversation = conversation_at(&path);
        let error = augment_modern_codex_messages(&mut conversation, Some(&append)).unwrap_err();
        assert!(error.to_string().contains("changed while reading"));
        assert_eq!(
            conversation.messages.len(),
            1,
            "read only the opened prefix"
        );
        let mut retry = conversation_at(&path);
        augment_modern_codex_messages(&mut retry, None)?;
        assert_eq!(retry.messages.len(), 2);
        Ok(())
    }

    #[test]
    fn oversized_enrichment_source_fails_before_parsing_or_allocating_its_body() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("rollout-oversized.jsonl");
        let file = File::create(&path)?;
        file.set_len(MAX_AUGMENT_ROLLOUT_BYTES + 1)?;
        let ticks = AtomicUsize::new(0);
        let tick = || {
            ticks.fetch_add(1, Ordering::Relaxed);
        };
        let mut conversation = conversation_at(&path);
        let error = augment_modern_codex_messages(&mut conversation, Some(&tick)).unwrap_err();
        let message = error.to_string();
        assert!(message.contains("admitted read budget"), "{message}");
        assert!(
            message.contains(&format!("({} bytes)", MAX_AUGMENT_ROLLOUT_BYTES + 1)),
            "{message}"
        );
        assert_eq!(ticks.load(Ordering::Relaxed), 0);
        assert!(conversation.messages.is_empty());
        assert_eq!(
            std::fs::metadata(&path)?.len(),
            MAX_AUGMENT_ROLLOUT_BYTES + 1
        );
        Ok(())
    }

    #[test]
    fn every_connector_route_withholds_an_unfinished_source_then_retries() -> Result<()> {
        use super::super::ScanRoot;
        use franken_agent_detection::connectors::{SourceCompletion, SourceScanHooks};
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("rollout-incomplete.jsonl");
        let first = custom_call("patch-1", "canonical_prefix");
        let second = custom_call("patch-2", "retried_tail").to_string();
        std::fs::write(&path, format!("{first}\n{}", &second[..second.len() - 1]))?;
        let ctx = ScanContext::with_roots(
            dir.path().join("cass-data"),
            vec![ScanRoot::local(path.clone())],
            None,
        );
        let connector = CodexConnector::new();
        assert!(
            connector.scan(&ctx).is_err(),
            "batch scan must not return a partial success"
        );
        let mut emitted = Vec::new();
        assert!(
            connector
                .scan_with_callback(&ctx, &mut |conversation| {
                    emitted.push(conversation);
                    Ok(())
                })
                .is_err()
        );
        assert!(emitted.is_empty());
        let mut completions = 0;
        {
            let mut complete = |_: &SourceCompletion| {
                completions += 1;
                Ok(())
            };
            let mut hooks = SourceScanHooks {
                should_scan_source: None,
                on_source_complete: Some(&mut complete),
            };
            assert!(
                connector
                    .scan_with_source_boundaries(&ctx, &mut hooks, &mut |conversation| {
                        emitted.push(conversation);
                        Ok(())
                    })
                    .is_err()
            );
        }
        assert!(emitted.is_empty());
        assert_eq!(
            completions, 0,
            "failed enrichment must not certify source completion"
        );
        std::fs::write(&path, format!("{first}\n{second}\n"))?;
        let before = std::fs::read(&path)?;
        {
            let mut complete = |_: &SourceCompletion| {
                completions += 1;
                Ok(())
            };
            let mut hooks = SourceScanHooks {
                should_scan_source: None,
                on_source_complete: Some(&mut complete),
            };
            connector.scan_with_source_boundaries(&ctx, &mut hooks, &mut |conversation| {
                emitted.push(conversation);
                Ok(())
            })?;
        }
        assert_eq!(emitted.len(), 1);
        assert_eq!(completions, 1);
        assert_eq!(emitted[0].messages.len(), 2);
        assert!(emitted[0].messages[1].content.contains("retried_tail"));
        assert_eq!(std::fs::read(&path)?, before);
        Ok(())
    }
}
