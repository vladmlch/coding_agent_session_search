#!/usr/bin/env python3
"""Unit contracts for scripts/check_include_format.py."""
from __future__ import annotations

import importlib.util
from pathlib import Path
import subprocess
import tempfile
import unittest
from unittest.mock import patch

SCRIPT = Path(__file__).resolve().parents[1] / "check_include_format.py"
spec = importlib.util.spec_from_file_location("check_include_format", SCRIPT)
module = importlib.util.module_from_spec(spec)
spec.loader.exec_module(module)


def write_fixture(repo: Path, rels=module.EXPECTED):
    for root in module.ROOTS:
        (repo / root).mkdir(parents=True, exist_ok=True)
    includes = {
        "crates/cass-connectors/src/connectors/codex/source_budget.rs": [
            "source_budget/coverage_tests.rs",
            "source_budget/tests.rs",
        ],
        "crates/cass-search/src/search/query/ann_shards.rs": [
            "ann_shards/mixed_tests.rs",
        ],
        "crates/cass-storage/src/raw_mirror.rs": [
            "raw_mirror/store.rs",
            "raw_mirror/policy.rs",
        ],
        "crates/cass-storage/src/raw_mirror/policy.rs": [
            "policy_tests.rs",
            "retention.rs",
        ],
        "crates/cass-storage/src/raw_mirror/retention.rs": [
            "retention_tests.rs",
        ],
        "crates/cass-indexer/src/indexer/tests/mod.rs": [
            "../gh473_tests.rs",
            "../gh494_tests.rs",
        ],
        "crates/cass-cli/src/cli_root/search_self_heal_tests.rs": [
            "gh494_repair_tests.rs",
        ],
        "crates/cass-cli/src/search_service/mcp_tests.rs": [
            "mcp_refinement_evidence_tests.rs",
        ],
    }
    for rel in rels:
        path = repo / rel
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text("pub fn fixture() {}\n")
    for owner, literals in includes.items():
        owner_path = repo / owner
        owner_path.parent.mkdir(parents=True, exist_ok=True)
        owner_path.write_text("".join(f'include!("{literal}");\n' for literal in literals))


class IncludeFormatTests(unittest.TestCase):
    def fixture(self):
        temp = tempfile.TemporaryDirectory()
        repo = Path(temp.name)
        write_fixture(repo)
        self.addCleanup(temp.cleanup)
        return repo

    def test_pristine_inventory_has_no_errors(self):
        self.assertEqual(module.inventory_errors(self.fixture()), [])

    def test_missing_include_target_is_an_error(self):
        repo = self.fixture()
        (repo / "crates/cass-storage/src/raw_mirror/policy_tests.rs").unlink()
        errors = module.inventory_errors(repo)
        self.assertTrue(any("not a file" in error for error in errors), errors)

    def test_each_include_file_positive_and_missing_negative(self):
        for rel in module.EXPECTED:
            with self.subTest(include=rel):
                repo = self.fixture()
                self.assertEqual(module.inventory_errors(repo), [])
                target = repo / rel
                backup = target.with_suffix(target.suffix + ".moved")
                target.rename(backup)
                errors = module.inventory_errors(repo)
                self.assertTrue(any(rel in error and "not a file" in error for error in errors), errors)

    def test_unknown_include_is_an_error(self):
        repo = self.fixture()
        extra = repo / "crates/cass-storage/src/raw_mirror/extra.rs"
        extra.write_text("pub fn extra() {}\n")
        owner = repo / "crates/cass-storage/src/raw_mirror.rs"
        with owner.open("a") as handle:
            handle.write('include!("raw_mirror/extra.rs");\n')
        errors = module.inventory_errors(repo)
        self.assertTrue(any("unexpected literal include target" in error for error in errors), errors)

    def test_duplicate_include_is_an_error(self):
        repo = self.fixture()
        owner = repo / "crates/cass-storage/src/raw_mirror.rs"
        with owner.open("a") as handle:
            handle.write('include!("raw_mirror/store.rs");\n')
        errors = module.inventory_errors(repo)
        self.assertTrue(any("duplicate literal include target" in error for error in errors), errors)

    def test_non_literal_raw_bracket_brace_and_escaping_includes_fail_closed(self):
        cases = [
            ('include!(concat!("raw_mirror/", "extra.rs"));\n', "non-literal include!"),
            ('include!(r"raw_mirror/extra.rs");\n', "non-literal include!"),
            ('include!(r#"raw_mirror/extra.rs"#);\n', "non-literal include!"),
            ('include!["raw_mirror/extra.rs"];\n', "non-literal include!"),
            ('include!{"raw_mirror/extra.rs"}\n', "non-literal include!"),
            ('include!();\n', "non-literal include!"),
            ('include!("/tmp/outside.rs");\n', "absolute path"),
            ('include!("../../../../../../outside.rs");\n', "escapes repository"),
        ]
        for snippet, expected_msg in cases:
            with self.subTest(snippet=snippet.strip()):
                repo = self.fixture()
                owner = repo / "crates/cass-storage/src/raw_mirror.rs"
                with owner.open("a") as handle:
                    handle.write(snippet)
                errors = module.inventory_errors(repo)
                self.assertTrue(any(expected_msg in error for error in errors), errors)

    def test_comments_strings_and_include_str_are_ignored(self):
        repo = self.fixture()
        owner = repo / "crates/cass-viewer-extensions/src/lib.rs"
        owner.parent.mkdir(parents=True, exist_ok=True)
        owner.write_text(
            '// include!(concat!("a", ".rs"));\n'
            '/* include!["nope.rs"]; /* nested include!{"x.rs"} */ */\n'
            'pub const A: &str = "include!(concat!(\\"a\\", \\".rs\\"))";\n'
            'pub const B: &str = r#"include!(r"nope.rs")"#;\n'
            'pub const C: &str = include_str!("ignored.txt");\n'
            'pub const D: &[u8] = include_bytes!("ignored.bin");\n'
        )
        self.assertEqual(module.inventory_errors(repo), [])

    def test_missing_scan_root_is_an_error(self):
        repo = self.fixture()
        (repo / "crates/cass-search/src/search/query/ann_shards/mixed_tests.rs").unlink()
        (repo / "crates/cass-search/src/search/query/ann_shards").rmdir()
        (repo / "crates/cass-search/src/search/query/ann_shards.rs").unlink()
        (repo / "crates/cass-search/src/search/query").rmdir()
        (repo / "crates/cass-search/src/search").rmdir()
        (repo / "crates/cass-search/src").rmdir()
        errors = module.inventory_errors(repo)
        self.assertTrue(any("missing include scan root" in error for error in errors), errors)

    def test_rustfmt_failure_is_nonzero(self):
        repo = self.fixture()
        def fake_run(command, **kwargs):
            return subprocess.CompletedProcess(command, 3, stdout="", stderr="diff")
        with patch.object(module.shutil, "which", lambda name: "/bin/rustfmt"), patch.object(module.subprocess, "run", fake_run):
            self.assertEqual(module.check(repo), 1)

    def test_missing_rustfmt_is_nonzero(self):
        with patch.object(module.shutil, "which", lambda name: None):
            self.assertEqual(module.check(self.fixture()), 1)

    def test_success_invokes_pinned_arguments_for_twelve_files(self):
        repo = self.fixture()
        calls = []
        def fake_run(command, **kwargs):
            calls.append(command)
            return subprocess.CompletedProcess(command, 0, stdout="", stderr="")
        with patch.object(module.shutil, "which", lambda name: "/bin/rustfmt"), patch.object(module.subprocess, "run", fake_run):
            self.assertEqual(module.check(repo), 0)
        self.assertEqual(len(calls), 12)
        for call in calls:
            self.assertEqual(call[:6], ["/bin/rustfmt", "--edition", "2024", "--check", "--config", "skip_children=true"])
            self.assertTrue(Path(call[-1]).is_absolute())


if __name__ == "__main__":
    unittest.main()
