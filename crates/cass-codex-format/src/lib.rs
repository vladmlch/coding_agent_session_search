//! Pure parser for the modern Codex rollout message format (`response_item` and `event_msg`).
//!
//! This crate intentionally avoids depending on `franken-agent-detection`, `cass-connectors`,
//! or `frankensearch` so lightweight consumers (such as `cass-search`'s pack planner) can parse
//! modern Codex JSONL records without pulling in connector registries or scan runtimes.
//!
//! The returned [`ModernCodexMessage`] and [`CodexInvocation`] structs mirror the field layout
//! and serde attributes of `franken_agent_detection::NormalizedMessage` (without `snippets`,
//! which this parser always leaves empty) and `franken_agent_detection::NormalizedInvocation`.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Maximum number of characters preserved verbatim from a tool output payload.
pub const MAX_INDEXED_TOOL_OUTPUT_CHARS: usize = 128 * 1024;

/// Parsed modern Codex message mirroring `franken_agent_detection::NormalizedMessage`.
///
/// `cass-connectors` can convert this into `NormalizedMessage` directly with `snippets: Vec::new()`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ModernCodexMessage {
    pub idx: i64,
    pub role: String,
    pub author: Option<String>,
    pub created_at: Option<i64>,
    pub content: String,
    pub extra: Value,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub invocations: Vec<CodexInvocation>,
}

/// Single tool or skill invocation mirroring `franken_agent_detection::NormalizedInvocation`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CodexInvocation {
    pub kind: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub call_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub arguments: Option<Value>,
}

/// Parse a raw modern Codex rollout JSON record into a [`ModernCodexMessage`].
///
/// Handles `response_item` (`message`, omitted type, `function_call`, `custom_tool_call`,
/// `function_call_output`) and `event_msg` (`agent_message`, `tool_result`).
#[must_use]
pub fn modern_codex_message(raw: &Value) -> Option<ModernCodexMessage> {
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
) -> Option<ModernCodexMessage> {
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
                payload
                    .get("content")
                    .map_or_else(Vec::new, extract_invocations_from_content_blocks),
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
                vec![CodexInvocation {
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
) -> Option<ModernCodexMessage> {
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
    invocations: Vec<CodexInvocation>,
) -> ModernCodexMessage {
    ModernCodexMessage {
        idx: 0,
        role,
        author,
        created_at,
        content,
        extra,
        invocations,
    }
}

fn non_empty_message(
    role: String,
    author: Option<String>,
    created_at: Option<i64>,
    content: String,
    raw: &Value,
) -> Option<ModernCodexMessage> {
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

pub fn truncate_tool_output(output: &str) -> String {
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
        return output.to_string();
    }
    truncated.push_str(&format!(
        "\n[truncated {omitted} additional chars from tool output]"
    ));
    truncated
}

// Verbatim extraction of `franken_agent_detection::connectors::utils::extract_invocations_from_content_blocks`.
fn extract_invocations_from_content_blocks(val: &Value) -> Vec<CodexInvocation> {
    let Some(arr) = val.as_array() else {
        return Vec::new();
    };

    let mut invocations = Vec::new();
    for item in arr {
        let item_type = item.get("type").and_then(|v| v.as_str());
        if item_type != Some("tool_use") {
            continue;
        }

        let Some(raw_name) = item.get("name").and_then(|v| v.as_str()) else {
            continue;
        };
        let call_id = item
            .get("id")
            .and_then(|v| v.as_str())
            .map(std::string::ToString::to_string);
        let input = item.get("input");

        invocations.push(CodexInvocation {
            kind: "tool".to_string(),
            name: raw_name.to_string(),
            raw_name: None,
            call_id,
            arguments: input.cloned(),
        });
    }

    invocations
}

// Verbatim extraction of `franken_agent_detection::connectors::utils::parse_timestamp`.
/// Returns milliseconds since Unix epoch, or `None` if unparseable.
fn parse_timestamp(val: &Value) -> Option<i64> {
    if let Some(ts) = val.as_i64() {
        let ts = if (0..100_000_000_000).contains(&ts) {
            ts.saturating_mul(1000)
        } else if (100_000_000_000_000..=100_000_000_000_000_000).contains(&ts) {
            // Microsecond epoch: 1e14–1e17 µs spans 1973–5138.
            ts / 1000
        } else {
            ts
        };
        return Some(ts);
    }
    if val.is_number()
        && let Some(f) = val.as_f64()
        && f.is_finite()
        && f > 0.0
    {
        #[allow(clippy::cast_possible_truncation)]
        let ts = if f < 100_000_000_000.0 {
            (f * 1000.0).round() as i64
        } else if (100_000_000_000_000.0..=100_000_000_000_000_000.0).contains(&f) {
            (f / 1000.0).round() as i64
        } else {
            f.round() as i64
        };
        return Some(ts);
    }
    if let Some(s) = val.as_str() {
        if let Ok(num) = s.parse::<i64>() {
            let ts = if (0..100_000_000_000).contains(&num) {
                num.saturating_mul(1000)
            } else if (100_000_000_000_000..=100_000_000_000_000_000).contains(&num) {
                num / 1000
            } else {
                num
            };
            return Some(ts);
        }
        if let Ok(num) = s.parse::<f64>() {
            if !num.is_finite() {
                return None;
            }
            #[allow(clippy::cast_possible_truncation)]
            let ts = if (0.0..100_000_000_000.0).contains(&num) {
                (num * 1000.0).round() as i64
            } else if (100_000_000_000_000.0..=100_000_000_000_000_000.0).contains(&num) {
                (num / 1000.0).round() as i64
            } else {
                num.round() as i64
            };
            return Some(ts);
        }
        if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(s) {
            return Some(dt.timestamp_millis());
        }
        if let Ok(dt) = chrono::NaiveDateTime::parse_from_str(s, "%Y-%m-%dT%H:%M:%S%.fZ") {
            return Some(dt.and_utc().timestamp_millis());
        }
        if let Ok(dt) = chrono::NaiveDateTime::parse_from_str(s, "%Y-%m-%dT%H:%M:%SZ") {
            return Some(dt.and_utc().timestamp_millis());
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn response(payload: Value) -> Value {
        json!({
            "type": "response_item",
            "timestamp": "2026-09-01T12:00:00Z",
            "payload": payload,
        })
    }

    fn custom_call(call_id: &str, input: &str) -> Value {
        response(json!({
            "type": "custom_tool_call",
            "name": "apply_patch",
            "call_id": call_id,
            "input": input,
        }))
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
        for input in [Value::Null, json!(123), json!({"cmd": "x"})] {
            let raw = response(json!({
                "type": "custom_tool_call",
                "name": "apply_patch",
                "call_id": "patch-1",
                "input": input,
                "arguments": "wrong field",
            }));
            assert!(modern_codex_message(&raw).is_none());
        }
        let function = response(json!({
            "type": "function_call",
            "name": "exec_command",
            "call_id": "shell-1",
            "arguments": "{\"cmd\":\"git status\"}",
        }));
        let parsed = modern_codex_message(&function).expect("function call");
        assert_eq!(
            parsed.invocations[0].arguments,
            Some(json!({"cmd": "git status"}))
        );
        assert_eq!(
            parsed.content,
            "[Tool: exec_command]\n{\"cmd\":\"git status\"}"
        );
    }

    #[test]
    fn response_item_message_flattens_content_and_extracts_invocations() {
        let raw = response(json!({
            "type": "message",
            "content": [
                { "type": "input_text", "text": "  hello  " },
                { "type": "tool_use", "id": "t-1", "name": "Read", "input": { "path": "src/lib.rs" } },
                "  world  "
            ],
        }));
        let parsed = modern_codex_message(&raw).expect("message");
        assert_eq!(parsed.role, "agent");
        assert_eq!(
            parsed.content,
            "hello\n[Tool: Read - src/lib.rs]\nworld"
        );
        assert_eq!(parsed.invocations.len(), 1);
        assert_eq!(parsed.invocations[0].kind, "tool");
        assert_eq!(parsed.invocations[0].name, "Read");
        assert_eq!(parsed.invocations[0].call_id.as_deref(), Some("t-1"));
        assert!(parsed.created_at.is_some());
    }

    #[test]
    fn response_item_function_call_output_and_event_messages() {
        let output_raw = response(json!({
            "type": "function_call_output",
            "call_id": "c-1",
            "output": "  ok  ",
        }));
        let output = modern_codex_message(&output_raw).expect("function_call_output");
        assert_eq!(output.role, "tool");
        assert_eq!(output.content, "[Tool output: c-1]\nok");

        let agent_raw = json!({
            "type": "event_msg",
            "payload": { "type": "agent_message", "text": "  done  " },
        });
        let agent = modern_codex_message(&agent_raw).expect("agent_message");
        assert_eq!(agent.role, "assistant");
        assert_eq!(agent.content, "done");

        let empty_agent = json!({
            "type": "event_msg",
            "payload": { "type": "agent_message", "message": "   " },
        });
        assert!(modern_codex_message(&empty_agent).is_none());

        let tool_res_raw = json!({
            "type": "event_msg",
            "payload": { "type": "tool_result", "id": "r-1", "result": "" },
        });
        let tool_res = modern_codex_message(&tool_res_raw).expect("tool_result");
        assert_eq!(tool_res.role, "tool");
        assert_eq!(tool_res.content, "[Tool output: r-1]");
    }

    #[test]
    fn unknown_entries_return_none() {
        assert!(modern_codex_message(&json!({"type": "session_meta", "payload": {}})).is_none());
        assert!(modern_codex_message(&json!({"type": "response_item"})).is_none());
        assert!(modern_codex_message(&response(json!({"type": "reasoning"}))).is_none());
    }

    #[test]
    fn parse_timestamp_handles_common_encodings() {
        assert_eq!(parse_timestamp(&json!(1_700_000_000_i64)), Some(1_700_000_000_000));
        assert_eq!(parse_timestamp(&json!(1_700_000_000_000_i64)), Some(1_700_000_000_000));
        assert_eq!(
            parse_timestamp(&json!(1_700_000_000_000_000_i64)),
            Some(1_700_000_000_000)
        );
        assert_eq!(parse_timestamp(&json!("2023-11-14T22:13:20Z")), Some(1_700_000_000_000));
        assert_eq!(parse_timestamp(&json!("not-a-timestamp")), None);
    }

    #[test]
    #[test]
    fn truncate_tool_output_boundary_and_unicode_cases() {
        // Below boundary
        let below = "x".repeat(MAX_INDEXED_TOOL_OUTPUT_CHARS - 1);
        assert_eq!(truncate_tool_output(&below), below);

        // Exact boundary (must NOT append "[truncated 0 additional chars...]")
        let exact = "x".repeat(MAX_INDEXED_TOOL_OUTPUT_CHARS);
        let exact_out = truncate_tool_output(&exact);
        assert_eq!(exact_out, exact);
        assert!(!exact_out.contains("[truncated 0 additional chars"));

        // Above boundary by 1 char
        let above = "x".repeat(MAX_INDEXED_TOOL_OUTPUT_CHARS + 1);
        let above_out = truncate_tool_output(&above);
        assert!(above_out.ends_with("\n[truncated 1 additional chars from tool output]"));

        // Multibyte Unicode: exact boundary (3-byte CJK + 4-byte emoji chars)
        let exact_uni = "\u{1F980}".repeat(MAX_INDEXED_TOOL_OUTPUT_CHARS);
        assert_eq!(truncate_tool_output(&exact_uni), exact_uni);

        // Multibyte Unicode: above boundary by 3 chars (never splits UTF-8 codepoint)
        let above_uni = "\u{4E2D}".repeat(MAX_INDEXED_TOOL_OUTPUT_CHARS + 3);
        let above_uni_out = truncate_tool_output(&above_uni);
        assert!(above_uni_out.starts_with(&"\u{4E2D}".repeat(MAX_INDEXED_TOOL_OUTPUT_CHARS)));
        assert!(above_uni_out.ends_with("\n[truncated 3 additional chars from tool output]"));
    }

    fn truncate_tool_output_respects_char_limit() {
        let exact = "a".repeat(MAX_INDEXED_TOOL_OUTPUT_CHARS);
        assert_eq!(truncate_tool_output(&exact), exact);

        let over = "a".repeat(MAX_INDEXED_TOOL_OUTPUT_CHARS + 5);
        let truncated = truncate_tool_output(&over);
        assert!(truncated.ends_with("\n[truncated 5 additional chars from tool output]"));
    }
}
