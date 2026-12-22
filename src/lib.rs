#![recursion_limit = "512"]
// `unsafe` is denied crate-wide outside tests; the only sanctioned sites carry
// `#[allow(unsafe_code)]` + a SAFETY comment (startup env writes, unavoidable FFI per AGENTS.md).
#![cfg_attr(not(test), deny(unsafe_code))]

// Modules shared verbatim (via `#[path]`) between this crate and binaries
// spell crate-internal paths as `coding_agent_search::…`; the alias makes
// that spelling resolve inside the library too.
extern crate self as coding_agent_search;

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
#[doc(hidden)]
pub use cass_storage::__cass_franken_params;
pub use cass_storage::{bookmarks, franken_sync, raw_mirror, storage};
pub use cass_viewer_extensions::viewer_extensions;

#[cfg(unix)]
pub use cass_daemon::daemon;
pub use cass_doctor::{doctor, doctor_recover};

pub use cass_cli::{
    AgentFormat, AgentsAction, AggregateField, AggregationBucket, Aggregations, ArgumentSchema,
    CapabilitiesLimits, CapabilitiesResponse, Cli, ColorPref, CommandSchema, Commands,
    ConvExportFormat, DisplayFormat, EnvVarCapability, ExitCodeCapability, FieldAggregation,
    ImportCommand, IntrospectResponse, InvocationInterpretation, MappingsAction,
    MessageClassification, MirrorCommand, MistakeRecoveryCapability, ModelsCommand,
    PagesDeployTarget, ParsedCli, ProgressMode, ProgressResolved, QuarantineCommand,
    RebuildProfileArg, RobotTopic, SemanticSearchOptions, SourceIngestReuseCapability,
    SourcesCommand, TimeFilter, TimelineGrouping, WorkflowCapability, classify_message,
    detect_agent_format, extract_correlation_id, group_messages_for_export, parse_cli,
    register_external_subcommands, run, run_with_parsed, try_run_with_parsed_fast,
};

/// Shut down synchronous bridge runtimes cached on the calling thread.
///
/// The CLI calls this after its command future completes so Windows tears down
/// the runtimes before the CRT starts destroying thread-local storage.
#[doc(hidden)]
pub use search::quill_bridge::shutdown_thread_local_bridge_runtimes;

pub use cass_model::model::cli_error::{CliError, CliResult, RobotFormat};
pub use cass_model::model::paths::{default_data_dir, default_db_path, resolve_data_dir};

#[doc(hidden)]
pub use cass_cli::{MAX_RECORD_BYTES, MAX_WINDOW_RECORDS};

fn build_metadata() -> cass_model::dependency_pin_correlation::build_metadata::BuildMetadata {
    cass_model::dependency_pin_correlation::build_metadata::BuildMetadata {
        ingest_contract: env!("CASS_SOURCE_INGEST_CONTRACT"),
        ingest_reuse: env!("CASS_SOURCE_INGEST_REUSE") == "true",
        ingest_reuse_blocker: env!("CASS_SOURCE_INGEST_REUSE_BLOCKER"),
        build_commit: option_env!("CASS_BUILD_COMMIT"),
        build_commit_date: option_env!("CASS_BUILD_COMMIT_DATE"),
        git_sha: option_env!("VERGEN_GIT_SHA"),
    }
}

/// Register process-wide runtime hooks, delegating composition to `cass-cli`.
///
/// The compile-time metadata values are minted only by this root package's
/// build script; the registration and archive-repair hook composition live in
/// `cass-cli`, so no OnceLock state or build logic is duplicated here.
pub fn ensure_runtime_hooks_registered() {
    cass_cli::ensure_runtime_hooks_registered_with_metadata(build_metadata());
}

#[cfg(test)]
mod facade_smoke_tests {
    use super::*;

    #[test]
    fn parse_cli_smoke_through_reexported_facade() {
        let parsed = parse_cli(vec![
            "cass".to_owned(),
            "search".to_owned(),
            "probe".to_owned(),
        ])
        .expect("facade parse_cli accepts a canonical search invocation");
        assert!(parsed.cli.command.is_some());
    }

    #[test]
    fn runtime_hook_registration_is_idempotent() {
        ensure_runtime_hooks_registered();
        ensure_runtime_hooks_registered();
    }

    #[test]
    fn external_subcommand_registration_accepts_a_builder() {
        register_external_subcommands(Vec::new);
    }

    #[test]
    fn facade_type_reexports_compile() {
        let _format = RobotFormat::Json;
        let _detect_format: fn(&[html_export::Message]) -> AgentFormat = detect_agent_format;
        let _parse: fn(Vec<String>) -> CliResult<ParsedCli> = parse_cli;
        let _default_db: fn() -> std::path::PathBuf = default_db_path;
    }
}
