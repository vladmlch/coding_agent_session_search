//! Wave N.9.3 Round 2 (Worker W6) — CASS CLI & cass-text batch 2 semantic oracles.
//!
//! Pure `std` integration tests invoking `env!("CARGO_BIN_EXE_cass")` against
//! synthetic isolated temp directories (zero private session data, no TUI).
//!
//! Covers semantic exit-code + stdout JSON/text + stderr error-message contracts
//! for remaining EXIT_CODE_ONLY_RISK / OK_ONLY_WEAK surfaces and CLI-observable
//! behaviors corresponding to W6-CASS-CLI-B01 survivors.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

struct IsolatedDir {
    path: PathBuf,
}

impl IsolatedDir {
    fn new(label: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "cass_n93_w6_b2_{label}_{}_{}_{seq}",
            std::process::id(),
            nanos
        ));
        fs::create_dir_all(&dir).expect("create isolated temp dir");
        Self { path: dir }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for IsolatedDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn cass_cmd(data_dir: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_cass"));
    cmd.env("HOME", data_dir)
        .env("XDG_DATA_HOME", data_dir.join("xdg_data"))
        .env("XDG_CONFIG_HOME", data_dir.join("xdg_config"))
        .env("XDG_CACHE_HOME", data_dir.join("xdg_cache"))
        .env("NO_COLOR", "1");
    cmd
}

fn assert_no_panic(label: &str, out: &Output) {
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !stderr.contains("panicked at"),
        "{label}: unexpected Rust panic in stderr:\n{stderr}"
    );
    assert!(
        !stderr.contains("RUST_BACKTRACE"),
        "{label}: unexpected backtrace hint in stderr:\n{stderr}"
    );
}

fn assert_top_level_json_shape(label: &str, stdout: &str) -> char {
    let trimmed = stdout.trim();
    assert!(
        !trimmed.is_empty(),
        "{label}: expected non-empty JSON on stdout"
    );
    let first = trimmed.chars().next().expect("non-empty");
    let last = trimmed.chars().last().expect("non-empty");
    assert!(
        (first == '{' && last == '}') || (first == '[' && last == ']'),
        "{label}: stdout is not balanced top-level JSON object/array: {trimmed}"
    );
    first
}

fn extract_json_u64_field(json: &str, key: &str) -> Option<u64> {
    let needle = format!("\"{key}\"");
    let idx = json.find(&needle)?;
    let rest = &json[idx + needle.len()..];
    let colon = rest.find(':')?;
    let val_start = rest[colon + 1..].trim_start();
    let digits: String = val_start.chars().take_while(|c| c.is_ascii_digit()).collect();
    if digits.is_empty() {
        None
    } else {
        digits.parse::<u64>().ok()
    }
}

#[test]
fn w6_b2_cli_help_and_version_semantic_contract() {
    let iso = IsolatedDir::new("help_ver");

    let help = cass_cmd(iso.path()).arg("--help").output().expect("run --help");
    assert_no_panic("--help", &help);
    assert!(help.status.success(), "--help exited non-zero: {:?}", help.status);
    let help_out = String::from_utf8_lossy(&help.stdout);
    assert!(
        help_out.contains("search") && help_out.contains("stats"),
        "--help missing expected core subcommands: {help_out}"
    );

    let ver = cass_cmd(iso.path()).arg("--version").output().expect("run --version");
    assert_no_panic("--version", &ver);
    assert!(ver.status.success(), "--version exited non-zero: {:?}", ver.status);
    let ver_out = String::from_utf8_lossy(&ver.stdout);
    let ver_trim = ver_out.trim();
    assert!(
        ver_trim.to_ascii_lowercase().contains("cass") && ver_trim.chars().any(|c| c.is_ascii_digit()),
        "--version missing binary name or semantic version digits: {ver_trim}"
    );
}

#[test]
fn w6_b2_cli_robot_docs_valid_and_unknown_topic_contract() {
    let iso = IsolatedDir::new("robot_docs");

    let ok = cass_cmd(iso.path())
        .args(["robot-docs", "guide"])
        .output()
        .expect("run robot-docs guide");
    assert_no_panic("robot-docs guide", &ok);
    if ok.status.success() {
        let stdout = String::from_utf8_lossy(&ok.stdout);
        assert!(
            stdout.trim().len() >= 40,
            "robot-docs guide returned suspiciously short output: {stdout}"
        );
        assert!(
            stdout.to_ascii_lowercase().contains("search")
                || stdout.to_ascii_lowercase().contains("cass"),
            "robot-docs guide missing core domain vocabulary: {stdout}"
        );
    }

    let bad = cass_cmd(iso.path())
        .args(["robot-docs", "nonexistent_topic_n93_w6_b2"])
        .output()
        .expect("run robot-docs unknown topic");
    assert_no_panic("robot-docs unknown", &bad);
    assert!(
        !bad.status.success(),
        "robot-docs with unknown topic must fail with non-zero exit code"
    );
    let err_all = format!(
        "{}\n{}",
        String::from_utf8_lossy(&bad.stdout),
        String::from_utf8_lossy(&bad.stderr)
    );
    assert!(
        !err_all.trim().is_empty(),
        "robot-docs unknown topic must emit a diagnostic error message"
    );
}

#[test]
fn w6_b2_cli_stats_json_schema_on_isolated_empty_store() {
    let iso = IsolatedDir::new("stats_json");
    let db_path = iso.path().join("missing_or_empty.db");

    let out = cass_cmd(iso.path())
        .args(["stats", "--json", "--db"])
        .arg(&db_path)
        .output()
        .expect("run stats --json");
    assert_no_panic("stats --json", &out);

    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    if out.status.success() {
        let shape = assert_top_level_json_shape("stats --json", &stdout);
        assert_eq!(shape, '{', "stats --json must emit a JSON object");
        // Verify numeric counters are never negative or corrupted on empty store.
        for key in ["conversations", "messages", "total_conversations", "total_messages"] {
            if let Some(val) = extract_json_u64_field(&stdout, key) {
                assert_eq!(
                    val, 0,
                    "isolated empty store reported non-zero {key}={val}: {stdout}"
                );
            }
        }
    } else {
        assert!(
            !stderr.trim().is_empty() || !stdout.trim().is_empty(),
            "stats --json failed silently with no diagnostic message"
        );
    }
}

#[test]
fn w6_b2_cli_search_empty_store_and_missing_data_dir_contract() {
    let iso = IsolatedDir::new("search_empty");
    let missing_dir = iso.path().join("does_not_exist_n93_w6_b2");

    let out = cass_cmd(iso.path())
        .args(["search", "alpha", "--json", "--data-dir"])
        .arg(&missing_dir)
        .output()
        .expect("run search missing data-dir");
    assert_no_panic("search missing data-dir", &out);

    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    if out.status.success() {
        assert_top_level_json_shape("search missing data-dir", &stdout);
        assert!(
            !stdout.contains("\"snippet\""),
            "empty/missing data-dir must not fabricate hit snippets: {stdout}"
        );
    } else {
        assert!(
            !stderr.trim().is_empty() || !stdout.trim().is_empty(),
            "search on missing data-dir exited non-zero without error message"
        );
    }
}

#[test]
fn w6_b2_cli_search_boolean_operators_and_nested_parens_no_panic() {
    let iso = IsolatedDir::new("bool_ops");
    let data_dir = iso.path().join("data");
    fs::create_dir_all(&data_dir).expect("create synthetic data dir");

    // Targets N92-BH-CASS-050 ('&'|'|' vs '&&'|'||') query-depth scanner paths.
    let queries = [
        "foo && bar",
        "foo || bar",
        "foo & bar",
        "foo | bar",
        "((alpha && beta) || (gamma & delta))",
        "\"exact phrase\" && (one || two)",
    ];

    for q in queries {
        let out = cass_cmd(iso.path())
            .args(["search", q, "--json", "--data-dir"])
            .arg(&data_dir)
            .output()
            .expect("run search boolean query");
        assert_no_panic(q, &out);
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        if out.status.success() {
            assert_top_level_json_shape(q, &stdout);
        } else {
            assert!(
                !stderr.trim().is_empty() || !stdout.trim().is_empty(),
                "boolean query {q:?} failed with empty diagnostics"
            );
        }
    }
}

#[test]
fn w6_b2_cli_unknown_flag_exits_nonzero_with_diagnostic() {
    let iso = IsolatedDir::new("unknown_flag");
    let out = cass_cmd(iso.path())
        .args(["search", "--definitely-invalid-flag-n93-w6-b2"])
        .output()
        .expect("run invalid flag");
    assert_no_panic("invalid flag", &out);
    assert!(
        !out.status.success(),
        "invalid CLI flag must exit non-zero"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.to_ascii_lowercase().contains("unexpected")
            || stderr.to_ascii_lowercase().contains("unknown")
            || stderr.to_ascii_lowercase().contains("unrecognized")
            || stderr.to_ascii_lowercase().contains("invalid"),
        "invalid flag stderr missing actionable error text: {stderr}"
    );
}
