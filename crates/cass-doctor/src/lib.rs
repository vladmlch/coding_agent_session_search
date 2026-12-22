#![recursion_limit = "512"]
#![cfg_attr(not(test), deny(unsafe_code))]

pub mod doctor;
pub mod doctor_recover;
pub mod lib_doctor;

pub(crate) mod doctor_chokepoint;
pub(crate) mod doctor_robot_docs;
pub(crate) mod doctor_runs;
pub(crate) mod doctor_undo;
pub(crate) mod recovery_support_bundle;

#[cfg(test)]
mod doctor_candidate_wal_tests;

#[doc(hidden)]
pub use doctor_robot_docs::doctor_robot_docs_body;
#[doc(hidden)]
pub use recovery_support_bundle::{
    BundleRedactionReport, ExecutionMode, ProofLogKind, ProofLogLink, RecoverySupportBundle,
    SourceProvenance, SupportBundleInputs, SupportBundleManifest, build_support_bundle,
    default_redaction_policy,
};

#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub mod test_support {
    pub use crate::doctor_recover::ENGINE_REPAIRS_MISSING_FTS5_SHADOW_AUTOINDEX;
    pub use crate::lib_doctor::config_exclusion_and_semantic::collect_doctor_config_exclusion_risks;
    pub use crate::lib_doctor::doctor_inventory_types::DOCTOR_STORAGE_MIN_FREE_BYTES;
    pub use crate::lib_doctor::doctor_run::archive_probe::{
        CASS_DOCTOR_FULL_PAGE_INTEGRITY_PROBE, DOCTOR_FRANKEN_DEEP_INTEGRITY_MAX_BYTES,
        doctor_archive_queryable_for_non_destructive_derived_rebuild,
        doctor_canonical_candidate_replacement_authorized,
        doctor_db_open_error_is_affirmative_integrity_failure,
        doctor_deferred_archive_recommended_action, doctor_franken_deep_integrity_skip_reason,
        doctor_franken_deep_integrity_skip_reason_for_bytes, doctor_probe_timeout_for_bundle,
    };
    pub use crate::lib_doctor::doctor_storage_pressure::{
        DoctorConfigExclusionRiskReport, DoctorFullRebuildReadinessReport,
        DoctorStoragePressureReport, build_doctor_full_rebuild_readiness,
        build_doctor_storage_pressure_report,
    };
    pub use crate::lib_doctor::doctor_taxonomy::{
        DoctorAnomaly, DoctorCheckReport, DoctorDataLossRisk, DoctorHealth,
        doctor_anomaly_for_check, doctor_check_report,
    };
    pub use crate::lib_doctor::readiness::{
        lexical_readiness_from_state, semantic_readiness_from_state,
    };
    pub use crate::lib_doctor::state_probe::{
        STATE_DB_OPEN_TIMEOUT, format_timestamp_millis_rfc3339, state_db_strict_open_error_message,
        unpublished_wal_sidecar_bytes,
    };
}
