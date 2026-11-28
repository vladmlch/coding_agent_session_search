#!/usr/bin/env python3
"""Run focused real raw-mirror and Codex exclusion workspace coverage.

Default and --full are the same focused workspace runner. The synthetic slim
consumer from older revisions is intentionally not maintained: its generated
SQLite facade no longer represented the pinned rusqlite storage boundary.
Requires Python 3.11+ and the repository's Rust toolchain.
"""
from __future__ import annotations

import argparse
import os
from pathlib import Path
import re
import shutil
import subprocess

COMMANDS = (
    ("raw_mirror_lib", ["cargo", "test", "-p", "coding-agent-search", "--locked", "--lib", "raw_mirror::"]),
    ("codex_exclusion_e2e", ["cargo", "test", "-p", "coding-agent-search", "--locked", "--test", "e2e_codex_exclusion_capture"]),
    ("clippy", ["cargo", "clippy", "-p", "coding-agent-search", "--locked", "--all-targets", "--", "-D", "warnings"]),
)
TEST_COUNT = re.compile(r"test result: ok\. (\d+) passed;")


def sanitized_environment() -> dict[str, str]:
    env = {key: value for key, value in os.environ.items() if not key.startswith("CASS_")}
    env["CASS_EXCLUDE_PATHS"] = ""
    return env


def execute(command: list[str], root: Path, env: dict[str, str]) -> subprocess.CompletedProcess[str]:
    print("+ " + " ".join(command), flush=True)
    return subprocess.run(command, cwd=root, env=env, text=True, capture_output=True)


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--full", action="store_true", help="accepted alias for the same focused workspace runner")
    parser.parse_args()
    root = Path(__file__).resolve().parents[1]
    cargo = shutil.which("cargo")
    if cargo is None:
        raise SystemExit("cargo is required")
    env = sanitized_environment()
    print("MODE=workspace-focused", flush=True)
    for label, command in COMMANDS:
        command[0] = cargo
        result = execute(command, root, env)
        output = result.stdout + result.stderr
        if result.returncode != 0:
            print(output, end="" if output.endswith("\n") else "\n")
            print(f"FAIL {label}: command exited {result.returncode}", flush=True)
            return result.returncode
        if label != "clippy":
            counts = [int(match.group(1)) for match in TEST_COUNT.finditer(output)]
            if not counts or sum(counts) <= 0:
                print(output, end="" if output.endswith("\n") else "\n")
                print(f"FAIL {label}: no positive completed test count", flush=True)
                return 1
        print(output, end="" if output.endswith("\n") else "\n")
    print("PASS raw-mirror workspace-focused", flush=True)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
