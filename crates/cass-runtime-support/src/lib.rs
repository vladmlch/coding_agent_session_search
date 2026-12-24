//! Shared machine-responsiveness governor and bounded child-process helpers
//! for CASS.
//!
//! This crate isolates runtime infrastructure previously bundled inside
//! `cass-connectors`, keeping it free of `franken-agent-detection`,
//! `cass-connectors`, and `frankensearch` dependencies.

pub mod child_process;
pub mod host_responsiveness;

pub use child_process::{configure_child_process_group, wait_for_child_output_with_limit};
pub use host_responsiveness::{
    GovernorConfig, GovernorDecision, GovernorDecisionReason, GovernorTelemetry, HealthReader,
    HealthSnapshot, MachinePressure, MemoryTotal, ProcHealthReader, ResourcePolicyTelemetry,
    UserIdleGate, available_memory_bytes, current_capacity_pct,
    default_reserved_cores_for_available, disabled_via_env, effective_inflight_byte_limit,
    effective_worker_count, machine_pressure_now, memory_total, next_capacity,
    process_resident_memory_bytes, scale_inflight_byte_limit, scale_worker_count,
    scale_worker_count_with_policy, telemetry_snapshot_passive, total_memory_bytes,
    user_idle_gate,
};

#[cfg(test)]
pub(crate) fn test_sanitize_cass_env(command: &mut std::process::Command) -> &mut std::process::Command {
    let mut keys: Vec<std::ffi::OsString> = std::env::vars_os()
        .filter_map(|(k, _)| {
            k.to_str()
                .is_some_and(|s| s.starts_with("CASS_"))
                .then_some(k)
        })
        .collect();
    for (k, _) in command.get_envs() {
        if k.to_str().is_some_and(|s| s.starts_with("CASS_")) {
            keys.push(k.to_os_string());
        }
    }
    for key in keys {
        command.env_remove(key);
    }
    command
}
