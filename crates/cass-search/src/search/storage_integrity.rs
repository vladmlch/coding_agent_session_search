// Some contract helpers are projected only by fleet/support-bundle follow-ons;
// retain them while the live doctor/status/search probes share this module.
#![allow(dead_code)]

//! Storage-integrity diagnostic taxonomy and JSON contract (bead
//! cass-fleet-resilience-20260608-uojcg.14.1).
//!
//! Storage failures surface today as scattered symptoms — OpenRead cursor
//! errors, integrity-check failures, stale WAL/SHM sidecars, schema-version
//! drift, busy locks, FTS metadata mismatch, legacy-DB readability problems,
//! unsafe SQL construction, and zero-result regressions — with no shared
//! vocabulary. Without one, doctor/status give generic "stale index" advice
//! when the operator actually needs archive-risk handling.
//!
//! This module defines the single contract every storage surface (health,
//! status, doctor, triage, fleet, search metadata, support bundles) projects:
//! a [`StorageState`], a [`SourceOfTruthRisk`], an [`ArchiveReadability`],
//! and the [`StorageCheck`]s attempted (each carrying `elapsed_ms`,
//! `timed_out`, an optional `skipped_reason`, and whether it is read-only).
//! [`StorageIntegrityReport::derive`] computes the source-of-truth risk from
//! the state so robot JSON and human summaries agree.
//!
//! The schema and its dedicated read-only refinements live together here so
//! doctor/status/search cannot drift into different classifications. Probe SQL
//! uses bound parameters for variable values and avoids raw `File::open` +
//! `close` on live database inodes so in-process POSIX `fcntl` locks are never
//! dropped.
//! All enums serialize as snake_case, matching the readiness vocabulary; the
//! associated root-cause family reuses
//! [`cass_model::root_cause_taxonomy::RootCauseFamily`].

use serde::{Deserialize, Serialize};

use crate::root_cause_taxonomy::RootCauseFamily;

/// Results from the dedicated, read-only probes required to distinguish the
/// four storage states that db-open/index-readiness signals alone cannot prove.
///
/// In particular, `busy_or_locked` is set only after observing a typed
/// `FrankenError` classified by `contention_diagnostics`; a generic CLI
/// `retryable` hint is deliberately not an input. Likewise, sidecar presence
/// is not enough for `wal_sidecar_suspect`: the probe requires an orphaned SHM
/// or a structurally malformed non-empty WAL.
#[derive(Debug, Clone, Default)]
#[doc(hidden)]
pub struct DedicatedStorageProbe {
    pub busy_or_locked: bool,
    pub schema_drift: bool,
    pub legacy_interop_failed: bool,
    pub wal_sidecar_suspect: bool,
    /// The main file has a structurally plausible SQLite header. This is not
    /// an integrity verdict; it only prevents a broken arbitrary file from
    /// being relabeled when a malformed sidecar happens to coexist with it.
    pub main_db_header_plausible: bool,
    pub checks_attempted: Vec<StorageCheck>,
}

/// The storage-engine integrity state. `Ok` and the failure modes the report
/// enumerated; `UnknownDeferred` is the explicit fallback when a check could
/// not run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[doc(hidden)]
pub enum StorageState {
    /// All attempted checks passed.
    Ok,
    /// Only derived assets drifted; the canonical DB itself is intact.
    DerivedOnlyDrift,
    /// The DB is busy or locked by another writer.
    BusyOrLocked,
    /// A WAL/SHM sidecar is suspect (stale, orphaned, or size-inconsistent).
    WalSidecarSuspect,
    /// The on-disk schema version drifted from the expected contract.
    SchemaDrift,
    /// A cursor/OpenRead operation failed.
    OpenreadFailed,
    /// An integrity / `PRAGMA integrity_check`-class check failed.
    IntegrityFailed,
    /// A legacy database could not be read by the current engine.
    LegacyInteropFailed,
    /// FTS metadata is missing or inconsistent.
    FtsMetadataFailed,
    /// An unsafe SQL construction / query shape (bind-risk) was detected.
    UnsafeSqlShape,
    /// A check could not run and the verdict is deferred — never omit it.
    UnknownDeferred,
    /// The archive opened and bounded reads worked, but NO structural
    /// integrity probe ran on this surface and no still-valid cached
    /// attestation exists (#331). Distinct from `Ok`, which is reserved for
    /// a passed structural check (live or fingerprint-matched cached): a
    /// lightweight surface that only proved "db_open succeeded" must not
    /// synthesize a definitive `ok` verdict from openability alone.
    Unchecked,
}

/// Risk to the canonical source of truth implied by the storage state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[doc(hidden)]
pub enum SourceOfTruthRisk {
    None,
    Low,
    Medium,
    High,
    Unknown,
}

/// Whether the canonical archive could be read during the diagnostic.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[doc(hidden)]
pub enum ArchiveReadability {
    Readable,
    PartiallyReadable,
    Unreadable,
    NotChecked,
    TimedOut,
}

/// One diagnostic check that was attempted (or skipped).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[doc(hidden)]
pub struct StorageCheck {
    /// Stable check name (snake_case), e.g. `open_read`, `integrity_check`.
    pub name: String,
    pub elapsed_ms: i64,
    pub timed_out: bool,
    /// Why the check was skipped, when it was. `None` when it ran.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skipped_reason: Option<String>,
    /// Whether the check only reads (never mutates) the archive — true for
    /// every diagnostic probe; repairs are not checks.
    pub read_only: bool,
}

impl StorageCheck {
    /// A read-only check that ran to completion.
    #[doc(hidden)]
    pub fn ran(name: impl Into<String>, elapsed_ms: i64) -> Self {
        Self {
            name: name.into(),
            elapsed_ms,
            timed_out: false,
            skipped_reason: None,
            read_only: true,
        }
    }

    /// A read-only check that timed out.
    #[doc(hidden)]
    pub fn timed_out(name: impl Into<String>, elapsed_ms: i64) -> Self {
        Self {
            name: name.into(),
            elapsed_ms,
            timed_out: true,
            skipped_reason: None,
            read_only: true,
        }
    }

    /// A check that was skipped with a reason.
    #[doc(hidden)]
    pub fn skipped(name: impl Into<String>, reason: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            elapsed_ms: 0,
            timed_out: false,
            skipped_reason: Some(reason.into()),
            read_only: true,
        }
    }
}

impl StorageState {
    /// The default source-of-truth risk implied by this state. Conservative:
    /// anything that prevents trusting/reading the canonical rows is high;
    /// derived-only / FTS issues are low because the canonical rows survive.
    #[doc(hidden)]
    pub fn default_risk(self) -> SourceOfTruthRisk {
        match self {
            Self::Ok => SourceOfTruthRisk::None,
            Self::FtsMetadataFailed | Self::DerivedOnlyDrift | Self::BusyOrLocked => {
                SourceOfTruthRisk::Low
            }
            Self::WalSidecarSuspect
            | Self::SchemaDrift
            | Self::LegacyInteropFailed
            | Self::UnsafeSqlShape => SourceOfTruthRisk::Medium,
            Self::OpenreadFailed | Self::IntegrityFailed => SourceOfTruthRisk::High,
            Self::UnknownDeferred | Self::Unchecked => SourceOfTruthRisk::Unknown,
        }
    }

    /// The root-cause family this state attributes to. Storage states map to
    /// `RootCauseFamily::FrankensqliteStorage` except the explicit deferred fallback.
    #[doc(hidden)]
    pub fn root_cause_family(self) -> RootCauseFamily {
        match self {
            Self::UnknownDeferred | Self::Unchecked => RootCauseFamily::Unknown,
            _ => RootCauseFamily::FrankensqliteStorage,
        }
    }

    /// Whether ordinary search can still trust the canonical rows.
    #[doc(hidden)]
    pub fn canonical_trustworthy(self) -> bool {
        !matches!(self, Self::OpenreadFailed | Self::IntegrityFailed)
    }
}

/// One diagnostic check that a surface deliberately did NOT attempt, with the
/// reason — the explicit probe-coverage complement of `checks_attempted`
/// (#331: "a false definitive success is worse than an explicit unchecked").
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[doc(hidden)]
pub struct StorageCheckNotAttempted {
    pub name: String,
    pub reason: String,
}

/// The storage-integrity report every surface projects.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[doc(hidden)]
pub struct StorageIntegrityReport {
    pub storage_state: StorageState,
    pub source_of_truth_risk: SourceOfTruthRisk,
    pub archive_readability: ArchiveReadability,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub checks_attempted: Vec<StorageCheck>,
    /// Checks this surface knows about but deliberately did not run (#331),
    /// e.g. `quick_check` on the lightweight status budget.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub checks_not_attempted: Vec<StorageCheckNotAttempted>,
    /// Where the structural-integrity verdict came from: `live` (a probe ran
    /// on this surface), `cached` (a fingerprint-matched attestation from an
    /// earlier doctor/index probe), or `none` (no structural evidence).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attestation_source: Option<String>,
    /// Wall-clock ms timestamp of the cached attestation, when one was used.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attested_at_ms: Option<i64>,
    /// Depth of the attested structural check (`quick_check` /
    /// `integrity_check`), when a cached attestation was used.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attestation_check_depth: Option<String>,
    /// Stable, non-sensitive digest of the DB/WAL stat tuple the attestation
    /// covers. This lets operators correlate a cached verdict with the exact
    /// archive generation without exposing archive paths or content (#331).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attested_db_fingerprint: Option<String>,
}

impl StorageIntegrityReport {
    /// Build a report, deriving `source_of_truth_risk` from the state so
    /// robot JSON and human summaries never disagree.
    #[doc(hidden)]
    pub fn derive(
        state: StorageState,
        archive_readability: ArchiveReadability,
        checks_attempted: Vec<StorageCheck>,
    ) -> Self {
        Self {
            storage_state: state,
            source_of_truth_risk: state.default_risk(),
            archive_readability,
            checks_attempted,
            checks_not_attempted: Vec::new(),
            attestation_source: None,
            attested_at_ms: None,
            attestation_check_depth: None,
            attested_db_fingerprint: None,
        }
    }

    /// A one-line human summary built from the SAME enum vocabulary the
    /// robot JSON serializes, so the two surfaces stay in lockstep.
    #[doc(hidden)]
    pub fn human_summary(&self) -> String {
        format!(
            "storage {} (source-of-truth risk {}, archive {})",
            serde_plain_label(self.storage_state),
            serde_plain_label(self.source_of_truth_risk),
            serde_plain_label(self.archive_readability),
        )
    }

    /// Whether every attempted check was read-only (a pure diagnostic pass
    /// never mutated the archive).
    #[doc(hidden)]
    pub fn all_checks_read_only(&self) -> bool {
        self.checks_attempted.iter().all(|c| c.read_only)
    }
}

/// The common read-only signals `cass doctor --check` gathers about the
/// canonical archive. This base classifier covers db-open, integrity, and
/// derived-index drift; [`probe_dedicated_storage_state`] supplies the four
/// probe-dependent refinements and [`apply_dedicated_storage_probe`] overlays
/// them with explicit precedence.
///
/// `FtsMetadataFailed` is not derived from these signals. A doctor run that
/// only sees a generic open/integrity failure still honestly reports the coarser
/// [`StorageState::OpenreadFailed`] / [`StorageState::IntegrityFailed`] rather
/// than over-claiming a precise cause it cannot prove. (`FtsMetadataFailed` is
/// deferred because doctor's `fts_table` probe cannot distinguish a *benign*
/// absent in-DB `fts_messages` shadow — which it reports as `pass`, since
/// lexical search falls back to the Tantivy index — from a genuinely corrupt
/// one; deriving a failure from the benign case would contradict that `pass`.)
#[derive(Debug, Clone, Copy, Default)]
#[doc(hidden)]
pub struct DoctorStorageSignals {
    /// The canonical `agent_search.db` file is present on disk.
    pub db_file_present: bool,
    /// The data dir has never been indexed (no archive is expected yet).
    pub not_initialized: bool,
    /// The read-only opener could not open the present DB file.
    pub db_open_failed: bool,
    /// The bounded archive probe hit its deadline, so the verdict is deferred.
    pub probe_timed_out: bool,
    /// A `PRAGMA quick_check` / `integrity_check`-class probe reported failure.
    pub integrity_failed: bool,
    /// The DB opened but its row/integrity probe could not complete (a read
    /// failed), so integrity could not be confirmed either way.
    pub integrity_unverified: bool,
    /// The derived lexical (Tantivy) index drifted from an intact DB — empty,
    /// missing, or unreadable while the canonical rows survive.
    pub lexical_index_drifted: bool,
}

impl DoctorStorageSignals {
    /// Derive the `(StorageState, ArchiveReadability)` pair these signals imply.
    /// Conservative and total: read failures dominate, an unverifiable probe is
    /// `UnknownDeferred` (never silently "ok"), and a healthy canonical DB whose
    /// only problem is a drifted *derived* asset stays low-risk
    /// `DerivedOnlyDrift`. Precedence runs most-severe first so a DB that fails
    /// to open is never masked by a downstream derived-asset signal.
    #[doc(hidden)]
    pub fn classify(self) -> (StorageState, ArchiveReadability) {
        if self.db_file_present {
            if self.db_open_failed {
                (StorageState::OpenreadFailed, ArchiveReadability::Unreadable)
            } else if self.probe_timed_out {
                (StorageState::UnknownDeferred, ArchiveReadability::TimedOut)
            } else if self.integrity_failed {
                (
                    StorageState::IntegrityFailed,
                    ArchiveReadability::PartiallyReadable,
                )
            } else if self.integrity_unverified {
                // The DB opened but a read failed mid-probe; treat as an
                // integrity failure with an unreadable verdict rather than
                // claiming health we never confirmed.
                (
                    StorageState::IntegrityFailed,
                    ArchiveReadability::Unreadable,
                )
            } else if self.lexical_index_drifted {
                (StorageState::DerivedOnlyDrift, ArchiveReadability::Readable)
            } else {
                // Canonical DB opened, integrity passed, derived assets in sync.
                // An absent in-DB `fts_messages` shadow is intentionally NOT
                // escalated here (see the struct docs): doctor reports it as a
                // benign `pass` because lexical search falls back to Tantivy, so
                // claiming `FtsMetadataFailed` would contradict that verdict.
                (StorageState::Ok, ArchiveReadability::Readable)
            }
        } else if self.not_initialized {
            // No archive yet — nothing is broken; a from-scratch index will
            // create it. Vacuously ok, but nothing was read.
            (StorageState::Ok, ArchiveReadability::NotChecked)
        } else {
            // Expected but missing — missing != corrupt, so do not claim a
            // failure state. The verdict is deferred until an archive exists.
            (
                StorageState::UnknownDeferred,
                ArchiveReadability::NotChecked,
            )
        }
    }
}

/// Build the storage-integrity report `cass doctor --check --json` projects from
/// the signals its database + lexical-index checks already gathered, recording
/// the read-only checks attempted so the report carries its own provenance and
/// `source_of_truth_risk` stays derived from the state (never hand-set).
#[doc(hidden)]
pub fn build_doctor_storage_integrity(
    signals: DoctorStorageSignals,
    checks_attempted: Vec<StorageCheck>,
) -> StorageIntegrityReport {
    let (state, readability) = signals.classify();
    StorageIntegrityReport::derive(state, readability, checks_attempted)
}

/// Build the storage-integrity report a *lightweight readiness surface* —
/// `cass status --json` and `cass search --robot-meta` — projects from the
/// db-open + index-drift signals it already gathered while serving the request
/// (bead `…-qfswx`, follow-on to `vl1cj`'s doctor wiring).
///
/// Unlike [`build_doctor_storage_integrity`], these surfaces do NOT run the
/// deep PRAGMA integrity probe the doctor owns, so the recorded checks honestly
/// say only `db_open` ran (never `archive_integrity`). #331: a successful open
/// alone therefore projects `unchecked` (risk `unknown`) — never a synthesized
/// `ok` — unless a fingerprint-still-valid cached attestation from an earlier
/// deep probe upgrades it to `ok` (attested pass) or `integrity_failed`
/// (attested fail). Both surfaces call this one function and feed it the same
/// [`DoctorStorageSignals`] shape, so they project the SAME [`StorageState`]
/// vocabulary by construction (the "all truth surfaces agree" invariant). The
/// `source_of_truth_risk` stays derived from the state, never hand-set.
#[doc(hidden)]
pub fn build_readiness_storage_integrity(
    signals: DoctorStorageSignals,
    attestation: Option<&IntegrityAttestation>,
) -> StorageIntegrityReport {
    let mut checks: Vec<StorageCheck> = Vec::new();
    if signals.db_file_present {
        // The readiness surface opened (or attempted to open) the canonical DB
        // while serving the request; that open is the only check it ran — it
        // never runs the deep integrity PRAGMA the doctor owns. Recorded with
        // `elapsed_ms = 0` because the open was timed inside the shared
        // state-meta probe, not separately here.
        checks.push(StorageCheck::ran("db_open", 0));
    } else {
        let reason = if signals.not_initialized {
            "database not initialized"
        } else {
            "no archive present to probe"
        };
        checks.push(StorageCheck::skipped("db_open", reason));
    }
    let (state, readability) = signals.classify();
    // #331: openability alone never proves structural integrity. When the
    // classifier's verdict rests only on a successful open (state `Ok` with
    // the DB file present), consult the fingerprint-matched attestation an
    // earlier deep probe (doctor / index preflight) persisted:
    //   - matched PASS  → project `ok` with cached provenance;
    //   - matched FAIL  → project `integrity_failed` (known-bad archives must
    //     not read as healthy just because they still open);
    //   - none/stale    → honest `unchecked` + an explicit not-attempted
    //     `quick_check` entry, never a synthesized `ok`.
    if signals.db_file_present && state == StorageState::Ok {
        if let Some(att) = attestation {
            let projected_state = match att.verdict {
                IntegrityAttestationVerdict::Pass => StorageState::Ok,
                IntegrityAttestationVerdict::Fail => StorageState::IntegrityFailed,
            };
            let projected_readability = match att.verdict {
                IntegrityAttestationVerdict::Pass => readability,
                IntegrityAttestationVerdict::Fail => ArchiveReadability::PartiallyReadable,
            };
            let mut report =
                StorageIntegrityReport::derive(projected_state, projected_readability, checks);
            report.attestation_source = Some("cached".to_string());
            report.attested_at_ms = Some(att.checked_at_ms);
            report.attestation_check_depth = Some(att.check_depth.clone());
            report.attested_db_fingerprint = Some(integrity_attestation_fingerprint(att));
            return report;
        }
        let mut report =
            StorageIntegrityReport::derive(StorageState::Unchecked, readability, checks);
        report.attestation_source = Some("none".to_string());
        report.checks_not_attempted.push(StorageCheckNotAttempted {
            name: "quick_check".to_string(),
            reason: "outside_status_budget".to_string(),
        });
        return report;
    }
    // A known-bad cached attestation also outranks a derived-only verdict:
    // canonical structural damage dominates a drifted derived asset.
    if signals.db_file_present
        && state == StorageState::DerivedOnlyDrift
        && let Some(att) = attestation
        && att.verdict == IntegrityAttestationVerdict::Fail
    {
        let mut report = StorageIntegrityReport::derive(
            StorageState::IntegrityFailed,
            ArchiveReadability::PartiallyReadable,
            checks,
        );
        report.attestation_source = Some("cached".to_string());
        report.attested_at_ms = Some(att.checked_at_ms);
        report.attestation_check_depth = Some(att.check_depth.clone());
        report.attested_db_fingerprint = Some(integrity_attestation_fingerprint(att));
        return report;
    }
    StorageIntegrityReport::derive(state, readability, checks)
}

/// Run the dedicated, bounded, non-mutating probes that distinguish contention,
/// schema drift, legacy interoperability, and suspect WAL/SHM sidecars.
///
/// The schema leg enforces the 16 MiB archive+sidecar size budget before
/// opening through `franken_sync`'s non-mutating strict read-only opener
/// (`open_schema_only_with_wal_index_recovery`), which never mutates the
/// archive and never calls raw `File::open` + `close` on live inodes. The
/// contention leg opens read-only with `readonly_shm=1` and `busy_timeout=0`
/// so C SQLite checks locks through its inode table without mutating sidecars;
/// neither leg changes canonical rows.
/// That preserves the archive and lets an old but structurally openable schema
/// be classified without upgrading it. Any open/query error is inspected by
/// concrete `FrankenError` type; text and the generic CLI retryability flag
/// never imply contention.
/// Wall-clock budget for [`probe_dedicated_storage_state`]'s bounded typed
/// probes (contention / schema snapshot / sidecar shape). Defaults to 100ms so
/// lightweight readiness surfaces stay fast; `CASS_STORAGE_PROBE_TIMEOUT_MS`
/// (clamped to 10..=10_000) widens it on hosts where the isolated-snapshot
/// copy + open cannot finish inside the default (observed flaking the
/// storage-failure E2E gate under co-load: the `schema_version` stage times
/// out and the honest-but-unclassified `unchecked`/`ok` verdict replaces
/// `schema_drift`).
#[doc(hidden)]
pub fn dedicated_storage_probe_timeout() -> std::time::Duration {
    let default_ms = 100_u64;
    let ms = std::env::var("CASS_STORAGE_PROBE_TIMEOUT_MS")
        .ok()
        .and_then(|raw| raw.trim().parse::<u64>().ok())
        .map_or(default_ms, |value| value.clamp(10, 10_000));
    std::time::Duration::from_millis(ms)
}

#[doc(hidden)]
pub fn probe_dedicated_storage_state(
    db_path: &std::path::Path,
    timeout: std::time::Duration,
) -> DedicatedStorageProbe {
    let mut probe = DedicatedStorageProbe::default();
    if !db_path.is_file() {
        probe.checks_attempted.push(StorageCheck::skipped(
            "contention_classification",
            "database file absent",
        ));
        probe.checks_attempted.push(StorageCheck::skipped(
            "schema_version",
            "database file absent",
        ));
        probe.checks_attempted.push(StorageCheck::skipped(
            "wal_sidecar_shape",
            "database file absent",
        ));
        return probe;
    }
    probe.main_db_header_plausible = sqlite_main_db_header_is_plausible(db_path);

    let sidecar_started = std::time::Instant::now();
    probe.wal_sidecar_suspect = wal_sidecars_are_structurally_suspect(db_path);
    probe.checks_attempted.push(StorageCheck::ran(
        "wal_sidecar_shape",
        elapsed_millis(sidecar_started),
    ));

    if probe.wal_sidecar_suspect {
        // The sidecar verdict already explains why the archive is deferred.
        // Avoid any additional database handle so this diagnostic preserves
        // the orphan/malformed evidence byte-for-byte.
        probe.checks_attempted.push(StorageCheck::skipped(
            "contention_classification",
            "structurally suspect sidecar already explains the deferred archive",
        ));
    } else {
        let contention_started = std::time::Instant::now();
        let contention_timed_out = match probe_writer_lock_state(db_path, timeout) {
            LockAdmissionProbe::Available => false,
            LockAdmissionProbe::BusyOrLocked => {
                probe.busy_or_locked = true;
                false
            }
            LockAdmissionProbe::TimedOut => {
                probe.checks_attempted.push(StorageCheck::timed_out(
                    "contention_classification",
                    elapsed_millis(contention_started),
                ));
                true
            }
            LockAdmissionProbe::Unclassified => false,
        };
        if !contention_timed_out {
            probe.checks_attempted.push(StorageCheck::ran(
                "contention_classification",
                elapsed_millis(contention_started),
            ));
        }
    }

    if probe.wal_sidecar_suspect || probe.busy_or_locked {
        probe.checks_attempted.push(StorageCheck::skipped(
            "schema_version",
            "sidecar or writer evidence already requires deferring canonical schema reads",
        ));
    } else {
        let schema_started = std::time::Instant::now();
        match probe_schema_state_from_isolated_snapshot(db_path, timeout) {
            SchemaSnapshotProbe::Observed(observation) => {
                probe.schema_drift = observation.schema_drift;
                probe.legacy_interop_failed = observation.legacy_interop_failed;
                probe.checks_attempted.push(StorageCheck::ran(
                    "schema_version",
                    elapsed_millis(schema_started),
                ));
            }
            SchemaSnapshotProbe::TimedOut => {
                probe.checks_attempted.push(StorageCheck::timed_out(
                    "schema_version",
                    elapsed_millis(schema_started),
                ));
            }
            SchemaSnapshotProbe::SkippedOversized => {
                probe.checks_attempted.push(StorageCheck::skipped(
                    "schema_version",
                    SCHEMA_SNAPSHOT_OVERSIZED_REASON,
                ));
            }
            SchemaSnapshotProbe::Unclassified => {
                probe.checks_attempted.push(StorageCheck::skipped(
                    "schema_version",
                    "isolated snapshot could not be opened or queried",
                ));
            }
        }
    }

    probe
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LockAdmissionProbe {
    Available,
    BusyOrLocked,
    TimedOut,
    Unclassified,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct SchemaSnapshotObservation {
    schema_drift: bool,
    legacy_interop_failed: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SchemaSnapshotProbe {
    Observed(SchemaSnapshotObservation),
    TimedOut,
    SkippedOversized,
    Unclassified,
}

const SCHEMA_SNAPSHOT_MAX_BYTES: u64 = 16 * 1024 * 1024;
const SCHEMA_SNAPSHOT_OVERSIZED_REASON: &str = "isolated_snapshot_exceeds_16_mib_budget";

/// Query schema metadata without mutating the canonical archive or dropping
/// in-process POSIX `fcntl` locks.
///
/// Archives larger than 16 MiB (main DB + sidecars) are deferred without
/// opening. Smaller archives open on a bounded worker via
/// `Connection::open_schema_only_with_wal_index_recovery`, which preserves
/// live in-process locks and isolates any offline WAL-recovery snapshot in a
/// private `TempDir`.
fn probe_schema_state_from_isolated_snapshot(
    db_path: &std::path::Path,
    timeout: std::time::Duration,
) -> SchemaSnapshotProbe {
    match isolated_snapshot_preflight_bytes(db_path) {
        Ok(total) if total <= SCHEMA_SNAPSHOT_MAX_BYTES => {}
        Ok(_) => return SchemaSnapshotProbe::SkippedOversized,
        Err(()) => return SchemaSnapshotProbe::Unclassified,
    }

    let path = db_path.to_path_buf();
    let (tx, rx) = std::sync::mpsc::channel();
    // ubs:ignore[rust.resource-lifecycle.thread_join] — intentionally detached timeout-bounded probe thread
    let _worker = std::thread::spawn(move || {
        let outcome = inspect_schema_state_from_isolated_snapshot(&path, timeout);
        let _ = tx.send(outcome);
    });

    match rx.recv_timeout(timeout) {
        Ok(outcome) => outcome,
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => SchemaSnapshotProbe::TimedOut,
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => SchemaSnapshotProbe::Unclassified,
    }
}

fn inspect_schema_state_from_isolated_snapshot(
    db_path: &std::path::Path,
    timeout: std::time::Duration,
) -> SchemaSnapshotProbe {
    use crate::franken_sync::compat::{ConnectionExt as _, RowExt as _};

    let Some(path_str) = db_path.to_str() else {
        return SchemaSnapshotProbe::Unclassified;
    };
    let mut conn =
        match crate::franken_sync::Connection::open_schema_only_with_wal_index_recovery(path_str) {
            Ok(conn) => conn,
            Err(_) => return SchemaSnapshotProbe::Unclassified,
        };
    let _ = conn.raw().busy_timeout(timeout);
    let table_count = conn.query_row_map(
        "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table'",
        &[],
        |row: &crate::franken_sync::Row| row.get_typed::<i64>(0),
    );
    let meta_count = conn.query_row_map(
        "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'meta'",
        &[],
        |row: &crate::franken_sync::Row| row.get_typed::<i64>(0),
    );

    let outcome = match (table_count, meta_count) {
        (Ok(table_count), Ok(0)) if table_count > 0 => {
            SchemaSnapshotProbe::Observed(SchemaSnapshotObservation {
                legacy_interop_failed: true,
                ..SchemaSnapshotObservation::default()
            })
        }
        (Ok(_), Ok(_)) => match conn.query_row_map(
            "SELECT value FROM meta WHERE key = 'schema_version'",
            &[],
            |row: &crate::franken_sync::Row| row.get_typed::<String>(0),
        ) {
            Ok(raw_version) => match raw_version.trim().parse::<i64>() {
                Ok(version)
                    if (1..crate::storage::sqlite::MIN_IN_PLACE_MIGRATION_SCHEMA_VERSION)
                        .contains(&version) =>
                {
                    SchemaSnapshotProbe::Observed(SchemaSnapshotObservation {
                        legacy_interop_failed: true,
                        ..SchemaSnapshotObservation::default()
                    })
                }
                Ok(version) => SchemaSnapshotProbe::Observed(SchemaSnapshotObservation {
                    schema_drift: version != crate::storage::sqlite::CURRENT_SCHEMA_VERSION,
                    legacy_interop_failed: false,
                }),
                Err(_) => SchemaSnapshotProbe::Observed(SchemaSnapshotObservation {
                    legacy_interop_failed: true,
                    ..SchemaSnapshotObservation::default()
                }),
            },
            Err(_) => SchemaSnapshotProbe::Unclassified,
        },
        (Err(_), _) | (_, Err(_)) => SchemaSnapshotProbe::Unclassified,
    };
    if conn.close_without_checkpoint_in_place().is_err() {
        conn.close_best_effort_in_place();
    }
    outcome
}

fn isolated_snapshot_sidecar_paths(db_path: &std::path::Path) -> [std::path::PathBuf; 3] {
    [
        wal_sidecar_path(db_path),
        shm_sidecar_path(db_path),
        suffixed_db_path(db_path, "-journal"),
    ]
}

fn isolated_snapshot_preflight_bytes(db_path: &std::path::Path) -> Result<u64, ()> {
    let main = std::fs::symlink_metadata(db_path).map_err(|_| ())?;
    if !main.file_type().is_file() {
        return Err(());
    }
    let mut total = main.len();
    for sidecar in isolated_snapshot_sidecar_paths(db_path) {
        match std::fs::symlink_metadata(sidecar) {
            Ok(metadata) if metadata.file_type().is_file() => {
                total = total.checked_add(metadata.len()).ok_or(())?;
            }
            Ok(_) => return Err(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return Err(()),
        }
    }
    Ok(total)
}

/// Inspect writer lock contention on `db_path` without mutating the database or
/// its sidecars and without dropping in-process POSIX `fcntl` locks. On Unix,
/// `inspect_native_writer_lock` opens read-only with `readonly_shm=1` and
/// `busy_timeout=0` so C SQLite checks locks through its inode table. The work
/// runs on a bounded thread because a storage diagnosis must never inherit an
/// engine-level wait indefinitely.
fn probe_writer_lock_state(
    db_path: &std::path::Path,
    timeout: std::time::Duration,
) -> LockAdmissionProbe {
    let path = db_path.to_path_buf();
    let (tx, rx) = std::sync::mpsc::channel();
    // ubs:ignore[rust.resource-lifecycle.thread_join] — intentionally detached timeout-bounded probe thread
    let _worker = std::thread::spawn(move || {
        let outcome = inspect_native_writer_lock(&path);
        let _ = tx.send(outcome);
    });

    match rx.recv_timeout(timeout) {
        Ok(outcome) => outcome,
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => LockAdmissionProbe::TimedOut,
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => LockAdmissionProbe::Unclassified,
    }
}

#[cfg(unix)]
fn inspect_native_writer_lock(db_path: &std::path::Path) -> LockAdmissionProbe {
    // The registered facade accepts UTF-8 paths. A lossy conversion can point
    // at a different, healthy archive and falsely certify this one.
    let Some(path_str) = db_path.to_str() else {
        return LockAdmissionProbe::Unclassified;
    };

    if wal_sidecars_are_structurally_suspect(db_path) {
        return LockAdmissionProbe::Unclassified;
    }

    let wal_exists = wal_sidecar_path(db_path).symlink_metadata().is_ok();
    let shm_exists = shm_sidecar_path(db_path).symlink_metadata().is_ok();

    if wal_exists && shm_exists {
        // Join the facade's inode registration before opening the native
        // descriptor. A private snapshot may currently be closing raw source
        // descriptors; the probe must wait just like an ordinary connection.
        // The dedicated helper installs `busy_timeout = 0` before its initial
        // `PRAGMA schema_version;` probe so live writer/recovery contention
        // returns immediately instead of hitting rusqlite's 5 s default wait.
        let conn =
            match crate::franken_sync::Connection::open_strict_readonly_for_lock_probe(path_str) {
                Ok(conn) => conn,
                Err(err) => return lock_admission_outcome_from_franken_error(db_path, &err),
            };
        let raw = conn.raw();
        let _ = raw.busy_timeout(std::time::Duration::ZERO);
        return match raw.query_row("PRAGMA schema_version;", [], |row| row.get::<usize, i64>(0)) {
            Ok(_) => LockAdmissionProbe::Available,
            Err(err) => lock_admission_outcome_from_rusqlite_error(&err),
        };
    }

    if !wal_exists && !shm_exists {
        // When neither `-wal` nor `-shm` exists, opening with `readonly_shm=1`
        // on a cleanly closed WAL archive causes C SQLite to create a 0-byte
        // `-wal` sidecar in place. Bound by the 16 MiB snapshot budget and
        // delegate to `open_strict_readonly_for_lock_probe` so WAL archives
        // inspect a private snapshot and rollback-mode archives check locks in
        // place with `busy_timeout = 0`.
        match isolated_snapshot_preflight_bytes(db_path) {
            Ok(total) if total <= SCHEMA_SNAPSHOT_MAX_BYTES => {}
            _ => return LockAdmissionProbe::Unclassified,
        }
        let mut conn =
            match crate::franken_sync::Connection::open_strict_readonly_for_lock_probe(path_str) {
                Ok(conn) => conn,
                Err(err) => return lock_admission_outcome_from_franken_error(db_path, &err),
            };
        let outcome = match conn.try_raw() {
            Ok(raw) => {
                let _ = raw.busy_timeout(std::time::Duration::ZERO);
                match raw.query_row("PRAGMA schema_version;", [], |row| row.get::<usize, i64>(0)) {
                    Ok(_) => LockAdmissionProbe::Available,
                    Err(err) => lock_admission_outcome_from_rusqlite_error(&err),
                }
            }
            Err(err) => lock_admission_outcome_from_franken_error(db_path, &err),
        };
        if conn.close_without_checkpoint_in_place().is_err() {
            conn.close_best_effort_in_place();
        }
        return outcome;
    }

    LockAdmissionProbe::Unclassified
}

#[cfg(not(unix))]
fn inspect_native_writer_lock(_db_path: &std::path::Path) -> LockAdmissionProbe {
    // The Windows VFS materializes advisory-lock sidecars when opened. Keep
    // this diagnostic non-mutating there and rely on the typed raw read/query
    // errors below until a side-effect-free lock-inspection API is available.
    LockAdmissionProbe::Unclassified
}

#[cfg(unix)]
fn lock_admission_outcome_from_franken_error(
    db_path: &std::path::Path,
    err: &crate::franken_sync::FrankenError,
) -> LockAdmissionProbe {
    if matches!(
        err,
        crate::franken_sync::FrankenError::Busy
            | crate::franken_sync::FrankenError::DatabaseLocked { .. }
            | crate::franken_sync::FrankenError::LockFailed { .. }
            | crate::franken_sync::FrankenError::BusySnapshot { .. }
    ) {
        LockAdmissionProbe::BusyOrLocked
    } else if matches!(err, crate::franken_sync::FrankenError::BusyRecovery)
        && !wal_sidecars_are_structurally_suspect(db_path)
    {
        // Match `observe_typed_contention`: `SQLITE_BUSY_RECOVERY`,
        // `SQLITE_PROTOCOL`, and torn `-shm` headers during a live write map
        // to `BusyRecovery`, while structurally corrupt sidecars stay
        // `Unclassified` instead of masking as contention.
        LockAdmissionProbe::BusyOrLocked
    } else {
        LockAdmissionProbe::Unclassified
    }
}

#[cfg(unix)]
fn lock_admission_outcome_from_rusqlite_error(err: &rusqlite::Error) -> LockAdmissionProbe {
    use rusqlite::ffi::ErrorCode as C;

    if matches!(
        err,
        rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error {
                code: C::DatabaseBusy | C::DatabaseLocked | C::FileLockingProtocolFailed,
                ..
            },
            ..
        )
    ) {
        LockAdmissionProbe::BusyOrLocked
    } else {
        LockAdmissionProbe::Unclassified
    }
}

fn elapsed_millis(started: std::time::Instant) -> i64 {
    i64::try_from(started.elapsed().as_millis()).unwrap_or(i64::MAX)
}

fn observe_anyhow_contention(err: &anyhow::Error, probe: &mut DedicatedStorageProbe) {
    for cause in err.chain() {
        if let Some(franken) = cause.downcast_ref::<crate::franken_sync::FrankenError>() {
            observe_typed_contention(franken, probe);
        }
    }
}

fn observe_typed_contention(
    err: &crate::franken_sync::FrankenError,
    probe: &mut DedicatedStorageProbe,
) {
    use crate::search::contention_diagnostics::{ContentionClass, classify_franken_error};

    probe.busy_or_locked |= classify_franken_error(err).is_some_and(|class| {
        matches!(
            class,
            ContentionClass::BusyLocked
                | ContentionClass::BusyRecovery
                | ContentionClass::SnapshotConflict
        )
    });
}

fn shm_sidecar_path(db_path: &std::path::Path) -> std::path::PathBuf {
    let mut name = db_path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    name.push_str("-shm");
    db_path.with_file_name(name)
}

fn suffixed_db_path(db_path: &std::path::Path, suffix: &str) -> std::path::PathBuf {
    let mut name = db_path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    name.push_str(suffix);
    db_path.with_file_name(name)
}

/// Check only the SQLite file-header signature without opening raw
/// descriptors on live in-process database inodes (preserving POSIX `fcntl`
/// locks). This deliberately does not claim that the database is readable or
/// passes integrity checks.
fn sqlite_main_db_header_is_plausible(db_path: &std::path::Path) -> bool {
    match crate::franken_sync::probe_sqlite_header_stamp_safely(db_path) {
        Ok(crate::franken_sync::SqliteHeaderStamp::Stamp { .. }) => true,
        Ok(crate::franken_sync::SqliteHeaderStamp::NotSqlite) => false,
        Err(err) => err.kind() == std::io::ErrorKind::WouldBlock,
    }
}

/// Require structural evidence before calling a WAL/SHM sidecar suspect.
/// Healthy WAL-mode databases routinely have sidecars while open, so presence
/// alone is deliberately a non-signal.
fn wal_sidecars_are_structurally_suspect(db_path: &std::path::Path) -> bool {
    use std::io::Read as _;

    let wal_path = wal_sidecar_path(db_path);
    let shm_path = shm_sidecar_path(db_path);
    let wal_meta = std::fs::symlink_metadata(&wal_path).ok();
    let shm_meta = std::fs::symlink_metadata(&shm_path).ok();

    // SHM is derived from a WAL. SHM with no WAL is therefore orphaned. A
    // symlink/non-file sidecar is also off-contract and must not be followed.
    if shm_meta.is_some() && wal_meta.is_none() {
        return true;
    }
    if wal_meta
        .as_ref()
        .is_some_and(|meta| !meta.file_type().is_file())
        || shm_meta
            .as_ref()
            .is_some_and(|meta| !meta.file_type().is_file())
    {
        return true;
    }
    // A non-empty `-shm` smaller than the 136-byte SQLite wal-index header
    // (two 48-byte header copies plus the 40-byte read-mark table) is
    // structurally truncated and must not be reclassified as writer contention.
    if shm_meta
        .as_ref()
        .is_some_and(|meta| meta.len() > 0 && meta.len() < 136)
    {
        return true;
    }

    let Some(wal_meta) = wal_meta else {
        return false;
    };
    let wal_len = wal_meta.len();
    // A zero-length WAL may be a freshly created healthy sidecar. Non-empty
    // WALs must carry the 32-byte header plus whole page frames.
    if wal_len == 0 {
        return false;
    }
    if wal_len < 32 {
        return true;
    }

    let mut header = [0_u8; 12];
    let mut file = match std::fs::File::open(&wal_path) {
        Ok(file) => file,
        Err(_) => return true,
    };
    if file.read_exact(&mut header).is_err() {
        return true;
    }
    let [
        magic_0,
        magic_1,
        magic_2,
        magic_3,
        _,
        _,
        _,
        _,
        page_0,
        page_1,
        page_2,
        page_3,
    ] = header;
    let magic = u32::from_be_bytes([magic_0, magic_1, magic_2, magic_3]);
    if !matches!(magic, 0x377f_0682 | 0x377f_0683) {
        return true;
    }
    let raw_page_size = u32::from_be_bytes([page_0, page_1, page_2, page_3]);
    let page_size = if raw_page_size == 1 {
        65_536_u64
    } else {
        u64::from(raw_page_size)
    };
    if !(512..=65_536).contains(&page_size) || !page_size.is_power_of_two() {
        return true;
    }
    let frame_size = 24_u64.saturating_add(page_size);
    !(wal_len - 32).is_multiple_of(frame_size)
}

/// Overlay the dedicated-probe verdict on the report derived from the common
/// db-open/index/integrity signals. Busy is checked before generic open failure
/// because it is typed, low-risk contention. Generic open/integrity failures
/// otherwise retain precedence so broken headers are never relabeled merely
/// because a sidecar happens to exist. A structurally suspect sidecar may
/// explain an open failure only when the main file still has a plausible
/// SQLite header; this preserves open-failure precedence for arbitrary broken
/// canonical files while making an orphaned/malformed sidecar diagnosable.
#[doc(hidden)]
pub fn apply_dedicated_storage_probe(
    mut report: StorageIntegrityReport,
    dedicated: DedicatedStorageProbe,
) -> StorageIntegrityReport {
    let state = if dedicated.busy_or_locked && report.storage_state != StorageState::IntegrityFailed {
        Some(StorageState::BusyOrLocked)
    } else if report.storage_state == StorageState::OpenreadFailed
        && dedicated.wal_sidecar_suspect
        && dedicated.main_db_header_plausible
    {
        Some(StorageState::WalSidecarSuspect)
    } else if matches!(
        report.storage_state,
        StorageState::OpenreadFailed | StorageState::IntegrityFailed
    ) {
        None
    } else if dedicated.legacy_interop_failed {
        Some(StorageState::LegacyInteropFailed)
    } else if dedicated.schema_drift {
        Some(StorageState::SchemaDrift)
    } else if dedicated.wal_sidecar_suspect {
        Some(StorageState::WalSidecarSuspect)
    } else {
        None
    };

    if let Some(state) = state {
        report.storage_state = state;
        report.source_of_truth_risk = state.default_risk();
        if state == StorageState::BusyOrLocked {
            report.archive_readability = ArchiveReadability::NotChecked;
        }
    }
    report.checks_attempted.extend(dedicated.checks_attempted);
    report
}

/// Verdict of a persisted structural-integrity attestation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[doc(hidden)]
pub enum IntegrityAttestationVerdict {
    Pass,
    Fail,
}

/// A persisted record of the most recent deep structural-integrity probe
/// (`PRAGMA quick_check` / `integrity_check`-class) run against the canonical
/// archive, fingerprinted so lightweight surfaces only reuse it while the
/// archive bytes it attested are still plausibly current (#331).
///
/// The fingerprint is deliberately conservative: it covers the main DB file's
/// size + mtime AND the WAL sidecar's size + mtime, so any checkpoint or WAL
/// append invalidates the attestation and status honestly degrades to
/// `unchecked` rather than projecting a stale verdict.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[doc(hidden)]
pub struct IntegrityAttestation {
    /// Schema version for forward compatibility; readers reject other values.
    pub version: u32,
    pub verdict: IntegrityAttestationVerdict,
    /// Depth of the probe that produced the verdict (`quick_check` /
    /// `integrity_check`).
    pub check_depth: String,
    /// Wall-clock ms when the probe completed.
    pub checked_at_ms: i64,
    pub db_size_bytes: u64,
    pub db_mtime_ns: i64,
    /// 0 when no WAL sidecar existed at attestation time.
    pub wal_size_bytes: u64,
    pub wal_mtime_ns: i64,
    /// Optional short human diagnostic (first integrity error line, etc.).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

const INTEGRITY_ATTESTATION_VERSION: u32 = 1;
const INTEGRITY_ATTESTATION_FILE: &str = "integrity_attestation.json";
/// Cached verdicts older than this are ignored even when the fingerprint
/// still matches (a quiet archive should still be re-proven eventually).
const INTEGRITY_ATTESTATION_MAX_AGE_MS: i64 = 7 * 24 * 60 * 60 * 1000;

#[doc(hidden)]
pub fn integrity_attestation_fingerprint(attestation: &IntegrityAttestation) -> String {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"cass-integrity-attestation-fingerprint-v1\0");
    hasher.update(&attestation.db_size_bytes.to_le_bytes());
    hasher.update(&attestation.db_mtime_ns.to_le_bytes());
    hasher.update(&attestation.wal_size_bytes.to_le_bytes());
    hasher.update(&attestation.wal_mtime_ns.to_le_bytes());
    hasher.finalize().to_hex().to_string()
}

#[doc(hidden)]
pub fn integrity_attestation_path(data_dir: &std::path::Path) -> std::path::PathBuf {
    // ubs:ignore[rust.security.path-traversal] — joins compile-time INTEGRITY_ATTESTATION_FILE constant
    data_dir.join(INTEGRITY_ATTESTATION_FILE)
}

fn file_size_and_mtime_ns(path: &std::path::Path) -> (u64, i64) {
    match std::fs::metadata(path) {
        Ok(meta) => {
            let mtime_ns = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| i64::try_from(d.as_nanos()).unwrap_or(i64::MAX))
                .unwrap_or(0);
            (meta.len(), mtime_ns)
        }
        Err(_) => (0, 0),
    }
}

/// Capture the outcome of a completed deep integrity probe against the CURRENT
/// db/WAL stat. This is read-only; callers may project the live evidence without
/// violating `doctor check`'s no-mutation contract.
#[doc(hidden)]
pub fn capture_integrity_attestation(
    db_path: &std::path::Path,
    verdict: IntegrityAttestationVerdict,
    check_depth: &str,
    detail: Option<String>,
) -> Option<IntegrityAttestation> {
    let (db_size_bytes, db_mtime_ns) = file_size_and_mtime_ns(db_path);
    if db_size_bytes == 0 {
        return None;
    }
    let wal_path = wal_sidecar_path(db_path);
    let (wal_size_bytes, wal_mtime_ns) = file_size_and_mtime_ns(&wal_path);
    Some(IntegrityAttestation {
        version: INTEGRITY_ATTESTATION_VERSION,
        verdict,
        check_depth: check_depth.to_string(),
        checked_at_ms: chrono::Utc::now().timestamp_millis(),
        db_size_bytes,
        db_mtime_ns,
        wal_size_bytes,
        wal_mtime_ns,
        detail,
    })
}

/// Persist a captured attestation. Best-effort: an IO failure only logs a
/// debug line (the attestation is a cache, never a source of truth). Callers
/// must only invoke this from an explicitly mutating command surface; ordinary
/// `doctor check` is contractually read-only.
#[doc(hidden)]
pub fn persist_integrity_attestation(
    data_dir: &std::path::Path,
    attestation: &IntegrityAttestation,
) {
    let path = integrity_attestation_path(data_dir);
    let write_outcome = serde_json::to_vec_pretty(attestation)
        .map_err(std::io::Error::other)
        // A torn cache write is safe: readers reject malformed JSON and
        // degrade to `unchecked`. Writing in place is intentionally more
        // portable than rename-over-existing, which fails on Windows and
        // would otherwise prevent later doctor probes from refreshing the
        // attestation.
        .and_then(|bytes| std::fs::write(&path, bytes));
    if let Err(err) = write_outcome {
        tracing::debug!(
            target: "coding_agent_search::search::storage_integrity",
            error = %err,
            path = %path.display(),
            "failed to persist integrity attestation (non-fatal cache write)"
        );
    }
}

/// Capture and persist an attestation for mutating command surfaces and test
/// fixtures. Keeping this composition here prevents callers from persisting a
/// fingerprint assembled from stale metadata.
#[doc(hidden)]
pub fn store_integrity_attestation(
    data_dir: &std::path::Path,
    db_path: &std::path::Path,
    verdict: IntegrityAttestationVerdict,
    check_depth: &str,
    detail: Option<String>,
) -> Option<IntegrityAttestation> {
    let attestation = capture_integrity_attestation(db_path, verdict, check_depth, detail)?;
    persist_integrity_attestation(data_dir, &attestation);
    Some(attestation)
}

fn wal_sidecar_path(db_path: &std::path::Path) -> std::path::PathBuf {
    let mut name = db_path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    name.push_str("-wal");
    db_path.with_file_name(name)
}

/// Load the persisted attestation and return it only when its fingerprint
/// still matches the archive's current db/WAL stat AND it is not older than
/// `INTEGRITY_ATTESTATION_MAX_AGE_MS`. Any mismatch (checkpoint, WAL
/// append, replaced file, clock skew) yields `None` so callers degrade to the
/// honest `unchecked` verdict.
#[doc(hidden)]
pub fn load_matching_integrity_attestation(
    data_dir: &std::path::Path,
    db_path: &std::path::Path,
) -> Option<IntegrityAttestation> {
    let raw = std::fs::read(integrity_attestation_path(data_dir)).ok()?;
    let attestation: IntegrityAttestation = serde_json::from_slice(&raw).ok()?;
    if attestation.version != INTEGRITY_ATTESTATION_VERSION {
        return None;
    }
    let now_ms = chrono::Utc::now().timestamp_millis();
    let age_ms = now_ms.saturating_sub(attestation.checked_at_ms);
    if !(0..=INTEGRITY_ATTESTATION_MAX_AGE_MS).contains(&age_ms) {
        return None;
    }
    let (db_size_bytes, db_mtime_ns) = file_size_and_mtime_ns(db_path);
    if db_size_bytes == 0
        || db_size_bytes != attestation.db_size_bytes
        || db_mtime_ns != attestation.db_mtime_ns
    {
        return None;
    }
    let (wal_size_bytes, wal_mtime_ns) = file_size_and_mtime_ns(&wal_sidecar_path(db_path));
    if wal_size_bytes != attestation.wal_size_bytes || wal_mtime_ns != attestation.wal_mtime_ns {
        return None;
    }
    Some(attestation)
}

/// Render an enum's snake_case wire label for human summaries (shared
/// vocabulary). Falls back to `unknown` if serialization is somehow not a
/// bare string (never expected for these unit enums).
fn serde_plain_label<T: Serialize>(value: T) -> String {
    serde_json::to_value(value)
        .ok()
        .and_then(|v| v.as_str().map(str::to_string))
        .unwrap_or_else(|| "unknown".to_string())
}

#[cfg(test)]
mod tests;

#[cfg(all(test, unix))]
mod lock_preservation_tests {
    use super::probe_dedicated_storage_state;
    use crate::franken_sync::Connection;
    use std::path::Path;
    use std::time::Duration;

    #[test]
    fn dedicated_probe_preserves_live_writer_posix_lock() {
        const CHILD_ENV: &str = "CASS_TEST_STORAGE_INTEGRITY_LOCK_PROBE_DB";
        const TEST_NAME: &str = "search::storage_integrity::lock_preservation_tests::dedicated_probe_preserves_live_writer_posix_lock";

        if let Some(probe_db) = std::env::var_os(CHILD_ENV) {
            let probe_str = probe_db.to_string_lossy().into_owned();
            let probe = Connection::open(&probe_str).expect("child open");
            probe
                .execute("PRAGMA busy_timeout = 0")
                .expect("child timeout");
            match probe.execute("BEGIN IMMEDIATE") {
                Ok(_) => {
                    let _ = probe.execute_batch("ROLLBACK");
                    println!("\nLOCK_PROBE=ACQUIRED");
                }
                Err(error)
                    if crate::search::contention_diagnostics::is_retryable_contention(&error) =>
                {
                    println!("\nLOCK_PROBE=HELD_BY_PARENT");
                }
                Err(error) => panic!("unexpected child lock probe error: {error:?}"),
            }
            return;
        }

        let probe_child = |db_path: &Path| -> String {
            let mut command =
                std::process::Command::new(std::env::current_exe().expect("current_exe"));
            cass_env_test_support::sanitize_cass_env(&mut command);
            let output = command
                .args(["--exact", TEST_NAME, "--test-threads=1", "--nocapture"])
                .env(CHILD_ENV, db_path)
                .output()
                .expect("spawn lock probe child");
            let stdout = String::from_utf8_lossy(&output.stdout);
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(
                output.status.success(),
                "child lock probe failed ({}):\nstdout:\n{stdout}\nstderr:\n{stderr}",
                output.status
            );
            stdout
                .lines()
                .find_map(|line| {
                    line.split_once("LOCK_PROBE=")
                        .and_then(|(_, rest)| rest.split_whitespace().next())
                })
                .map(str::to_owned)
                .unwrap_or_else(|| panic!("missing LOCK_PROBE line in stdout:\n{stdout}"))
        };

        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("agent_search.db");
        let storage = crate::storage::sqlite::FrankenStorage::open(&db_path).expect("seed archive");
        let conn = storage.raw();
        conn.execute("BEGIN IMMEDIATE").expect("begin immediate");
        conn.execute("INSERT OR REPLACE INTO meta (key, value) VALUES ('lock_probe', '1')")
            .expect("acquire WAL write lock");
        assert_eq!(probe_child(&db_path), "HELD_BY_PARENT");

        let probe = probe_dedicated_storage_state(&db_path, Duration::from_secs(1));
        assert!(!probe.schema_drift);
        assert!(!probe.legacy_interop_failed);
        assert_eq!(
            probe_child(&db_path),
            "HELD_BY_PARENT",
            "probe_dedicated_storage_state must not drop live in-process POSIX locks"
        );

        conn.execute_batch("ROLLBACK;").expect("rollback");
        assert_eq!(probe_child(&db_path), "ACQUIRED");
        drop(storage);
    }
}
