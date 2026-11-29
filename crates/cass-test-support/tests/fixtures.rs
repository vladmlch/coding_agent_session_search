use cass_test_support::{
    ConversationFixtureBuilder, MultiSourceConversationBuilder, SnippetSpec, fixture_amp,
    fixture_claude_code, fixture_cline, fixture_codex, fixture_gemini, fixture_opencode,
    multi_source_fixtures,
};

#[test]
fn fixture_factories_build_deterministic_conversations() {
    let mut builders = vec![
        fixture_codex(),
        fixture_cline(),
        fixture_claude_code(),
        fixture_gemini(),
        fixture_opencode(),
        fixture_amp(),
    ];
    let slugs: Vec<String> = builders
        .drain(..)
        .map(|builder| {
            let normalized = builder.build_normalized();
            assert_eq!(normalized.messages.len(), 2);
            normalized.agent_slug
        })
        .collect();
    assert_eq!(
        slugs,
        vec!["codex", "cline", "claude_code", "gemini", "opencode", "amp"]
    );
}

#[test]
fn conversation_builder_preserves_snippets_and_multi_source_provenance() {
    let conversation = ConversationFixtureBuilder::new("codex")
        .with_snippet(
            SnippetSpec::new(0)
                .file("src/lib.rs")
                .language("rust")
                .text("fn main() {}")
                .lines(1, 1),
        )
        .build_conversation();
    assert_eq!(conversation.messages[0].snippets.len(), 1);
    assert_eq!(conversation.messages[0].snippets[0].language.as_deref(), Some("rust"));

    let remote = MultiSourceConversationBuilder::remote("claude_code", "laptop", "host")
        .build();
    assert_eq!(remote.source_id, "laptop");
    assert_eq!(remote.origin_host.as_deref(), Some("host"));
    assert_eq!(multi_source_fixtures::all_sessions().len(), 4);
}
