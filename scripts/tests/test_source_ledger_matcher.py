#!/usr/bin/env python3
"""Fixture tests for source-ledger matcher member layout and pin admission."""
import importlib.util
from pathlib import Path
import subprocess
import tempfile
import unittest

MATCHER = Path(__file__).resolve().parents[1] / "test_source_ledger_matcher.py"


def load_matcher():
    spec = importlib.util.spec_from_file_location("source_ledger_matcher", MATCHER)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def commit_fixture(path: Path) -> str:
    subprocess.run(["git", "init", "-q"], cwd=path, check=True)
    (path / "src").mkdir()
    (path / "src/file.rs").write_text("// fixture\n")
    subprocess.run(["git", "add", "src/file.rs"], cwd=path, check=True)
    subprocess.run([
        "git", "-c", "user.name=fixture", "-c", "user.email=fixture@example.invalid",
        "commit", "-q", "-m", "fixture",
    ], cwd=path, check=True)
    return subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=path, text=True).strip()


class SourceLedgerMatcherTests(unittest.TestCase):
    def setUp(self):
        self.matcher = load_matcher()

    def test_connector_source_accepts_only_fresh_member_layout(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            target = root / "crates/cass-connectors/src/connectors/source_dependencies.rs"
            target.parent.mkdir(parents=True)
            target.write_bytes(b"member bytes")
            self.assertEqual(
                self.matcher.connector_source(root, "source_dependencies.rs"),
                target,
            )
            self.assertEqual(target.read_bytes(), b"member bytes")

    def test_connector_source_never_falls_back_to_old_src(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            old = root / "src/connectors/source_dependencies.rs"
            old.parent.mkdir(parents=True)
            old.write_text("legacy")
            with self.assertRaises(FileNotFoundError):
                self.matcher.connector_source(root, "source_dependencies.rs")

    def test_exact_pinned_revision_accepted_and_other_revision_rejected_before_cargo(self):
        with tempfile.TemporaryDirectory() as directory:
            checkout = Path(directory)
            revision = commit_fixture(checkout)
            lock = {"package": [{
                "name": "franken-agent-detection", "version": "0.3.11",
                "source": "git+https://example.invalid/fad?rev=" + revision + "#" + revision,
            }]}
            self.assertEqual(self.matcher.validate_fad_revision(lock, checkout), revision)
            (checkout / "src/file.rs").write_text("// changed\n")
            subprocess.run(["git", "add", "src/file.rs"], cwd=checkout, check=True)
            subprocess.run([
                "git", "-c", "user.name=fixture", "-c", "user.email=fixture@example.invalid",
                "commit", "-q", "-m", "other",
            ], cwd=checkout, check=True)
            with self.assertRaisesRegex(RuntimeError, "differs from Cargo.lock"):
                self.matcher.validate_fad_revision(lock, checkout)

    def test_cass_policy_extraction_uses_public_registration_boundary(self):
        source = MATCHER.read_text()
        self.assertIn('"pub struct ConnectorRegistration"', source)
        self.assertNotIn('"pub(crate) struct ConnectorRegistration"', source)


if __name__ == "__main__":
    unittest.main()
