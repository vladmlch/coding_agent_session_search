//! Export functionality for search results.
//!
//! Provides conversion of search results to various output formats:
//! - Markdown - formatted with headers, code blocks, and metadata
//! - JSON - structured data for programmatic use
//! - Plain Text - simple, copy-paste friendly format

use anyhow::{Context, Result, bail};
use chrono::{DateTime, Utc};
use serde_json::{Map, Value};
use std::borrow::Cow;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use cass_model::SearchHit;

#[doc(hidden)]
pub mod indexed;
pub mod message_parse;
#[doc(hidden)]
pub mod projection;

/// Append a SQLite sidecar suffix to the whole path spelling (`db` +
/// `-wal` is `db-wal`, not an extension replacement).
fn sqlite_sidecar_path(path: &Path, suffix: &str) -> PathBuf {
    let mut spelling = path.as_os_str().to_os_string();
    spelling.push(suffix);
    PathBuf::from(spelling)
}

/// Resolve a path's existing parent and reattach its final component. This
/// canonicalizes `..` and symlinked directories even when the output file
/// itself does not exist yet, without following a final-output symlink away
/// from the entry `File::create` would open.
fn resolve_path_through_parent(path: &Path, label: &str) -> Result<PathBuf> {
    let file_name = path
        .file_name()
        .ok_or_else(|| anyhow::anyhow!("{label} has no file name: {}", path.display()))?;
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let resolved_parent = std::fs::canonicalize(parent)
        .with_context(|| format!("Failed to resolve {label} directory {}", parent.display()))?;
    Ok(resolved_parent.join(file_name))
}

/// Prove an export output path cannot truncate an input before
/// `File::create` follows symlinks and truncates it.
///
/// The checks are deliberately dual: canonical-path comparison catches a
/// missing SQLite sidecar spelled exactly as `archive.db-wal`, while
/// `FileIdentity` catches hardlinks and symlinks to existing protected
/// files whose canonical spellings differ. Both the database path as the
/// caller spelled it (SQLite derives sidecar names from that spelling) and
/// its canonical target are protected, together with `-wal`, `-shm` and
/// `-journal` companions and the source session path used as the export
/// identity key.
#[doc(hidden)]
pub fn ensure_export_output_does_not_alias_inputs(
    output_path: &Path,
    db_path: &Path,
    source_path: &Path,
) -> Result<()> {
    let resolved_output = resolve_path_through_parent(output_path, "export output path")?;
    let output_canonical = match std::fs::canonicalize(&resolved_output) {
        Ok(path) => path,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => resolved_output.clone(),
        Err(error) => {
            return Err(error).with_context(|| {
                format!(
                    "Failed to resolve export output path {}",
                    resolved_output.display()
                )
            });
        }
    };

    let resolved_db_input = resolve_path_through_parent(db_path, "archive database path")?;
    let db_canonical = std::fs::canonicalize(db_path).with_context(|| {
        format!(
            "Failed to resolve archive database path {}",
            db_path.display()
        )
    })?;

    let mut protected = vec![
        (resolved_db_input.clone(), "archive database".to_string()),
        (db_canonical.clone(), "archive database".to_string()),
    ];
    for db_spelling in [&resolved_db_input, &db_canonical] {
        for (suffix, label) in [
            ("-wal", "archive database WAL sidecar"),
            ("-shm", "archive database SHM sidecar"),
            ("-journal", "archive database rollback journal"),
        ] {
            protected.push((sqlite_sidecar_path(db_spelling, suffix), label.to_string()));
        }
    }
    if let Ok(source_canonical) = std::fs::canonicalize(source_path) {
        protected.push((source_canonical, "source session file".to_string()));
    }
    protected.sort();
    protected.dedup();

    for (protected_path, label) in &protected {
        if resolved_output == *protected_path || output_canonical == *protected_path {
            bail!(
                "export output {} aliases the {label} {}",
                output_path.display(),
                protected_path.display()
            );
        }
    }

    let output_identity =
        match cass_storage::franken_sync::FileIdentity::from_path(&resolved_output) {
            Ok(identity) => identity,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => {
                return Err(error).with_context(|| {
                    format!(
                        "Failed to inspect export output identity {}",
                        resolved_output.display()
                    )
                });
            }
        };
    let Some(output_identity) = output_identity else {
        return Ok(());
    };
    for (protected_path, label) in &protected {
        let protected_identity =
            match cass_storage::franken_sync::FileIdentity::from_path(protected_path) {
                Ok(identity) => identity,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
                Err(error) => {
                    return Err(error).with_context(|| {
                        format!(
                            "Failed to inspect {label} identity {}",
                            protected_path.display()
                        )
                    });
                }
            };
        if protected_identity == Some(output_identity) {
            bail!(
                "export output {} refers to the same filesystem object as the {label} {}",
                output_path.display(),
                protected_path.display()
            );
        }
    }
    Ok(())
}

/// Sharing policy applied before raw or archived conversation data is rendered.
/// Export policy is independent of index-time settings: an archive built with
/// redaction disabled must still be safe to share by default.
#[doc(hidden)]
pub struct ExportPrivacy {
    include_secrets: bool,
    redaction_applied: bool,
}

impl ExportPrivacy {
    #[doc(hidden)]
    pub fn new(include_secrets: bool) -> Self {
        Self {
            include_secrets,
            redaction_applied: false,
        }
    }

    #[doc(hidden)]
    pub fn redact_messages(&mut self, messages: &mut [Value]) {
        if self.include_secrets {
            return;
        }
        for message in messages {
            let redacted = cass_model::resource_plan::redact_secrets::redact_json(message);
            self.redaction_applied |= redacted != *message;
            *message = redacted;
        }
    }

    #[doc(hidden)]
    pub fn redact_optional_text(&mut self, text: &mut Option<String>) {
        if let Some(text) = text {
            self.redact_text(text);
        }
    }

    pub(crate) fn redact_text(&mut self, text: &mut String) {
        if !self.include_secrets {
            if text.contains(':') || text.contains('=') {
                let redacted = cass_model::resource_plan::redact_secrets::redact_content(text);
                if redacted != *text {
                    *text = redacted;
                    self.redaction_applied = true;
                }
            } else if let Cow::Owned(redacted) =
                cass_model::resource_plan::redact_secrets::redact_text(text)
                && redacted != *text
            {
                *text = redacted;
                self.redaction_applied = true;
            }
        }
    }

    #[doc(hidden)]
    pub fn metadata(&self) -> Value {
        serde_json::json!({
            "policy": if self.include_secrets { "include-secrets" } else { "redact-secrets" },
            "redaction_applied": self.redaction_applied,
            "sensitive_output": self.include_secrets,
        })
    }

    #[doc(hidden)]
    pub fn announce(&self) {
        eprintln!("note: export privacy: {}", self.metadata());
    }
}

#[doc(hidden)]
pub use cass_model::resource_plan::text_filters::is_skill_injection;

/// Supported export formats
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ExportFormat {
    /// Markdown format with headers, code blocks, and rich formatting
    #[default]
    Markdown,
    /// JSON format for programmatic consumption
    Json,
    /// Plain text format for simple copy-paste
    PlainText,
}

impl ExportFormat {
    fn metadata(self) -> (&'static str, &'static str, Self) {
        match self {
            Self::Markdown => ("Markdown", "md", Self::Json),
            Self::Json => ("JSON", "json", Self::PlainText),
            Self::PlainText => ("Plain Text", "txt", Self::Markdown),
        }
    }

    /// Get the display name for this format
    pub fn name(self) -> &'static str {
        self.metadata().0
    }

    /// Get the file extension for this format
    pub fn extension(self) -> &'static str {
        self.metadata().1
    }

    /// Cycle to the next export format
    pub fn next(self) -> Self {
        self.metadata().2
    }

    /// List all available formats
    pub fn all() -> &'static [Self] {
        &[Self::Markdown, Self::Json, Self::PlainText]
    }
}

/// Options for export customization
#[derive(Debug, Clone)]
pub struct ExportOptions {
    /// Include full content (not just snippets)
    pub include_content: bool,
    /// Include score in output
    pub include_score: bool,
    /// Include source path
    pub include_path: bool,
    /// Maximum snippet length (0 = unlimited)
    pub max_snippet_len: usize,
    /// Query string (for header/metadata)
    pub query: Option<String>,
}

impl Default for ExportOptions {
    fn default() -> Self {
        Self {
            include_content: false,
            include_score: true,
            include_path: true,
            max_snippet_len: 500,
            query: None,
        }
    }
}

/// Export search results to the specified format
pub fn export_results(hits: &[SearchHit], format: ExportFormat, options: &ExportOptions) -> String {
    match format {
        ExportFormat::Markdown => export_markdown(hits, options),
        ExportFormat::Json => export_json(hits, options),
        ExportFormat::PlainText => export_plain_text(hits, options),
    }
}

/// Escape special Markdown characters to prevent formatting issues or injection.
fn escape_markdown(text: &str) -> String {
    text.replace('\\', "\\\\")
        .replace('|', "\\|")
        .replace('*', "\\*")
        .replace('_', "\\_")
        .replace('[', "\\[")
        .replace(']', "\\]")
        .replace('<', "\\<")
        .replace('>', "\\>")
        .replace('`', "\\`")
        .replace('\n', " ") // Replace newlines with space to prevent breaking tables
        .replace('\r', "") // Remove carriage returns
}

/// Determine the appropriate code block delimiter (e.g., ``` or ````) based on content.
fn get_code_block_delimiter(content: &str) -> String {
    let mut max_backticks = 0;
    let mut current = 0;
    for c in content.chars() {
        if c == '`' {
            current += 1;
        } else {
            max_backticks = max_backticks.max(current);
            current = 0;
        }
    }
    max_backticks = max_backticks.max(current);

    let needed = (max_backticks + 1).max(3);
    "`".repeat(needed)
}

fn get_code_span_delimiter(content: &str) -> String {
    let mut max_backticks = 0;
    let mut current = 0;
    for c in content.chars() {
        if c == '`' {
            current += 1;
        } else {
            max_backticks = max_backticks.max(current);
            current = 0;
        }
    }
    max_backticks = max_backticks.max(current);

    "`".repeat(max_backticks + 1)
}

fn markdown_code_span(content: &str) -> String {
    let delim = get_code_span_delimiter(content);
    if content.starts_with('`') || content.ends_with('`') {
        format!("{delim} {content} {delim}")
    } else {
        format!("{delim}{content}{delim}")
    }
}

/// Export to Markdown format
fn export_markdown(hits: &[SearchHit], options: &ExportOptions) -> String {
    let mut output = String::new();

    // Header
    output.push_str("# Search Results\n\n");

    if let Some(query) = &options.query {
        output.push_str(&format!("**Query:** {}\n\n", markdown_code_span(query)));
    }

    output.push_str(&format!(
        "**Results:** {} | **Exported:** {}\n\n",
        hits.len(),
        Utc::now().format("%Y-%m-%d %H:%M:%S UTC")
    ));

    output.push_str("---\n\n");

    // Results
    for (i, hit) in hits.iter().enumerate() {
        let safe_title = escape_markdown(&hit.title);
        let _ = write!(output, "## {}. {}\n\n", i + 1, safe_title);

        // Metadata table
        output.push_str("| Field | Value |\n");
        output.push_str("|-------|-------|\n");
        let _ = writeln!(output, "| Agent | {} |", escape_markdown(&hit.agent));
        let _ = writeln!(
            output,
            "| Workspace | {} |",
            escape_markdown(&hit.workspace)
        );

        if options.include_score {
            let _ = writeln!(output, "| Score | {:.2} |", hit.score);
        }

        if let Some(ts) = hit.created_at
            && let Some(dt) = DateTime::from_timestamp_millis(ts)
        {
            let _ = writeln!(output, "| Date | {} |", dt.format("%Y-%m-%d %H:%M"));
        }

        if options.include_path {
            let source_path_chars = hit.source_path.chars().count();
            let path_display: Cow<'_, str> = if source_path_chars > 60 {
                let skip = source_path_chars - 57;
                Cow::Owned(format!(
                    "...{}",
                    hit.source_path.chars().skip(skip).collect::<String>()
                ))
            } else {
                Cow::Borrowed(hit.source_path.as_str())
            };
            let _ = writeln!(
                output,
                "| Source | {} |",
                escape_markdown(path_display.as_ref())
            );

            if let Some(line) = hit.line_number {
                let _ = writeln!(output, "| Line | {line} |");
            }
        }

        output.push('\n');

        // Snippet
        output.push_str("### Snippet\n\n");
        let snippet = truncate_text(&hit.snippet, options.max_snippet_len);
        let delim = get_code_block_delimiter(&snippet);
        let _ = writeln!(output, "{delim}");
        output.push_str(&snippet);
        if !snippet.ends_with('\n') {
            output.push('\n');
        }
        let _ = write!(output, "{delim}\n\n");

        // Full content (optional)
        if options.include_content && !hit.content.is_empty() {
            output.push_str("<details>\n<summary>Full Content</summary>\n\n");
            let content_delim = get_code_block_delimiter(&hit.content);
            let _ = writeln!(output, "{content_delim}");
            output.push_str(&hit.content);
            if !hit.content.ends_with('\n') {
                output.push('\n');
            }
            let _ = write!(output, "{content_delim}\n\n");
            output.push_str("</details>\n\n");
        }

        output.push_str("---\n\n");
    }

    output
}

/// Export to JSON format
fn export_json(hits: &[SearchHit], options: &ExportOptions) -> String {
    let exported_at = Utc::now().to_rfc3339();
    let export_data = export_json_value(hits, options, &exported_at);

    serde_json::to_string_pretty(&export_data).unwrap_or_else(|_| "{}".to_string())
}

fn export_json_value(
    hits: &[SearchHit],
    options: &ExportOptions,
    exported_at: &str,
) -> serde_json::Value {
    serde_json::json!({
        "query": options.query,
        "count": hits.len(),
        "exported_at": exported_at,
        "hits": hits
            .iter()
            .map(|hit| export_hit_json(hit, options))
            .collect::<Vec<_>>()
    })
}

fn export_hit_json(hit: &SearchHit, options: &ExportOptions) -> serde_json::Value {
    let mut obj = export_hit_base_json(hit, options);

    if options.include_score {
        let score = if hit.score.is_finite() {
            hit.score
        } else {
            0.0
        };
        obj.insert("score".to_string(), serde_json::json!(score));
    }

    if options.include_path {
        obj.insert(
            "source_path".to_string(),
            serde_json::json!(hit.source_path),
        );
        if let Some(line) = hit.line_number {
            obj.insert("line_number".to_string(), serde_json::json!(line));
        }
    }

    if let Some(ts) = hit.created_at {
        obj.insert("created_at".to_string(), serde_json::json!(ts));
        if let Some(dt) = DateTime::from_timestamp_millis(ts) {
            obj.insert(
                "created_at_formatted".to_string(),
                serde_json::json!(dt.to_rfc3339()),
            );
        }
    }

    if options.include_content && !hit.content.is_empty() {
        obj.insert("content".to_string(), serde_json::json!(hit.content));
    }

    Value::Object(obj)
}

fn export_hit_base_json(hit: &SearchHit, options: &ExportOptions) -> Map<String, Value> {
    Map::from_iter([
        ("title".to_string(), serde_json::json!(hit.title)),
        ("agent".to_string(), serde_json::json!(hit.agent)),
        ("workspace".to_string(), serde_json::json!(hit.workspace)),
        (
            "snippet".to_string(),
            serde_json::json!(truncate_text(&hit.snippet, options.max_snippet_len)),
        ),
    ])
}

/// Export to plain text format
fn export_plain_text(hits: &[SearchHit], options: &ExportOptions) -> String {
    let mut output = String::new();

    // Header
    output.push_str("SEARCH RESULTS\n");
    output.push_str(&"=".repeat(60));
    output.push('\n');

    if let Some(query) = &options.query {
        output.push_str(&format!("Query: {query}\n"));
    }

    output.push_str(&format!(
        "Results: {} | Exported: {}\n",
        hits.len(),
        Utc::now().format("%Y-%m-%d %H:%M:%S UTC")
    ));

    output.push_str(&"=".repeat(60));
    output.push_str("\n\n");

    // Results
    for (i, hit) in hits.iter().enumerate() {
        let _ = writeln!(output, "[{}] {}", i + 1, hit.title);
        output.push_str(&"-".repeat(60));
        output.push('\n');

        let _ = writeln!(output, "Agent: {}", hit.agent);
        let _ = writeln!(output, "Workspace: {}", hit.workspace);

        if options.include_score {
            let _ = writeln!(output, "Score: {:.2}", hit.score);
        }

        if let Some(ts) = hit.created_at
            && let Some(dt) = DateTime::from_timestamp_millis(ts)
        {
            let _ = writeln!(output, "Date: {}", dt.format("%Y-%m-%d %H:%M"));
        }

        if options.include_path {
            let _ = writeln!(output, "Source: {}", hit.source_path);
            if let Some(line) = hit.line_number {
                let _ = writeln!(output, "Line: {line}");
            }
        }

        output.push('\n');
        output.push_str("Snippet:\n");
        let snippet = truncate_text(&hit.snippet, options.max_snippet_len);
        for line in snippet.lines() {
            let _ = writeln!(output, "  {line}");
        }

        if options.include_content && !hit.content.is_empty() {
            output.push_str("\nFull Content:\n");
            for line in hit.content.lines() {
                let _ = writeln!(output, "  {line}");
            }
        }

        output.push('\n');
    }

    output
}

/// Truncate text to max length (in characters), adding ellipsis if needed.
///
/// When max_len <= 3, truncates without ellipsis to avoid exceeding max_len.
fn truncate_text(text: &str, max_len: usize) -> String {
    if max_len == 0 {
        return text.to_string();
    }

    let mut chars = text.chars();
    let mut preview: String = chars.by_ref().take(max_len).collect();

    if chars.next().is_none() {
        return preview;
    }

    // For very small max_len (≤3), truncate without ellipsis to avoid exceeding limit
    if max_len <= 3 {
        return preview;
    }

    let take = max_len.saturating_sub(3);
    preview.truncate(preview.chars().take(take).map(|c| c.len_utf8()).sum());
    preview.push_str("...");
    preview
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn export_privacy_redacts_nested_credentials_and_preserves_message_identity() {
        let original = serde_json::json!({
            "role": "assistant",
            "message_index": 7,
            "content": "Keep café 界 and password=synthetic-secret-84 visible only with consent",
            "tool": {"name": "Read", "input": {"passphrase": "short", "path": "src/lib.rs"}},
            "metadata": {"authorization": "short", "answer": 42}
        });
        let mut messages = [original.clone()];
        let mut title = Some("Title password=synthetic-title-84".to_string());
        let mut privacy = ExportPrivacy::new(false);
        privacy.redact_messages(&mut messages);
        privacy.redact_optional_text(&mut title);

        assert_eq!(messages[0]["message_index"], 7);
        assert_eq!(messages[0]["role"], "assistant");
        assert_eq!(messages[0]["tool"]["name"], "Read");
        assert_eq!(messages[0]["tool"]["input"]["path"], "src/lib.rs");
        assert_eq!(messages[0]["tool"]["input"]["passphrase"], "[REDACTED]");
        assert_eq!(messages[0]["metadata"]["authorization"], "[REDACTED]");
        assert_eq!(messages[0]["metadata"]["answer"], 42);
        assert_eq!(
            messages[0]["content"],
            "Keep café 界 and [REDACTED] visible only with consent"
        );
        assert_eq!(title.as_deref(), Some("Title [REDACTED]"));
        assert_eq!(privacy.metadata()["redaction_applied"], true);
        assert_eq!(privacy.metadata()["sensitive_output"], false);
        assert_eq!(original["tool"]["input"]["passphrase"], "short");
    }

    #[test]
    fn export_privacy_preserves_benign_text_and_marks_explicit_raw_output() {
        let benign = serde_json::json!({"content": "Discuss password rotation; café 界", "idx": 3});
        let mut messages = [benign.clone()];
        let mut privacy = ExportPrivacy::new(false);
        privacy.redact_messages(&mut messages);
        assert_eq!(messages[0], benign);
        assert_eq!(privacy.metadata()["redaction_applied"], false);

        let raw = serde_json::json!({"content": "password=synthetic-explicit-84"});
        let mut messages = [raw.clone()];
        let mut title = Some("password=synthetic-title-84".to_string());
        let mut privacy = ExportPrivacy::new(true);
        privacy.redact_messages(&mut messages);
        privacy.redact_optional_text(&mut title);
        assert_eq!(messages[0], raw);
        assert_eq!(title.as_deref(), Some("password=synthetic-title-84"));
        assert_eq!(privacy.metadata()["policy"], "include-secrets");
        assert_eq!(privacy.metadata()["sensitive_output"], true);
        assert_eq!(privacy.metadata()["redaction_applied"], false);
    }

    #[test]
    fn skill_injection_policy_preserves_ordinary_discussion() {
        for marker in [
            "Base directory for this skill:",
            "<system-reminder>",
            "The following skills are available for use with the Skill tool:",
            "skillInjection: metadata matchedSkills",
            "<!-- skillInjection:",
        ] {
            assert!(is_skill_injection(&format!(
                "{}\n{marker}",
                "界".repeat(200)
            )));
        }
        for ordinary in [
            "",
            "Implement a new skill and test it.",
            "matchedSkills is the parser field name.",
            "skillInjection: is a label without matched entries.",
            "The skill tool should preserve ordinary discussion.",
        ] {
            assert!(!is_skill_injection(ordinary), "{ordinary}");
        }
    }

    fn sample_hit() -> SearchHit {
        SearchHit {
            title: "Test Result".to_string(),
            snippet: "This is a test snippet".to_string(),
            content: "Full content here".to_string(),
            content_hash: cass_model::stable_content_hash("Full content here"),
            conversation_id: None,
            score: 8.5,
            source_path: "/path/to/file.jsonl".to_string(),
            agent: "claude_code".to_string(),
            workspace: "/projects/test".to_string(),
            workspace_original: None,
            created_at: Some(1700000000000),
            line_number: Some(42),
            match_type: cass_model::MatchType::Exact,
            source_id: "local".to_string(),
            origin_kind: "local".to_string(),
            origin_host: None,
        }
    }

    fn assert_json_field(value: &serde_json::Value, key: &str, expected: serde_json::Value) {
        assert_eq!(
            value.get(key),
            Some(&expected),
            "unexpected JSON field `{key}` in {value}"
        );
    }

    #[test]
    fn test_export_format_cycle() {
        let format = ExportFormat::Markdown;
        assert_eq!(format.next(), ExportFormat::Json);
        assert_eq!(format.next().next(), ExportFormat::PlainText);
        assert_eq!(format.next().next().next(), ExportFormat::Markdown);
    }

    #[test]
    fn test_export_format_extension() {
        assert_eq!(ExportFormat::Markdown.extension(), "md");
        assert_eq!(ExportFormat::Json.extension(), "json");
        assert_eq!(ExportFormat::PlainText.extension(), "txt");
    }

    #[test]
    fn test_truncate_text() {
        assert_eq!(truncate_text("short", 100), "short");
        assert_eq!(truncate_text("this is long text", 10), "this is...");
        assert_eq!(truncate_text("any", 0), "any");

        // Edge case: very small max_len should not exceed limit
        assert_eq!(truncate_text("hello", 3), "hel"); // No ellipsis for max_len <= 3
        assert_eq!(truncate_text("hello", 2), "he");
        assert_eq!(truncate_text("hello", 1), "h");
        assert_eq!(truncate_text("hello", 4), "h..."); // max_len > 3 gets ellipsis
    }

    #[test]
    fn test_export_markdown() {
        let hits = vec![sample_hit()];
        let options = ExportOptions::default();
        let output = export_markdown(&hits, &options);

        assert!(output.contains("# Search Results"));
        assert!(output.contains("Test Result"));
        // underscores are escaped in markdown
        assert!(output.contains("claude\\_code"));
        assert!(output.contains("```"));
    }

    #[test]
    fn test_export_markdown_preserves_backticks_in_query() {
        let options = ExportOptions {
            query: Some("literal `foo` search".to_string()),
            ..ExportOptions::default()
        };
        let output = export_markdown(&[], &options);

        assert!(output.contains("**Query:** ``literal `foo` search``"));
        assert!(
            !output.contains("literal foo search"),
            "query backticks must not be stripped from Markdown export: {output}"
        );
    }

    #[test]
    fn test_export_json() {
        let hits = vec![sample_hit()];
        let options = ExportOptions::default();
        let output = export_json(&hits, &options);

        assert!(output.contains("\"count\": 1"));
        assert!(output.contains("\"agent\": \"claude_code\""));
    }

    #[test]
    fn test_export_json_value_shape() {
        let hits = vec![sample_hit()];
        let options = ExportOptions {
            query: Some("authentication error".to_string()),
            ..ExportOptions::default()
        };

        let projected = export_json_value(&hits, &options, "2026-04-26T17:26:00Z");

        assert_eq!(
            projected,
            serde_json::json!({
                "query": "authentication error",
                "count": 1,
                "exported_at": "2026-04-26T17:26:00Z",
                "hits": [{
                    "title": "Test Result",
                    "agent": "claude_code",
                    "workspace": "/projects/test",
                    "snippet": "This is a test snippet",
                    "score": 8.5,
                    "source_path": "/path/to/file.jsonl",
                    "line_number": 42,
                    "created_at": 1700000000000i64,
                    "created_at_formatted": "2023-11-14T22:13:20+00:00"
                }]
            })
        );
    }

    #[test]
    fn test_export_hit_json_shape() {
        let mut hit = sample_hit();
        hit.score = f32::NAN;
        let options = ExportOptions {
            include_content: true,
            include_score: true,
            include_path: true,
            max_snippet_len: 10,
            query: Some("ignored by hit projection".to_string()),
        };

        let projected = export_hit_json(&hit, &options);

        for (key, expected) in [
            ("title", serde_json::json!("Test Result")),
            ("agent", serde_json::json!("claude_code")),
            ("workspace", serde_json::json!("/projects/test")),
            ("snippet", serde_json::json!("This is...")),
            ("score", serde_json::json!(0.0)),
            ("source_path", serde_json::json!("/path/to/file.jsonl")),
            ("line_number", serde_json::json!(42)),
            ("created_at", serde_json::json!(1700000000000i64)),
            (
                "created_at_formatted",
                serde_json::json!("2023-11-14T22:13:20+00:00"),
            ),
            ("content", serde_json::json!("Full content here")),
        ] {
            assert_json_field(&projected, key, expected);
        }
        assert_eq!(projected.as_object().expect("object").len(), 10);
    }

    #[test]
    fn test_export_plain_text() {
        let hits = vec![sample_hit()];
        let options = ExportOptions::default();
        let output = export_plain_text(&hits, &options);

        assert!(output.contains("SEARCH RESULTS"));
        assert!(output.contains("[1] Test Result"));
        assert!(output.contains("Agent: claude_code"));
    }

    #[test]
    fn test_export_markdown_escapes_special_chars() {
        let mut hit = sample_hit();
        hit.title = "[Link](javascript:alert(1))".to_string();
        hit.agent = "agent|pipe".to_string();
        hit.content = "Contains ``` backticks".to_string();

        let options = ExportOptions {
            include_content: true,
            ..ExportOptions::default()
        };
        let output = export_markdown(&[hit], &options);

        assert!(output.contains("\\[Link\\](javascript:alert(1))"));
        assert!(output.contains("agent\\|pipe"));
        // Should use 4 backticks because content has 3
        assert!(output.contains("````\nContains ``` backticks"));
    }
}

#[cfg(test)]
mod n93_export_tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn n93_ensure_export_output_allows_nonexistent_output_and_rejects_symlink_alias() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("agent_search.db");
        let src_path = dir.path().join("session.jsonl");
        std::fs::write(&db_path, b"db").unwrap();
        std::fs::write(&src_path, b"{}").unwrap();

        // Non-existent output path must be allowed (kills NotFound == -> != on lines 68 & 119)
        let fresh_out = dir.path().join("out.md");
        ensure_export_output_does_not_alias_inputs(&fresh_out, &db_path, &src_path)
            .expect("non-existent output path must be accepted");

        // Symlink to db_path: resolved_output != db_canonical, output_canonical == db_canonical
        let sym_out = dir.path().join("sym_to_db.md");
        symlink(&db_path, &sym_out).unwrap();
        assert!(
            ensure_export_output_does_not_alias_inputs(&sym_out, &db_path, &src_path).is_err(),
            "symlink aliasing db_path must be rejected"
        );
    }

    #[test]
    fn n93_export_markdown_exact_60_char_path_not_truncated_and_json_omits_content_when_disabled() {
        let path_60 = "a".repeat(60);
        let hit = SearchHit {
            title: "t".into(),
            snippet: "snip".into(),
            content: "full body content".into(),
            content_hash: 0,
            conversation_id: None,
            score: 1.0,
            source_path: path_60.clone(),
            agent: "codex".into(),
            workspace: "/tmp".into(),
            workspace_original: None,
            created_at: None,
            line_number: None,
            match_type: cass_model::MatchType::Exact,
            source_id: "local".into(),
            origin_kind: "local".into(),
            origin_host: None,
        };

        let mut opts = ExportOptions::default();
        opts.include_path = true;
        opts.include_content = false;

        let md = export_results(&[hit.clone()], ExportFormat::Markdown, &opts);
        assert!(md.contains(&path_60), "exact 60-char path must not be truncated");
        assert!(!md.contains("...aaa"), "exact 60-char path must not have ellipsis");

        let json_str = export_results(&[hit], ExportFormat::Json, &opts);
        assert!(!json_str.contains("full body content"), "content must be omitted when include_content=false");
    }
}

#[cfg(test)]
mod n96_markdown_oracles {
    use super::markdown_code_span;

    #[test]
    fn n96_cass_036_code_span_pads_each_single_backtick_boundary() {
        assert_eq!(markdown_code_span("`left"), "`` `left ``");
        assert_eq!(markdown_code_span("right`"), "`` right` ``");
        assert_eq!(markdown_code_span("inner`tick"), "``inner`tick``");
    }
}
