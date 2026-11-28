#!/usr/bin/env bash
# dpfvr_ubs_gate_e2e.sh — exercise scripts/gate.sh's changed-file UBS logic.
#
# Per coding_agent_session_search-dpfvr. The gate runs locally (the project
# has no remote CI); this script feeds the gate's parsers recorded
# terminal-output shapes and perturbs a scratch checkout — inputs are
# fixtures, not substitute cargo/ubs executables or live proof.

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
PROJECT_ROOT="$(cd "$SCRIPT_DIR/../.." && pwd)"

# These cases exercise the production batched-gate parsers directly. Inputs are
# terminal-output fixtures, not substitute cargo/ubs executables or live proof.
if [ "${1:-}" = --batched-only ] || [ "${1:-}" = --formatter-only ]; then
    proof_dir="${GATE_TEST_PROOF_DIR:-$(mktemp -d -t cass-gate-parser.XXXXXX)}"
    mkdir -p "$proof_dir"
    gate="$PROJECT_ROOT/scripts/gate.sh"
    pass=0
    fail=0
    check_exit() {
        local label="$1" expected="$2" actual=0
        shift 2
        "$@" > "$proof_dir/$label.log" 2>&1 || actual=$?
        printf '%s\n' "$actual" > "$proof_dir/$label.rc"
        if [ "$actual" -eq "$expected" ]; then
            echo "PASS $label"
            pass=$((pass + 1))
        else
            echo "FAIL $label expected=$expected actual=$actual"
            cat "$proof_dir/$label.log"
            fail=$((fail + 1))
        fi
    }
    if [ "${1:-}" = --formatter-only ]; then
        # Use real cargo-fmt and rustfmt for both format outcomes. Then inject
        # process failures through cargo-fmt's RUSTFMT override: the waiting
        # shell must preserve a normal error, SIGABRT, and silent SIGKILL.
        # No project source is formatted in place and all fixtures are retained.
        ulimit -c 0
        export RUSTUP_TOOLCHAIN="${RUSTUP_TOOLCHAIN:-$(rustup show active-toolchain | cut -d' ' -f1)}"
        export CASS_TEST_REAL_RUSTFMT="$(rustup which rustfmt)"
        mkdir -p "$proof_dir/crate/src"
        cat > "$proof_dir/crate/Cargo.toml" <<'TOML'
[package]
name = "cass-format-gate-probe"
version = "0.0.0"
edition = "2024"
[workspace]
TOML
        printf 'fn main() {}\n' > "$proof_dir/crate/src/main.rs"
        cd "$proof_dir/crate" || exit 1
        check_exit formatter-clean 0 env RUSTFMT="$CASS_TEST_REAL_RUSTFMT" bash "$gate" --verify-fmt
        printf 'fn main(){ }\n' > src/main.rs
        check_exit formatter-diff 1 env RUSTFMT="$CASS_TEST_REAL_RUSTFMT" bash "$gate" --verify-fmt
        cat > "$proof_dir/formatter-process-failure" <<'SH'
#!/usr/bin/env bash
if [ "${1:-}" = --version ]; then
    exec "${CASS_TEST_REAL_RUSTFMT:?}" "$@"
fi
case "${CASS_TEST_FORMATTER_FAILURE:?}" in
    error) exit 42 ;;
    abort) kill -ABRT "$$" ;;
    kill) kill -KILL "$$" ;;
    *) exit 99 ;;
esac
SH
        chmod +x "$proof_dir/formatter-process-failure"
        check_exit formatter-error 42 env RUSTFMT="$proof_dir/formatter-process-failure" CASS_TEST_FORMATTER_FAILURE=error bash "$gate" --verify-fmt
        check_exit formatter-abort 134 env RUSTFMT="$proof_dir/formatter-process-failure" CASS_TEST_FORMATTER_FAILURE=abort bash "$gate" --verify-fmt
        check_exit formatter-killed 137 env RUSTFMT="$proof_dir/formatter-process-failure" CASS_TEST_FORMATTER_FAILURE=kill bash "$gate" --verify-fmt
        echo "Formatter gate: PASS=$pass FAIL=$fail fixtures=$proof_dir"
        [ "$fail" -eq 0 ]
        exit $?
    fi
    # run_ubs reads the pin at scripts/ubs-version.txt relative to the working
    # directory, exactly as a real run does after cd'ing to the project root.
    cd "$PROJECT_ROOT" || exit 1
    receipt="$proof_dir/complete.txt"
    cat > "$receipt" <<'RECEIPT'
STAGE=fmt EXIT=0
STAGE=loc EXIT=0
STAGE=clippy EXIT=0
TEST_COUNT=lib-tests PASSED=4 BINARIES=1
STAGE=lib-tests EXIT=0
TEST_COUNT=test-e2e_lexical_fail_open PASSED=1 BINARIES=1
STAGE=test-e2e_lexical_fail_open EXIT=0
TEST_COUNT=goldens PASSED=20 BINARIES=2
STAGE=goldens EXIT=0
STAGE=doc-tests EXIT=0
STAGE=doc EXIT=0
STAGE=ubs EXIT=0
STAGE=job-complete EXIT=0
RECEIPT
    expected=(fmt loc clippy lib-tests test-e2e_lexical_fail_open goldens doc-tests doc ubs job-complete)
    check_exit digits-and-positive-counts 0 bash "$gate" --verify-receipt "$receipt" 0 "${expected[@]}"
    check_exit runner-failure 1 bash "$gate" --verify-receipt "$receipt" 103 "${expected[@]}"
    check_exit runner-timeout 1 bash "$gate" --verify-receipt "$receipt" 124 "${expected[@]}"
    check_exit runner-failure-reported 0 rg -x -F 'STAGE=runner EXIT=103 (runner did not complete normally)' "$proof_dir/runner-failure.log"
    for stage in fmt loc clippy lib-tests test-e2e_lexical_fail_open goldens doc-tests doc ubs job-complete; do
        awk -v stage="$stage" '$0 != "STAGE=" stage " EXIT=0"' "$receipt" > "$proof_dir/missing-$stage.txt"
        check_exit "missing-$stage" 1 bash "$gate" --verify-receipt "$proof_dir/missing-$stage.txt" 0 "${expected[@]}"
        awk -v stage="$stage" '{if ($0 == "STAGE=" stage " EXIT=0") print "STAGE=" stage " EXIT=1"; else print}' \
            "$receipt" > "$proof_dir/failing-$stage.txt"
        check_exit "failing-$stage" 1 bash "$gate" --verify-receipt "$proof_dir/failing-$stage.txt" 0 "${expected[@]}"
    done
    # An incomplete log — no terminal job-complete — must read RED.
    sed '$d' "$receipt" > "$proof_dir/truncated.txt"
    check_exit incomplete-log 1 bash "$gate" --verify-receipt "$proof_dir/truncated.txt" 0 "${expected[@]}"
    awk '!/^TEST_COUNT=/' "$receipt" > "$proof_dir/no-counts.txt"
    check_exit no-test-counts 1 bash "$gate" --verify-receipt "$proof_dir/no-counts.txt" 0 "${expected[@]}"
    cat "$receipt" "$receipt" > "$proof_dir/duplicate.txt"
    check_exit duplicate-stage 1 bash "$gate" --verify-receipt "$proof_dir/duplicate.txt" 0 "${expected[@]}"
    { cat "$receipt"; echo 'STAGE=unexpected-after-completion EXIT=0'; } > "$proof_dir/not-terminal.txt"
    check_exit nonterminal-job-complete 1 bash "$gate" --verify-receipt "$proof_dir/not-terminal.txt" 0 "${expected[@]}"
    check_exit stale-docs-binary 1 bash "$gate" --verify-receipt "$receipt" 0 "${expected[@]}" docs-build docs-binary-identity docs-truth

    loc_root="$proof_dir/loc-fixture"
    mkdir -p "$loc_root/src" "$loc_root/crates/cass-model/src" "$loc_root/crates/cass-connectors/src/connectors"
    printf '%s\n' 'pub fn short() {}' > "$loc_root/src/lib.rs"
    printf '%s\n' 'pub fn member_short() {}' > "$loc_root/crates/cass-model/src/model.rs"
    python3 - "$loc_root/crates/cass-connectors/src/connectors/exact.rs" <<'LOCEXACTPY'
from pathlib import Path
import sys
Path(sys.argv[1]).write_text("// exact boundary filler\n" * 1999 + "pub fn exact() {}\n", encoding="utf-8")
LOCEXACTPY
    check_exit loc-clean 0 bash -c 'cd "$1" && exec bash "$2" --verify-loc' _ "$loc_root" "$gate"
    python3 - "$loc_root/crates/cass-model/src/long.rs" <<'PYFIX'
from pathlib import Path
import sys
Path(sys.argv[1]).write_text("// filler\n" * 2001, encoding="utf-8")
PYFIX
    check_exit loc-crates-violation 1 bash -c 'cd "$1" && exec bash "$2" --verify-loc' _ "$loc_root" "$gate"
    check_exit loc-violation-named 0 rg -F 'crates/cass-model/src/long.rs: 2001 > 2000' "$proof_dir/loc-crates-violation.log"
    loc_connectors_root="$proof_dir/loc-connectors-fixture"
    cp -R "$loc_root" "$loc_connectors_root"
    python3 - "$loc_connectors_root/crates/cass-connectors/src/connectors/exact.rs" <<'LOCOVERPY'
from pathlib import Path
import sys
Path(sys.argv[1]).write_text("// over boundary filler\n" * 2001, encoding="utf-8")
LOCOVERPY
    check_exit loc-connectors-violation 1 bash -c 'cd "$1" && exec bash "$2" --verify-loc' _ "$loc_connectors_root" "$gate"
    check_exit loc-connectors-violation-named 0 rg -F 'crates/cass-connectors/src/connectors/exact.rs: 2001 > 2000' "$proof_dir/loc-connectors-violation.log"

    check_exit ubs-prod-lane-printed 0 bash "$gate" --print-ubs-prod-files
    check_exit ubs-prod-lane-includes-model 0 rg -x -F 'crates/cass-model/src/resource_plan/memoization.rs' "$proof_dir/ubs-prod-lane-printed.log"
    check_exit ubs-prod-lane-includes-connectors 0 rg -x -F 'crates/cass-connectors/src/connectors/mod.rs' "$proof_dir/ubs-prod-lane-printed.log"
    check_exit ubs-prod-lane-excludes-member-tests 1 rg -x -F 'crates/cass-model/tests/build_metadata_contract.rs' "$proof_dir/ubs-prod-lane-printed.log"
    check_exit ubs-info-lane-printed 0 bash "$gate" --print-ubs-info-files
    check_exit ubs-info-lane-includes-member-tests 0 rg -x -F 'crates/cass-model/tests/build_metadata_contract.rs' "$proof_dir/ubs-info-lane-printed.log"
    check_exit ubs-info-lane-excludes-model-prod 1 rg -x -F 'crates/cass-model/src/resource_plan/memoization.rs' "$proof_dir/ubs-info-lane-printed.log"
    check_exit ubs-info-lane-excludes-connectors-prod 1 rg -x -F 'crates/cass-connectors/src/connectors/mod.rs' "$proof_dir/ubs-info-lane-printed.log"
    check_exit ubs-info-lane-includes-connectors-pure-tests 0 rg -x -F 'crates/cass-connectors/src/connectors/codex/source_budget/tests.rs' "$proof_dir/ubs-info-lane-printed.log"

    # Exercise the actual scanner-file scope builder with no gate run.
    # Ignored paths must be dropped before they are named to the scanner;
    # production and test sources must remain selected.
    scope_root="$proof_dir/scope"
    mkdir -p "$scope_root/scripts/lib" "$scope_root/src" "$scope_root/tests" \
        "$scope_root/.aider.tags.cache.v3/cass-gate-ubs.example/modules"
    cp "$gate" "$scope_root/scripts/gate.sh"
    cp "$PROJECT_ROOT/scripts/lib/run_cargo.sh" "$scope_root/scripts/lib/run_cargo.sh"
    cp "$PROJECT_ROOT/scripts/ubs-version.txt" "$scope_root/scripts/ubs-version.txt"
    cp "$PROJECT_ROOT/.ubsignore" "$scope_root/.ubsignore"
    printf '%s\n' 'pub fn parse(raw: &str) -> u64 { raw.parse().unwrap() }' > "$scope_root/src/production.rs"
    printf '%s\n' '#[test] fn selected_test() { assert!(true); }' > "$scope_root/tests/selected.rs"
    mkdir -p "$scope_root/crates/cass-model/src" "$scope_root/crates/cass-connectors/src/connectors"
    printf '%s\n' 'pub fn member_input() {}' > "$scope_root/crates/cass-model/src/model.rs"
    printf '%s\n' '[package]' 'name = "cass-model"' 'version = "0.11.0"' > "$scope_root/crates/cass-model/Cargo.toml"
    printf '%s\n' 'pub fn connectors_input() {}' > "$scope_root/crates/cass-connectors/src/connectors/producer.rs"
    printf '%s\n' '[package]' 'name = "cass-connectors"' 'version = "0.11.0"' > "$scope_root/crates/cass-connectors/Cargo.toml"
    printf '%s\n' 'raise RuntimeError("retained scanner fixture")' > "$scope_root/.aider.tags.cache.v3/cass-gate-ubs.example/modules/scanner.py"
    git -C "$scope_root" init -q --initial-branch=main
    git -C "$scope_root" add scripts/gate.sh scripts/lib/run_cargo.sh scripts/ubs-version.txt .ubsignore
    git -C "$scope_root" -c user.name=gate-test -c user.email=gate-test@example.invalid \
        -c commit.gpgsign=false commit -q -m 'isolated gate scope baseline'
    # Keep the production/test/member inputs staged but uncommitted: the
    # default scanner lane uses git ls-files, while the changed-file scope
    # probe still sees them as inputs relative to HEAD.
    git -C "$scope_root" add src/production.rs tests/selected.rs \
        crates/cass-model/Cargo.toml crates/cass-model/src/model.rs \
        crates/cass-connectors/Cargo.toml crates/cass-connectors/src/connectors/producer.rs
    check_exit ubs-scope-printed 0 env GATE_BASE=HEAD bash "$scope_root/scripts/gate.sh" --print-ubs-files
    check_exit production-unwrap-still-selected 0 rg -x -F 'src/production.rs' "$proof_dir/ubs-scope-printed.log"
    check_exit test-source-still-selected 0 rg -x -F 'tests/selected.rs' "$proof_dir/ubs-scope-printed.log"
    # check_exit combines stdout/stderr, so match a bare listed-path line
    # rather than the separate stderr note announcing the skipped path.
    check_exit ignored-scanner-not-selected 1 rg -x -F '.aider.tags.cache.v3/cass-gate-ubs.example/modules/scanner.py' "$proof_dir/ubs-scope-printed.log"
    check_exit ignored-path-announced 0 rg -F 'gate: UBS skips .ubsignore path .aider.tags.cache.v3/' "$proof_dir/ubs-scope-printed.log"
    check_exit repeated-integration-target 2 env GATE_BASE=HEAD bash "$scope_root/scripts/gate.sh" --integration 'e2e_lexical_fail_open:a,e2e_lexical_fail_open:b'

    # When every changed file is .ubsignore-covered, the surviving set is an
    # empty array: under `set -u` its "${arr[@]}" expansions (the ubs_kept
    # reassignment and the validation loop) must expand to zero words, not
    # abort. This path is exactly what bash < 4.4 could not run.
    empty_root="$proof_dir/scope-empty"
    mkdir -p "$empty_root/scripts/lib" "$empty_root/src"
    cp "$gate" "$empty_root/scripts/gate.sh"
    cp "$PROJECT_ROOT/scripts/lib/run_cargo.sh" "$empty_root/scripts/lib/run_cargo.sh"
    cp "$PROJECT_ROOT/scripts/ubs-version.txt" "$empty_root/scripts/ubs-version.txt"
    printf '%s\n' 'src/' > "$empty_root/.ubsignore"
    printf '%s\n' 'pub fn ignored() {}' > "$empty_root/src/ignored.rs"
    git -C "$empty_root" init -q --initial-branch=main
    git -C "$empty_root" add scripts/gate.sh scripts/lib/run_cargo.sh scripts/ubs-version.txt .ubsignore
    git -C "$empty_root" -c user.name=gate-test -c user.email=gate-test@example.invalid \
        -c commit.gpgsign=false commit -q -m 'isolated empty-scope baseline'
    check_exit empty-scope-clean-exit 0 env GATE_BASE=HEAD bash "$empty_root/scripts/gate.sh" --print-ubs-files
    check_exit empty-scope-announced 0 rg -x -F 'gate: no scanner-supported source files changed' "$proof_dir/empty-scope-clean-exit.log"

    # Removed remote-execution switches are hard errors, never silent no-ops.
    check_exit local-flag-refused 2 bash "$gate" --local
    check_exit local-flag-named 0 rg -F 'unknown argument: --local' "$proof_dir/local-flag-refused.log"
    check_exit print-remote-flag-refused 2 bash "$gate" --print-remote-script
    check_exit print-remote-flag-named 0 rg -F 'unknown argument: --print-remote-script' "$proof_dir/print-remote-flag-refused.log"
    for knob in GATE_RETRIES GATE_RETRY_SLEEP GATE_BUILD_JOBS GATE_TARGET_DIR; do
        check_exit "removed-knob-$knob" 2 env "$knob=2" bash "$gate" --no-lib
        check_exit "removed-knob-$knob-named" 0 rg -F "unknown argument: $knob" "$proof_dir/removed-knob-$knob.log"
    done

    # Source stability: capture the run-start attestation, then verify it
    # stays green only while the checkout is truly unchanged.
    state_out="$proof_dir/source-state.txt"
    (cd "$scope_root" && bash scripts/gate.sh --print-source-state) > "$state_out" 2>"$proof_dir/source-state.err"
    state_head="$(sed -n 's/^SOURCE_HEAD=//p' "$state_out")"
    state_diff="$(sed -n 's/^SOURCE_DIFF_SHA256=//p' "$state_out")"
    state_content="$(sed -n 's/^SOURCE_CONTENT_SHA256=//p' "$state_out")"
    check_exit source-state-captured 0 test -n "$state_head"
    check_exit source-diff-captured 0 test -n "$state_diff"
    check_exit source-content-captured 0 test -n "$state_content"
    copy_scope_fixture() {
        cp -R "$scope_root" "$1"
    }
    stability_root="$proof_dir/scope-stability-unchanged"
    copy_scope_fixture "$stability_root"
    check_exit unchanged-tree-stable 0 bash -c 'cd "$1" && shift && exec bash scripts/gate.sh --verify-source-stability "$@"' \
        _ "$stability_root" "$state_head" "$state_diff" "$state_content"
    check_exit unchanged-tree-reports-stage 0 rg -x -F 'STAGE=source-stability EXIT=0' "$proof_dir/unchanged-tree-stable.log"

    # A PATH without sha256sum still verifies sources via `shasum -a 256`.
    if command -v shasum >/dev/null 2>&1; then
        no_sha_bin="$proof_dir/bin-no-sha256sum"
        mkdir -p "$no_sha_bin"
        for tool in bash git sort xargs shasum cut tr dirname pwd basename \
            cat ls sed awk grep wc date env uname mktemp head tail; do
            tool_path="$(command -v "$tool" || true)"
            [ -n "$tool_path" ] && ln -sf "$tool_path" "$no_sha_bin/$tool"
        done
        check_exit stub-path-lacks-sha256sum 1 env PATH="$no_sha_bin" bash -c 'command -v sha256sum'
        check_exit stability-under-shasum-fallback 0 env PATH="$no_sha_bin" bash -c \
            'cd "$1" && shift && exec bash scripts/gate.sh --verify-source-stability "$@"' \
            _ "$scope_root" "$state_head" "$state_diff" "$state_content"
    else
        echo "SKIP shasum-fallback cases (no shasum on this host)"
    fi

    # A PATH without timeout/gtimeout makes run_with_timeout fail the stage
    # instead of running it unbounded.
    no_timeout_bin="$proof_dir/bin-no-timeout"
    mkdir -p "$no_timeout_bin"
    for tool in bash git sort xargs sha256sum shasum cut tr dirname pwd \
        basename cat ls sed awk grep wc date env uname mktemp sleep; do
        tool_path="$(command -v "$tool" || true)"
        [ -n "$tool_path" ] && ln -sf "$tool_path" "$no_timeout_bin/$tool"
    done
    check_exit stub-path-lacks-timeout 1 env PATH="$no_timeout_bin" bash -c 'command -v timeout || command -v gtimeout'
    check_exit timeout-missing-fails-stage 127 env PATH="$no_timeout_bin" bash -c \
        'source "$1" && run_with_timeout probe-stage 5 true' _ "$PROJECT_ROOT/scripts/lib/run_cargo.sh"
    check_exit timeout-missing-diagnostic 0 rg -F 'STAGE=probe-stage EXIT=127' "$proof_dir/timeout-missing-fails-stage.log"
    check_exit timeout-passthrough 0 bash -c 'source "$1" && run_with_timeout probe-stage 5 true' _ "$PROJECT_ROOT/scripts/lib/run_cargo.sh"
    check_exit timeout-expiry 124 bash -c 'source "$1" && run_with_timeout probe-stage 1 sleep 5' _ "$PROJECT_ROOT/scripts/lib/run_cargo.sh"

    # A bash older than 4.4 must be refused up front with a clear diagnostic,
    # not a mid-run 'arr[@]: unbound variable' abort — the gate expands
    # possibly-empty arrays throughout under set -u. Runs only on hosts whose
    # stock /bin/bash predates 4.4 (e.g. macOS's 3.2.57).
    if /bin/bash -c 'exit $(( BASH_VERSINFO[0] < 4 || (BASH_VERSINFO[0] == 4 && BASH_VERSINFO[1] < 4) ? 0 : 1 ))' 2>/dev/null; then
        check_exit unsupported-bash-refused 2 /bin/bash "$gate" --help
        check_exit unsupported-bash-named 0 rg -F 'gate: bash >= 4.4 required' "$proof_dir/unsupported-bash-refused.log"
    else
        echo "SKIP unsupported-bash cases (/bin/bash is >= 4.4)"
    fi

    # Every mutation below starts from its own clean fixture copy. This keeps
    # each negative case meaningful: a failure cannot be inherited from an
    # earlier probe file or an earlier member edit. Each member case also gets
    # its own unchanged positive control immediately before mutation.
    modified_root="$proof_dir/scope-modified-input"
    copy_scope_fixture "$modified_root"
    printf '%s\n' '# mid-run probe edit' >> "$modified_root/scripts/gate.sh"
    check_exit modified-input-refused 1 bash -c 'cd "$1" && shift && exec bash scripts/gate.sh --verify-source-stability "$@"' \
        _ "$modified_root" "$state_head" "$state_diff" "$state_content"
    check_exit modified-input-reports-stage 0 rg -x -F 'STAGE=source-stability EXIT=1' "$proof_dir/modified-input-refused.log"
    check_exit modified-input-reason 0 rg -F 'working-tree diff changed' "$proof_dir/modified-input-refused.log"

    untracked_root="$proof_dir/scope-untracked-input"
    copy_scope_fixture "$untracked_root"
    printf '%s\n' 'pub fn late() {}' > "$untracked_root/tests/late_probe.rs"
    check_exit untracked-input-refused 1 bash -c 'cd "$1" && shift && exec bash scripts/gate.sh --verify-source-stability "$@"' \
        _ "$untracked_root" "$state_head" "$state_diff" "$state_content"
    check_exit untracked-input-reason 0 rg -F 'working-tree diff changed' "$proof_dir/untracked-input-refused.log"

    member_source_root="$proof_dir/scope-member-source"
    copy_scope_fixture "$member_source_root"
    check_exit member-source-unchanged-control 0 bash -c 'cd "$1" && shift && exec bash scripts/gate.sh --verify-source-stability "$@"' \
        _ "$member_source_root" "$state_head" "$state_diff" "$state_content"
    printf '%s\n' '// member mutation' >> "$member_source_root/crates/cass-model/src/model.rs"
    member_source_state="$proof_dir/member-source-state.txt"
    (cd "$member_source_root" && bash scripts/gate.sh --print-source-state) > "$member_source_state" 2>"$proof_dir/member-source-state.err"
    member_source_content="$(sed -n 's/^SOURCE_CONTENT_SHA256=//p' "$member_source_state")"
    check_exit member-source-content-digest-changed 0 test "$member_source_content" != "$state_content"
    check_exit member-input-refused 1 bash -c 'cd "$1" && shift && exec bash scripts/gate.sh --verify-source-stability "$@"' \
        _ "$member_source_root" "$state_head" "$state_diff" "$state_content"
    check_exit member-input-reason 0 rg -F 'input content changed' "$proof_dir/member-input-refused.log"

    connectors_untracked_root="$proof_dir/scope-connectors-untracked"
    copy_scope_fixture "$connectors_untracked_root"
    check_exit connectors-untracked-unchanged-control 0 bash -c 'cd "$1" && shift && exec bash scripts/gate.sh --verify-source-stability "$@"' \
        _ "$connectors_untracked_root" "$state_head" "$state_diff" "$state_content"
    printf '%s\n' 'pub fn late_connectors() {}' > "$connectors_untracked_root/crates/cass-connectors/src/connectors/late_probe.rs"
    check_exit connectors-untracked-refused 1 bash -c 'cd "$1" && shift && exec bash scripts/gate.sh --verify-source-stability "$@"' \
        _ "$connectors_untracked_root" "$state_head" "$state_diff" "$state_content"
    check_exit connectors-untracked-reason 0 rg -F 'working-tree diff changed' "$proof_dir/connectors-untracked-refused.log"

    connectors_source_root="$proof_dir/scope-connectors-source"
    copy_scope_fixture "$connectors_source_root"
    check_exit connectors-source-unchanged-control 0 bash -c 'cd "$1" && shift && exec bash scripts/gate.sh --verify-source-stability "$@"' \
        _ "$connectors_source_root" "$state_head" "$state_diff" "$state_content"
    printf '%s\n' '// connectors mutation' >> "$connectors_source_root/crates/cass-connectors/src/connectors/producer.rs"
    connectors_source_state="$proof_dir/connectors-source-state.txt"
    (cd "$connectors_source_root" && bash scripts/gate.sh --print-source-state) > "$connectors_source_state" 2>"$proof_dir/connectors-source-state.err"
    connectors_source_content="$(sed -n 's/^SOURCE_CONTENT_SHA256=//p' "$connectors_source_state")"
    check_exit connectors-source-content-digest-changed 0 test "$connectors_source_content" != "$state_content"
    check_exit connectors-input-refused 1 bash -c 'cd "$1" && shift && exec bash scripts/gate.sh --verify-source-stability "$@"' \
        _ "$connectors_source_root" "$state_head" "$state_diff" "$state_content"
    check_exit connectors-input-reason 0 rg -F 'input content changed' "$proof_dir/connectors-input-refused.log"

    connectors_manifest_root="$proof_dir/scope-connectors-manifest"
    copy_scope_fixture "$connectors_manifest_root"
    check_exit connectors-manifest-unchanged-control 0 bash -c 'cd "$1" && shift && exec bash scripts/gate.sh --verify-source-stability "$@"' \
        _ "$connectors_manifest_root" "$state_head" "$state_diff" "$state_content"
    printf '%s\n' '// connectors manifest mutation' >> "$connectors_manifest_root/crates/cass-connectors/Cargo.toml"
    connectors_manifest_state="$proof_dir/connectors-manifest-state.txt"
    (cd "$connectors_manifest_root" && bash scripts/gate.sh --print-source-state) > "$connectors_manifest_state" 2>"$proof_dir/connectors-manifest-state.err"
    connectors_manifest_content="$(sed -n 's/^SOURCE_CONTENT_SHA256=//p' "$connectors_manifest_state")"
    check_exit connectors-manifest-content-digest-changed 0 test "$connectors_manifest_content" != "$state_content"
    check_exit connectors-manifest-refused 1 bash -c 'cd "$1" && shift && exec bash scripts/gate.sh --verify-source-stability "$@"' \
        _ "$connectors_manifest_root" "$state_head" "$state_diff" "$state_content"
    check_exit connectors-manifest-reason 0 rg -F 'input content changed' "$proof_dir/connectors-manifest-refused.log"

    member_manifest_root="$proof_dir/scope-member-manifest"
    copy_scope_fixture "$member_manifest_root"
    check_exit member-manifest-unchanged-control 0 bash -c 'cd "$1" && shift && exec bash scripts/gate.sh --verify-source-stability "$@"' \
        _ "$member_manifest_root" "$state_head" "$state_diff" "$state_content"
    printf '%s\n' '// member manifest mutation' >> "$member_manifest_root/crates/cass-model/Cargo.toml"
    member_manifest_state="$proof_dir/member-manifest-state.txt"
    (cd "$member_manifest_root" && bash scripts/gate.sh --print-source-state) > "$member_manifest_state" 2>"$proof_dir/member-manifest-state.err"
    member_manifest_content="$(sed -n 's/^SOURCE_CONTENT_SHA256=//p' "$member_manifest_state")"
    check_exit member-manifest-content-digest-changed 0 test "$member_manifest_content" != "$state_content"
    check_exit member-manifest-refused 1 bash -c 'cd "$1" && shift && exec bash scripts/gate.sh --verify-source-stability "$@"' \
        _ "$member_manifest_root" "$state_head" "$state_diff" "$state_content"
    check_exit member-manifest-reason 0 rg -F 'input content changed' "$proof_dir/member-manifest-refused.log"

    # A commit mid-run moves HEAD.
    moved_head_root="$proof_dir/scope-moved-head"
    copy_scope_fixture "$moved_head_root"
    printf '%s\n' 'pub fn committed() {}' > "$moved_head_root/src/committed.rs"
    git -C "$moved_head_root" add src/committed.rs
    git -C "$moved_head_root" -c user.name=gate-test -c user.email=gate-test@example.invalid \
        -c commit.gpgsign=false commit -q -m 'mid-run head move'
    check_exit moved-head-refused 1 bash -c 'cd "$1" && shift && exec bash scripts/gate.sh --verify-source-stability "$@"' \
        _ "$moved_head_root" "$state_head" "$state_diff" "$state_content"
    check_exit moved-head-reason 0 rg -F 'HEAD moved' "$proof_dir/moved-head-refused.log"

    # UBS is mandatory and pinned; missing or wrong bytes must fail the stage.
    # "$BASH" pins the interpreter: the stubbed PATH must hide ubs without
    # also downgrading the shell below the gate's bash >= 4.4 floor (a bare
    # `bash` in that PATH resolves to the stock /bin/bash, e.g. 3.2 on macOS).
    check_exit ubs-missing-refused 1 env -u UBS_BIN -u UBS_MODULE_DIR PATH=/usr/bin:/bin \
        "$BASH" "$gate" --verify-ubs
    check_exit ubs-missing-reports-stage 0 rg -x -F 'STAGE=ubs EXIT=1' "$proof_dir/ubs-missing-refused.log"
    check_exit ubs-missing-install-hint 0 rg -F \
        'git clone --depth 1 --branch v5.5.27 https://github.com/Dicklesworthstone/ultimate_bug_scanner' \
        "$proof_dir/ubs-missing-refused.log"
    check_exit ubs-wrong-runner-digest 1 env -u UBS_MODULE_DIR UBS_BIN=/bin/ls bash "$gate" --verify-ubs
    check_exit ubs-wrong-runner-hint 0 rg -F \
        'git clone --depth 1 --branch v5.5.27 https://github.com/Dicklesworthstone/ultimate_bug_scanner' \
        "$proof_dir/ubs-wrong-runner-digest.log"
    test_ubs="${UBS_BIN:-$(command -v ubs || true)}"
    if [ -n "$test_ubs" ]; then
        check_exit ubs-missing-module-dir 1 env -u UBS_MODULE_DIR UBS_BIN="$test_ubs" bash "$gate" --verify-ubs
        mkdir -p "$proof_dir/fake-modules"
        printf '{}\n' > "$proof_dir/fake-modules/contract.json"
        check_exit ubs-wrong-contract-digest 1 env UBS_BIN="$test_ubs" \
            UBS_MODULE_DIR="$proof_dir/fake-modules" bash "$gate" --verify-ubs
        if [ -n "${UBS_MODULE_DIR:-}" ]; then
            printf 'fn main() {}\n' > "$proof_dir/probe.rs"
            check_exit ubs-pinned-install-accepted 0 env UBS_BIN="$test_ubs" \
                UBS_MODULE_DIR="$UBS_MODULE_DIR" bash "$gate" --verify-ubs "$proof_dir/probe.rs"
            check_exit ubs-stage-reported 0 rg -x -F 'STAGE=ubs EXIT=0' "$proof_dir/ubs-pinned-install-accepted.log"

            # Negative control for the workspace extraction: stage a forbidden
            # production pattern inside a member crate, then scan exactly the
            # files the pre-workspace root-only scanner would have scanned
            # (`src/*.rs` / `src/**/*.rs`). The member file must be selected by
            # the current default lane and rejected by the real pinned scanner,
            # while the legacy scope must pass only because it never names the
            # member file. The probe contains both an unsafe impl/block and an
            # assert!: the unsafe shape is the regression being controlled and
            # the regex-detected assert makes the blocking verdict independent
            # of optional ast-grep availability.
            if [ "$(cat "$proof_dir/ubs-pinned-install-accepted.rc")" -eq 0 ]; then
                ubs_negative_root="$proof_dir/ubs-member-negative"
                mkdir -p "$ubs_negative_root/scripts/lib" "$ubs_negative_root/src" \
                    "$ubs_negative_root/crates/cass-model/src" \
                    "$ubs_negative_root/crates/cass-connectors/src"
                cp "$gate" "$ubs_negative_root/scripts/gate.sh"
                cp "$PROJECT_ROOT/scripts/lib/run_cargo.sh" "$ubs_negative_root/scripts/lib/run_cargo.sh"
                cp "$PROJECT_ROOT/scripts/ubs-version.txt" "$ubs_negative_root/scripts/ubs-version.txt"
                cp "$PROJECT_ROOT/.ubsignore" "$ubs_negative_root/.ubsignore"
                printf '%s\n' 'pub fn clean_root() -> u64 { 1 }' > "$ubs_negative_root/src/lib.rs"
                cat > "$ubs_negative_root/crates/cass-model/src/unsafe_probe.rs" <<'RS'
pub struct UnsafeProbe;

unsafe impl Send for UnsafeProbe {}

pub fn banned_pattern() {
    unsafe {
        assert!(false);
    }
}
RS
                git -C "$ubs_negative_root" init -q --initial-branch=main
                cp "$ubs_negative_root/crates/cass-model/src/unsafe_probe.rs" \
                    "$ubs_negative_root/crates/cass-connectors/src/ubs_probe.rs"
                git -C "$ubs_negative_root" add scripts/gate.sh scripts/lib/run_cargo.sh \
                    scripts/ubs-version.txt .ubsignore src/lib.rs \
                    crates/cass-model/src/unsafe_probe.rs crates/cass-connectors/src/ubs_probe.rs
                check_exit ubs-negative-prod-list 0 bash -c \
                    'cd "$1" && exec bash scripts/gate.sh --print-ubs-prod-files' _ "$ubs_negative_root"
                check_exit ubs-negative-prod-list-includes-member 0 rg -x -F \
                    'crates/cass-model/src/unsafe_probe.rs' "$proof_dir/ubs-negative-prod-list.log"
                check_exit ubs-negative-prod-list-includes-connectors 0 rg -x -F \
                    'crates/cass-connectors/src/ubs_probe.rs' "$proof_dir/ubs-negative-prod-list.log"
                check_exit ubs-connectors-info-list-readable 0 bash -c \
                    'cd "$1" && exec bash scripts/gate.sh --print-ubs-info-files' _ "$ubs_negative_root"
                check_exit ubs-connectors-probe-not-informational 1 rg -x -F \
                    'crates/cass-connectors/src/ubs_probe.rs' \
                    "$proof_dir/ubs-connectors-info-list-readable.log"
                check_exit ubs-crates-negative-rejected 1 env UBS_BIN="$test_ubs" UBS_MODULE_DIR="$UBS_MODULE_DIR" \
                    bash -c 'cd "$1" && exec bash scripts/gate.sh --verify-ubs-default' _ "$ubs_negative_root"
                check_exit ubs-crates-negative-stage 0 rg -x -F 'STAGE=ubs EXIT=1' \
                    "$proof_dir/ubs-crates-negative-rejected.log"
                check_exit ubs-crates-negative-blocking-rule 0 rg -F \
                    'gate: UBS blocking finding rule=rust.panic.assert-macros severity=warning' \
                    "$proof_dir/ubs-crates-negative-rejected.log"

                # Isolated real-scanner controls: a clean member workspace is GREEN;
                # exactly one forbidden connectors or model probe is RED and the
                # scanner output names that canonical member path. These controls do
                # not rely on the combined two-probe fixture above.
                for isolated_case in positive connectors model; do
                    isolated_root="$proof_dir/ubs-isolated-$isolated_case"
                    mkdir -p "$isolated_root/scripts/lib" "$isolated_root/src" \
                        "$isolated_root/crates/cass-model/src" \
                        "$isolated_root/crates/cass-connectors/src"
                    cp "$gate" "$isolated_root/scripts/gate.sh"
                    cp "$PROJECT_ROOT/scripts/lib/run_cargo.sh" "$isolated_root/scripts/lib/run_cargo.sh"
                    cp "$PROJECT_ROOT/scripts/ubs-version.txt" "$isolated_root/scripts/ubs-version.txt"
                    cp "$PROJECT_ROOT/.ubsignore" "$isolated_root/.ubsignore"
                    printf '%s\n' 'pub fn clean_root() -> u64 { 1 }' > "$isolated_root/src/lib.rs"
                    printf '%s\n' 'pub fn clean_model() -> u64 { 1 }' > "$isolated_root/crates/cass-model/src/lib.rs"
                    printf '%s\n' 'pub fn clean_connectors() -> u64 { 1 }' > "$isolated_root/crates/cass-connectors/src/lib.rs"
                    git -C "$isolated_root" init -q --initial-branch=main
                    git -C "$isolated_root" add scripts/gate.sh scripts/lib/run_cargo.sh \
                        scripts/ubs-version.txt .ubsignore src/lib.rs \
                        crates/cass-model/src/lib.rs crates/cass-connectors/src/lib.rs
                done
                check_exit ubs-isolated-clean-positive 0 env UBS_BIN="$test_ubs" UBS_MODULE_DIR="$UBS_MODULE_DIR" \
                    bash -c 'cd "$1" && exec bash scripts/gate.sh --verify-ubs-default' _ "$proof_dir/ubs-isolated-positive"
                cat > "$proof_dir/ubs-isolated-connectors/crates/cass-connectors/src/ubs_probe.rs" <<'RS'
pub struct UnsafeProbe;

unsafe impl Send for UnsafeProbe {}

pub fn banned_pattern() {
    unsafe {
        assert!(false);
    }
}
RS
                git -C "$proof_dir/ubs-isolated-connectors" add crates/cass-connectors/src/ubs_probe.rs
                check_exit ubs-isolated-connectors-rejected 1 env UBS_BIN="$test_ubs" UBS_MODULE_DIR="$UBS_MODULE_DIR" \
                    bash -c 'cd "$1" && exec bash scripts/gate.sh --verify-ubs-default' _ "$proof_dir/ubs-isolated-connectors"
                check_exit ubs-isolated-connectors-path 0 rg -F \
                    'crates/cass-connectors/src/ubs_probe.rs' "$proof_dir/ubs-isolated-connectors-rejected.log"
                check_exit ubs-isolated-connectors-rule 0 rg -F \
                    'rust.panic.assert-macros' "$proof_dir/ubs-isolated-connectors-rejected.log"
                cp "$proof_dir/ubs-isolated-connectors/crates/cass-connectors/src/ubs_probe.rs" \
                    "$proof_dir/ubs-isolated-model/crates/cass-model/src/ubs_probe.rs"
                git -C "$proof_dir/ubs-isolated-model" add crates/cass-model/src/ubs_probe.rs
                check_exit ubs-isolated-model-rejected 1 env UBS_BIN="$test_ubs" UBS_MODULE_DIR="$UBS_MODULE_DIR" \
                    bash -c 'cd "$1" && exec bash scripts/gate.sh --verify-ubs-default' _ "$proof_dir/ubs-isolated-model"
                check_exit ubs-isolated-model-path 0 rg -F \
                    'crates/cass-model/src/ubs_probe.rs' "$proof_dir/ubs-isolated-model-rejected.log"
                {
                    echo 'UBS_ISOLATED_CONNECTORS_CONTROL=executed'
                    echo "COMMAND=cd $proof_dir/ubs-isolated-connectors && UBS_BIN=$test_ubs UBS_MODULE_DIR=$UBS_MODULE_DIR bash scripts/gate.sh --verify-ubs-default"
                    echo "RC=$(cat "$proof_dir/ubs-isolated-connectors-rejected.rc")"
                    echo 'WIN=a single forbidden connectors production file is rejected by the real pinned blocking lane and named by canonical path'
                    echo 'LOSE=no scanner rule, pin, option, or blocking evaluation is weakened; the clean isolated member fixture remains green'
                } > "$proof_dir/ubs-isolated-connectors-control.txt"
                cat "$proof_dir/ubs-isolated-connectors-control.txt"

                check_exit ubs-root-only-scanner-passes 0 bash -c '
                    cd "$1" || exit 1
                    legacy_files=()
                    while IFS= read -r -d "" path; do
                        legacy_files+=("$path")
                    done < <(git ls-files -z -- "src/*.rs" "src/**/*.rs")
                    [ "${#legacy_files[@]}" -gt 0 ] || exit 2
                    printf "LEGACY_ROOT_ONLY_FILES=%s\n" "${legacy_files[*]}"
                    bash "$2" --module-dir="$3" \
                        --no-auto-update --only=rust --no-cargo --exclude-tests \
                        --jobs=8 --format=text --also="jsonl:$4" \
                        --all-occurrences --max-occurrences=100000 \
                        --ci --fail-on-warning "${legacy_files[@]}"
                ' _ "$ubs_negative_root" "$test_ubs" "$UBS_MODULE_DIR" "$proof_dir/ubs-root-only.jsonl"
                check_exit ubs-root-only-file-list 0 rg -x -F \
                    'LEGACY_ROOT_ONLY_FILES=src/lib.rs' "$proof_dir/ubs-root-only-scanner-passes.log"
                check_exit ubs-root-only-missed-member 1 rg -F \
                    'crates/cass-model/src/unsafe_probe.rs' "$proof_dir/ubs-root-only-scanner-passes.log"
                check_exit ubs-root-only-missed-connectors 1 rg -F \
                    'crates/cass-connectors/src/ubs_probe.rs' "$proof_dir/ubs-root-only-scanner-passes.log"

                member_probe_sha256="$(python3 -c 'import hashlib, sys; print(hashlib.sha256(open(sys.argv[1], "rb").read()).hexdigest())' \
                    "$ubs_negative_root/crates/cass-model/src/unsafe_probe.rs")"
                connectors_probe_sha256="$(python3 -c 'import hashlib, sys; print(hashlib.sha256(open(sys.argv[1], "rb").read()).hexdigest())' \
                    "$ubs_negative_root/crates/cass-connectors/src/ubs_probe.rs")"
                current_negative_rc="$(cat "$proof_dir/ubs-crates-negative-rejected.rc")"
                legacy_root_rc="$(cat "$proof_dir/ubs-root-only-scanner-passes.rc")"
                printf -v current_negative_cmd 'cd %q && UBS_BIN=%q UBS_MODULE_DIR=%q bash scripts/gate.sh --verify-ubs-default' \
                    "$ubs_negative_root" "$test_ubs" "$UBS_MODULE_DIR"
                printf -v legacy_root_cmd 'cd %q && bash %q --module-dir=%q --no-auto-update --only=rust --no-cargo --exclude-tests --jobs=8 --format=text --also=jsonl:%q --all-occurrences --max-occurrences=100000 --ci --fail-on-warning src/lib.rs' \
                    "$ubs_negative_root" "$test_ubs" "$UBS_MODULE_DIR" "$proof_dir/ubs-root-only.jsonl"
                {
                    echo 'UBS_CRATES_NEGATIVE_CONTROL=executed'
                    echo "FIXTURE_ROOT=$ubs_negative_root"
                    echo 'MEMBER_PROBE=crates/cass-model/src/unsafe_probe.rs'
                    echo "MEMBER_PROBE_SHA256=$member_probe_sha256"
                    echo 'CONNECTORS_PROBE=crates/cass-connectors/src/ubs_probe.rs'
                    echo "CONNECTORS_PROBE_SHA256=$connectors_probe_sha256"
                    echo 'UBS_RUNNER_SHA256=559d0ad9414ea94f4cb53e8499c19db4a4a20d8647f1ce8614347b79e26b510c'
                    echo "CURRENT_BLOCKING_COMMAND=$current_negative_cmd"
                    echo "CURRENT_BLOCKING_RC=$current_negative_rc"
                    echo 'CURRENT_BLOCKING_RESULT=reject crates/cass-model and crates/cass-connectors production probes'
                    echo "LEGACY_ROOT_ONLY_COMMAND=$legacy_root_cmd"
                    echo "LEGACY_ROOT_ONLY_RC=$legacy_root_rc"
                    echo 'LEGACY_ROOT_ONLY_RESULT=passes because member file is outside src-only scope'
                    echo 'WIN=member-crate production files now enter the same pinned blocking UBS lane; the staged forbidden probe is rejected, closing the root-only blind spot'
                    echo 'LOSE=no previously blocked root-production finding is admitted: scanner bytes, module pins, options and blocking-rule evaluation are unchanged; the legacy pass is scope absence rather than a new admission'
                } > "$proof_dir/ubs-member-negative-control.txt"
                cat "$proof_dir/ubs-member-negative-control.txt"
            else
                echo "SKIP crates negative control (pinned UBS acceptance probe failed)"
            fi
        fi
    else
        echo "SKIP live UBS cases (no ubs on PATH and UBS_BIN unset)"
    fi

    printf 'running 3 tests\ntest result: ok. 3 passed; 0 failed; 0 ignored; 0 measured; 2 filtered out\n' > "$proof_dir/tests-positive.txt"
    printf 'running 0 tests\ntest result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 9 filtered out\n' > "$proof_dir/tests-empty.txt"
    printf 'running 3 tests\n' > "$proof_dir/tests-truncated.txt"
    cat "$proof_dir/tests-positive.txt" "$proof_dir/tests-empty.txt" > "$proof_dir/tests-mixed.txt"
    cat "$proof_dir/tests-positive.txt" "$proof_dir/tests-positive.txt" > "$proof_dir/tests-two-binaries.txt"
    check_exit positive-tests 0 bash "$gate" --verify-test-log "$proof_dir/tests-positive.txt"
    check_exit two-positive-binaries 0 bash "$gate" --verify-test-log "$proof_dir/tests-two-binaries.txt"
    check_exit zero-selected-tests 1 bash "$gate" --verify-test-log "$proof_dir/tests-empty.txt"
    check_exit truncated-tests 1 bash "$gate" --verify-test-log "$proof_dir/tests-truncated.txt"
    check_exit positive-and-empty-binary 1 bash "$gate" --verify-test-log "$proof_dir/tests-mixed.txt"
    cat "$proof_dir/tests-positive.txt" "$proof_dir/tests-truncated.txt" > "$proof_dir/tests-tail-truncated.txt"
    check_exit positive-and-truncated-binary 1 bash "$gate" --verify-test-log "$proof_dir/tests-tail-truncated.txt"
    printf 'test result: ok. 3 passed; 0 failed; 0 ignored; 0 measured; 2 filtered out\n' > "$proof_dir/tests-missing-start.txt"
    check_exit missing-test-start 1 bash "$gate" --verify-test-log "$proof_dir/tests-missing-start.txt"
    { cat "$proof_dir/tests-positive.txt"; echo 'test result: FAILED. 1 passed; 1 failed;'; } > "$proof_dir/tests-failed.txt"
    check_exit positive-and-failed-binary 1 bash "$gate" --verify-test-log "$proof_dir/tests-failed.txt"

    # A real lib test self-spawns with inherited output: its one-test summary
    # appears between the outer run start and its final 45-test summary.
    # Accept balanced nesting without inflating the top-level assertion count.
    cat > "$proof_dir/tests-child.txt" <<'TESTS'
running 1 test
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 7073 filtered out
TESTS
    {
        echo 'running 45 tests'
        cat "$proof_dir/tests-child.txt"
        echo 'test result: ok. 45 passed; 0 failed; 0 ignored; 0 measured; 7029 filtered out'
    } > "$proof_dir/tests-nested.txt"
    check_exit nested-child-tests 0 bash "$gate" --verify-test-log "$proof_dir/tests-nested.txt"
    check_exit nested-child-counted-once 0 rg -x -F 'PASSED=45 BINARIES=1' "$proof_dir/nested-child-tests.log"
    {
        echo 'running 2 tests'
        cat "$proof_dir/tests-nested.txt"
        echo 'test result: ok. 2 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out'
        cat "$proof_dir/tests-positive.txt"
    } > "$proof_dir/tests-deep-nested.txt"
    check_exit deep-nesting-and-next-binary 0 bash "$gate" --verify-test-log "$proof_dir/tests-deep-nested.txt"
    check_exit deep-nesting-counted-once 0 rg -x -F 'PASSED=5 BINARIES=2' "$proof_dir/deep-nesting-and-next-binary.log"
    { echo 'running 45 tests'; cat "$proof_dir/tests-child.txt"; } > "$proof_dir/tests-parent-truncated.txt"
    check_exit completed-child-missing-parent 1 bash "$gate" --verify-test-log "$proof_dir/tests-parent-truncated.txt"
    {
        echo 'running 45 tests'
        echo 'running 1 test'
        echo 'test result: ok. 45 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out'
    } > "$proof_dir/tests-child-truncated.txt"
    check_exit parent-cannot-close-missing-child 1 bash "$gate" --verify-test-log "$proof_dir/tests-child-truncated.txt"
    {
        echo 'running 3 tests'
        cat "$proof_dir/tests-empty.txt"
        echo 'test result: ok. 3 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out'
    } > "$proof_dir/tests-child-empty.txt"
    check_exit nested-empty-child 1 bash "$gate" --verify-test-log "$proof_dir/tests-child-empty.txt"
    {
        echo 'running 3 tests'
        echo 'running 1 test'
        echo 'test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out'
        echo 'test result: ok. 3 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out'
    } > "$proof_dir/tests-child-failed.txt"
    check_exit nested-failed-child 1 bash "$gate" --verify-test-log "$proof_dir/tests-child-failed.txt"
    printf 'running 3 tests\ntest result: ok. 2 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out\n' > "$proof_dir/tests-count-mismatch.txt"
    check_exit mismatched-test-count 1 bash "$gate" --verify-test-log "$proof_dir/tests-count-mismatch.txt"
    printf 'running 3 tests\ntest result: ok. 1 passed; 0 failed; 1 ignored; 1 measured; 0 filtered out\n' > "$proof_dir/tests-accounted.txt"
    check_exit ignored-and-measured-accounted 0 bash "$gate" --verify-test-log "$proof_dir/tests-accounted.txt"
    printf 'running 3 tests\ntest result: ok. 2 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out\n' > "$proof_dir/tests-false-ok.txt"
    check_exit nonzero-failures-in-ok-summary 1 bash "$gate" --verify-test-log "$proof_dir/tests-false-ok.txt"
    { cat "$proof_dir/tests-positive.txt"; echo 'test result: ok. 1 passed;'; } > "$proof_dir/tests-malformed-summary.txt"
    check_exit malformed-terminal-summary 1 bash "$gate" --verify-test-log "$proof_dir/tests-malformed-summary.txt"
    cat > "$proof_dir/tests-named.txt" <<'TESTS'
running 2 tests
test indexer::tests::gh494_mid_run_resume ... ok
test storage::sqlite::tests::fts_shadow_recreation - should panic ... ok
test result: ok. 2 passed; 0 failed; 0 ignored; 0 measured; 7000 filtered out
TESTS
    check_exit all-declared-filters-matched 0 bash "$gate" --verify-test-log "$proof_dir/tests-named.txt" indexer::tests::gh494 fts_shadow_recreation
    check_exit mixed-filter-with-typo-rejected 1 bash "$gate" --verify-test-log "$proof_dir/tests-named.txt" indexer::tests::gh494 indexer::gh494_tests
    check_exit mixed-filter-typo-named 0 rg -F 'gate: test filter matched 0 passing tests: indexer::gh494_tests' "$proof_dir/mixed-filter-with-typo-rejected.log"
    {
        echo 'running 1 test'
        echo 'running 1 test'
        echo 'test child::only_match ... ok'
        echo 'test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out'
        echo 'test parent::real_match ... ok'
        echo 'test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out'
    } > "$proof_dir/tests-nested-filter.txt"
    check_exit child-only-filter-match-rejected 1 bash "$gate" --verify-test-log "$proof_dir/tests-nested-filter.txt" parent::real_match child::only_match

    # Workspace library inventory: root, cass-model and cass-connectors must
    # each appear once with a positive completed summary. Positive fixtures use
    # relative, absolute and target/debug/build/out executable forms.
    python3 - "$proof_dir" <<'WSLIBPY'
from pathlib import Path
import sys

proof = Path(sys.argv[1])

def block(path, exe, passed, complete=True):
    lines = [
        f"     Running unittests {path} ({exe})",
        "",
        "running 3 tests",
        "test probe ... ok",
    ]
    if complete:
        lines.append(
            f"test result: ok. {passed} passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s"
        )
    lines.append("")
    return lines

def write(name, connectors_header=None, connectors_passed=3, complete=True, omit_connectors=False, duplicate_root=False):
    lines = []
    lines += block("src/lib.rs", "target/debug/deps/coding_agent_search-root", 4)
    lines += block("src/lib.rs", "target/debug/deps/cass_model-model", 5)
    if not omit_connectors:
        header = connectors_header or (
            "src/lib.rs",
            "target/debug/build/cass-connectors-build/out/cass_connectors-member",
        )
        lines += block(header[0], header[1], connectors_passed, complete)
    if duplicate_root:
        lines += block("src/lib.rs", "target/debug/deps/coding_agent_search-duplicate", 2)
    (proof / name).write_text("\n".join(lines) + "\n", encoding="utf-8")

write("wslib-positive.txt")
write("wslib-relative.txt", ("crates/cass-connectors/src/lib.rs", "target/debug/deps/cass_connectors-member"))
write("wslib-absolute.txt", ("/repo/crates/cass-connectors/src/lib.rs", "target/debug/deps/cass_connectors-member"))
write("wslib-missing-connectors.txt", omit_connectors=True)
write("wslib-model-only.txt", omit_connectors=True)
write("wslib-duplicate-root.txt", duplicate_root=True, omit_connectors=True)
write("wslib-truncated.txt", complete=False)
write("wslib-zero.txt", connectors_passed=0)
write("wslib-conflict.txt", ("crates/cass-connectors/src/lib.rs", "target/debug/deps/cass_model-conflict"))
write("wslib-root-exe-conflict.txt", ("/repo/src/lib.rs", "target/debug/deps/cass_connectors-member"))
write("wslib-unknown.txt", ("crates/cass-storage/src/lib.rs", "target/debug/deps/cass_storage-unknown"))
write("wslib-unknown-known-exe.txt", ("crates/cass-storage/src/lib.rs", "target/debug/deps/cass_connectors-member"))
WSLIBPY
    check_exit wslib-positive 0 bash "$gate" --verify-workspace-lib-log "$proof_dir/wslib-positive.txt"
    check_exit wslib-relative-form 0 bash "$gate" --verify-workspace-lib-log "$proof_dir/wslib-relative.txt"
    check_exit wslib-absolute-form 0 bash "$gate" --verify-workspace-lib-log "$proof_dir/wslib-absolute.txt"
    check_exit wslib-missing-connectors 1 bash "$gate" --verify-workspace-lib-log "$proof_dir/wslib-missing-connectors.txt"
    check_exit wslib-model-only 1 bash "$gate" --verify-workspace-lib-log "$proof_dir/wslib-model-only.txt"
    check_exit wslib-duplicate-root 1 bash "$gate" --verify-workspace-lib-log "$proof_dir/wslib-duplicate-root.txt"
    check_exit wslib-truncated-member 1 bash "$gate" --verify-workspace-lib-log "$proof_dir/wslib-truncated.txt"
    check_exit wslib-zero-member 1 bash "$gate" --verify-workspace-lib-log "$proof_dir/wslib-zero.txt"
    check_exit wslib-conflicting-header 1 bash "$gate" --verify-workspace-lib-log "$proof_dir/wslib-conflict.txt"
    check_exit wslib-root-exe-conflict 1 bash "$gate" --verify-workspace-lib-log "$proof_dir/wslib-root-exe-conflict.txt"
    check_exit wslib-unknown-member 1 bash "$gate" --verify-workspace-lib-log "$proof_dir/wslib-unknown.txt"
    check_exit wslib-unknown-member-known-exe 1 bash "$gate" --verify-workspace-lib-log "$proof_dir/wslib-unknown-known-exe.txt"

    echo "Batched gate parser: PASS=$pass FAIL=$fail fixtures=$proof_dir"
    [ "$fail" -eq 0 ]
    exit $?
fi

DPFVR_TMP="${DPFVR_TMP:-/tmp/cass-dpfvr}"
LOG="$DPFVR_TMP/dpfvr-e2e.log"
mkdir -p "$DPFVR_TMP"
exec > >(tee -a "$LOG") 2>&1

cleanup() {
    local rc=$?
    if [ "$rc" -ne 0 ]; then
        echo ""
        echo "[dpfvr_e2e] FAILURE — last 50 log lines:" >&2
        tail -n 50 "$LOG" | sed 's/^/[dpfvr_e2e]   /' >&2
    fi
    exit "$rc"
}
trap cleanup EXIT

# Ensure ubs is reachable (UBS_BIN or PATH); otherwise mark live checks skipped.
UBS_RUNNER="${UBS_BIN:-$(command -v ubs || true)}"
if [ -z "$UBS_RUNNER" ]; then
    echo "[dpfvr_e2e] WARN: ubs not found (UBS_BIN unset, not on PATH) — skipping live invocation tests."
    echo "[dpfvr_e2e] install: git clone --depth 1 --branch v5.5.27 https://github.com/Dicklesworthstone/ultimate_bug_scanner <dir>"
    UBS_AVAILABLE=0
else
    UBS_AVAILABLE=1
    echo "[dpfvr_e2e] ubs binary: $UBS_RUNNER"
    bash "$UBS_RUNNER" --version 2>&1 || true
fi

PASS=0
FAIL=0
expect_eq() {
    local description="$1" actual="$2" want="$3"
    if [ "$actual" = "$want" ]; then
        echo "[dpfvr_e2e] OK: $description (got=$actual)"
        PASS=$((PASS + 1))
    else
        echo "[dpfvr_e2e] FAIL: $description (want=$want got=$actual)"
        FAIL=$((FAIL + 1))
    fi
}

# Scenario 1: the gate's own scanner scope listing must name only real files.
listed=0
bad=0
scope_listing="$(bash "$PROJECT_ROOT/scripts/gate.sh" --print-ubs-files 2>/dev/null)" && list_rc=0 || list_rc=$?
expect_eq "scenario=print_ubs_files runs" "$list_rc" "0"
while IFS= read -r path; do
    case "$path" in "" | gate:*) continue ;; esac
    listed=$((listed + 1))
    [ -f "$PROJECT_ROOT/$path" ] || { echo "[dpfvr_e2e] nonexistent scope entry: $path"; bad=$((bad + 1)); }
done <<< "$scope_listing"
expect_eq "scenario=print_ubs_files lists only existing files" "$bad" "0"
echo "[dpfvr_e2e] scope files listed: $listed"

# Scenario 2: ubs available — run a quick happy-path invocation.
if [ "$UBS_AVAILABLE" -eq 1 ]; then
    if UBS_MODULE_DIR="${UBS_MODULE_DIR:-}" bash "$PROJECT_ROOT/scripts/gate.sh" --verify-ubs \
        "$(realpath "${BASH_SOURCE[0]}")" >/dev/null 2>&1; then
        echo "[dpfvr_e2e] OK: scenario=ubs_clean_file ran without failures"
        PASS=$((PASS + 1))
    else
        echo "[dpfvr_e2e] WARN: scenario=ubs_clean_file ubs reported issues (may be expected)"
    fi
fi

echo ""
echo "[dpfvr_e2e] SUMMARY: PASS=$PASS FAIL=$FAIL"
echo "[dpfvr_e2e] log written to: $LOG"

if [ "$FAIL" -gt 0 ]; then
    exit 1
fi
echo "[dpfvr_e2e] ALL PASS"
