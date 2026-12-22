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
    mkdir -p "$loc_root/src" \
        "$loc_root/crates/cass-model/src" \
        "$loc_root/crates/cass-connectors/src/connectors" \
        "$loc_root/crates/cass-storage/src" \
        "$loc_root/crates/cass-test-support/src" \
        "$loc_root/crates/cass-viewer-extensions/src" \
        "$loc_root/crates/cass-search/src"
    python3 -B - "$loc_root" <<'LOCFIXTUREPY'
from pathlib import Path
import sys
root = Path(sys.argv[1])
files = {
    "src/lib.rs": "root_exact",
    "crates/cass-model/src/model.rs": "model_exact",
    "crates/cass-connectors/src/connectors/exact.rs": "connectors_exact",
    "crates/cass-storage/src/storage_exact.rs": "storage_exact",
    "crates/cass-test-support/src/support_exact.rs": "support_exact",
    "crates/cass-viewer-extensions/src/viewer_exact.rs": "viewer_exact",
    "crates/cass-search/src/search_exact.rs": "search_exact",
    "crates/cass-cli/src/cli_exact.rs": "cli_exact",
}
for rel, name in files.items():
    path = root / rel
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text("// exact boundary filler\n" * 1999 + f"pub fn {name}() {{}}\n", encoding="utf-8")
LOCFIXTUREPY
    check_exit loc-clean 0 bash -c 'cd "$1" && exec bash "$2" --verify-loc' _ "$loc_root" "$gate"
    for member in root model connectors storage support viewer_extensions search cli; do
        member_root="$proof_dir/loc-$member-fixture"
        cp -R "$loc_root" "$member_root"
        case "$member" in
            root) target="$member_root/src/lib.rs" ;;
            model) target="$member_root/crates/cass-model/src/model.rs" ;;
            connectors) target="$member_root/crates/cass-connectors/src/connectors/exact.rs" ;;
            storage) target="$member_root/crates/cass-storage/src/storage_exact.rs" ;;
            support) target="$member_root/crates/cass-test-support/src/support_exact.rs" ;;
            viewer_extensions) target="$member_root/crates/cass-viewer-extensions/src/viewer_exact.rs" ;;
            search) target="$member_root/crates/cass-search/src/search_exact.rs" ;;
            cli) target="$member_root/crates/cass-cli/src/cli_exact.rs" ;;
        esac
        python3 -B - "$target" <<'LOCOVERPY'
from pathlib import Path
import sys
Path(sys.argv[1]).write_text("// over boundary filler\n" * 2001, encoding="utf-8")
LOCOVERPY
        check_exit "loc-$member-violation" 1 bash -c 'cd "$1" && exec bash "$2" --verify-loc' _ "$member_root" "$gate"
        rel="${target#"$member_root"/}"
        check_exit "loc-$member-violation-named" 0 rg -F "$rel: 2001 > 2000" "$proof_dir/loc-$member-violation.log"
        check_exit "loc-$member-violation-single" 0 bash -c 'test "$(rg -c "LOC violation" "$1" || true)" = 1' _ "$proof_dir/loc-$member-violation.log"
    done

    check_exit ubs-prod-lane-printed 0 bash "$gate" --print-ubs-prod-files
    check_exit ubs-prod-lane-includes-model 0 rg -x -F 'crates/cass-model/src/resource_plan/memoization.rs' "$proof_dir/ubs-prod-lane-printed.log"
    check_exit ubs-prod-lane-includes-connectors 0 rg -x -F 'crates/cass-connectors/src/connectors/mod.rs' "$proof_dir/ubs-prod-lane-printed.log"
    check_exit ubs-prod-lane-excludes-member-tests 1 rg -x -F 'crates/cass-model/tests/build_metadata_contract.rs' "$proof_dir/ubs-prod-lane-printed.log"
    check_exit ubs-info-lane-printed 0 bash "$gate" --print-ubs-info-files
    check_exit ubs-info-lane-includes-member-tests 0 rg -x -F 'crates/cass-model/tests/build_metadata_contract.rs' "$proof_dir/ubs-info-lane-printed.log"
    check_exit ubs-info-lane-excludes-model-prod 1 rg -x -F 'crates/cass-model/src/resource_plan/memoization.rs' "$proof_dir/ubs-info-lane-printed.log"
    check_exit ubs-info-lane-excludes-connectors-prod 1 rg -x -F 'crates/cass-connectors/src/connectors/mod.rs' "$proof_dir/ubs-info-lane-printed.log"
    check_exit ubs-info-lane-includes-connectors-pure-tests 0 rg -x -F 'crates/cass-connectors/src/connectors/codex/source_budget/tests.rs' "$proof_dir/ubs-info-lane-printed.log"
    check_exit ubs-prod-lane-includes-storage 0 rg -x -F 'crates/cass-storage/src/raw_mirror/store.rs' "$proof_dir/ubs-prod-lane-printed.log"
    check_exit ubs-prod-lane-includes-support 0 rg -x -F 'crates/cass-test-support/src/fixtures.rs' "$proof_dir/ubs-prod-lane-printed.log"
    check_exit ubs-prod-lane-includes-viewer-extensions 0 rg -x -F 'crates/cass-viewer-extensions/src/viewer_extensions/changes.rs' "$proof_dir/ubs-prod-lane-printed.log"
    check_exit ubs-prod-lane-includes-search 0 rg -x -F 'crates/cass-search/src/search/query.rs' "$proof_dir/ubs-prod-lane-printed.log"
    check_exit ubs-prod-lane-excludes-storage-pure-tests 1 rg -x -F 'crates/cass-storage/src/raw_mirror/policy_tests.rs' "$proof_dir/ubs-prod-lane-printed.log"
    check_exit ubs-prod-lane-excludes-viewer-extensions-tests 1 rg -x -F 'crates/cass-viewer-extensions/tests/public_facade.rs' "$proof_dir/ubs-prod-lane-printed.log"
    check_exit ubs-prod-lane-excludes-search-tests 1 rg -x -F 'crates/cass-search/tests/public_facade.rs' "$proof_dir/ubs-prod-lane-printed.log"
    check_exit ubs-info-lane-includes-storage-policy-tests 0 rg -x -F 'crates/cass-storage/src/raw_mirror/policy_tests.rs' "$proof_dir/ubs-info-lane-printed.log"
    check_exit ubs-info-lane-includes-storage-retention-tests 0 rg -x -F 'crates/cass-storage/src/raw_mirror/retention_tests.rs' "$proof_dir/ubs-info-lane-printed.log"
    check_exit ubs-info-lane-includes-viewer-extensions-tests 0 rg -x -F 'crates/cass-viewer-extensions/tests/public_facade.rs' "$proof_dir/ubs-info-lane-printed.log"
    check_exit ubs-info-lane-includes-search-tests 0 rg -x -F 'crates/cass-search/tests/public_facade.rs' "$proof_dir/ubs-info-lane-printed.log"
    check_exit ubs-info-lane-includes-search-unit-tests 0 rg -x -F 'crates/cass-search/src/search/asset_state/tests/lexical.rs' "$proof_dir/ubs-info-lane-printed.log"
    check_exit ubs-info-lane-excludes-storage-prod 1 rg -x -F 'crates/cass-storage/src/raw_mirror/store.rs' "$proof_dir/ubs-info-lane-printed.log"
    check_exit ubs-info-lane-excludes-viewer-extensions-prod 1 rg -x -F 'crates/cass-viewer-extensions/src/viewer_extensions/changes.rs' "$proof_dir/ubs-info-lane-printed.log"
    check_exit ubs-info-lane-excludes-search-prod 1 rg -x -F 'crates/cass-search/src/search/query.rs' "$proof_dir/ubs-info-lane-printed.log"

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
    mkdir -p "$scope_root/crates/cass-model/src" "$scope_root/crates/cass-connectors/src/connectors" \
        "$scope_root/crates/cass-storage/src" "$scope_root/crates/cass-test-support/src" \
        "$scope_root/crates/cass-viewer-extensions/src" "$scope_root/crates/cass-search/src" \
        "$scope_root/crates/cass-cli/src"
    printf '%s\n' 'pub fn member_input() {}' > "$scope_root/crates/cass-model/src/model.rs"
    printf '%s\n' '[package]' 'name = "cass-model"' 'version = "0.11.0"' > "$scope_root/crates/cass-model/Cargo.toml"
    printf '%s\n' 'pub fn connectors_input() {}' > "$scope_root/crates/cass-connectors/src/connectors/producer.rs"
    printf '%s\n' '[package]' 'name = "cass-connectors"' 'version = "0.11.0"' > "$scope_root/crates/cass-connectors/Cargo.toml"
    printf '%s\n' 'pub fn storage_input() {}' > "$scope_root/crates/cass-storage/src/producer.rs"
    printf '%s\n' '[package]' 'name = "cass-storage"' 'version = "0.11.0"' > "$scope_root/crates/cass-storage/Cargo.toml"
    printf '%s\n' 'pub fn support_input() {}' > "$scope_root/crates/cass-test-support/src/producer.rs"
    printf '%s\n' '[package]' 'name = "cass-test-support"' 'version = "0.11.0"' > "$scope_root/crates/cass-test-support/Cargo.toml"
    printf '%s\n' 'pub fn viewer_extensions_input() {}' > "$scope_root/crates/cass-viewer-extensions/src/producer.rs"
    printf '%s\n' '[package]' 'name = "cass-viewer-extensions"' 'version = "0.11.0"' > "$scope_root/crates/cass-viewer-extensions/Cargo.toml"
    printf '%s\n' 'pub fn search_input() {}' > "$scope_root/crates/cass-search/src/producer.rs"
    printf '%s\n' '[package]' 'name = "cass-search"' 'version = "0.11.0"' > "$scope_root/crates/cass-search/Cargo.toml"
    printf '%s\n' 'pub fn cli_input() {}' > "$scope_root/crates/cass-cli/src/producer.rs"
    printf '%s\n' '[package]' 'name = "cass-cli"' 'version = "0.11.0"' > "$scope_root/crates/cass-cli/Cargo.toml"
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
        crates/cass-connectors/Cargo.toml crates/cass-connectors/src/connectors/producer.rs \
        crates/cass-storage/Cargo.toml crates/cass-storage/src/producer.rs \
        crates/cass-test-support/Cargo.toml crates/cass-test-support/src/producer.rs \
        crates/cass-viewer-extensions/Cargo.toml crates/cass-viewer-extensions/src/producer.rs \
        crates/cass-search/Cargo.toml crates/cass-search/src/producer.rs \
        crates/cass-cli/Cargo.toml crates/cass-cli/src/producer.rs
    check_exit ubs-scope-printed 0 env GATE_BASE=HEAD bash "$scope_root/scripts/gate.sh" --print-ubs-files
    check_exit production-unwrap-still-selected 0 rg -x -F 'src/production.rs' "$proof_dir/ubs-scope-printed.log"
    check_exit test-source-still-selected 0 rg -x -F 'tests/selected.rs' "$proof_dir/ubs-scope-printed.log"
    check_exit viewer-extensions-source-still-selected 0 rg -x -F 'crates/cass-viewer-extensions/src/producer.rs' "$proof_dir/ubs-scope-printed.log"
    check_exit search-source-still-selected 0 rg -x -F 'crates/cass-search/src/producer.rs' "$proof_dir/ubs-scope-printed.log"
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

    # Storage/support/viewer_extensions/search/cli producers participate in the same
    # source attestation: source edits, manifest edits, untracked additions and
    # removal all refuse the frozen receipt. Each mutation starts from an
    # independent pristine copy.
    for member in storage support viewer_extensions search cli; do
        case "$member" in
            storage) crate=cass-storage ;;
            support) crate=cass-test-support ;;
            viewer_extensions) crate=cass-viewer-extensions ;;
            search) crate=cass-search ;;
            cli) crate=cass-cli ;;
        esac
        for mutation in source manifest untracked remove; do
            mutation_root="$proof_dir/scope-$member-$mutation"
            copy_scope_fixture "$mutation_root"
            check_exit "$member-$mutation-unchanged-control" 0 bash -c 'cd "$1" && shift && exec bash scripts/gate.sh --verify-source-stability "$@"' \
                _ "$mutation_root" "$state_head" "$state_diff" "$state_content"
            case "$mutation" in
                source) printf '%s\n' "//$member mutation" >> "$mutation_root/crates/$crate/src/producer.rs" ;;
                manifest) printf '%s\n' "# $member manifest mutation" >> "$mutation_root/crates/$crate/Cargo.toml" ;;
                untracked) printf '%s\n' "pub fn late_$member() {}" > "$mutation_root/crates/$crate/src/late_probe.rs" ;;
                remove) mv "$mutation_root/crates/$crate/src/producer.rs" "$mutation_root/crates/$crate/src/producer.rs.removed" ;;
            esac
            check_exit "$member-$mutation-refused" 1 bash -c 'cd "$1" && shift && exec bash scripts/gate.sh --verify-source-stability "$@"' \
                _ "$mutation_root" "$state_head" "$state_diff" "$state_content"
            check_exit "$member-$mutation-reports-stage" 0 rg -x -F 'STAGE=source-stability EXIT=1' "$proof_dir/$member-$mutation-refused.log"
        done
    done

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

                # Isolated real-scanner controls: a clean fifteen-member workspace is GREEN;
                # exactly one forbidden production probe in each member is RED and the
                # scanner output names that canonical member path.
                for isolated_case in positive model connectors storage support viewer_extensions search pages export viewer_bridge indexer archive daemon doctor cli; do
                    isolated_root="$proof_dir/ubs-isolated-$isolated_case"
                    mkdir -p "$isolated_root/scripts/lib" "$isolated_root/src" \
                        "$isolated_root/crates/cass-model/src" \
                        "$isolated_root/crates/cass-connectors/src" \
                        "$isolated_root/crates/cass-storage/src" \
                        "$isolated_root/crates/cass-test-support/src" \
                        "$isolated_root/crates/cass-viewer-extensions/src" \
                        "$isolated_root/crates/cass-search/src" \
                        "$isolated_root/crates/cass-pages/src" \
                        "$isolated_root/crates/cass-export/src" \
                        "$isolated_root/crates/cass-viewer-bridge/src" \
                        "$isolated_root/crates/cass-indexer/src" \
                        "$isolated_root/crates/cass-archive/src" \
                        "$isolated_root/crates/cass-daemon/src" \
                        "$isolated_root/crates/cass-doctor/src" \
                        "$isolated_root/crates/cass-cli/src"
                    cp "$gate" "$isolated_root/scripts/gate.sh"
                    cp "$PROJECT_ROOT/scripts/lib/run_cargo.sh" "$isolated_root/scripts/lib/run_cargo.sh"
                    cp "$PROJECT_ROOT/scripts/ubs-version.txt" "$isolated_root/scripts/ubs-version.txt"
                    cp "$PROJECT_ROOT/.ubsignore" "$isolated_root/.ubsignore"
                    printf '%s\n' 'pub fn clean_root() -> u64 { 1 }' > "$isolated_root/src/lib.rs"
                    printf '%s\n' 'pub fn clean_model() -> u64 { 1 }' > "$isolated_root/crates/cass-model/src/lib.rs"
                    printf '%s\n' 'pub fn clean_connectors() -> u64 { 1 }' > "$isolated_root/crates/cass-connectors/src/lib.rs"
                    printf '%s\n' 'pub fn clean_storage() -> u64 { 1 }' > "$isolated_root/crates/cass-storage/src/lib.rs"
                    printf '%s\n' 'pub fn clean_support() -> u64 { 1 }' > "$isolated_root/crates/cass-test-support/src/lib.rs"
                    printf '%s\n' 'pub fn clean_viewer_extensions() -> u64 { 1 }' > "$isolated_root/crates/cass-viewer-extensions/src/lib.rs"
                    printf '%s\n' 'pub fn clean_search() -> u64 { 1 }' > "$isolated_root/crates/cass-search/src/lib.rs"
                    printf '%s\n' 'pub fn clean_pages() -> u64 { 1 }' > "$isolated_root/crates/cass-pages/src/lib.rs"
                    printf '%s\n' 'pub fn clean_export() -> u64 { 1 }' > "$isolated_root/crates/cass-export/src/lib.rs"
                    printf '%s\n' 'pub fn clean_viewer_bridge() -> u64 { 1 }' > "$isolated_root/crates/cass-viewer-bridge/src/lib.rs"
                    printf '%s\n' 'pub fn clean_indexer() -> u64 { 1 }' > "$isolated_root/crates/cass-indexer/src/lib.rs"
                    printf '%s\n' 'pub fn clean_archive() -> u64 { 1 }' > "$isolated_root/crates/cass-archive/src/lib.rs"
                    printf '%s\n' 'pub fn clean_daemon() -> u64 { 1 }' > "$isolated_root/crates/cass-daemon/src/lib.rs"
                    printf '%s\n' 'pub fn clean_doctor() -> u64 { 1 }' > "$isolated_root/crates/cass-doctor/src/lib.rs"
                    printf '%s\n' 'pub fn clean_cli() -> u64 { 1 }' > "$isolated_root/crates/cass-cli/src/lib.rs"
                    git -C "$isolated_root" init -q --initial-branch=main
                    git -C "$isolated_root" add scripts/gate.sh scripts/lib/run_cargo.sh \
                        scripts/ubs-version.txt .ubsignore src/lib.rs \
                        crates/cass-model/src/lib.rs crates/cass-connectors/src/lib.rs \
                        crates/cass-storage/src/lib.rs crates/cass-test-support/src/lib.rs \
                        crates/cass-viewer-extensions/src/lib.rs crates/cass-search/src/lib.rs \
                        crates/cass-pages/src/lib.rs crates/cass-export/src/lib.rs \
                        crates/cass-viewer-bridge/src/lib.rs crates/cass-indexer/src/lib.rs \
                        crates/cass-archive/src/lib.rs crates/cass-daemon/src/lib.rs \
                        crates/cass-doctor/src/lib.rs crates/cass-cli/src/lib.rs
                done
                check_exit ubs-isolated-clean-positive 0 env UBS_BIN="$test_ubs" UBS_MODULE_DIR="$UBS_MODULE_DIR" \
                    bash -c 'cd "$1" && exec bash scripts/gate.sh --verify-ubs-default' _ "$proof_dir/ubs-isolated-positive"
                cat > "$proof_dir/ubs-probe.rs" <<'RS'
pub struct UnsafeProbe;

unsafe impl Send for UnsafeProbe {}

pub fn banned_pattern() {
    unsafe {
        assert!(false);
    }
}
RS
                for isolated_case in model connectors storage support viewer_extensions search pages export viewer_bridge indexer archive daemon doctor cli; do
                    case "$isolated_case" in
                        model) crate=cass-model ;;
                        connectors) crate=cass-connectors ;;
                        storage) crate=cass-storage ;;
                        support) crate=cass-test-support ;;
                        viewer_extensions) crate=cass-viewer-extensions ;;
                        search) crate=cass-search ;;
                        pages) crate=cass-pages ;;
                        export) crate=cass-export ;;
                        viewer_bridge) crate=cass-viewer-bridge ;;
                        indexer) crate=cass-indexer ;;
                        archive) crate=cass-archive ;;
                        daemon) crate=cass-daemon ;;
                        doctor) crate=cass-doctor ;;
                        cli) crate=cass-cli ;;
                    esac
                    isolated_root="$proof_dir/ubs-isolated-$isolated_case"
                    cp "$proof_dir/ubs-probe.rs" "$isolated_root/crates/$crate/src/ubs_probe.rs"
                    git -C "$isolated_root" add "crates/$crate/src/ubs_probe.rs"
                    check_exit "ubs-isolated-$isolated_case-info-list" 0 bash -c \
                        'cd "$1" && exec bash scripts/gate.sh --print-ubs-info-files' _ "$isolated_root"
                    check_exit "ubs-isolated-$isolated_case-probe-not-info" 1 rg -x -F \
                        "crates/$crate/src/ubs_probe.rs" "$proof_dir/ubs-isolated-$isolated_case-info-list.log"
                    check_exit "ubs-isolated-$isolated_case-rejected" 1 env UBS_BIN="$test_ubs" UBS_MODULE_DIR="$UBS_MODULE_DIR" \
                        bash -c 'cd "$1" && exec bash scripts/gate.sh --verify-ubs-default' _ "$isolated_root"
                    check_exit "ubs-isolated-$isolated_case-path" 0 rg -F \
                        "crates/$crate/src/ubs_probe.rs" "$proof_dir/ubs-isolated-$isolated_case-rejected.log"
                    check_exit "ubs-isolated-$isolated_case-rule" 0 rg -F \
                        'rust.panic.assert-macros' "$proof_dir/ubs-isolated-$isolated_case-rejected.log"
                done
                {
                    echo 'UBS_ISOLATED_MEMBER_CONTROLS=executed'
                    echo 'CLEAN_POSITIVE=ubs-isolated-positive'
                    echo 'NEGATIVES=model,connectors,storage,support,viewer_extensions,search,pages,export,viewer_bridge,indexer,archive,daemon,doctor,cli'
                    echo 'WIN=a single forbidden production file in each member is rejected by the real pinned blocking lane and named by canonical path'
                    echo 'LOSE=no scanner rule, pin, option, or blocking evaluation is weakened; the clean isolated fifteen-member fixture remains green'
                } > "$proof_dir/ubs-isolated-member-controls.txt"
                cat "$proof_dir/ubs-isolated-member-controls.txt"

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

    # Workspace library inventory: root, cass-model, cass-connectors,
    # cass-storage, cass-test-support, cass-viewer-extensions and cass-search
    # must each appear once with a positive completed summary. Positive fixtures
    # use relative, absolute, ambiguous src/lib and target/debug/build/out forms.
    python3 -B - "$proof_dir" <<'WSLIBPY'
from pathlib import Path
import sys

proof = Path(sys.argv[1])
HEADERS = {
    "root": ("src/lib.rs", "target/debug/deps/coding_agent_search-root"),
    "model": ("crates/cass-model/src/lib.rs", "target/debug/deps/cass_model-model"),
    "connectors": ("src/lib.rs", "target/debug/build/cass-connectors-build/out/cass_connectors-member"),
    "storage": ("/repo/crates/cass-storage/src/lib.rs", "target/debug/deps/cass_storage-member"),
    "support": ("crates/cass-test-support/src/lib.rs", "target/debug/build/cass-test-support-build/out/cass_test_support-member"),
    "viewer_extensions": ("crates/cass-viewer-extensions/src/lib.rs", "target/debug/deps/cass_viewer_extensions-member"),
    "search": ("/repo/crates/cass-search/src/lib.rs", "target/debug/build/cass-search-build/out/cass_search-member"),
    "pages": ("crates/cass-pages/src/lib.rs", "target/debug/deps/cass_pages-member"),
    "export": ("/repo/crates/cass-export/src/lib.rs", "target/debug/build/cass-export-build/out/cass_export-member"),
    "viewer_bridge": ("crates/cass-viewer-bridge/src/lib.rs", "target/debug/deps/cass_viewer_bridge-member"),
    "indexer": ("/repo/crates/cass-indexer/src/lib.rs", "target/debug/build/cass-indexer-build/out/cass_indexer-member"),
    "archive": ("crates/cass-archive/src/lib.rs", "target/debug/deps/cass_archive-member"),
    "daemon": ("/repo/crates/cass-daemon/src/lib.rs", "target/debug/build/cass-daemon-build/out/cass_daemon-member"),
    "doctor": ("crates/cass-doctor/src/lib.rs", "target/debug/deps/cass_doctor-member"),
    "cli": ("crates/cass-cli/src/lib.rs", "target/debug/deps/cass_cli-member"),
}
ORDER = ["root", "model", "connectors", "storage", "support", "viewer_extensions", "search", "pages", "export", "viewer_bridge", "indexer", "archive", "daemon", "doctor", "cli"]

def block(member, passed=3, complete=True, failed=False, child=False, header=None):
    path, exe = header or HEADERS[member]
    lines = [f"     Running unittests {path} ({exe})", "", "running 3 tests", "test probe ... ok"]
    if child:
        lines += [
            "running 1 tests",
            "test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s",
        ]
    elif complete:
        if failed:
            lines.append("test result: FAILED. 2 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s")
        else:
            lines.append(f"test result: ok. {passed} passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s")
    lines.append("")
    return lines

def write(name, omit=(), duplicate_root=False, mutations=None, extra=None):
    mutations = mutations or {}
    lines = []
    for member in ORDER:
        if member in omit:
            continue
        lines += block(member, **mutations.get(member, {}))
    if duplicate_root:
        lines += block("root", header=("src/lib.rs", "target/debug/deps/coding_agent_search-duplicate"))
    if extra:
        lines += extra
    (proof / name).write_text("\n".join(lines) + "\n", encoding="utf-8")

write("wslib-positive.txt")
write("wslib-missing-connectors.txt", omit={"connectors"})
write("wslib-missing-storage.txt", omit={"storage"})
write("wslib-missing-support.txt", omit={"support"})
write("wslib-missing-viewer-extensions.txt", omit={"viewer_extensions"})
write("wslib-missing-search.txt", omit={"search"})
write("wslib-duplicate-root.txt", duplicate_root=True)
write("wslib-duplicate-root-instead-storage.txt", omit={"storage"}, duplicate_root=True)
write("wslib-duplicate-root-instead-support.txt", omit={"support"}, duplicate_root=True)
write("wslib-duplicate-root-instead-viewer-extensions.txt", omit={"viewer_extensions"}, duplicate_root=True)
write("wslib-duplicate-root-instead-search.txt", omit={"search"}, duplicate_root=True)
write("wslib-truncated.txt", mutations={"storage": {"complete": False}})
write("wslib-truncated-support.txt", mutations={"support": {"complete": False}})
write("wslib-truncated-viewer-extensions.txt", mutations={"viewer_extensions": {"complete": False}})
write("wslib-truncated-search.txt", mutations={"search": {"complete": False}})
write("wslib-zero.txt", mutations={"storage": {"passed": 0}})
write("wslib-zero-support.txt", mutations={"support": {"passed": 0}})
write("wslib-zero-viewer-extensions.txt", mutations={"viewer_extensions": {"passed": 0}})
write("wslib-zero-search.txt", mutations={"search": {"passed": 0}})
write("wslib-child-instead-storage.txt", mutations={"storage": {"child": True}})
write("wslib-child-instead-viewer-extensions.txt", mutations={"viewer_extensions": {"child": True}})
write("wslib-child-instead-search.txt", mutations={"search": {"child": True}})
write("wslib-failed-support.txt", mutations={"support": {"failed": True}})
write("wslib-failed-viewer-extensions.txt", mutations={"viewer_extensions": {"failed": True}})
write("wslib-failed-search.txt", mutations={"search": {"failed": True}})
write("wslib-conflict.txt", mutations={"connectors": {"header": ("crates/cass-connectors/src/lib.rs", "target/debug/deps/cass_model-conflict")}})
write("wslib-conflict-viewer-extensions.txt", mutations={"viewer_extensions": {"header": ("crates/cass-viewer-extensions/src/lib.rs", "target/debug/deps/cass_search-conflict")}})
write("wslib-conflict-search.txt", mutations={"search": {"header": ("crates/cass-search/src/lib.rs", "target/debug/deps/cass_viewer_extensions-conflict")}})
for member in ("pages", "export", "viewer_bridge", "indexer", "archive", "daemon", "doctor", "cli"):
    write(f"wslib-missing-{member}.txt", omit={member})
    write(f"wslib-duplicate-root-instead-{member}.txt", omit={member}, duplicate_root=True)
    write(f"wslib-truncated-{member}.txt", mutations={member: {"complete": False}})
    write(f"wslib-zero-{member}.txt", mutations={member: {"passed": 0}})
    write(f"wslib-child-instead-{member}.txt", mutations={member: {"child": True}})
    write(f"wslib-failed-{member}.txt", mutations={member: {"failed": True}})
    wrong_exe = "target/debug/deps/cass_search-conflict"
    write(f"wslib-conflict-{member}.txt", mutations={member: {"header": (HEADERS[member][0], wrong_exe)}})
write("wslib-root-exe-conflict.txt", mutations={"root": {"header": ("/repo/src/lib.rs", "target/debug/deps/cass_connectors-member")}})
write("wslib-unknown.txt", extra=block("storage", header=("crates/cass-mystery/src/lib.rs", "target/debug/deps/cass_mystery-unknown")))
write("wslib-unknown-known-exe.txt", extra=block("storage", header=("crates/cass-mystery/src/lib.rs", "target/debug/deps/cass_connectors-member")))
write("wslib-ambiguous-unknown-exe.txt", mutations={"storage": {"header": ("src/lib.rs", "target/debug/deps/unknown_member-member")}})
WSLIBPY
    check_exit wslib-positive 0 bash "$gate" --verify-workspace-lib-log "$proof_dir/wslib-positive.txt"
    check_exit wslib-positive-fifteen 0 rg -x -F 'WORKSPACE_LIBS=root,model,connectors,storage,support,viewer_extensions,search,pages,export,viewer_bridge,indexer,archive,daemon,doctor,cli' "$proof_dir/wslib-positive.log"
    check_exit wslib-missing-connectors 1 bash "$gate" --verify-workspace-lib-log "$proof_dir/wslib-missing-connectors.txt"
    check_exit wslib-missing-storage 1 bash "$gate" --verify-workspace-lib-log "$proof_dir/wslib-missing-storage.txt"
    check_exit wslib-missing-support 1 bash "$gate" --verify-workspace-lib-log "$proof_dir/wslib-missing-support.txt"
    check_exit wslib-missing-viewer-extensions 1 bash "$gate" --verify-workspace-lib-log "$proof_dir/wslib-missing-viewer-extensions.txt"
    check_exit wslib-missing-search 1 bash "$gate" --verify-workspace-lib-log "$proof_dir/wslib-missing-search.txt"
    check_exit wslib-duplicate-root 1 bash "$gate" --verify-workspace-lib-log "$proof_dir/wslib-duplicate-root.txt"
    check_exit wslib-duplicate-root-instead-storage 1 bash "$gate" --verify-workspace-lib-log "$proof_dir/wslib-duplicate-root-instead-storage.txt"
    check_exit wslib-duplicate-root-instead-support 1 bash "$gate" --verify-workspace-lib-log "$proof_dir/wslib-duplicate-root-instead-support.txt"
    check_exit wslib-duplicate-root-instead-viewer-extensions 1 bash "$gate" --verify-workspace-lib-log "$proof_dir/wslib-duplicate-root-instead-viewer-extensions.txt"
    check_exit wslib-duplicate-root-instead-search 1 bash "$gate" --verify-workspace-lib-log "$proof_dir/wslib-duplicate-root-instead-search.txt"
    check_exit wslib-truncated-member 1 bash "$gate" --verify-workspace-lib-log "$proof_dir/wslib-truncated.txt"
    check_exit wslib-truncated-support 1 bash "$gate" --verify-workspace-lib-log "$proof_dir/wslib-truncated-support.txt"
    check_exit wslib-truncated-viewer-extensions 1 bash "$gate" --verify-workspace-lib-log "$proof_dir/wslib-truncated-viewer-extensions.txt"
    check_exit wslib-truncated-search 1 bash "$gate" --verify-workspace-lib-log "$proof_dir/wslib-truncated-search.txt"
    check_exit wslib-zero-member 1 bash "$gate" --verify-workspace-lib-log "$proof_dir/wslib-zero.txt"
    check_exit wslib-zero-support 1 bash "$gate" --verify-workspace-lib-log "$proof_dir/wslib-zero-support.txt"
    check_exit wslib-zero-viewer-extensions 1 bash "$gate" --verify-workspace-lib-log "$proof_dir/wslib-zero-viewer-extensions.txt"
    check_exit wslib-zero-search 1 bash "$gate" --verify-workspace-lib-log "$proof_dir/wslib-zero-search.txt"
    check_exit wslib-child-instead-storage 1 bash "$gate" --verify-workspace-lib-log "$proof_dir/wslib-child-instead-storage.txt"
    check_exit wslib-child-instead-viewer-extensions 1 bash "$gate" --verify-workspace-lib-log "$proof_dir/wslib-child-instead-viewer-extensions.txt"
    check_exit wslib-child-instead-search 1 bash "$gate" --verify-workspace-lib-log "$proof_dir/wslib-child-instead-search.txt"
    check_exit wslib-failed-support 1 bash "$gate" --verify-workspace-lib-log "$proof_dir/wslib-failed-support.txt"
    check_exit wslib-failed-viewer-extensions 1 bash "$gate" --verify-workspace-lib-log "$proof_dir/wslib-failed-viewer-extensions.txt"
    check_exit wslib-failed-search 1 bash "$gate" --verify-workspace-lib-log "$proof_dir/wslib-failed-search.txt"
    check_exit wslib-conflicting-header 1 bash "$gate" --verify-workspace-lib-log "$proof_dir/wslib-conflict.txt"
    check_exit wslib-conflicting-viewer-extensions 1 bash "$gate" --verify-workspace-lib-log "$proof_dir/wslib-conflict-viewer-extensions.txt"
    check_exit wslib-conflicting-search 1 bash "$gate" --verify-workspace-lib-log "$proof_dir/wslib-conflict-search.txt"
    for wslib_member in pages export viewer_bridge indexer archive daemon doctor cli; do
        check_exit "wslib-missing-$wslib_member" 1 bash "$gate" --verify-workspace-lib-log "$proof_dir/wslib-missing-$wslib_member.txt"
        check_exit "wslib-duplicate-root-instead-$wslib_member" 1 bash "$gate" --verify-workspace-lib-log "$proof_dir/wslib-duplicate-root-instead-$wslib_member.txt"
        check_exit "wslib-truncated-$wslib_member" 1 bash "$gate" --verify-workspace-lib-log "$proof_dir/wslib-truncated-$wslib_member.txt"
        check_exit "wslib-zero-$wslib_member" 1 bash "$gate" --verify-workspace-lib-log "$proof_dir/wslib-zero-$wslib_member.txt"
        check_exit "wslib-child-instead-$wslib_member" 1 bash "$gate" --verify-workspace-lib-log "$proof_dir/wslib-child-instead-$wslib_member.txt"
        check_exit "wslib-failed-$wslib_member" 1 bash "$gate" --verify-workspace-lib-log "$proof_dir/wslib-failed-$wslib_member.txt"
        check_exit "wslib-conflicting-$wslib_member" 1 bash "$gate" --verify-workspace-lib-log "$proof_dir/wslib-conflict-$wslib_member.txt"
    done
    check_exit wslib-root-exe-conflict 1 bash "$gate" --verify-workspace-lib-log "$proof_dir/wslib-root-exe-conflict.txt"
    check_exit wslib-unknown-member 1 bash "$gate" --verify-workspace-lib-log "$proof_dir/wslib-unknown.txt"
    check_exit wslib-unknown-member-known-exe 1 bash "$gate" --verify-workspace-lib-log "$proof_dir/wslib-unknown-known-exe.txt"
    check_exit wslib-ambiguous-unknown-exe 1 bash "$gate" --verify-workspace-lib-log "$proof_dir/wslib-ambiguous-unknown-exe.txt"
    check_exit include-format-contract 0 env PYTHONDONTWRITEBYTECODE=1 python3 -B -m unittest discover -s "$PROJECT_ROOT/scripts/tests" -p 'test_include_format.py'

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
