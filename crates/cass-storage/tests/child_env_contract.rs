use std::ffi::{OsStr, OsString};
use std::process::Command;

const CHILD_MARKER: &str = "CASS_W33_CHILD_PROBE";
const CHILD_TEST: &str = "child_env_probe";
const EXPLICIT_KEY: &str = "CASS_W33_EXPLICIT";
const NON_CASS_KEY: &str = "W33_NON_CASS_SENTINEL";
const EXPECT_PATH: &str = "W33_EXPECT_PATH";
const EXPECT_TMPDIR: &str = "W33_EXPECT_TMPDIR";

#[cfg(unix)]
fn non_utf8_cass_key() -> OsString {
    use std::os::unix::ffi::OsStringExt;
    OsString::from_vec(b"CASS_W33_\xff".to_vec())
}

fn assert_contract_env() {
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
        Some(OsStr::new("kept")),
        "non-CASS command environment was not preserved"
    );
    if let Some(expected) = std::env::var_os(EXPECT_PATH) {
        assert_eq!(
            std::env::var_os("PATH"),
            Some(expected),
            "PATH was not preserved"
        );
    }
    if let Some(expected) = std::env::var_os(EXPECT_TMPDIR) {
        assert_eq!(
            std::env::var_os("TMPDIR"),
            Some(expected),
            "TMPDIR was not preserved"
        );
    }
    println!("CHILD_ENV_CONTRACT=ok");
}

#[test]
#[ignore = "subprocess fixture invoked explicitly by the parent contract test"]
fn child_env_probe() {
    assert_contract_env();
}

#[test]
fn std_child_environment_is_sanitized_before_fixture_env() {
    let fixture = tempfile::TempDir::new().expect("child env fixture");
    let mut command = Command::new(std::env::current_exe().expect("current test executable"));
    command.env("CASS_W33_COMMAND_POISON", "1");
    #[cfg(unix)]
    command.env(non_utf8_cass_key(), "1");
    cass_connectors::test_support::sanitize_cass_env(&mut command);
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
    let output = command.output().expect("run child env probe");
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
