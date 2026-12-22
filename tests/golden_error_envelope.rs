//! Golden-file test for the error envelope kind taxonomy.
//!
//! Ensures every `kind: "..."` literal in src/lib.rs is:
//!   1. Strictly kebab-case (no underscores)
//!   2. Present in the canonical golden file
//!   3. No stale entries exist in the golden that aren't in source
//!
//! Regenerate:
//!   UPDATE_GOLDENS=1 cargo test --test golden_error_envelope
//!
//! Then review:
//!   git diff tests/golden/robot/error_envelope_kinds.json.golden

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

mod ws_paths_1c;

fn golden_path() -> PathBuf {
    ws_paths_1c::workspace_root()
        .join("tests")
        .join("golden")
        .join("robot")
        .join("error_envelope_kinds.json.golden")
}

fn is_src_test_only(rel: &str) -> bool {
    rel.ends_with("_tests.rs")
        || rel.ends_with(".tests.rs")
        || rel.contains("/tests/")
        || rel.ends_with("/tests.rs")
}

fn collect_non_test_rs_files(
    manifest_dir: &std::path::Path,
    dir: &std::path::Path,
    out: &mut Vec<PathBuf>,
) {
    if !dir.is_dir() {
        return;
    }
    let mut entries: Vec<_> = std::fs::read_dir(dir)
        .unwrap_or_else(|e| panic!("read {}: {e}", dir.display()))
        .filter_map(|e| e.ok())
        .collect();
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let path = entry.path();
        if path.is_dir() {
            collect_non_test_rs_files(manifest_dir, &path, out);
        } else if path.extension().and_then(|e| e.to_str()) == Some("rs") {
            let rel = path
                .strip_prefix(manifest_dir)
                .unwrap_or(&path)
                .to_string_lossy()
                .replace('\\', "/");
            if !is_src_test_only(&rel) {
                out.push(path);
            }
        }
    }
}

fn lib_split_production_files() -> Vec<PathBuf> {
    let workspace_root = ws_paths_1c::workspace_root();
    let mut files = vec![ws_paths_1c::resolve_workspace_source("src/lib.rs")];
    for subdir in [
        "crates/cass-cli/src/cli_root",
        "src/lib_doctor",
        "crates/cass-cli/src/cli_app",
    ] {
        let dir = ws_paths_1c::resolve_workspace_source(subdir);
        collect_non_test_rs_files(&workspace_root, &dir, &mut files);
    }
    let model_cli_error = ws_paths_1c::resolve_workspace_source("src/model/cli_error.rs");
    assert!(
        model_cli_error.is_file(),
        "moved model cli_error.rs must resolve through the cass-model source tree: {}",
        model_cli_error.display()
    );
    files.push(model_cli_error);
    files
}

fn error_kind_rs_path() -> PathBuf {
    ws_paths_1c::resolve_workspace_source("src/model/cli_error_kind.rs")
}

fn extract_kind_str_mappings() -> BTreeMap<String, (String, usize)> {
    let source =
        std::fs::read_to_string(error_kind_rs_path()).expect("read src/model/cli_error_kind.rs");
    let re = regex::Regex::new(r#"Self::([A-Za-z][A-Za-z0-9]*)\s*=>\s*"([a-zA-Z][a-zA-Z0-9_-]*)""#)
        .unwrap();

    let mut mappings = BTreeMap::new();
    for (line_no, line) in source.lines().enumerate() {
        if let Some(cap) = re.captures(line) {
            mappings.insert(cap[1].to_string(), (cap[2].to_string(), line_no + 1));
        }
    }
    mappings
}

fn extract_kind_literals() -> BTreeMap<String, Vec<usize>> {
    let mut kinds: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    for (_variant, (kind, line_no)) in extract_kind_str_mappings() {
        kinds.entry(kind).or_default().push(line_no);
    }
    kinds
}

fn extract_kind_exit_codes() -> BTreeMap<String, Vec<i32>> {
    let mut merged: BTreeMap<String, BTreeSet<i32>> = BTreeMap::new();
    for path in lib_split_production_files() {
        let source = std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
        for (kind, codes) in extract_kind_exit_codes_from_source(&source) {
            merged.entry(kind).or_default().extend(codes);
        }
    }
    merged
        .into_iter()
        .map(|(k, v)| (k, v.into_iter().collect()))
        .collect()
}

fn extract_kind_exit_codes_from_source(source: &str) -> BTreeMap<String, Vec<i32>> {
    let kind_re =
        regex::Regex::new(r#"CliErrorKind::([A-Za-z][A-Za-z0-9]*)\.kind_str\(\)"#).unwrap();
    let code_re = regex::Regex::new(r"code:\s*(\d+)").unwrap();
    let already_reported_code_re =
        regex::Regex::new(r"already_reported(?:_from)?\(\s*(\d+)").unwrap();
    let lines: Vec<&str> = source.lines().collect();
    let kind_by_variant = extract_kind_str_mappings();

    let mut kind_codes: BTreeMap<String, BTreeSet<i32>> = BTreeMap::new();

    for (i, line) in lines.iter().enumerate() {
        for cap in kind_re.captures_iter(line) {
            let variant = cap[1].to_string();
            let Some((kind, _line_no)) = kind_by_variant.get(&variant) else {
                panic!("CliErrorKind::{variant} used in src/lib.rs but not mapped in kind_str()");
            };

            // Associate this kind with its nearest code field or helper call.
            // Earlier codes in the window can belong to adjacent error producers.
            for candidate in lines.iter().take(i + 1).skip(i.saturating_sub(10)).rev() {
                if let Some(cm) = code_re.captures(candidate) {
                    let code: i32 = cm[1].parse().unwrap();
                    kind_codes.entry(kind.clone()).or_default().insert(code);
                    break;
                }
                if let Some(cm) = already_reported_code_re.captures(candidate) {
                    let code: i32 = cm[1].parse().unwrap();
                    kind_codes.entry(kind.clone()).or_default().insert(code);
                    break;
                }
            }
        }
    }

    kind_codes
        .into_iter()
        .map(|(k, v)| (k, v.into_iter().collect()))
        .collect()
}

fn build_golden_json(kinds: &BTreeMap<String, Vec<i32>>) -> serde_json::Value {
    let mut kinds_obj = serde_json::Map::new();
    for (kind, codes) in kinds {
        kinds_obj.insert(kind.clone(), serde_json::json!({ "exit_codes": codes }));
    }

    serde_json::json!({
        "_meta": {
            "description": "Canonical error kind taxonomy for cass robot-mode error envelopes",
            "rule": "All err.kind values MUST be kebab-case per AGENTS.md",
            "total_kinds": kinds.len(),
            "regenerate": "UPDATE_GOLDENS=1 cargo test --test golden_error_envelope",
        },
        "kinds": kinds_obj,
    })
}

#[test]
fn moved_model_error_sources_resolve_inside_cass_model() {
    let root = ws_paths_1c::workspace_root();
    for rel in ["src/model/cli_error.rs", "src/model/cli_error_kind.rs"] {
        let resolved = ws_paths_1c::resolve_workspace_source(rel);
        assert!(
            resolved.starts_with(root.join("crates/cass-model/src")),
            "{rel} resolved outside cass-model: {}",
            resolved.display()
        );
        assert!(
            resolved.is_file(),
            "{rel} missing at {}",
            resolved.display()
        );
    }
}

#[test]
fn error_kind_exit_codes_do_not_leak_from_adjacent_producers() {
    let source = r#"
        let manifest = read_manifest().map_err(|err| CliError {
            code: 5,
            kind: CliErrorKind::Storage.kind_str(),
            message: err.to_string(),
        })?.ok_or_else(|| CliError {
            code: 3,
            kind: CliErrorKind::MissingIndex.kind_str(),
        })?;
        let first = CliError {
            code: 9,
            kind: CliErrorKind::Io.kind_str(),
        };
        let second = CliError {
            code: 14,
            kind: CliErrorKind::Io.kind_str(),
        };
        let reported = CliError::already_reported(1, CliErrorKind::Selftest.kind_str(), message);
        let from = CliError::already_reported_from(2, CliErrorKind::Selftest.kind_str(), error);
    "#;
    assert_eq!(
        serde_json::to_value(extract_kind_exit_codes_from_source(source)).unwrap(),
        serde_json::json!({
            "io": [9, 14],
            "missing-index": [3],
            "selftest": [1, 2],
            "storage": [5],
        })
    );
}

#[test]
fn error_kinds_are_strictly_kebab_case() {
    let kinds = extract_kind_literals();
    let mut violations = Vec::new();

    for (kind, lines) in &kinds {
        if kind.contains('_') {
            violations.push(format!(
                "  {kind} (lines: {lines:?}) — contains underscore, should be: {}",
                kind.replace('_', "-")
            ));
        }
    }

    assert!(
        violations.is_empty(),
        "Snake_case err.kind values found in src/lib.rs:\n{}\n\n\
         All err.kind values must be kebab-case per AGENTS.md.",
        violations.join("\n")
    );
}

#[test]
fn error_kinds_golden_coverage() {
    let source_kinds = extract_kind_exit_codes();
    let golden = golden_path();

    if std::env::var("UPDATE_GOLDENS").is_ok() {
        let json = build_golden_json(&source_kinds);
        std::fs::create_dir_all(golden.parent().unwrap()).expect("create golden dir");
        std::fs::write(&golden, serde_json::to_string_pretty(&json).unwrap())
            .expect("write golden");
        eprintln!("[GOLDEN] Updated: {}", golden.display());
        return;
    }

    let golden_content = std::fs::read_to_string(&golden).unwrap_or_else(|err| {
        panic!(
            "Golden file missing: {}\n{err}\n\n\
             Run: UPDATE_GOLDENS=1 cargo test --test golden_error_envelope",
            golden.display(),
        )
    });

    let golden_json: serde_json::Value =
        serde_json::from_str(&golden_content).expect("parse golden JSON");
    let expected_json = build_golden_json(&source_kinds);
    assert_eq!(
        golden_json["_meta"], expected_json["_meta"],
        "Error envelope golden metadata drift detected.\n\n\
         Regenerate: UPDATE_GOLDENS=1 cargo test --test golden_error_envelope"
    );
    let golden_kinds = golden_json["kinds"].as_object().expect("kinds object");

    let mut missing_from_golden = Vec::new();
    let mut stale_in_golden = Vec::new();

    for kind in source_kinds.keys() {
        if !golden_kinds.contains_key(kind) {
            missing_from_golden.push(kind.as_str());
        }
    }

    for kind in golden_kinds.keys() {
        if !source_kinds.contains_key(kind) {
            stale_in_golden.push(kind.as_str());
        }
    }

    let mut errors = Vec::new();
    if !missing_from_golden.is_empty() {
        errors.push(format!(
            "Kinds in src/lib.rs but NOT in golden ({}):\n  {}",
            missing_from_golden.len(),
            missing_from_golden.join(", ")
        ));
    }
    if !stale_in_golden.is_empty() {
        errors.push(format!(
            "Kinds in golden but NOT in src/lib.rs ({}):\n  {}",
            stale_in_golden.len(),
            stale_in_golden.join(", ")
        ));
    }

    assert!(
        errors.is_empty(),
        "Error envelope golden drift detected:\n{}\n\n\
         Regenerate: UPDATE_GOLDENS=1 cargo test --test golden_error_envelope",
        errors.join("\n\n")
    );

    // Also verify the counts match
    assert_eq!(
        source_kinds.len(),
        golden_kinds.len(),
        "Kind count mismatch: source={}, golden={}",
        source_kinds.len(),
        golden_kinds.len()
    );
}

#[test]
fn error_kinds_exit_codes_match_golden() {
    let source_kinds = extract_kind_exit_codes();
    let golden = golden_path();

    if std::env::var("UPDATE_GOLDENS").is_ok() {
        return; // handled by error_kinds_golden_coverage
    }

    let golden_content = std::fs::read_to_string(&golden).unwrap_or_else(|err| {
        panic!(
            "Golden file missing: {}\n{err}\n\n\
             Run: UPDATE_GOLDENS=1 cargo test --test golden_error_envelope",
            golden.display(),
        )
    });

    let golden_json: serde_json::Value =
        serde_json::from_str(&golden_content).expect("parse golden JSON");
    let golden_kinds = golden_json["kinds"].as_object().expect("kinds object");

    let mut mismatches = Vec::new();
    for (kind, source_codes) in &source_kinds {
        if let Some(golden_entry) = golden_kinds.get(kind) {
            let golden_codes: Vec<i32> = golden_entry["exit_codes"]
                .as_array()
                .unwrap()
                .iter()
                .map(|v| v.as_i64().unwrap() as i32)
                .collect();

            if *source_codes != golden_codes {
                mismatches.push(format!(
                    "  {kind}: source={source_codes:?} golden={golden_codes:?}"
                ));
            }
        }
    }

    assert!(
        mismatches.is_empty(),
        "Exit code mismatches between source and golden:\n{}\n\n\
         Regenerate: UPDATE_GOLDENS=1 cargo test --test golden_error_envelope",
        mismatches.join("\n")
    );
}
