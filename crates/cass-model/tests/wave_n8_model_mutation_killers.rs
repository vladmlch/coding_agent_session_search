//! Wave N.8 permanent mutation-killing & defect-regression test suite for cass-model.

use cass_model::daemon_runtime_state::{DaemonRuntimeState, SearcherCacheMetrics};
use cass_model::model::origin_identity::normalized_index_origin_host;
use cass_model::model::paths::{
    normalize_path_identity, path_identities_match, resolve_data_dir, same_directory,
    stored_path_identity_matches,
};
use cass_model::resource_plan::text_filters::is_skill_injection;

/// Permanent regression test for CASS-DEF-01:
/// POSIX symlink/.. must resolve through the symlink target BEFORE folding `..`,
/// rather than lexically popping the symlink component.
#[cfg(unix)]
#[test]
fn n8_normalize_path_identity_resolves_posix_symlink_parent_dir() {
    use std::os::unix::fs::symlink;

    let tmp = tempfile::tempdir().unwrap();
    let dir_a = tmp.path().join("a");
    let dir_x_y = tmp.path().join("x/y");
    let dir_x_z = tmp.path().join("x/z");
    std::fs::create_dir_all(&dir_a).unwrap();
    std::fs::create_dir_all(&dir_x_y).unwrap();
    std::fs::create_dir_all(&dir_x_z).unwrap();

    let sym = dir_a.join("sym");
    symlink(&dir_x_y, &sym).unwrap();

    // POSIX: /tmp/.../a/sym/../z -> /tmp/.../x/z (NOT /tmp/.../a/z!)
    let via_sym = sym.join("..").join("z");
    let resolved = normalize_path_identity(&via_sym);
    let expected = dunce::canonicalize(&dir_x_z).unwrap();
    assert_eq!(
        resolved, expected,
        "symlink/.. must resolve through symlink target to x/z, not lexically to a/z"
    );
    assert!(path_identities_match(&via_sym, &dir_x_z));
    assert!(stored_path_identity_matches(
        expected.to_str().unwrap(),
        &via_sym
    ));
}

/// Kills M8-SEM-CASS-01 & M8-SEM-CASS-02: resolve_data_dir and same_directory contracts.
#[test]
fn n8_resolve_data_dir_and_same_directory_contracts() {
    let tmp = tempfile::tempdir().unwrap();
    let custom_dir = tmp.path().join("custom_cass_data");
    std::fs::create_dir_all(&custom_dir).unwrap();
    let other_dir = tmp.path().join("other_dir");
    std::fs::create_dir_all(&other_dir).unwrap();

    assert!(same_directory(&custom_dir, &custom_dir));
    assert!(!same_directory(&custom_dir, &other_dir));

    let db_path = custom_dir.join("agent_search.db");
    let resolved = resolve_data_dir(&None, Some(&db_path));
    assert_eq!(
        resolved, custom_dir,
        "--db outside default dir must redirect data_dir to db parent"
    );

    let explicit = Some(other_dir.clone());
    assert_eq!(
        resolve_data_dir(&explicit, Some(&db_path)),
        other_dir,
        "explicit --data-dir must take precedence over --db"
    );
}

/// Kills M8-SEM-CASS-04: skill injection filter markers including <system-reminder>.
#[test]
fn n8_is_skill_injection_detects_all_markers_and_allows_plain_text() {
    assert!(is_skill_injection("Base directory for this skill: /opt/skills"));
    assert!(is_skill_injection("<system-reminder>Internal note</system-reminder>"));
    assert!(is_skill_injection(
        "The following skills are available for use with the Skill tool:"
    ));
    assert!(is_skill_injection("skillInjection: true matchedSkills: [a]"));
    assert!(is_skill_injection("<!-- skillInjection: v1 -->"));
    assert!(!is_skill_injection("Normal user question about Rust lifetimes"));
    assert!(!is_skill_injection("skillInjection without matched key"));
}

/// Kills surviving mutants in DaemonRuntimeState::is_usable and SearcherCacheMetrics.
#[test]
fn n8_daemon_runtime_state_usability_and_metrics_totals() {
    assert!(DaemonRuntimeState::Ok.is_usable());
    assert!(!DaemonRuntimeState::NotRunning.is_usable());
    assert!(!DaemonRuntimeState::StaleLock.is_usable());
    assert!(!DaemonRuntimeState::StaleSocket.is_usable());
    assert!(!DaemonRuntimeState::Unresponsive.is_usable());
    assert!(!DaemonRuntimeState::GhostProcess.is_usable());

    let m = SearcherCacheMetrics::default();
    assert_eq!(m.total(), 0);
}

/// Kills surviving mutant in normalized_index_origin_host.
#[test]
fn n8_normalized_index_origin_host_trims_and_preserves_case() {
    assert_eq!(
        normalized_index_origin_host(Some("  Example.COM  ")),
        Some("Example.COM".to_string())
    );
    assert_eq!(normalized_index_origin_host(Some("   ")), None);
    assert_eq!(normalized_index_origin_host(None), None);
}

#[test]
fn n8_is_tool_acknowledgement_and_hard_noise_contracts() {
    use cass_model::resource_plan::text_filters::{is_hard_message_noise, is_tool_acknowledgement};

    assert!(!is_tool_acknowledgement(Some("tool"), ""));
    assert!(!is_tool_acknowledgement(Some("tool"), "   
	 "));
    assert!(is_hard_message_noise(Some("tool"), "   "));

    // Exact 200-char boundary vs 201-char
    let ok_200 = format!("successfully wrote to /tmp/{}", "a".repeat(200 - "successfully wrote to /tmp/".len()));
    assert_eq!(ok_200.len(), 200);
    assert!(is_tool_acknowledgement(Some("assistant"), &ok_200));
    let too_long_201 = format!("{ok_200}b");
    assert_eq!(too_long_201.len(), 201);
    assert!(!is_tool_acknowledgement(Some("assistant"), &too_long_201));

    // Short acknowledgements regardless of role
    for s in ["ok", "OK.", "okay", "done!", "got it.", "ack", "acknowledged", "confirmed", "completed", "complete."] {
        assert!(is_tool_acknowledgement(Some("assistant"), s), "expected ack: {s}");
        assert!(is_hard_message_noise(Some("assistant"), s));
    }

    // short_tool_ack requires tool role OR "file" OR "match"
    assert!(is_tool_acknowledgement(Some("  TOOL  "), "no changes made"));
    assert!(!is_tool_acknowledgement(Some("user"), "no changes made"));
    assert!(is_tool_acknowledgement(Some("assistant"), "file written"));
    assert!(is_tool_acknowledgement(Some("assistant"), "no matches found"));
    assert!(is_tool_acknowledgement(Some("tool"), "already up to date"));
    assert!(!is_tool_acknowledgement(Some("user"), "up to date"));

    // prefixed_tool_ack requires tool role OR '/' OR 'file'
    assert!(is_tool_acknowledgement(Some("assistant"), "Successfully wrote to src/lib.rs"));
    assert!(is_tool_acknowledgement(Some("assistant"), "successfully saved file config"));
    assert!(is_tool_acknowledgement(Some("tool"), "successfully updated config"));
    assert!(!is_tool_acknowledgement(Some("user"), "successfully updated config"));
    assert!(is_tool_acknowledgement(Some("assistant"), "applied patch to a/b.rs"));
    assert!(is_tool_acknowledgement(Some("tool"), "patch applied cleanly"));
    assert!(!is_tool_acknowledgement(Some("user"), "Here is the detailed architecture analysis."));
    assert!(!is_hard_message_noise(Some("user"), "Here is the detailed architecture analysis."));
}

#[test]
fn n8_is_skill_injection_conjunction_and_individual_markers() {
    assert!(is_skill_injection("Base directory for this skill: /tmp/foo"));
    assert!(is_skill_injection("prefix <system-reminder> hello"));
    assert!(is_skill_injection("The following skills are available for use with the Skill tool:"));
    assert!(is_skill_injection("<!-- skillInjection: true -->"));
    assert!(is_skill_injection("skillInjection: enabled, matchedSkills: [a]"));
    // Conjunction boundary: each half alone must NOT trigger
    assert!(!is_skill_injection("skillInjection: enabled without second key"));
    assert!(!is_skill_injection("matchedSkills: [a] without first key"));
    assert!(!is_skill_injection("normal conversation message"));
}

#[test]
fn n8_expected_vector_space_revision_all_embedders() {
    use cass_model::search_defaults::{
        expected_vector_space_revision, HASH_VECTOR_SPACE_REVISION, MINILM_VECTOR_SPACE_REVISION,
        MULTILINGUAL_MINILM_VECTOR_SPACE_REVISION,
    };

    assert_eq!(
        expected_vector_space_revision("minilm-384"),
        Some(MINILM_VECTOR_SPACE_REVISION)
    );
    assert_eq!(
        expected_vector_space_revision("multilingual-minilm-384"),
        Some(MULTILINGUAL_MINILM_VECTOR_SPACE_REVISION)
    );
    assert_eq!(
        expected_vector_space_revision("fnv1a-384"),
        Some(HASH_VECTOR_SPACE_REVISION)
    );
    assert_eq!(expected_vector_space_revision("unknown-embedder"), None);
    assert_eq!(expected_vector_space_revision(""), None);
}
