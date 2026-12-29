//! Provider-specific session-fact extractors plugged into the ingest pass.
//!
//! Each provider module consumes the normalized packet's `extra_json`
//! evidence (raw source records the connector preserved verbatim) and emits
//! a [`ProviderExtraction`]. New providers land by adding a module and one
//! dispatch arm below. Qoder uses the pinned connector's Claude-compatible
//! records; providers without a connector remain unavailable.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};

use serde_json::Value;

use crate::model::conversation_packet::ConversationPacket;

use super::facts::{CoverageEntry, FACTS_EXTRACTOR_VERSION, FactPublication, ToolCallFact};

mod antigravity;
mod claude;
mod codex;
mod copilot;
mod cursor;
mod devin;
mod gemini;
mod opencode;
mod pi_agent;

/// Codex census-proven names whose outputs render the exit-status trailer
/// `Process exited with code N`, shared with the search-regions codex arm
/// so the facts verdicts and the region rows stay identical.
pub(crate) use codex::RENDERED_EXIT_NAMES;
/// Copilot archived-response-part classification, shared with the
/// search-regions copilot arm so the completeness claims and the indexed
/// surface stay identical.
pub(crate) use copilot::scan_copilot_parts;
/// Gemini tool-result text + status verdict derivation, shared with the
/// search-regions gemini arm so the facts and region lanes stay identical.
pub(crate) use gemini::{gemini_call_result_text, gemini_status_verdict};

pub(crate) mod classification;

/// Bound on decoded text/JSON payloads, matching the oracle's MAX_FACT_TEXT.
const MAX_FACT_TEXT: usize = 1_000_000;

/// Coverage fields every provider reports on (oracle `CORE_FIELDS`).
const CORE_FIELDS: &[&str] = &[
    "chat",
    "tools",
    "thinking",
    "tool_exit",
    "tool_error",
    "block_inventory",
    "text_inventory",
    "files",
    "mcp",
];

fn severity(state: &str) -> u8 {
    match state {
        "complete" => 0,
        "partial" => 1,
        "unavailable" => 2,
        "pending" => 3,
        _ => 4,
    }
}

fn canonical_state(state: &str) -> Cow<'static, str> {
    match state {
        "complete" => Cow::Borrowed("complete"),
        "partial" => Cow::Borrowed("partial"),
        "unavailable" => Cow::Borrowed("unavailable"),
        "pending" => Cow::Borrowed("pending"),
        other => Cow::Owned(other.to_owned()),
    }
}

/// Accumulates per-scope coverage marks; only raises severity.
pub(crate) struct CoverageBuilder {
    states: BTreeMap<String, (Cow<'static, str>, BTreeSet<String>)>,
    /// Scopes with at least one recorded piece of evidence; an `unavailable`
    /// field that still produced data degrades to `partial`, mirroring the
    /// oracle's `finish()`.
    known: BTreeSet<String>,
}

impl CoverageBuilder {
    pub fn new() -> Self {
        Self {
            states: CORE_FIELDS
                .iter()
                .map(|field| {
                    (
                        field.to_string(),
                        (Cow::Borrowed("complete"), BTreeSet::new()),
                    )
                })
                .collect(),
            known: BTreeSet::new(),
        }
    }

    /// Every field reports `unavailable` with the same reason (stub
    /// extractors, empty unverified sources).
    pub fn all_unavailable(&mut self, reason: &str) {
        for field in CORE_FIELDS {
            self.mark(&[field], reason, "unavailable");
        }
    }

    pub fn mark(&mut self, fields: &[&str], reason: &str, state: &str) {
        for field in fields {
            let entry = self
                .states
                .entry((*field).to_string())
                .or_insert_with(|| (Cow::Borrowed("complete"), BTreeSet::new()));
            if severity(state) > severity(&entry.0) {
                entry.0 = canonical_state(state);
            }
            entry.1.insert(reason.to_string());
        }
    }

    /// The whole event's evidence was unusable: every core field is unknown.
    pub fn unknown(&mut self, reason: &str) {
        self.mark(CORE_FIELDS, reason, "unavailable");
    }

    /// The record itself was compacted by normalization (`{"cass":{…}}`
    /// envelope): evidence is partial, not absent.
    pub fn mark_compacted(&mut self, reason: &str) {
        self.mark(CORE_FIELDS, reason, "partial");
    }

    pub fn evidence(&mut self, scope: &str) {
        self.known.insert(scope.to_string());
    }

    /// `true` when `reason` was already recorded on any scope — used by
    /// extractors that must not downgrade an explicit conflict.
    #[allow(dead_code)]
    pub fn has_reason(&self, reason: &str) -> bool {
        self.states
            .values()
            .any(|(_, reasons)| reasons.contains(reason))
    }

    /// Fold marks into the persisted manifest, adding the fixed entries the
    /// oracle always reports (overlay-bound scopes, relation, metrics).
    fn finish(
        mut self,
        tools: &[ToolCallFact],
        file_facts: usize,
        relation: (Option<bool>, Option<&str>),
    ) -> Vec<CoverageEntry> {
        // Overlay-bound scopes are never produced by the extractor itself.
        for field in ["title", "artifacts", "subagents"] {
            let entry = self
                .states
                .entry(field.to_string())
                .or_insert_with(|| (Cow::Borrowed("unavailable"), BTreeSet::new()));
            entry.0 = Cow::Borrowed("unavailable");
            entry.1.insert("overlay_not_supplied".to_string());
        }
        let (is_subagent, parent_external_id) = relation;
        let relation_known = parent_external_id.is_some() || is_subagent == Some(false);
        let relation_state = if relation_known {
            "complete"
        } else if is_subagent == Some(true) {
            "partial"
        } else {
            "unavailable"
        };
        self.states.insert(
            "parent_relation".to_string(),
            (
                Cow::Borrowed(relation_state),
                if relation_known {
                    BTreeSet::new()
                } else {
                    BTreeSet::from(["relationship_not_supplied".to_string()])
                },
            ),
        );
        self.states.insert(
            "is_subagent".to_string(),
            (
                Cow::Borrowed(if is_subagent.is_some() {
                    "complete"
                } else {
                    "unavailable"
                }),
                if is_subagent.is_some() {
                    BTreeSet::new()
                } else {
                    BTreeSet::from(["relationship_not_supplied".to_string()])
                },
            ),
        );
        // Turn/category metrics are derived, but the full native metric set
        // (TTFE, one-shot rate, retries) is not ported yet.
        self.states.insert(
            "metrics".to_string(),
            (
                Cow::Borrowed("partial"),
                BTreeSet::from(["native_metrics_partial".to_string()]),
            ),
        );

        let mut coverage = Vec::with_capacity(self.states.len());
        for (field, (mut state, reasons)) in self.states {
            let known = match field.as_str() {
                "tool_exit" => tools.iter().any(|tool| tool.exit_code.is_some()),
                "tool_error" => tools.iter().any(|tool| tool.is_error.is_some()),
                "files" => file_facts > 0,
                _ => self.known.contains(&field),
            };
            if state == "unavailable" && known {
                state = Cow::Borrowed("partial");
            }
            coverage.push(CoverageEntry {
                field,
                state: state.into_owned(),
                reasons: reasons.into_iter().collect(),
            });
        }
        coverage
    }
}

/// One normalized packet message as a fact event; `key` binds to the
/// canonical message identity (`m<id>`) or falls back to `idx`.
pub(crate) struct Event<'a> {
    pub key: String,
    pub idx: i64,
    pub role: &'a str,
    pub content: &'a str,
    pub extra: &'a Value,
    pub message_id: Option<i64>,
    /// Recorded message timestamp (ms) — the TTFE turn/edit clock input.
    pub created_at: Option<i64>,
}

pub(crate) fn events(packet: &ConversationPacket) -> Vec<Event<'_>> {
    packet
        .payload
        .messages
        .iter()
        .map(|message| Event {
            key: message
                .message_id
                .map(|id| format!("m{id}"))
                .unwrap_or_else(|| format!("i{}", message.idx)),
            idx: message.idx,
            role: &message.role,
            content: &message.content,
            extra: &message.extra_json,
            message_id: message.message_id,
            created_at: message.created_at,
        })
        .collect()
}

/// Canonical JSON (sorted keys, no whitespace) for dedup signatures and
/// segment digests — identical bytes for semantically identical records.
pub(crate) fn json_text(value: &Value) -> String {
    let mut out = String::new();
    write_json_text(&mut out, value);
    out
}

fn write_json_text(out: &mut String, value: &Value) {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(flag) => out.push_str(if *flag { "true" } else { "false" }),
        Value::Number(number) => out.push_str(&number.to_string()),
        Value::String(text) => {
            out.push_str(&serde_json::to_string(text).unwrap_or_else(|_| "null".to_string()));
        }
        Value::Array(items) => {
            out.push('[');
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                write_json_text(out, item);
            }
            out.push(']');
        }
        Value::Object(map) => {
            out.push('{');
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            for (index, key) in keys.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                out.push_str(&serde_json::to_string(key).unwrap_or_else(|_| "null".to_string()));
                out.push(':');
                write_json_text(out, &map[*key]);
            }
            out.push('}');
        }
    }
}

/// A non-empty string identifier, or None (never a coerced value).
pub(crate) fn text_id(value: Option<&Value>) -> Option<String> {
    value
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
        .map(str::to_string)
}

/// The codex-rendered process-exit trailer: `Process exited with code N`.
/// The LAST match in the text is the verdict — a command may legitimately
/// echo the same line in its own stdout before codex appends the real
/// trailer (corpus probe: 20 of 9,785 trailer-bearing `exec_command`
/// outputs carry more than one match; the last is always the trailer).
/// The code must end at a non-code boundary, so `…code 12abc` never
/// parses as 12, and a non-numeric tail never parses at all.
pub(crate) fn rendered_exit_code(text: &str) -> Option<i64> {
    const MARKER: &str = "Process exited with code ";
    let mut code = None;
    let mut from = 0_usize;
    while let Some(found) = text[from..].find(MARKER) {
        let start = from + found + MARKER.len();
        let bytes = &text.as_bytes()[start..];
        let mut end = 0_usize;
        if end < bytes.len() && bytes[end] == b'-' {
            end += 1;
        }
        let digits_start = end;
        while end < bytes.len() && bytes[end].is_ascii_digit() {
            end += 1;
        }
        let boundary = end == bytes.len()
            || !(bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_' || bytes[end] == b'.');
        if end > digits_start && boundary {
            // The marker and the digit run are ASCII, so the slice is a
            // char boundary; an overflowing run just does not parse.
            if let Ok(parsed) = text[start + digits_start..start + end].parse::<i64>() {
                code = Some(parsed);
            }
        }
        from = start;
    }
    code
}

/// Explicit recorded status: an integer exit code can establish an error;
/// a generic error flag never invents `exit=1` (oracle `explicit_status`).
pub(crate) fn explicit_status(payload: &Value) -> (Option<i64>, Option<bool>) {
    let exit_code = payload
        .get("exit_code")
        .or_else(|| payload.get("exitCode"))
        .and_then(Value::as_i64);
    let mut is_error = payload
        .get("is_error")
        .or_else(|| payload.get("isError"))
        .and_then(Value::as_bool);
    if let Some(code) = exit_code {
        is_error = Some(code != 0 || is_error == Some(true));
    }
    (exit_code, is_error)
}

/// Read explicit textual content, retaining an unknown-part signal
/// (oracle `recorded_text`): `(text, complete)`.
pub(crate) fn recorded_text(value: &Value) -> (Option<String>, bool) {
    match value {
        Value::String(text) => (Some(text.clone()), true),
        Value::Array(parts) => {
            let mut texts = Vec::new();
            let mut complete = true;
            for part in parts {
                if let Some(text) = part.as_str() {
                    texts.push(text.to_string());
                } else if part.is_object() {
                    let kind = part.get("type").and_then(Value::as_str);
                    if matches!(
                        kind,
                        Some("text" | "input_text" | "output_text" | "summary_text")
                    ) && let Some(text) = part.get("text").and_then(Value::as_str)
                    {
                        texts.push(text.to_string());
                        continue;
                    }
                    // `image_url` is the codex tool-output image part
                    // (`{"type":"image_url","image_url":{…}}`, OpenAI
                    // shape): an image carries no text, so it is known
                    // non-text — never a "not recorded" claim.
                    if !matches!(kind, Some("image" | "input_image" | "image_url")) {
                        complete = false;
                    }
                } else {
                    complete = false;
                }
            }
            (Some(texts.join("\n")), complete)
        }
        _ => (None, false),
    }
}

/// Parse a bounded JSON string once; malformed or oversized strings stay
/// literal evidence `(None, false)` (oracle `_decode`).
pub(crate) fn decode_json_str(text: &str) -> Option<Value> {
    if text.len() > MAX_FACT_TEXT {
        return None;
    }
    serde_json::from_str(text).ok()
}

/// `true` when normalization replaced the raw record with the
/// `{"cass": {…}}` skeleton (large-session extra compaction).
pub(crate) fn is_compacted_extra(value: &Value) -> bool {
    value
        .as_object()
        .is_some_and(|map| map.len() == 1 && map.contains_key("cass"))
}

/// A recorded call before correlation.
pub(crate) struct RecordedCall {
    pub event_idx: i64,
    pub message_id: Option<i64>,
    pub call_id: String,
    pub raw_call_id: String,
    pub name: String,
    pub arguments: Option<Value>,
}

/// A recorded result before correlation.
pub(crate) struct RecordedResult {
    #[allow(dead_code)] // Source anchor retained for the Task-8 links table.
    pub event_idx: i64,
    pub call_id: String,
    pub text: Option<String>,
    pub exit_code: Option<i64>,
    pub is_error: Option<bool>,
}

/// Target path evidence from call arguments (oracle `_path`).
fn argument_path(arguments: Option<&Value>) -> Option<String> {
    let arguments = arguments?.as_object()?;
    for field in ["file_path", "path", "TargetFile", "file", "filename"] {
        if let Some(value) = arguments.get(field).and_then(Value::as_str)
            && !value.is_empty()
        {
            return Some(value.to_string());
        }
    }
    None
}

/// Strict recorded call/result correlation shared by providers (oracle
/// `ToolCollector`): same-ID calls with distinct signatures are ambiguous
/// and never merged; results without calls are orphans.
pub(crate) struct ToolCollector {
    pub calls: BTreeMap<String, Vec<RecordedCall>>,
    pub results: BTreeMap<String, Vec<RecordedResult>>,
    /// Scopes an unpaired call marks `tool_result_missing` partial. The
    /// default is text-bearing loss (the result record is missing from
    /// storage); claude_code narrows it to `tools` only.
    result_missing_scopes: &'static [&'static str],
    /// Call ids whose missing result record is PROVEN interrupted at the
    /// source (the rollout ends mid-call, or a later user message cuts the
    /// pending turn): the output text never existed in any local record, so
    /// `finish()` marks them `tool_output_interrupted` (source-absent,
    /// allowlisted) instead of the not-read `tool_result_missing`.
    interrupted: BTreeSet<String>,
    /// Call ids this extractor SYNTHESIZED because the source record named
    /// a tool but carried no call id (antigravity's name-only invocations —
    /// corpus-proven: all 10,103 archived calls are name-only, zero output
    /// records carry any id, and zero ids anywhere match the `agy-anon:`
    /// prefix). A synthesized id is a stable local pairing key, never a
    /// source identity: `raw_call_id` stays empty, and `finish()` skips the
    /// pairing/verdict marks for it — the identity partial already names
    /// the verdict gap on the exit/error scopes.
    synthesized: BTreeSet<String>,
    /// Call ids whose exit status is PROVEN absent at the source (codex
    /// only — `providers/codex.rs` proves it per NAME from the corpus
    /// census, never from a parse failure or unknown shape): `finish()`
    /// swaps the not-read `tool_exit_not_recorded`/`tool_error_not_recorded`
    /// verdicts for the allowlisted `codex_tool_status_absent_at_source`
    /// for these ids, and only when the recorded verdict really is missing
    /// (self-correcting per record).
    exit_absent_at_source: BTreeSet<String>,
    /// Codex only: tool names whose outputs systematically RENDER the
    /// process exit status as the trailer text
    /// `Process exited with code N` (`providers/codex.rs` census-proven
    /// `RENDERED_EXIT_NAMES`). `finish()` parses the last rendered trailer
    /// of a paired result into `exit_code`/`is_error` when the payload
    /// carried no explicit status fields — the rendered line IS a status
    /// record at the source. An output of these names WITHOUT the trailer
    /// keeps the not-read verdict.
    rendered_exit_names: &'static [&'static str],
}

impl ToolCollector {
    pub fn new() -> Self {
        Self {
            calls: BTreeMap::new(),
            results: BTreeMap::new(),
            result_missing_scopes: &["tools", "text_inventory"],
            interrupted: BTreeSet::new(),
            synthesized: BTreeSet::new(),
            exit_absent_at_source: BTreeSet::new(),
            rendered_exit_names: &[],
        }
    }

    /// Codex only: record that an unpaired call's result text is absent at
    /// the SOURCE (`providers/codex.rs` proves it — never a parse failure or
    /// unknown shape), which is what makes the gap source-absent rather
    /// than a not-read gap.
    pub fn note_interrupted(&mut self, call_id: &str) {
        self.interrupted.insert(call_id.to_string());
    }

    /// Antigravity only: mint the next synthetic id for a name-only
    /// invocation on `event_idx` — `agy-anon:{event_idx}:{n}` with the
    /// smallest `n` whose id is not already held (synthesized, call or
    /// result). Two name-only invocations on one event therefore never
    /// merge, and a source-issued id can never be displaced: synthesis
    /// runs only in the no-identity branch, and any real id that later
    /// collides with a synthesized string lands in the same candidates
    /// vector and degrades to an honest `conflicting_event`, never a
    /// silent pair.
    pub fn next_synthetic_call_id(&mut self, event_idx: i64) -> String {
        let candidate = (0u64..)
            .map(|n| format!("agy-anon:{event_idx}:{n}"))
            .find(|candidate| {
                !self.synthesized.contains(candidate)
                    && !self.calls.contains_key(candidate)
                    && !self.results.contains_key(candidate)
            })
            .expect("a name-only event holds finitely many ids");
        self.synthesized.insert(candidate.clone());
        candidate
    }

    /// Codex only: record that this call's exit status never existed at the
    /// source — `providers/codex.rs` proves it from the tool's record type
    /// (corpus census), never from a parse failure or unknown shape.
    pub fn note_exit_absent_at_source(&mut self, call_id: &str) {
        self.exit_absent_at_source.insert(call_id.to_string());
    }

    /// claude_code only: its connector drops `tool_result` content with no
    /// `text` part (ToolSearch `tool_reference` results, Read `image`
    /// results), so an unpaired call means the result carried no text —
    /// not that session text was lost. `tool_result_missing` then keeps
    /// `tools` partial but leaves the text inventory complete.
    pub fn unpaired_results_carry_no_text(mut self) -> Self {
        self.result_missing_scopes = &["tools"];
        self
    }

    /// Codex only: register the census-proven rendered-exit tool names
    /// (`providers/codex.rs::RENDERED_EXIT_NAMES`) whose outputs render
    /// `Process exited with code N` — `finish()` parses the last rendered
    /// trailer of a paired result into `exit_code`/`is_error` when the
    /// payload carried no explicit status fields.
    pub fn with_rendered_exit_names(mut self, names: &'static [&'static str]) -> Self {
        self.rendered_exit_names = names;
        self
    }

    pub fn call(&mut self, call: RecordedCall) {
        let signature = format!(
            "[{},{}]",
            json_text(&Value::String(call.name.clone())),
            json_text(&call.arguments.clone().unwrap_or(Value::Null))
        );
        let candidates = self.calls.entry(call.call_id.clone()).or_default();
        if !candidates.iter().any(|item| {
            format!(
                "[{},{}]",
                json_text(&Value::String(item.name.clone())),
                json_text(&item.arguments.clone().unwrap_or(Value::Null))
            ) == signature // ubs:ignore[rust.security.constant-time-compare] — non-secret tool-call correlation key
        }) {
            candidates.push(call);
        }
    }

    pub fn result(&mut self, result: RecordedResult) {
        let signature = json_text(&Value::Array(vec![
            result
                .text
                .clone()
                .map(Value::String)
                .unwrap_or(Value::Null),
            result.exit_code.map(Value::from).unwrap_or(Value::Null),
            result.is_error.map(Value::Bool).unwrap_or(Value::Null),
        ]));
        let candidates = self.results.entry(result.call_id.clone()).or_default();
        if !candidates.iter().any(|item| {
            json_text(&Value::Array(vec![
                item.text.clone().map(Value::String).unwrap_or(Value::Null),
                item.exit_code.map(Value::from).unwrap_or(Value::Null),
                item.is_error.map(Value::Bool).unwrap_or(Value::Null),
            ])) == signature // ubs:ignore[rust.security.constant-time-compare] — non-secret tool-call correlation key
        }) {
            candidates.push(result);
        }
    }

    fn ambiguous(&self, call_id: &str, coverage: &mut CoverageBuilder) {
        let _ = call_id;
        coverage.mark(
            &[
                "tools",
                "tool_exit",
                "tool_error",
                "files",
                "mcp",
                "block_inventory",
                "text_inventory",
            ],
            "conflicting_event",
            "unavailable",
        );
    }

    /// Correlate calls/results into verified links plus a file-fact count.
    pub fn finish(self, coverage: &mut CoverageBuilder) -> (Vec<ToolCallFact>, usize) {
        let mut tools = Vec::new();
        let mut file_facts = 0_usize;
        let keys: BTreeSet<&String> = self.calls.keys().chain(self.results.keys()).collect();
        for call_id in keys {
            let calls = self.calls.get(call_id).map(Vec::as_slice).unwrap_or(&[]);
            let results = self.results.get(call_id).map(Vec::as_slice).unwrap_or(&[]);
            if calls.len() > 1 {
                self.ambiguous(call_id, coverage);
                continue;
            }
            if calls.is_empty() {
                coverage.mark(
                    &["tools", "tool_exit", "tool_error"],
                    "orphan_tool_result",
                    "partial",
                );
                if results.len() > 1 {
                    self.ambiguous(call_id, coverage);
                }
                continue;
            }
            let call = &calls[0];
            let synthesized = self.synthesized.contains(call_id);
            if results.len() > 1 {
                self.ambiguous(call_id, coverage);
            }
            let result = if results.len() == 1 {
                Some(&results[0])
            } else {
                None
            };
            // A synthesized id has no source identity to pair against: the
            // source records antigravity outputs as nameless top-level
            // records (corpus-proven), so the absent result is not a
            // missing record, and the identity partial already names the
            // verdict gap. No pairing mark fires for it.
            if results.is_empty() && !synthesized {
                let reason = if self.interrupted.contains(call_id) {
                    "tool_output_interrupted"
                } else {
                    "tool_result_missing"
                };
                coverage.mark(self.result_missing_scopes, reason, "partial");
            }
            let mut exit_code = result.and_then(|r| r.exit_code);
            let mut is_error = result.and_then(|r| r.is_error);
            // Follow-up 1 (owner decision, 2026-11-11): a renderer tool's
            // output text IS a status record — the census-proven rendered
            // trailer (`Process exited with code N`, see
            // `providers/codex.rs::RENDERED_EXIT_NAMES`) parses exactly like
            // an explicit status field, so the exit/error verdicts exist
            // and neither the not-read mark nor the source-absent swap
            // fires. An output of a renderer name WITHOUT the trailer
            // keeps the not-read verdict and keeps blocking strict.
            if exit_code.is_none()
                && self.rendered_exit_names.contains(&call.name.as_str())
                && let Some(code) = result
                    .and_then(|r| r.text.as_deref())
                    .and_then(rendered_exit_code)
            {
                exit_code = Some(code);
                if is_error.is_none() {
                    is_error = Some(code != 0);
                }
            }
            // Same for the exit/error verdicts: a synthesized id's verdict
            // gap is already named by the identity partial on both scopes,
            // so the not-read verdicts would only duplicate it — and raise
            // the severity past what the source can justify.
            if exit_code.is_none() && !synthesized {
                if self.exit_absent_at_source.contains(call_id) {
                    // Codex only: this tool's record type is corpus-proven
                    // to never carry exit status, so the missing verdict is
                    // a source-absent gap, not a not-read one.
                    coverage.mark(
                        &["tool_exit"],
                        "codex_tool_status_absent_at_source",
                        "unavailable",
                    );
                } else {
                    coverage.mark(&["tool_exit"], "tool_exit_not_recorded", "unavailable");
                }
            }
            if is_error.is_none() && !synthesized {
                if self.exit_absent_at_source.contains(call_id) {
                    coverage.mark(
                        &["tool_error"],
                        "codex_tool_status_absent_at_source",
                        "unavailable",
                    );
                } else {
                    coverage.mark(&["tool_error"], "tool_error_not_recorded", "unavailable");
                }
            }
            let path = argument_path(call.arguments.as_ref());
            if path.is_some() {
                file_facts += 1;
            }
            coverage.evidence("tools");
            tools.push(ToolCallFact {
                call_id: call.call_id.clone(),
                raw_call_id: call.raw_call_id.clone(),
                name: call.name.clone(),
                has_result: result.is_some(),
                exit_code,
                is_error,
                file_path: path,
                source_idx: call.event_idx,
                source_message_id: call.message_id,
            });
        }
        (tools, file_facts)
    }
}

/// What a provider extractor produced; `facts::extract_session_facts` folds
/// it into the persisted [`FactPublication`].
pub(crate) struct ProviderExtraction {
    pub extractor: &'static str,
    pub coverage: CoverageBuilder,
    pub tools: Vec<ToolCallFact>,
    pub file_fact_count: Option<i64>,
    pub thinking_block_count: Option<i64>,
    /// `Some(n)` when boundary records were observed; `None` when the
    /// provider's normalization drops them (coverage records the reason).
    pub compaction_count: Option<i64>,
    pub model_set: Vec<String>,
    pub is_subagent: Option<bool>,
    pub parent_external_id: Option<String>,
    pub turn_count: Option<i64>,
    pub step_count: Option<i64>,
    pub first_prompt: Option<String>,
    pub task_category: Option<String>,
    /// `SessionMetricsCalculator` metric bundle (Task 10); `None` only for
    /// `extractor_unavailable` — a ran extractor always produces the bundle
    /// (individual fields stay `None` where the oracle leaves them
    /// unmeasured).
    pub quality: Option<classification::SessionQualityMetrics>,
}

impl ProviderExtraction {
    fn unavailable(provider: &str) -> Self {
        let mut coverage = CoverageBuilder::new();
        coverage.all_unavailable("extractor_unavailable");
        let _ = provider;
        Self {
            extractor: "extractor_unavailable",
            coverage,
            tools: Vec::new(),
            file_fact_count: None,
            thinking_block_count: None,
            compaction_count: None,
            model_set: Vec::new(),
            is_subagent: None,
            parent_external_id: None,
            turn_count: None,
            step_count: None,
            first_prompt: None,
            task_category: None,
            quality: None,
        }
    }

    pub fn into_publication(self, packet: &ConversationPacket, provider: &str) -> FactPublication {
        let coverage = self.coverage.finish(
            &self.tools,
            self.file_fact_count.unwrap_or(0).max(0) as usize,
            (self.is_subagent, self.parent_external_id.as_deref()),
        );
        let coverage_state = coverage
            .iter()
            .map(|entry| entry.state.as_str())
            .max_by_key(|state| severity(state))
            .unwrap_or("unknown")
            .to_string();
        let coverage_state = if self.extractor == "extractor_unavailable" {
            "unknown".to_string()
        } else {
            coverage_state
        };
        let tool_error_count = (!self.tools.is_empty()).then(|| {
            self.tools
                .iter()
                .filter(|t| t.is_error == Some(true))
                .count() as i64
        });
        let tool_calls_with_exit_status = (!self.tools.is_empty())
            .then(|| self.tools.iter().filter(|t| t.exit_code.is_some()).count() as i64);
        FactPublication {
            extractor: self.extractor.to_string(),
            extractor_version: FACTS_EXTRACTOR_VERSION,
            source_revision: 0, // stamped by extract_session_facts
            provider: provider.to_string(),
            source_id: packet.payload.provenance.source_id.clone(),
            coverage,
            coverage_state,
            is_subagent: self.is_subagent,
            parent_external_id: self.parent_external_id,
            task_category: self.task_category,
            turn_count: self.turn_count,
            step_count: self.step_count,
            thinking_block_count: self.thinking_block_count,
            artifact_count: None, // artifacts are overlay-bound, not extracted
            subagent_count: None, // child inventory is relation-bound (Task 8+)
            tool_error_count,
            tool_calls_with_exit_status,
            file_fact_count: if self.tools.is_empty() {
                None
            } else {
                self.file_fact_count
            },
            compaction_count: self.compaction_count,
            model_set: self.model_set,
            first_prompt: self.first_prompt,
            tools: self.tools,
            quality: self.quality,
            health: None, // canonical totals live outside the packet; see facts_for_canonical
        }
    }
}

/// Provider dispatch. `provider` is the canonical `agent_slug`.
///
/// `junie` stays `extractor_unavailable` without a canonical connector input.
/// The pinned Qoder connector already uses the Claude record parser, so its
/// retained records share the Claude facts extractor.
pub(crate) fn extract(packet: &ConversationPacket, provider: &str) -> ProviderExtraction {
    match provider.to_ascii_lowercase().as_str() {
        "claude_code" | "claude" | "qoder" => claude::extract(packet),
        "codex" => codex::extract(packet),
        "antigravity" => antigravity::extract(packet),
        "devin" => devin::extract(packet),
        "cursor" => cursor::extract(packet),
        "copilot" => copilot::extract(packet),
        "gemini" => gemini::extract(packet),
        "opencode" => opencode::extract(packet),
        "pi_agent" => pi_agent::extract(packet),
        other => ProviderExtraction::unavailable(other),
    }
}

// N93-A05-014-PROVIDERS-TESTS
#[cfg(test)]
mod n93_a05_014_tests {
    use super::*;

    fn find_state(entries: &[CoverageEntry], field: &str) -> String {
        let entry = entries
            .iter()
            .find(|e| e.field == field)
            .unwrap_or_else(|| panic!("missing coverage entry for field '{field}'"));
        entry.state.to_string()
    }

    #[test]
    fn n93_a05_014_coverage_relation_state_matrix() {
        let tools: Vec<ToolCallFact> = Vec::new();
        let cases = [
            ((Some(false), None), "complete", "complete"),
            ((Some(true), None), "partial", "complete"),
            ((Some(true), Some("parent-1")), "complete", "complete"),
            ((None, None), "unavailable", "unavailable"),
        ];

        for (relation, expected_parent, expected_is_subagent) in cases {
            let coverage = (CoverageBuilder::new()).finish(&tools, 0, relation);
            assert_eq!(
                find_state(&coverage, "parent_relation"),
                expected_parent,
                "parent_relation state mismatch for relation={relation:?}"
            );
            assert_eq!(
                find_state(&coverage, "is_subagent"),
                expected_is_subagent,
                "is_subagent state mismatch for relation={relation:?}"
            );
        }
    }

    #[test]
    fn n93_a05_014_coverage_overlay_fields_unavailable_and_metrics_partial() {
        let coverage = (CoverageBuilder::new()).finish(&[], 0, (Some(false), None));

        for field in ["title", "artifacts", "subagents"] {
            let entry = coverage
                .iter()
                .find(|e| e.field == field)
                .unwrap_or_else(|| panic!("missing overlay field '{field}'"));
            assert_eq!(
                entry.state, "unavailable",
                "overlay field '{field}' must be unavailable"
            );
            assert!(
                entry.reasons.iter().any(|r| r == "overlay_not_supplied"),
                "overlay field '{field}' must record overlay_not_supplied reason"
            );
        }

        let metrics = coverage
            .iter()
            .find(|e| e.field == "metrics")
            .expect("missing metrics coverage entry");
        assert_eq!(metrics.state, "partial", "metrics field must report partial state");
    }
}
