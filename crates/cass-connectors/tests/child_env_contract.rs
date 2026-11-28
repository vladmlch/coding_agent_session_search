use std::process::Command;

use cass_connectors::test_support::sanitize_cass_env;

const CHILD: &str = "CASS_W32_CHILD";
const EXPLICIT: &str = "CASS_W32_EXPLICIT";
const NON_CASS: &str = "W32_NON_CASS_SENTINEL";

#[test]
fn sanitized_child() {
    if std::env::var_os(CHILD).is_none() {
        return;
    }
    for key in [
        "CASS_W32_PARENT_POISON",
        "CASS_EXCLUDE_PATHS",
        "CASS_CODEX_MAX_SOURCE_BYTES",
        "CASS_DEFER_LEXICAL_UPDATES",
        "CASS_W32_COMMAND_POISON",
    ] {
        assert!(std::env::var_os(key).is_none(), "{key} leaked into child");
    }
    assert_eq!(
        std::env::var_os(EXPLICIT).as_deref(),
        Some(std::ffi::OsStr::new("fixture"))
    );
    assert_eq!(
        std::env::var_os(NON_CASS).as_deref(),
        Some(std::ffi::OsStr::new("kept"))
    );
    assert!(std::env::var_os("PATH").is_some());
}

#[test]
fn parent_environment_is_removed_before_fixture_overrides() -> Result<(), Box<dyn std::error::Error>>
{
    let temp = tempfile::tempdir()?;
    let mut command = Command::new(std::env::current_exe()?);
    command.env("CASS_W32_COMMAND_POISON", "1");
    sanitize_cass_env(&mut command);
    let output = command
        .args(["--exact", "sanitized_child", "--nocapture"])
        .current_dir(temp.path())
        .env("HOME", temp.path())
        .env("XDG_DATA_HOME", temp.path().join("xdg-data"))
        .env("XDG_CONFIG_HOME", temp.path().join("xdg-config"))
        .env(CHILD, "1")
        .env(EXPLICIT, "fixture")
        .env(NON_CASS, "kept")
        .output()?;
    assert!(
        output.status.success(),
        "child failed\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}
