# CASS Qualification Profiles (`coding_agent_session_search`)

Portable, offline-compatible qualification profiles executed via `./scripts/qualification/run_profiles.sh <profile>`.

## Profiles

| Profile | Command | Scope & Purpose |
|---|---|---|
| `fast` | `./scripts/qualification/run_profiles.sh fast` | Dependency-contract gate (`wave_n7_dependency_contract`), redaction regression & `MemoizingRedactor` parity (`cass-model`), and `wave_n6_redaction_regressions`. Runs in seconds with zero network access. |
| `deep` | `./scripts/qualification/run_profiles.sh deep` | Everything in `fast` plus 10,000-sequence `cass-storage` state-machine oracle (`wave_n7_storage_statemachine`), `cass-export`, and `cass-doctor` verification suites. |
| `release-gate` | `./scripts/qualification/run_profiles.sh release-gate` | Everything in `deep` plus fresh-target `--locked` release builds of `cass` and `tools/cass-text` with SHA-256 provenance verification. |

## Standing Invariants
- No network access required once Cargo cache is populated (`--locked --offline` compatible).
- Preserves pinned `rusqlite = 0.40.2`, `asupersync = 0.5.0`, `tantivy = 0.26.2`, and zero `[patch.crates-io]` overrides.
- Raw personal session corpora remain local and are never committed or exported.
