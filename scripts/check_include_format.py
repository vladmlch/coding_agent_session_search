#!/usr/bin/env python3
"""Check rustfmt formatting of literal include! item files in member crates."""
from __future__ import annotations

import argparse
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys

EXPECTED = frozenset({
    "crates/cass-connectors/src/connectors/codex/source_budget/coverage_tests.rs",
    "crates/cass-connectors/src/connectors/codex/source_budget/tests.rs",
    "crates/cass-search/src/search/query/ann_shards/mixed_tests.rs",
    "crates/cass-storage/src/raw_mirror/store.rs",
    "crates/cass-storage/src/raw_mirror/policy.rs",
    "crates/cass-storage/src/raw_mirror/policy_tests.rs",
    "crates/cass-storage/src/raw_mirror/retention.rs",
    "crates/cass-storage/src/raw_mirror/retention_tests.rs",
})
ROOTS = (
    "crates/cass-connectors/src",
    "crates/cass-storage/src",
    "crates/cass-viewer-extensions/src",
    "crates/cass-search/src",
)
INCLUDE_RE = re.compile(r'include!\s*\(\s*"([^"]+)"\s*\)')


def discover_includes(repo: Path) -> list[str]:
    found: list[str] = []
    for root_name in ROOTS:
        root = repo / root_name
        if not root.is_dir():
            raise ValueError(f"missing include scan root: {root_name}")
        for source in sorted(root.rglob("*.rs")):
            text = source.read_text(encoding="utf-8")
            for match in INCLUDE_RE.finditer(text):
                target = (source.parent / match.group(1)).resolve()
                try:
                    rel = target.relative_to(repo.resolve()).as_posix()
                except ValueError as exc:
                    raise ValueError(
                        f"include escapes repository: {source.relative_to(repo)} -> {match.group(1)}"
                    ) from exc
                found.append(rel)
    return found


def inventory_errors(repo: Path) -> list[str]:
    try:
        occurrences = discover_includes(repo)
    except ValueError as exc:
        return [str(exc)]
    errors = []
    seen: set[str] = set()
    for path in sorted(occurrences):
        if path in seen:
            errors.append(f"duplicate literal include target: {path}")
        seen.add(path)
    found = seen
    for path in sorted(found - EXPECTED):
        errors.append(f"unexpected literal include target: {path}")
    for path in sorted(EXPECTED - found):
        errors.append(f"missing literal include target: {path}")
    for path in sorted(EXPECTED & found):
        if not (repo / path).is_file():
            errors.append(f"include target is not a file: {path}")
    return errors


def rustfmt_command(rustfmt: str, path: Path) -> list[str]:
    return [
        rustfmt,
        "--edition",
        "2024",
        "--check",
        "--config",
        "skip_children=true",
        str(path),
    ]


def check(repo: Path, rustfmt: str | None = None) -> int:
    repo = repo.resolve()
    errors = inventory_errors(repo)
    if errors:
        for error in errors:
            print(f"include-format: {error}", file=sys.stderr)
        return 1
    rustfmt = rustfmt or shutil.which("rustfmt")
    if rustfmt is None:
        print("include-format: rustfmt is required", file=sys.stderr)
        return 1
    failed = 0
    for rel in sorted(EXPECTED):
        command = rustfmt_command(rustfmt, repo / rel)
        result = subprocess.run(command, cwd=repo, text=True, capture_output=True)
        if result.returncode != 0:
            failed = 1
            output = (result.stdout + result.stderr).strip()
            print(f"include-format: rustfmt failed for {rel} (rc={result.returncode})", file=sys.stderr)
            if output:
                print(output, file=sys.stderr)
    if failed:
        return failed
    print("INCLUDE_FORMAT=8 PASS")
    return 0


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--repo", type=Path, default=Path(__file__).resolve().parents[1])
    args = parser.parse_args()
    return check(args.repo)


if __name__ == "__main__":
    raise SystemExit(main())
