//! Additive Viewer adapter; the existing `cass` binary is unchanged.
//! Strictly read-only by default; the narrow `cass_owned_queries_v1` write
//! lane requires the explicit local `--enable-viewer-writes` opt-in, and
//! the Task-12 committed-change push channel requires the explicit local
//! `--enable-viewer-events` opt-in (loopback TCP listener plus a
//! `<db>.viewer_events.addr` endpoint sidecar; journal replay is truth).
#![forbid(unsafe_code)]

fn main() -> std::process::ExitCode {
    cass_model::dependency_pin_correlation::build_metadata::BuildMetadata::register_idempotent(
        cass_model::dependency_pin_correlation::build_metadata::BuildMetadata {
            ingest_contract: "viewer-bridge-standalone",
            ingest_reuse: false,
            ingest_reuse_blocker: "viewer-bridge-standalone",
            build_commit: option_env!("CASS_BUILD_COMMIT"),
            build_commit_date: option_env!("CASS_BUILD_COMMIT_DATE"),
            git_sha: option_env!("CASS_BUILD_COMMIT"),
        },
    );
    cass_viewer_bridge::viewer_bridge::run(std::env::args_os().collect())
}
