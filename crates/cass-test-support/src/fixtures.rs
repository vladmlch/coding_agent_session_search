use cass_connectors::connectors::{NormalizedConversation, NormalizedMessage, NormalizedSnippet};
use cass_model::model::types::{Conversation, Message, MessageRole, Snippet};
use serde_json::json;
use std::collections::HashMap;
use std::path::PathBuf;

/// Deterministic conversation/message generator for tests.
#[derive(Debug, Clone)]
pub struct ConversationFixtureBuilder {
    agent_slug: String,
    external_id: Option<String>,
    workspace: Option<PathBuf>,
    source_path: PathBuf,
    base_ts: i64,
    content_prefix: String,
    message_count: usize,
    snippets: Vec<SnippetSpec>,
    custom_content: HashMap<usize, String>,
    title: Option<String>,
}

#[allow(dead_code)]
impl ConversationFixtureBuilder {
    pub fn new(agent_slug: impl Into<String>) -> Self {
        let agent_slug = agent_slug.into();
        let source_path = PathBuf::from(format!("/tmp/{agent_slug}/session-0.jsonl"));
        Self {
            agent_slug,
            external_id: None,
            workspace: None,
            source_path,
            base_ts: 1_700_000_000_000, // stable timestamp for deterministic tests
            content_prefix: "msg".into(),
            message_count: 2,
            snippets: Vec::new(),
            custom_content: HashMap::new(),
            title: None,
        }
    }

    pub fn title(mut self, title: impl Into<String>) -> Self {
        self.title = Some(title.into());
        self
    }

    pub fn external_id(mut self, id: impl Into<String>) -> Self {
        self.external_id = Some(id.into());
        self
    }

    pub fn workspace(mut self, path: impl Into<PathBuf>) -> Self {
        self.workspace = Some(path.into());
        self
    }

    pub fn source_path(mut self, path: impl Into<PathBuf>) -> Self {
        self.source_path = path.into();
        self
    }

    pub fn base_ts(mut self, ts: i64) -> Self {
        self.base_ts = ts;
        self
    }

    pub fn content_prefix(mut self, prefix: impl Into<String>) -> Self {
        self.content_prefix = prefix.into();
        self
    }

    pub fn messages(mut self, count: usize) -> Self {
        self.message_count = count.max(1);
        self
    }

    pub fn with_content(mut self, idx: usize, content: impl Into<String>) -> Self {
        self.custom_content.insert(idx, content.into());
        // Ensure message count covers this index
        if idx >= self.message_count {
            self.message_count = idx + 1;
        }
        self
    }

    /// Attach a snippet to a specific message index (0-based).
    pub fn with_snippet(mut self, spec: SnippetSpec) -> Self {
        self.snippets.push(spec);
        self
    }

    /// Convenience: attach a snippet with text/language to the first message.
    pub fn with_snippet_text(self, text: impl Into<String>, language: impl Into<String>) -> Self {
        self.with_snippet(
            SnippetSpec::new(0)
                .text(text)
                .language(language)
                .lines(1, 1),
        )
    }

    /// Build a `NormalizedConversation` (connector-facing).
    pub fn build_normalized(self) -> NormalizedConversation {
        let messages: Vec<NormalizedMessage> = (0..self.message_count)
            .map(|i| {
                let is_user = i % 2 == 0;
                let snippets: Vec<NormalizedSnippet> = self
                    .snippets
                    .iter()
                    .filter(|s| s.msg_idx == i)
                    .map(|s| NormalizedSnippet {
                        file_path: s.file_path.clone(),
                        start_line: s.start_line,
                        end_line: s.end_line,
                        language: s.language.clone(),
                        snippet_text: s.text.clone(),
                    })
                    .collect();

                let content = self
                    .custom_content
                    .get(&i)
                    .cloned()
                    .unwrap_or_else(|| format!("{}-{}", self.content_prefix, i));

                NormalizedMessage {
                    idx: i as i64,
                    role: if is_user { "user" } else { "assistant" }.into(),
                    author: if is_user {
                        Some("user".into())
                    } else {
                        Some("agent".into())
                    },
                    created_at: Some(self.base_ts + i as i64),
                    content,
                    extra: json!({"seed": i}),
                    snippets,
                    invocations: Vec::new(),
                }
            })
            .collect();

        NormalizedConversation {
            agent_slug: self.agent_slug.clone(),
            external_id: self.external_id.clone(),
            title: self
                .title
                .or_else(|| Some(format!("{} conversation", self.agent_slug))),
            workspace: self.workspace.clone(),
            source_path: self.source_path.clone(),
            started_at: messages.first().and_then(|m| m.created_at),
            ended_at: messages.last().and_then(|m| m.created_at),
            metadata: json!({"fixture": true}),
            messages,
        }
    }

    /// Build a Conversation (storage-facing).
    pub fn build_conversation(self) -> Conversation {
        let messages: Vec<Message> = (0..self.message_count)
            .map(|i| {
                let role = if i % 2 == 0 {
                    MessageRole::User
                } else {
                    MessageRole::Agent
                };
                let snippets: Vec<Snippet> = self
                    .snippets
                    .iter()
                    .filter(|s| s.msg_idx == i)
                    .map(|s| Snippet {
                        id: None,
                        file_path: s.file_path.clone(),
                        start_line: s.start_line,
                        end_line: s.end_line,
                        language: s.language.clone(),
                        snippet_text: s.text.clone(),
                    })
                    .collect();

                let content = self
                    .custom_content
                    .get(&i)
                    .cloned()
                    .unwrap_or_else(|| format!("{}-{}", self.content_prefix, i));

                Message {
                    id: None,
                    idx: i as i64,
                    role,
                    author: if i % 2 == 0 {
                        Some("user".into())
                    } else {
                        Some("agent".into())
                    },
                    created_at: Some(self.base_ts + i as i64),
                    content,
                    extra_json: json!({"seed": i}),
                    snippets,
                }
            })
            .collect();

        Conversation {
            id: None,
            agent_slug: self.agent_slug.clone(),
            workspace: self.workspace.clone(),
            external_id: self.external_id.clone(),
            title: self
                .title
                .or_else(|| Some(format!("{} conversation", self.agent_slug))),
            source_path: self.source_path.clone(),
            started_at: messages.first().and_then(|m| m.created_at),
            ended_at: messages.last().and_then(|m| m.created_at),
            approx_tokens: Some((self.message_count * 12) as i64),
            metadata_json: json!({"fixture": true}),
            messages,
            source_id: "local".to_string(),
            origin_host: None,
        }
    }
}

/// Typical fixture shapes for each connector. Paths mirror real connectors but live in /tmp.
#[allow(dead_code)]
pub fn fixture_codex() -> ConversationFixtureBuilder {
    ConversationFixtureBuilder::new("codex")
        .workspace("/tmp/workspaces/codex")
        .source_path("/tmp/.codex/sessions/rollout-1.jsonl")
        .external_id("rollout-1")
}

#[allow(dead_code)]
pub fn fixture_cline() -> ConversationFixtureBuilder {
    ConversationFixtureBuilder::new("cline")
        .workspace("/tmp/workspaces/cline")
        .source_path(
            "/tmp/.config/Code/User/globalStorage/saoudrizwan.claude-dev/task/ui_messages.json",
        )
        .external_id("cline-task-1")
}

#[allow(dead_code)]
pub fn fixture_claude_code() -> ConversationFixtureBuilder {
    ConversationFixtureBuilder::new("claude_code")
        .workspace("/tmp/.claude/projects/demo")
        .source_path("/tmp/.claude/projects/demo/session.jsonl")
        .external_id("claude-session-1")
}

#[allow(dead_code)]
pub fn fixture_gemini() -> ConversationFixtureBuilder {
    ConversationFixtureBuilder::new("gemini")
        .workspace("/tmp/.gemini/tmp/project-hash")
        .source_path("/tmp/.gemini/tmp/project-hash/chats/session-1.json")
        .external_id("session-1")
}

#[allow(dead_code)]
pub fn fixture_opencode() -> ConversationFixtureBuilder {
    ConversationFixtureBuilder::new("opencode")
        .workspace("/tmp/opencode/workspace")
        .source_path("/tmp/opencode/database.db")
        .external_id("db-session-1")
}

#[allow(dead_code)]
pub fn fixture_amp() -> ConversationFixtureBuilder {
    ConversationFixtureBuilder::new("amp")
        .workspace("/tmp/sourcegraph.amp/ws")
        .source_path("/tmp/sourcegraph.amp/cache/session.json")
        .external_id("amp-1")
}

/// Create a conversation fixture with explicit provenance fields.
#[allow(dead_code)]
pub struct MultiSourceConversationBuilder {
    inner: ConversationFixtureBuilder,
    source_id: String,
    origin_host: Option<String>,
}

#[allow(dead_code)]
impl MultiSourceConversationBuilder {
    pub fn local(agent_slug: impl Into<String>) -> Self {
        Self {
            inner: ConversationFixtureBuilder::new(agent_slug),
            source_id: "local".to_string(),
            origin_host: None,
        }
    }

    pub fn remote(
        agent_slug: impl Into<String>,
        source_id: impl Into<String>,
        host: impl Into<String>,
    ) -> Self {
        let sid = source_id.into();
        Self {
            inner: ConversationFixtureBuilder::new(agent_slug),
            source_id: sid.clone(),
            origin_host: Some(host.into()),
        }
    }

    pub fn title(mut self, title: impl Into<String>) -> Self {
        self.inner = self.inner.title(title);
        self
    }

    pub fn external_id(mut self, id: impl Into<String>) -> Self {
        self.inner = self.inner.external_id(id);
        self
    }

    pub fn workspace(mut self, path: impl Into<PathBuf>) -> Self {
        self.inner = self.inner.workspace(path);
        self
    }

    pub fn source_path(mut self, path: impl Into<PathBuf>) -> Self {
        self.inner = self.inner.source_path(path);
        self
    }

    pub fn base_ts(mut self, ts: i64) -> Self {
        self.inner = self.inner.base_ts(ts);
        self
    }

    pub fn messages(mut self, count: usize) -> Self {
        self.inner = self.inner.messages(count);
        self
    }

    pub fn with_content(mut self, idx: usize, content: impl Into<String>) -> Self {
        self.inner = self.inner.with_content(idx, content);
        self
    }

    /// Build a Conversation with the specified provenance.
    pub fn build(self) -> Conversation {
        let mut conv = self.inner.build_conversation();
        conv.source_id = self.source_id;
        conv.origin_host = self.origin_host;
        conv
    }
}

/// Pre-built fixture scenarios for multi-source testing.
#[allow(dead_code)]
pub mod multi_source_fixtures {
    use super::*;

    /// Local Claude Code session on myapp project.
    pub fn local_myapp_session1() -> MultiSourceConversationBuilder {
        MultiSourceConversationBuilder::local("claude_code")
            .title("Fix login authentication bug")
            .external_id("local-cc-001")
            .workspace("/Users/dev/projects/myapp")
            .source_path("/Users/dev/.claude/projects/myapp/session-local-001.jsonl")
            .base_ts(1_702_195_200_000) // 2025-12-10T09:00:00Z
            .messages(4)
            .with_content(0, "Fix the login authentication bug that causes the session to expire too early")
            .with_content(1, "I'll investigate the authentication module. Let me look at the session management code.")
    }

    /// Local Claude Code session on myapp project (rate limiting).
    pub fn local_myapp_session2() -> MultiSourceConversationBuilder {
        MultiSourceConversationBuilder::local("claude_code")
            .title("Add API rate limiting")
            .external_id("local-cc-002")
            .workspace("/Users/dev/projects/myapp")
            .source_path("/Users/dev/.claude/projects/myapp/session-local-002.jsonl")
            .base_ts(1_702_299_600_000) // 2025-12-11T14:00:00Z
            .messages(3)
            .with_content(0, "Add rate limiting to the API endpoints")
            .with_content(
                1,
                "I'll implement rate limiting using a token bucket algorithm.",
            )
    }

    /// Remote laptop session on myapp project (same workspace, different path).
    pub fn laptop_myapp_session() -> MultiSourceConversationBuilder {
        MultiSourceConversationBuilder::remote("claude_code", "laptop", "laptop.local")
            .title("Add logout button to header")
            .external_id("laptop-cc-001")
            .workspace("/home/user/projects/myapp") // Different path, same logical project
            .source_path("/home/user/.claude/projects/myapp/session-laptop-001.jsonl")
            .base_ts(1_702_112_400_000) // 2025-12-09T10:00:00Z
            .messages(3)
            .with_content(0, "Add logout button to the header component")
            .with_content(1, "I'll add a logout button to the header. Let me check the current header component structure.")
    }

    /// Remote workstation session on backend project.
    pub fn workstation_backend_session() -> MultiSourceConversationBuilder {
        MultiSourceConversationBuilder::remote("claude_code", "workstation", "work.example.com")
            .title("Implement user registration with email verification")
            .external_id("work-cc-001")
            .workspace("/home/dev/backend")
            .source_path("/home/dev/.claude/projects/backend/session-work-001.jsonl")
            .base_ts(1_702_396_800_000) // 2025-12-12T16:00:00Z
            .messages(5)
            .with_content(0, "Implement the user registration endpoint with email verification")
            .with_content(1, "I'll create the registration endpoint with proper validation and email verification flow.")
    }

    /// Generate a complete multi-source test set (4 sessions from 3 sources).
    pub fn all_sessions() -> Vec<Conversation> {
        vec![
            local_myapp_session1().build(),
            local_myapp_session2().build(),
            laptop_myapp_session().build(),
            workstation_backend_session().build(),
        ]
    }

    /// Get sessions filtered by source.
    pub fn sessions_by_source(source_id: &str) -> Vec<Conversation> {
        all_sessions()
            .into_iter()
            .filter(|c| c.source_id == source_id)
            .collect()
    }

    /// Get local sessions only.
    pub fn local_sessions() -> Vec<Conversation> {
        sessions_by_source("local")
    }

    /// Get remote sessions only.
    pub fn remote_sessions() -> Vec<Conversation> {
        all_sessions()
            .into_iter()
            .filter(|c| c.source_id != "local")
            .collect()
    }
}

/// Snippet specification for attaching code fragments to generated messages.
#[derive(Debug, Clone)]
pub struct SnippetSpec {
    pub msg_idx: usize,
    pub file_path: Option<PathBuf>,
    pub start_line: Option<i64>,
    pub end_line: Option<i64>,
    pub language: Option<String>,
    pub text: Option<String>,
}

impl SnippetSpec {
    pub fn new(msg_idx: usize) -> Self {
        Self {
            msg_idx,
            file_path: None,
            start_line: None,
            end_line: None,
            language: None,
            text: None,
        }
    }

    #[allow(dead_code)]
    pub fn file(mut self, path: impl Into<PathBuf>) -> Self {
        self.file_path = Some(path.into());
        self
    }

    pub fn lines(mut self, start: i64, end: i64) -> Self {
        self.start_line = Some(start);
        self.end_line = Some(end);
        self
    }

    pub fn language(mut self, lang: impl Into<String>) -> Self {
        self.language = Some(lang.into());
        self
    }

    pub fn text(mut self, text: impl Into<String>) -> Self {
        self.text = Some(text.into());
        self
    }
}

