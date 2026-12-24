#![recursion_limit = "512"]
// `unsafe` is denied crate-wide outside tests; the only sanctioned sites carry
// `#[allow(unsafe_code)]` + a SAFETY comment (startup env writes, unavoidable FFI per AGENTS.md).
#![cfg_attr(not(test), deny(unsafe_code))]

pub use cass_model::{
    daemon_runtime_state, dependency_pin_correlation, evidence_bundle, model, perf_evidence,
    resource_plan, robot_budget_envelope, root_cause_taxonomy, search_defaults,
    subsystem_coverage_matrix, time_parser,
};

pub use cass_connectors::{connectors, source_onboarding, sources};
pub use cass_export::{conversation_view, export};
pub use cass_indexer::{connector_ingest_diagnostics, indexer, topology_budget};
pub use cass_pages::{html_export, pages, privacy_exposure};
pub use cass_search::{
    crash_replay, explainability, policy_registry, query_cost_planner, root_cause_projection,
    search, search_quality_eval,
};
pub use cass_storage::{bookmarks, franken_sync, raw_mirror, storage};

#[cfg(unix)]
pub use cass_daemon::daemon;
pub use cass_doctor::{doctor, doctor_recover};

mod followup_coordinates;
mod index_result;
pub(crate) mod recipes_robot_docs;
mod timeline_json;

#[doc(hidden)]
pub mod codex_layout_cli;
#[doc(hidden)]
pub mod codex_layout_migration;
#[doc(hidden)]
pub mod lexical_quarantine_cli;
#[doc(hidden)]
pub mod search_service;
#[doc(hidden)]
pub mod semantic_reclaim_cli;

pub(crate) mod cli_app;
pub(crate) mod cli_root;
#[allow(unused_imports)]
pub(crate) use cass_doctor::lib_doctor;

/// Shut down synchronous bridge runtimes cached on the calling thread.
///
/// The CLI calls this after its command future completes so Windows tears down
/// the runtimes before the CRT starts destroying thread-local storage.
#[doc(hidden)]
pub use cass_search::search::quill_bridge::shutdown_thread_local_bridge_runtimes;

/// Register the runtime hooks owned entirely by lower workspace crates.
///
/// This composition intentionally carries no build metadata: the root package
/// mints compile-time metadata in its build script and delegates through
/// [`ensure_runtime_hooks_registered_with_metadata`]. Calling this hook more
/// than once is harmless because the downstream registrations are OnceLocks.
pub fn ensure_runtime_hooks_registered() {
    cass_archive::archive_rebuild::register_archive_lexical_repair_hook(|db_path, data_dir| {
        cass_indexer::indexer::repair_lexical_index_from_canonical_db_for_search(
            db_path, data_dir, None,
        )
        .map(|outcome| outcome.indexed_docs)
    });
}

/// Register root-minted build metadata, then the metadata-free runtime hooks.
pub fn ensure_runtime_hooks_registered_with_metadata(
    meta: cass_model::dependency_pin_correlation::build_metadata::BuildMetadata,
) {
    cass_model::dependency_pin_correlation::build_metadata::BuildMetadata::register_idempotent(
        meta,
    );
    ensure_runtime_hooks_registered();
}

#[allow(unused_imports)]
use crate::franken_sync::compat::{
    ConnectionExt, OpenFlags as FrankenOpenFlags, RowExt,
    open_with_flags as open_franken_with_flags,
};
#[allow(unused_imports)]
use anyhow::Result;
#[allow(unused_imports)]
use base64::prelude::*;
#[allow(unused_imports)]
use chrono::Utc;
#[allow(unused_imports)]
use clap::{Arg, ArgAction, Command, CommandFactory, Parser, Subcommand, ValueEnum, ValueHint};
#[allow(unused_imports)]
use indexer::IndexOptions;
#[allow(unused_imports)]
pub(crate) use model::cli_error_kind::ErrorKind as CliErrorKind;
#[allow(unused_imports)]
use robot_budget_envelope::BudgetSnapshot;
#[allow(unused_imports)]
use serde::{Deserialize, Serialize};
#[allow(unused_imports)]
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
#[allow(unused_imports)]
use std::fs::{File, OpenOptions};
#[allow(unused_imports)]
use std::io::{self, BufRead, BufReader, IsTerminal, Read, Seek, SeekFrom, Write};
#[allow(unused_imports)]
use std::path::{Path, PathBuf};
#[allow(unused_imports)]
use std::sync::{Arc, Mutex};
#[allow(unused_imports)]
use std::time::{Duration, Instant};
#[allow(unused_imports)]
use tracing::{info, warn};
#[allow(unused_imports)]
use tracing_subscriber::{EnvFilter, layer::SubscriberExt, util::SubscriberInitExt};

pub use cass_model::model::cli_error::{CliError, CliResult, RobotFormat};
pub use cli_root::cli_types::{
    AgentsAction, AggregateField, AggregationBucket, Aggregations, ColorPref, ConvExportFormat,
    DisplayFormat, FieldAggregation, ImportCommand, MappingsAction, MirrorCommand, ModelsCommand,
    PagesDeployTarget, ProgressMode, ProgressResolved, QuarantineCommand, RebuildProfileArg,
    RobotTopic, SourcesCommand, TimelineGrouping,
};
pub use cli_root::commands::{Cli, Commands, InvocationInterpretation};
pub use cli_root::entry::{ParsedCli, parse_cli, run, run_with_parsed, try_run_with_parsed_fast};
pub use cli_root::search_filters::{SemanticSearchOptions, TimeFilter};

pub use cass_model::model::paths::{default_data_dir, default_db_path, resolve_data_dir};
pub use cli_app::introspect::capabilities::{
    ArgumentSchema, CapabilitiesLimits, CapabilitiesResponse, CommandSchema, EnvVarCapability,
    ExitCodeCapability, IntrospectResponse, MistakeRecoveryCapability, SourceIngestReuseCapability,
    WorkflowCapability,
};
pub use cli_app::introspect::clap_schema::register_external_subcommands;
pub use cli_app::view_export::message_grouping::{
    AgentFormat, MessageClassification, classify_message, detect_agent_format,
    extract_correlation_id, group_messages_for_export,
};

#[doc(hidden)]
pub use followup_coordinates::{MAX_RECORD_BYTES, MAX_WINDOW_RECORDS};

#[allow(unused_imports)]
pub(crate) use cli_app::{
    ViewWindow, cached_index_payload, doctor_archive_wide_collectors_deferred_reason,
    extract_message_timestamp, maybe_test_view_delay, normalized_source_identity_sql_expr,
    output_bounded_view_partial, run_expand, run_view, validate_followup_source_id,
};
#[allow(unused_imports)]
pub(crate) use cli_root::{
    auto_refresh_is_scratch_data_dir, cass_lexical_index_initialized,
    lexical_rebuild_progress_note, maybe_test_search_worker_delay, run_read_only_search_worker,
};
#[allow(unused_imports)]
pub(crate) use export::message_parse::{
    extract_role, extract_text_content, extract_text_content_without_tool_blocks,
    extract_tool_calls, format_as_markdown, smart_truncate, strip_flattened_tool_call_lines,
    strip_tool_marker,
};
#[allow(unused_imports)]
pub(crate) use lib_doctor::{
    DEFAULT_STALE_THRESHOLD_SECS, DOCTOR_LEAKED_PAGES_REPAIR_BACKUP_MANIFEST_KIND,
    DoctorCandidateLiveInventory, DoctorCandidatePromotionReport, DoctorRuntimeSummaryInput,
    build_doctor_runtime_summary, build_truth_table_for_data_dir, build_truth_table_from_state,
    canonical_followup_source_id, cass_not_initialized, cass_not_initialized_recommended_action,
    cli_error_json_payload, diagnostics_connector_paths, doctor_candidate_id,
    doctor_candidate_live_inventory, doctor_candidate_promotion_derived_status,
    doctor_candidate_promotion_root, doctor_candidate_root,
    doctor_copy_regular_file_to_private_target, doctor_fast_coverage_risk_unchecked,
    doctor_forensic_create_private_dir_all, doctor_now_ms,
    doctor_open_error_message_is_affirmative_corruption, doctor_redacted_path,
    doctor_sqlite_sidecar_path, doctor_write_private_json_artifact, encode_structured_value,
    file_blake3_hex, followup_source_is_local, is_fsqlite_runtime_lock_sidecar,
    normalized_provenance_origin_host, normalized_provenance_origin_kind,
    normalized_provenance_source_id, promote_doctor_reconstruct_candidate_bundle,
    robot_format_from_env, run_doctor_archive_normalize_impl, run_doctor_archive_scan_impl,
    run_doctor_backups_impl, run_doctor_impl, state_meta_json_for_health,
    write_doctor_restore_candidate_manifest,
};
#[allow(unused_imports)]
pub(crate) use model::cli_error::WrapConfig;
#[allow(unused_imports)]
pub(crate) use model::paths::{
    default_data_dir_with_source, normalize_path_identity, path_identities_match,
    stored_path_identity_matches,
};
#[allow(unused_imports)]
pub(crate) use storage::sqlite::open_and_locks::bounded_canonical_db_corruption_probe;
