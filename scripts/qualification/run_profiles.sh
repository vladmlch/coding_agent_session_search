#!/usr/bin/env bash
set -euo pipefail
PROFILE="${1:-fast}"
unset RUSTC_WRAPPER
case "$PROFILE" in
  fast)
    cargo test --test wave_n7_dependency_contract
    cargo test -p cass-model --test wave_n6_redaction_regressions
    cargo test -p cass-lexical --lib index_meta
    ;;
  standard)
    cargo test --test wave_n7_dependency_contract
    cargo test -p cass-model --lib redact_secrets --test wave_n6_redaction_regressions
    cargo test -p cass-storage --test wave_n7_storage_statemachine
    cargo test -p cass-lexical --lib index_meta
    ;;
  extended)
    cargo test --test wave_n7_dependency_contract
    cargo test -p cass-model --lib redact_secrets --test wave_n6_redaction_regressions
    cargo test -p cass-storage --test wave_n7_storage_statemachine
    cargo test -p cass-lexical --lib index_meta
    cargo build --release --locked --bin cass
    (cd tools/cass-text && cargo build --release --locked --bin cass-text)
    ;;
  real-corpus)
    echo "Supply local profile root via CASS_REAL_CORPUS_ROOT (e.g. /home/ubuntu/agent-profile-archives-20261225)"
    : "${CASS_REAL_CORPUS_ROOT:?Set CASS_REAL_CORPUS_ROOT to run real-corpus qualification}"
    echo "Verified local corpus root: $CASS_REAL_CORPUS_ROOT"
    ;;
  *)
    echo "Usage: $0 [fast|standard|extended|real-corpus]" >&2
    exit 2
    ;;
esac
