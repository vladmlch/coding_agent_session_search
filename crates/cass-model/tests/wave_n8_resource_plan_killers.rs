use cass_model::resource_plan::text_filters::{
    is_hard_message_noise, is_skill_injection, is_tool_acknowledgement,
};
use cass_model::resource_plan::{render_resource_plan_fixture, validate_action_filter};
use cass_model::search_defaults::{
    expected_vector_space_revision, resolve_limit, resolve_mode, resolve_timeout_ms,
};
use serde_json::json;

#[test]
fn text_filters_skill_injection_covers_every_disjunct_and_conjunct() {
    assert!(!is_skill_injection(
        "Normal assistant text about indexing and storage."
    ));
    assert!(is_skill_injection("Base directory for this skill: /tmp/x"));
    assert!(is_skill_injection("<system-reminder>do not leak</system-reminder>"));
    assert!(is_skill_injection(
        "The following skills are available for use with the Skill tool:"
    ));
    assert!(is_skill_injection("<!-- skillInjection: header -->"));

    assert!(is_skill_injection(
        "skillInjection: enabled matchedSkills: [a]"
    ));
    assert!(!is_skill_injection("skillInjection: enabled without list"));
    assert!(!is_skill_injection("matchedSkills: [a] without marker"));
}

#[test]
fn text_filters_tool_acknowledgement_enforces_length_role_and_prefix_rules() {
    assert!(!is_tool_acknowledgement(None, ""));
    assert!(!is_tool_acknowledgement(Some("tool"), "   \t\n  "));

    let prefix = "successfully wrote to /";
    let at_limit = format!("{prefix}{}", "a".repeat(200 - prefix.len()));
    let over_limit = format!("{prefix}{}", "a".repeat(201 - prefix.len()));
    assert_eq!(at_limit.len(), 200);
    assert_eq!(over_limit.len(), 201);
    assert!(is_tool_acknowledgement(Some("user"), &at_limit));
    assert!(!is_tool_acknowledgement(Some("user"), &over_limit));

    assert!(is_tool_acknowledgement(Some("user"), "File written"));
    assert!(is_tool_acknowledgement(None, "no matches found"));
    assert!(is_tool_acknowledgement(Some("tool"), "no changes made"));
    assert!(is_tool_acknowledgement(Some("tool"), "already up to date"));
    assert!(is_tool_acknowledgement(Some("tool"), "up to date"));
    assert!(is_tool_acknowledgement(Some("tool"), "no changes"));
    assert!(!is_tool_acknowledgement(Some("user"), "no changes made"));
    assert!(!is_tool_acknowledgement(None, "already up to date"));

    assert!(is_tool_acknowledgement(
        Some("user"),
        "successfully wrote to /tmp/out.txt"
    ));
    assert!(is_tool_acknowledgement(
        None,
        "successfully updated the config file"
    ));
    assert!(is_tool_acknowledgement(
        Some("user"),
        "successfully deleted /tmp/stale"
    ));
    assert!(is_tool_acknowledgement(
        Some("user"),
        "successfully saved file"
    ));
    assert!(is_tool_acknowledgement(
        Some("tool"),
        "successfully created item"
    ));
    assert!(is_tool_acknowledgement(
        Some("tool"),
        "successfully applied changes"
    ));
    assert!(is_tool_acknowledgement(Some("tool"), "applied patch"));
    assert!(is_tool_acknowledgement(Some("TOOL"), "  PATCH APPLIED  "));
    assert!(!is_tool_acknowledgement(
        Some("user"),
        "successfully created item"
    ));
    assert!(!is_tool_acknowledgement(
        Some("user"),
        "successfully applied changes"
    ));
    assert!(!is_tool_acknowledgement(Some("user"), "applied patch"));
    assert!(!is_tool_acknowledgement(None, "patch applied"));

    assert!(!is_tool_acknowledgement(
        Some("tool"),
        "Error: failed to write /tmp/out.txt"
    ));
}

#[test]
fn text_filters_hard_message_noise_combines_empty_and_tool_ack() {
    assert!(is_hard_message_noise(None, ""));
    assert!(is_hard_message_noise(Some("assistant"), "   \n  "));
    assert!(is_hard_message_noise(
        Some("tool"),
        "successfully applied changes"
    ));
    assert!(!is_hard_message_noise(
        Some("user"),
        "Please explain the storage transaction model."
    ));
    assert!(!is_hard_message_noise(
        Some("tool"),
        "Error: connection refused"
    ));
}

#[test]
fn resource_plan_validate_action_filter_handles_none_normalization_and_unknown() {
    assert_eq!(validate_action_filter(None), Ok(None));
    assert_eq!(
        validate_action_filter(Some("  FULL_INDEX  ")),
        Ok(Some("full-index".to_string()))
    );
    assert_eq!(
        validate_action_filter(Some("semantic_backfill")),
        Ok(Some("semantic-backfill".to_string()))
    );
    assert_eq!(
        validate_action_filter(Some("model-install")),
        Ok(Some("model-install".to_string()))
    );
    assert_eq!(
        validate_action_filter(Some("html_export")),
        Ok(Some("html-export".to_string()))
    );
    assert_eq!(
        validate_action_filter(Some("support-capsule")),
        Ok(Some("support-capsule".to_string()))
    );

    let err = validate_action_filter(Some("definitely_unknown_action_wave_n8"))
        .expect_err("unknown action filter must return Err");
    assert!(err.contains("full-index"), "err should list expected actions: {err}");
}

#[test]
fn resource_plan_render_fixture_enforces_estimates_filtering_and_contract() {
    let mut base = render_resource_plan_fixture("wave-n8-fixture", None, None);
    let mut repeat = render_resource_plan_fixture("wave-n8-fixture", None, None);

    assert_eq!(base["schema_version"], "cass.guide.resource_plan.v2");
    assert_eq!(base["status"], "partial");
    assert_eq!(base["summary"]["plan_count"], 5);
    assert_eq!(base["summary"]["warning_count"], 16);
    assert_eq!(base["summary"]["partial_input_count"], 6);
    assert_eq!(base["mutation_contract"]["read_only"], true);
    assert_eq!(base["mutation_contract"]["mutates_files"], false);
    assert_eq!(base["privacy"]["contains_secrets"], false);

    let plans = base["plans"].as_array().expect("plans array");
    assert_eq!(plans.len(), 5);
    assert_eq!(plans[0]["action"], "full-index");
    assert_eq!(plans[0]["estimated_work_units"], 164);
    assert_eq!(plans[0]["peak_memory_mb"], 736);
    assert_eq!(plans[0]["disk_write_mb"], 256);
    assert_eq!(plans[0]["estimated_duration"]["p50_seconds"], 492);
    assert_eq!(plans[0]["estimated_duration"]["p95_seconds"], 1014);
    assert_eq!(plans[1]["action"], "semantic-backfill");
    assert_eq!(plans[1]["estimated_work_units"], 232);
    assert_eq!(plans[1]["peak_memory_mb"], 1920);
    assert_eq!(plans[2]["action"], "model-install");
    assert_eq!(plans[2]["estimated_work_units"], 25);
    assert_eq!(plans[3]["action"], "html-export");
    assert_eq!(plans[3]["estimated_work_units"], 18);
    assert_eq!(plans[4]["action"], "support-capsule");
    assert_eq!(plans[4]["estimated_work_units"], 9);

    // Strip volatile timestamp and verify exact structural determinism.
    base["_meta"].as_object_mut().unwrap().remove("generated_at");
    repeat["_meta"].as_object_mut().unwrap().remove("generated_at");
    assert_eq!(base, repeat);

    // Action filter narrows to exactly the requested action.
    let filtered = render_resource_plan_fixture("wave-n8-fixture", None, Some("full-index"));
    assert_eq!(filtered["summary"]["plan_count"], 1);
    assert_eq!(filtered["plans"].as_array().unwrap().len(), 1);
    assert_eq!(filtered["plans"][0]["action"], "full-index");
}

#[test]
fn search_defaults_resolve_timeout_ms_enforces_precedence_zero_and_errors() {
    let (builtin_val, src_builtin) =
        resolve_timeout_ms(None, None, None).expect("builtin timeout");
    let (cli_val, src_cli) =
        resolve_timeout_ms(Some(500), Some("900"), Some(1200)).expect("cli timeout");
    let (env_val, src_env) =
        resolve_timeout_ms(None, Some("900"), Some(1200)).expect("env timeout");
    let (env_fallthrough_val, src_env_fallthrough) =
        resolve_timeout_ms(None, Some("   "), Some(1200)).expect("empty env falls through");
    let (cfg_val, src_cfg) = resolve_timeout_ms(None, None, Some(1200)).expect("config timeout");

    assert_eq!(cli_val, Some(500));
    assert_eq!(env_val, Some(900));
    assert_eq!(env_fallthrough_val, Some(1200));
    assert_eq!(cfg_val, Some(1200));
    assert_eq!(src_env_fallthrough, src_cfg);
    assert_ne!(src_cli, src_env);
    assert_ne!(src_env, src_cfg);
    assert_ne!(src_cfg, src_builtin);
    assert_ne!(src_cli, src_builtin);
    let _ = builtin_val;

    assert_eq!(
        resolve_timeout_ms(Some(0), Some("900"), Some(1200)).expect("cli zero"),
        (None, src_cli)
    );
    assert_eq!(
        resolve_timeout_ms(None, Some("0"), Some(1200)).expect("env zero"),
        (None, src_env)
    );
    assert_eq!(
        resolve_timeout_ms(None, None, Some(0)).expect("config zero"),
        (None, src_cfg)
    );

    assert!(resolve_timeout_ms(None, Some("not-a-number"), Some(1200)).is_err());
    assert!(resolve_timeout_ms(None, Some("-10"), None).is_err());
}

#[test]
fn search_defaults_resolve_limit_enforces_explicitness_precedence_and_errors() {
    let (cli_val, src_cli) =
        resolve_limit(25, true, Some("50"), Some(75)).expect("explicit cli limit");
    let (env_val, src_env) =
        resolve_limit(25, false, Some("50"), Some(75)).expect("env limit beats implicit cli");
    let (env_fallthrough_val, src_env_fallthrough) =
        resolve_limit(25, false, Some("  "), Some(75)).expect("empty env falls through");
    let (cfg_val, src_cfg) =
        resolve_limit(25, false, None, Some(75)).expect("config limit beats implicit cli");
    let (builtin_val, src_builtin) =
        resolve_limit(25, false, None, None).expect("implicit cli fallback");

    assert_eq!(cli_val, 25);
    assert_eq!(env_val, 50);
    assert_eq!(env_fallthrough_val, 75);
    assert_eq!(cfg_val, 75);
    assert_eq!(builtin_val, 25);
    assert_eq!(src_env_fallthrough, src_cfg);
    assert_ne!(src_cli, src_env);
    assert_ne!(src_env, src_cfg);
    assert_ne!(src_cfg, src_builtin);

    assert!(resolve_limit(25, false, Some("abc"), Some(75)).is_err());
    assert!(resolve_limit(25, false, Some("-1"), None).is_err());
}

#[test]
fn search_defaults_resolve_mode_normalizes_case_enforces_precedence_and_errors() {
    let (builtin_val, src_builtin) = resolve_mode(None, None, None).expect("builtin mode");
    let (cli_val, src_cli) =
        resolve_mode(Some("LEXICAL"), Some("semantic"), Some("hybrid")).expect("cli mode");
    let (env_val, src_env) =
        resolve_mode(None, Some("SeMaNtIc"), Some("hybrid")).expect("env mode");
    let (env_fallthrough_val, src_env_fallthrough) =
        resolve_mode(None, Some(""), Some("HYBRID")).expect("empty env falls through");
    let (cfg_val, src_cfg) = resolve_mode(None, None, Some("HYBRID")).expect("config mode");

    assert_eq!(builtin_val, None);
    assert_eq!(cli_val.as_deref(), Some("lexical"));
    assert_eq!(env_val.as_deref(), Some("semantic"));
    assert_eq!(env_fallthrough_val.as_deref(), Some("hybrid"));
    assert_eq!(cfg_val.as_deref(), Some("hybrid"));
    assert_eq!(src_env_fallthrough, src_cfg);
    assert_ne!(src_cli, src_env);
    assert_ne!(src_env, src_cfg);
    assert_ne!(src_cfg, src_builtin);

    assert!(resolve_mode(Some("unknown"), None, None).is_err());
    assert!(resolve_mode(None, Some("vector-only"), None).is_err());
    assert!(resolve_mode(None, None, Some("invalid")).is_err());
}

#[test]
fn search_defaults_expected_vector_space_revision_unknown_ids_return_none() {
    assert_eq!(expected_vector_space_revision(""), None);
    assert_eq!(
        expected_vector_space_revision("__nonexistent_embedder_wave_n8__"),
        None
    );
    assert_eq!(
        expected_vector_space_revision("unknown"),
        expected_vector_space_revision("unknown")
    );
}
