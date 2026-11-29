use cass_test_support::command::{sanitize_assert_cass_command, sanitize_cass_command};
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
    assert_eq!(
        conversation.messages[0].snippets[0].language.as_deref(),
        Some("rust")
    );

    let remote = MultiSourceConversationBuilder::remote("claude_code", "laptop", "host").build();
    assert_eq!(remote.source_id, "laptop");
    assert_eq!(remote.origin_host.as_deref(), Some("host"));
    assert_eq!(multi_source_fixtures::all_sessions().len(), 4);
}

mod child_env_contract {
    use super::{sanitize_assert_cass_command, sanitize_cass_command};
    use std::ffi::{OsStr, OsString};
    use std::process::Command;

    const CHILD_MARKER: &str = "CASS_W33_CHILD_PROBE";
    const CHILD_TEST: &str = "child_env_contract::child_env_probe";
    const EXPLICIT_KEY: &str = "CASS_W33_EXPLICIT";
    const NON_CASS_KEY: &str = "W33_NON_CASS_SENTINEL";
    const EXPECT_PATH: &str = "W33_EXPECT_PATH";
    const EXPECT_TMPDIR: &str = "W33_EXPECT_TMPDIR";

    #[cfg(unix)]
    fn non_utf8_cass_key() -> OsString {
        use std::os::unix::ffi::OsStringExt;
        OsString::from_vec(b"CASS_W33_\xff".to_vec())
    }

    #[test]
    #[ignore = "subprocess fixture invoked explicitly by adapter contract tests"]
    fn child_env_probe() {
        assert_eq!(
            std::env::var_os(CHILD_MARKER).as_deref(),
            Some(OsStr::new("1"))
        );
        assert_eq!(
            std::env::var_os(EXPLICIT_KEY).as_deref(),
            Some(OsStr::new("fixture"))
        );
        for key in [
            "CASS_W33_PARENT_POISON",
            "CASS_W33_COMMAND_POISON",
            "CASS_EXCLUDE_PATHS",
            "CASS_CODEX_MAX_SOURCE_BYTES",
            "CASS_DEFER_LEXICAL_UPDATES",
        ] {
            assert_eq!(std::env::var_os(key), None, "{key} leaked into child");
        }
        #[cfg(unix)]
        assert_eq!(std::env::var_os(non_utf8_cass_key()), None);
        assert_eq!(
            std::env::var_os(NON_CASS_KEY).as_deref(),
            Some(OsStr::new("kept"))
        );
        if let Some(expected) = std::env::var_os(EXPECT_PATH) {
            assert_eq!(std::env::var_os("PATH"), Some(expected));
        }
        if let Some(expected) = std::env::var_os(EXPECT_TMPDIR) {
            assert_eq!(std::env::var_os("TMPDIR"), Some(expected));
        }
        println!("CHILD_ENV_CONTRACT=ok");
    }

    fn configure_command(command: &mut Command, fixture: &tempfile::TempDir) {
        command
            .args([
                "--ignored",
                "--exact",
                CHILD_TEST,
                "--test-threads=1",
                "--nocapture",
            ])
            .current_dir(fixture.path())
            .env(CHILD_MARKER, "1")
            .env(EXPLICIT_KEY, "fixture")
            .env(NON_CASS_KEY, "kept")
            .env("HOME", fixture.path())
            .env("XDG_DATA_HOME", fixture.path().join("xdg-data"))
            .env("XDG_CONFIG_HOME", fixture.path().join("xdg-config"));
        if let Some(path) = std::env::var_os("PATH") {
            command.env(EXPECT_PATH, path);
        }
        if let Some(tmpdir) = std::env::var_os("TMPDIR") {
            command.env(EXPECT_TMPDIR, tmpdir);
        }
    }

    fn assert_child(output: std::process::Output) {
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success(),
            "stdout:\n{stdout}\nstderr:\n{stderr}"
        );
        assert!(
            stdout.contains("CHILD_ENV_CONTRACT=ok"),
            "stdout:\n{stdout}"
        );
        assert!(stdout.contains("1 passed"), "stdout:\n{stdout}");
    }

    #[test]
    fn std_adapter_sanitizes_child_environment() {
        let fixture = tempfile::TempDir::new().expect("child env fixture");
        let mut command = Command::new(std::env::current_exe().expect("current test executable"));
        command.env("CASS_W33_COMMAND_POISON", "1");
        #[cfg(unix)]
        command.env(non_utf8_cass_key(), "1");
        sanitize_cass_command(&mut command);
        configure_command(&mut command, &fixture);
        assert_child(command.output().expect("run std child env probe"));
    }

    #[test]
    fn assert_adapter_sanitizes_child_environment() {
        let fixture = tempfile::TempDir::new().expect("child env fixture");
        let mut command =
            assert_cmd::Command::new(std::env::current_exe().expect("current test executable"));
        command.env("CASS_W33_COMMAND_POISON", "1");
        #[cfg(unix)]
        command.env(non_utf8_cass_key(), "1");
        sanitize_assert_cass_command(&mut command);
        command
            .args([
                "--ignored",
                "--exact",
                CHILD_TEST,
                "--test-threads=1",
                "--nocapture",
            ])
            .current_dir(fixture.path())
            .env(CHILD_MARKER, "1")
            .env(EXPLICIT_KEY, "fixture")
            .env(NON_CASS_KEY, "kept")
            .env("HOME", fixture.path())
            .env("XDG_DATA_HOME", fixture.path().join("xdg-data"))
            .env("XDG_CONFIG_HOME", fixture.path().join("xdg-config"));
        if let Some(path) = std::env::var_os("PATH") {
            command.env(EXPECT_PATH, path);
        }
        if let Some(tmpdir) = std::env::var_os("TMPDIR") {
            command.env(EXPECT_TMPDIR, tmpdir);
        }
        assert_child(command.output().expect("run assert child env probe"));
    }
}
