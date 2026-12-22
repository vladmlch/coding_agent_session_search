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
    "crates/cass-indexer/src/indexer/gh473_tests.rs",
    "crates/cass-indexer/src/indexer/gh494_tests.rs",
    "crates/cass-cli/src/cli_root/gh494_repair_tests.rs",
    "crates/cass-cli/src/search_service/mcp_refinement_evidence_tests.rs",
})
ROOTS = (
    "crates/cass-connectors/src",
    "crates/cass-storage/src",
    "crates/cass-viewer-extensions/src",
    "crates/cass-search/src",
    "crates/cass-indexer/src",
    "crates/cass-cli/src",
)
PLAIN_STR_RE = re.compile(r'^"([^"\\]*)"$')


def _tokenize_rust(src: str) -> list[tuple[str, str, int]]:
    """Lex Rust enough to ignore comments, strings, chars, and raw idents."""
    tokens: list[tuple[str, str, int]] = []
    n = len(src)
    i = 0
    line = 1
    while i < n:
        c = src[i]
        if c == "\n":
            line += 1
            i += 1
            continue
        if c in " \t\r":
            i += 1
            continue
        if c == "/" and i + 1 < n and src[i + 1] == "/":
            i += 2
            while i < n and src[i] != "\n":
                i += 1
            continue
        if c == "/" and i + 1 < n and src[i + 1] == "*":
            i += 2
            depth = 1
            while i < n and depth > 0:
                if src[i] == "\n":
                    line += 1
                    i += 1
                elif src[i] == "/" and i + 1 < n and src[i + 1] == "*":
                    depth += 1
                    i += 2
                elif src[i] == "*" and i + 1 < n and src[i + 1] == "/":
                    depth -= 1
                    i += 2
                else:
                    i += 1
            continue
        if c in ("r", "b", "c"):
            j = i + 1
            if c in ("b", "c") and j < n and src[j] == "r":
                j += 1
            if j < n and (src[j] == "#" or src[j] == '"'):
                if c == "r" and src[j] == "#" and j + 1 < n and (src[j + 1].isalpha() or src[j + 1] == "_"):
                    k = j + 1
                    while k < n and (src[k].isalnum() or src[k] == "_"):
                        k += 1
                    tokens.append(("RAW_IDENT", src[i:k], line))
                    i = k
                    continue
                hashes = 0
                while j < n and src[j] == "#":
                    hashes += 1
                    j += 1
                if j < n and src[j] == '"':
                    start_line = line
                    j += 1
                    end_pat = '"' + ("#" * hashes)
                    while j < n:
                        if src[j] == "\n":
                            line += 1
                        if src.startswith(end_pat, j):
                            j += len(end_pat)
                            break
                        j += 1
                    tokens.append(("OTHER_STR", src[i:j], start_line))
                    i = j
                    continue
        if c == '"':
            start_line = line
            j = i + 1
            while j < n:
                if src[j] == "\\":
                    if j + 1 < n and src[j + 1] == "\n":
                        line += 1
                    j += 2
                    continue
                if src[j] == "\n":
                    line += 1
                if src[j] == '"':
                    j += 1
                    break
                j += 1
            tokens.append(("STR", src[i:j], start_line))
            i = j
            continue
        if c == "'":
            if i + 2 < n and src[i + 1] != "\\" and src[i + 2] == "'":
                tokens.append(("CHR", src[i : i + 3], line))
                i += 3
                continue
            if i + 3 < n and src[i + 1] == "\\" and src[i + 3] == "'":
                tokens.append(("CHR", src[i : i + 4], line))
                i += 4
                continue
            j = i + 1
            while j < n and (src[j].isalnum() or src[j] == "_"):
                j += 1
            tokens.append(("LIFETIME", src[i:j], line))
            i = j
            continue
        if c.isalpha() or c == "_":
            j = i + 1
            while j < n and (src[j].isalnum() or src[j] == "_"):
                j += 1
            tokens.append(("IDENT", src[i:j], line))
            i = j
            continue
        tokens.append(("PUNCT", c, line))
        i += 1
    return tokens


def _parse_include_literal(tokens: list[tuple[str, str, int]], idx: int, rel_source: str) -> tuple[str, int]:
    """Validate `include!(...)` at token index `idx` pointing to `include`."""
    n = len(tokens)
    ln = tokens[idx][2]
    if idx + 2 >= n:
        raise ValueError(f"non-literal include! invocation: {rel_source}:{ln}")
    delim = tokens[idx + 2]
    if delim[0] != "PUNCT" or delim[1] != "(":
        raise ValueError(f"non-literal include! delimiter {delim[1]!r}: {rel_source}:{ln}")
    if idx + 4 >= n or tokens[idx + 4][0] != "PUNCT" or tokens[idx + 4][1] != ")":
        raise ValueError(f"non-literal include! invocation: {rel_source}:{ln}")
    arg_kind, arg_val, _ = tokens[idx + 3]
    if arg_kind != "STR":
        raise ValueError(f"non-literal include! argument: {rel_source}:{ln}")
    match = PLAIN_STR_RE.match(arg_val)
    if match is None or not match.group(1):
        raise ValueError(f"non-literal include! string literal: {rel_source}:{ln}")
    literal = match.group(1)
    if Path(literal).is_absolute():
        raise ValueError(f"include uses absolute path: {rel_source}:{ln} -> {literal}")
    return literal, idx + 5


def discover_includes(repo: Path) -> list[str]:
    repo_res = repo.resolve()
    found: list[str] = []
    for root_name in ROOTS:
        root = repo_res / root_name
        if not root.is_dir():
            raise ValueError(f"missing include scan root: {root_name}")
        for source in sorted(root.rglob("*.rs")):
            rel_source = source.relative_to(repo_res).as_posix()
            tokens = _tokenize_rust(source.read_text(encoding="utf-8"))
            i = 0
            n = len(tokens)
            while i < n:
                kind, val, _ln = tokens[i]
                if (
                    kind == "IDENT"
                    and val == "include"
                    and i + 1 < n
                    and tokens[i + 1][0] == "PUNCT"
                    and tokens[i + 1][1] == "!"
                ):
                    if (
                        i >= 2
                        and tokens[i - 2][0] == "IDENT"
                        and tokens[i - 2][1] == "macro_rules"
                        and tokens[i - 1][1] == "!"
                    ):
                        i += 1
                        continue
                    literal, next_i = _parse_include_literal(tokens, i, rel_source)
                    raw_target = source.parent / literal
                    if raw_target.is_symlink():
                        raise ValueError(f"include target is a symlink: {rel_source} -> {literal}")
                    target = raw_target.resolve()
                    try:
                        rel = target.relative_to(repo_res).as_posix()
                    except ValueError as exc:
                        raise ValueError(
                            f"include escapes repository: {rel_source} -> {literal}"
                        ) from exc
                    found.append(rel)
                    i = next_i
                    continue
                i += 1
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
    print("INCLUDE_FORMAT=12 PASS")
    return 0


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--repo", type=Path, default=Path(__file__).resolve().parents[1])
    args = parser.parse_args()
    return check(args.repo)


if __name__ == "__main__":
    raise SystemExit(main())
