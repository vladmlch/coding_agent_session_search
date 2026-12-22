#[doc(hidden)]
pub mod archive_export;
pub(crate) mod archive_scan_normalize;
pub(crate) mod backups;
pub(crate) mod baseline;
pub(crate) mod candidate_promotion_apply;
pub(crate) mod candidate_promotion_prep;
pub(crate) mod candidate_reconstruct;
pub(crate) mod candidate_staging_core;
pub(crate) mod config_exclusion_and_semantic;
pub(crate) mod coverage_and_authority;
pub(crate) mod diag_and_onboarding_helpers;
pub(crate) mod diagnostics_status;
pub(crate) mod doctor_contracts;
pub(crate) mod doctor_forensics;
pub(crate) mod doctor_inventory_types;
pub(crate) mod doctor_policy;
pub(crate) mod doctor_run;
pub(crate) mod doctor_storage_pressure;
pub(crate) mod doctor_taxonomy;
pub(crate) mod fs_mutation_executor;
pub(crate) mod fs_mutation_guards;
pub(crate) mod health_probe;
pub(crate) mod locks_and_heartbeat;
pub(crate) mod plan_and_events;
pub(crate) mod post_repair_probes;
pub(crate) mod provenance;
pub(crate) mod quarantine_and_cleanup;
pub(crate) mod raw_mirror_amplification;
pub(crate) mod raw_mirror_backfill;
pub(crate) mod raw_mirror_verify;
pub(crate) mod read_db;
pub(crate) mod readiness;
pub(crate) mod repair_plan_and_failure_markers;
pub(crate) mod robot_output;
pub(crate) mod runs_and_subcommands;
pub(crate) mod source_inventory;
pub(crate) mod state_meta;
pub(crate) mod state_probe;
#[doc(hidden)]
pub mod support_bundle;

#[allow(unused_imports)]
pub(crate) use {
    archive_export::*, archive_scan_normalize::*, backups::*, baseline::*,
    candidate_promotion_apply::*, candidate_promotion_prep::*, candidate_reconstruct::*,
    candidate_staging_core::*, config_exclusion_and_semantic::*, coverage_and_authority::*,
    diag_and_onboarding_helpers::*, diagnostics_status::*, doctor_contracts::*,
    doctor_forensics::*, doctor_inventory_types::*, doctor_policy::*, doctor_run::*,
    doctor_storage_pressure::*, doctor_taxonomy::*, fs_mutation_executor::*, fs_mutation_guards::*,
    health_probe::*, locks_and_heartbeat::*, plan_and_events::*, post_repair_probes::*,
    provenance::*, quarantine_and_cleanup::*, raw_mirror_amplification::*, raw_mirror_backfill::*,
    raw_mirror_verify::*, read_db::*, readiness::*, repair_plan_and_failure_markers::*,
    robot_output::*, runs_and_subcommands::*, source_inventory::*, state_meta::*, state_probe::*,
    support_bundle::*,
};


#[doc(hidden)]
pub use archive_export::{
    DoctorArchiveExportCommandMode,
    DoctorArchiveExportRequest,
    DoctorArchiveExportWorkflow,
    run_doctor_archive_export_impl,
    validate_doctor_diagnostic_read_only_controls,
};

#[doc(hidden)]
pub use archive_scan_normalize::{
    run_doctor_archive_normalize_impl,
    run_doctor_archive_scan_impl,
};

#[doc(hidden)]
pub use backups::{
    DOCTOR_LEAKED_PAGES_REPAIR_BACKUP_MANIFEST_KIND,
    run_doctor_backups_impl,
    write_doctor_restore_candidate_manifest,
};

#[doc(hidden)]
pub use baseline::{
    DoctorBaselineCommandMode,
    run_doctor_baseline_impl,
};

#[doc(hidden)]
pub use candidate_promotion_apply::{
    promote_doctor_reconstruct_candidate_bundle,
};

#[doc(hidden)]
pub use candidate_promotion_prep::{
    doctor_candidate_promotion_derived_status,
    doctor_copy_regular_file_to_private_target,
    doctor_write_private_json_artifact,
};

#[doc(hidden)]
pub use candidate_reconstruct::{
    doctor_candidate_promotion_root,
};

#[doc(hidden)]
pub use candidate_staging_core::{
    doctor_candidate_id,
    doctor_candidate_live_inventory,
    doctor_candidate_root,
};

#[doc(hidden)]
pub use coverage_and_authority::{
    DoctorRuntimeSummaryInput,
    build_doctor_runtime_summary,
    doctor_fast_coverage_risk_unchecked,
};

#[doc(hidden)]
pub use crate::doctor::{
    execute_doctor_command_with_wrap,
};

#[doc(hidden)]
pub use crate::doctor_robot_docs::{
    doctor_robot_docs_body,
};

#[doc(hidden)]
pub use crate::recovery_support_bundle::{
    BundleRedactionReport,
    ExecutionMode,
    ProofLogKind,
    ProofLogLink,
    RecoverySupportBundle,
    SourceProvenance,
    SupportBundleInputs,
    SupportBundleManifest,
    build_support_bundle,
    default_redaction_policy,
};

#[doc(hidden)]
pub use diag_and_onboarding_helpers::{
    capabilities_connector_names,
    format_optional_i64,
    format_optional_u64,
    fs_dir_size,
    gather_onboarding_observation,
    public_connector_slug,
};

#[doc(hidden)]
pub use diagnostics_status::{
    diagnostics_connector_paths,
    gather_projection_signals_from_state,
    probe_daemon_runtime_for_diagnostics,
};

#[doc(hidden)]
pub use doctor_contracts::{
    DoctorActionStatus,
    DoctorEvent,
    DoctorEventLogMetadata,
    DoctorForensicBundleArtifact,
    DoctorForensicBundleMetadata,
    DoctorRepairMode,
};

#[doc(hidden)]
pub use doctor_forensics::{
    doctor_forensic_create_private_dir_all,
    doctor_now_ms,
    doctor_redacted_path,
    doctor_sqlite_sidecar_path,
};

#[doc(hidden)]
pub use doctor_inventory_types::{
    DoctorCandidateLiveInventory,
    DoctorCandidatePromotionArtifact,
    DoctorCandidatePromotionReport,
    DoctorCoverageRiskSummary,
};

#[doc(hidden)]
pub use doctor_run::{
    run_doctor_impl,
};

#[doc(hidden)]
pub use doctor_run::archive_probe::{
    doctor_archive_wide_collectors_deferred_reason,
    DoctorBoundedArchiveDbProbe,
    DoctorBoundedArchiveDbProbeOutcome,
    doctor_archive_bundle_bytes,
    doctor_archive_db_probe_hard_timeout,
    doctor_open_error_message_is_affirmative_corruption,
    run_bounded_doctor_archive_db_probe,
};

#[doc(hidden)]
pub use doctor_taxonomy::{
    DoctorArchiveReadConnection,
    DoctorAssetClass,
    DoctorAssetSafety,
    DoctorAssetSafetyClassification,
    DoctorDatabaseIntegrityProbe,
};

#[doc(hidden)]
pub use fs_mutation_executor::{
    file_blake3_hex,
};

#[doc(hidden)]
pub use health_probe::{
    DoctorFtsTableState,
    is_fsqlite_runtime_lock_sidecar,
    probe_doctor_fts_table,
    rebuild_tantivy_from_db,
    wait_with_progress,
};

#[doc(hidden)]
pub use locks_and_heartbeat::{
    CliHeartbeat,
};

#[doc(hidden)]
pub use provenance::{
    canonical_followup_source_id,
    followup_source_is_local,
    normalized_provenance_origin_host,
    normalized_provenance_origin_kind,
    normalized_provenance_source_id,
};

#[doc(hidden)]
pub use quarantine_and_cleanup::{
    DiagQuarantineArtifact,
    DiagQuarantineInspectionArtifact,
    DiagQuarantineReport,
    DiagQuarantineSummary,
    DiagQuarantinedGeneration,
    DoctorFsMutationKind,
    DoctorFsMutationReceipt,
    collect_diag_quarantine_report,
};

#[doc(hidden)]
pub use raw_mirror_backfill::{
    for_each_message_conversation_id,
};

#[doc(hidden)]
pub use read_db::{
    close_franken_cli_owner_read_db,
    close_franken_cli_read_db,
    close_franken_cli_read_db_without_checkpoint,
    fts_messages_integrity_cli_error,
    open_franken_cli_owner_read_db,
    open_franken_cli_read_db,
    open_franken_cli_read_db_with_hard_timeout,
    receive_franken_cli_read_db_open_result_with_hard_timeout,
    sqlite_header_preflight_error,
};

#[doc(hidden)]
pub use readiness::{
    ReadinessCommandRecommendation,
    build_truth_table_for_data_dir,
    build_truth_table_from_state,
    cass_dataset_command,
    print_human_readiness_section,
    readiness_command_recommendation,
    readiness_recommended_commands,
    semantic_recommended_action,
    shell_quote_arg,
};

#[doc(hidden)]
pub use robot_output::{
    apply_wrap,
    encode_structured_value,
    output_structured_value,
    robot_format_from_env,
    toon_encode_options_from_env,
};

#[doc(hidden)]
pub use runs_and_subcommands::{
    run_doctor_diff,
    run_doctor_emit_capabilities,
    run_doctor_explain,
    run_doctor_gc,
    run_doctor_ls,
    run_doctor_robot_triage,
    run_doctor_undo,
    run_doctor_watch,
};

#[doc(hidden)]
pub use source_inventory::{
    doctor_table_columns,
};

#[doc(hidden)]
pub use state_meta::{
    DEFAULT_STALE_THRESHOLD_SECS,
    cass_not_initialized,
    cass_not_initialized_explanation,
    cass_not_initialized_recommended_action,
    lexical_manifest_indexed_doc_count,
    state_db_count_json,
    state_meta_json,
    state_meta_json_for_health,
    state_meta_json_for_status,
    state_meta_json_for_strict_read,
    state_meta_json_full,
    state_meta_json_inner,
    state_meta_json_with_counts,
};

#[doc(hidden)]
pub use state_probe::{
    ActiveIndexRunDetails,
    CLI_DB_QUERY_RETRY_TIMEOUT,
    CLI_DIAG_DB_OPEN_TIMEOUT,
    STATUS_COUNT_SCAN_MAX_DB_BYTES,
    StateDbSnapshot,
    active_index_run_details,
    cli_error_json_payload,
    error_chain_indicates_active_cass_index,
    error_chain_indicates_archive_health_blocked,
    error_chain_indicates_index_disk_headroom_blocked,
    error_chain_indicates_lexical_rebuild_disk_stop,
    error_chain_indicates_orphan_fk_cleanup_blocked,
    error_chain_indicates_retryable_storage_contention,
    error_chain_indicates_unsupported_quill_writer_admission,
    index_archive_health_cli_error,
    index_disk_headroom_cli_error,
    index_orphan_fk_cleanup_cli_error,
    index_storage_contention_cli_error,
    index_unsupported_quill_writer_admission_cli_error,
    lexical_rebuild_disk_stop_cli_error,
    probe_index_run_lock,
    probe_state_db,
};

#[doc(hidden)]
pub use support_bundle::{
    DoctorSupportBundleCommandMode,
    DoctorSupportBundleRequest,
    run_doctor_support_bundle_impl,
};
#[cfg(test)]
#[path = "tests/doctor_asset_taxonomy/mod.rs"]
mod doctor_asset_taxonomy_tests;

#[cfg(all(test, unix))]
mod path_safety_tests;

#[cfg(all(test, unix))]
mod cleanup_target_safety_tests;
