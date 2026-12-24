//! Shared search hit and match-type domain contracts (FAD-free).

use crate::model::origin_identity::LOCAL_SOURCE_ID;

/// Indicates how a search result matched the query.
/// Used for ranking: exact matches rank higher than wildcard matches.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MatchType {
    /// No wildcards - matched via exact term or edge n-gram prefix
    #[default]
    Exact,
    /// Matched via trailing wildcard (foo*)
    Prefix,
    /// Matched via leading wildcard (*foo) - uses regex
    Suffix,
    /// Matched via both wildcards (*foo*) - uses regex
    Substring,
    /// Matched via complex wildcard (e.g. f*o) - uses regex
    Wildcard,
    /// Matched via automatic wildcard fallback when exact search was sparse
    ImplicitWildcard,
}

impl MatchType {
    /// Returns a quality factor for ranking (1.0 = best, lower = less precise match)
    pub fn quality_factor(self) -> f32 {
        match self {
            MatchType::Exact => 1.0,
            MatchType::Prefix => 0.9,
            MatchType::Suffix => 0.8,
            MatchType::Substring => 0.7,
            MatchType::Wildcard => 0.65,
            MatchType::ImplicitWildcard => 0.6,
        }
    }
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct SearchHit {
    pub title: String,
    pub snippet: String,
    pub content: String,
    #[serde(skip_serializing)]
    pub content_hash: u64,
    /// Canonical conversation identity in the archive used by search.
    /// Keep this with source_id, source_path and line_number for exact follow-ups.
    /// Null means no canonical conversation identity is available; never invent one.
    pub conversation_id: Option<i64>,
    pub score: f32,
    pub source_path: String,
    pub agent: String,
    pub workspace: String,
    /// Original workspace path before rewriting (P6.2)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workspace_original: Option<String>,
    pub created_at: Option<i64>,
    /// Canonical message ordinal (`messages.idx + 1`), NOT a physical file line.
    /// Pass unchanged to view/expand --message-index, with source_id and conversation_id.
    pub line_number: Option<usize>,
    /// How this result matched the query (exact, prefix wildcard, etc.)
    #[serde(default)]
    pub match_type: MatchType,
    // Provenance fields (P3.3)
    /// Source identifier (e.g., "local", "work-laptop")
    #[serde(default = "default_source_id")]
    pub source_id: String,
    /// Origin kind ("local" or "remote"; legacy "ssh" normalizes to "remote")
    #[serde(default = "default_source_id")]
    pub origin_kind: String,
    /// Origin host label for remote sources
    #[serde(skip_serializing_if = "Option::is_none")]
    pub origin_host: Option<String>,
}

fn default_source_id() -> String {
    LOCAL_SOURCE_ID.to_string()
}

/// Whitespace-invariant content hash used for search-hit dedup.
///
/// Uses xxhash3-64 (via `xxhash-rust`) for ~4-10x throughput over the prior
/// hand-rolled FNV-1a byte loop on the 1-2 KB tool-output bodies that
/// dominate the corpus. The hash value is in-memory only (dedup keys), never
/// persisted, so switching algorithms requires no migration. The canonical
/// byte stream fed to the hasher is: each whitespace-separated token
/// followed by a single 0x20 space between tokens — identical tokenization
/// rules as the former FNV implementation, so dedup semantics are preserved.
pub fn stable_content_hash(content: &str) -> u64 {
    use xxhash_rust::xxh3::Xxh3;
    let mut hasher = Xxh3::new();
    let mut first = true;
    for token in content.split_whitespace() {
        if !first {
            hasher.update(b" ");
        }
        hasher.update(token.as_bytes());
        first = false;
    }
    hasher.digest()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn match_type_default_and_serde_snake_case() {
        assert_eq!(MatchType::default(), MatchType::Exact);
        assert_eq!(serde_json::to_value(MatchType::Exact).unwrap(), json!("exact"));
        assert_eq!(serde_json::to_value(MatchType::Prefix).unwrap(), json!("prefix"));
        assert_eq!(serde_json::to_value(MatchType::Suffix).unwrap(), json!("suffix"));
        assert_eq!(serde_json::to_value(MatchType::Substring).unwrap(), json!("substring"));
        assert_eq!(serde_json::to_value(MatchType::Wildcard).unwrap(), json!("wildcard"));
        assert_eq!(
            serde_json::to_value(MatchType::ImplicitWildcard).unwrap(),
            json!("implicit_wildcard")
        );
    }

    #[test]
    fn match_type_quality_factor_parity() {
        assert_eq!(MatchType::Exact.quality_factor(), 1.0);
        assert_eq!(MatchType::Prefix.quality_factor(), 0.9);
        assert_eq!(MatchType::Suffix.quality_factor(), 0.8);
        assert_eq!(MatchType::Substring.quality_factor(), 0.7);
        assert_eq!(MatchType::Wildcard.quality_factor(), 0.65);
        assert_eq!(MatchType::ImplicitWildcard.quality_factor(), 0.6);
    }

    #[test]
    fn search_hit_serde_skips_content_hash_and_none_optional_fields() {
        let hit = SearchHit {
            title: "t".to_string(),
            snippet: "s".to_string(),
            content: "c".to_string(),
            content_hash: 0xdead_beef,
            conversation_id: Some(42),
            score: 1.5,
            source_path: "/tmp/a.jsonl".to_string(),
            agent: "codex".to_string(),
            workspace: "/repo".to_string(),
            workspace_original: None,
            created_at: Some(1_700_000_000_000),
            line_number: Some(3),
            match_type: MatchType::ImplicitWildcard,
            source_id: "local".to_string(),
            origin_kind: "local".to_string(),
            origin_host: None,
        };
        let value = serde_json::to_value(&hit).unwrap();
        let obj = value.as_object().unwrap();

        assert!(!obj.contains_key("content_hash"));
        assert!(!obj.contains_key("workspace_original"));
        assert!(!obj.contains_key("origin_host"));

        let keys: Vec<&str> = obj.keys().map(String::as_str).collect();
        assert_eq!(
            keys,
            vec![
                "title",
                "snippet",
                "content",
                "conversation_id",
                "score",
                "source_path",
                "agent",
                "workspace",
                "created_at",
                "line_number",
                "match_type",
                "source_id",
                "origin_kind",
            ]
        );
        assert_eq!(obj["match_type"], json!("implicit_wildcard"));
        assert_eq!(obj["conversation_id"], json!(42));
        assert_eq!(obj["line_number"], json!(3));
    }

    #[test]
    fn search_hit_serde_includes_some_optional_fields_in_order() {
        let hit = SearchHit {
            title: "t".to_string(),
            snippet: "s".to_string(),
            content: "c".to_string(),
            content_hash: 0,
            conversation_id: None,
            score: 0.5,
            source_path: "/tmp/b.jsonl".to_string(),
            agent: "claude_code".to_string(),
            workspace: "/repo".to_string(),
            workspace_original: Some("/orig/repo".to_string()),
            created_at: None,
            line_number: None,
            match_type: MatchType::Exact,
            source_id: "laptop".to_string(),
            origin_kind: "remote".to_string(),
            origin_host: Some("laptop.local".to_string()),
        };
        let value = serde_json::to_value(&hit).unwrap();
        let obj = value.as_object().unwrap();

        let keys: Vec<&str> = obj.keys().map(String::as_str).collect();
        assert_eq!(
            keys,
            vec![
                "title",
                "snippet",
                "content",
                "conversation_id",
                "score",
                "source_path",
                "agent",
                "workspace",
                "workspace_original",
                "created_at",
                "line_number",
                "match_type",
                "source_id",
                "origin_kind",
                "origin_host",
            ]
        );
        assert!(obj["conversation_id"].is_null());
        assert_eq!(obj["workspace_original"], json!("/orig/repo"));
        assert_eq!(obj["origin_host"], json!("laptop.local"));
    }

    #[test]
    fn stable_content_hash_is_whitespace_invariant_and_matches_xxh3() {
        let a = stable_content_hash("hello   world\n\tfoo");
        let b = stable_content_hash("hello world foo");
        assert_eq!(a, b);
        assert_eq!(a, xxhash_rust::xxh3::xxh3_64(b"hello world foo"));
        assert_eq!(stable_content_hash(""), xxhash_rust::xxh3::xxh3_64(b""));
        assert_eq!(stable_content_hash("   \n\t "), xxhash_rust::xxh3::xxh3_64(b""));
        assert_ne!(
            stable_content_hash("hello world"),
            stable_content_hash("helloworld")
        );
    }

    #[test]
    fn default_source_id_is_local() {
        assert_eq!(default_source_id(), "local");
    }
}
