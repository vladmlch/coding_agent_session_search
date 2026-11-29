#!/usr/bin/env python3
"""Command-contract tests for the focused raw-mirror workspace runner."""
import importlib.util
import os
from pathlib import Path
import subprocess
import unittest
from unittest.mock import patch

RUNNER = Path(__file__).resolve().parents[1] / "test_raw_mirror_exclusions.py"


def load_runner():
    spec = importlib.util.spec_from_file_location("raw_mirror_runner", RUNNER)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


class RawMirrorRunnerTests(unittest.TestCase):
    def setUp(self):
        self.runner = load_runner()
        self.commands = []

    def fake_run(self, output="test result: ok. 2 passed; 0 failed;", rc=0):
        def capture(command, **kwargs):
            self.commands.append((list(command), kwargs))
            return subprocess.CompletedProcess(command, rc, stdout=output, stderr="")
        return capture

    def run_runner(self, argv, run):
        with patch.object(self.runner.shutil, "which", lambda name: "/bin/cargo"), \
             patch.object(self.runner.subprocess, "run", run), \
             patch("sys.argv", argv), \
             patch.dict(os.environ, {"CASS_EXCLUDE_PATHS": "poison", "CASS_OTHER": "poison", "PATH": os.environ.get("PATH", "")}, clear=True):
            return self.runner.main()

    def test_default_and_full_use_same_locked_workspace_commands(self):
        for argv in ([str(RUNNER)], [str(RUNNER), "--full"]):
            self.commands.clear()
            self.assertEqual(self.run_runner(argv, self.fake_run()), 0)
            self.assertEqual(
                [command[:5] for command, _ in self.commands[:2]],
                [["/bin/cargo", "test", "-p", "cass-storage", "--locked"], ["/bin/cargo", "test", "-p", "coding-agent-search", "--locked"]],
            )
            self.assertIn("--lib", self.commands[0][0])
            self.assertIn("raw_mirror::", self.commands[0][0])
            self.assertIn("--test", self.commands[1][0])
            self.assertIn("e2e_codex_exclusion_capture", self.commands[1][0])
            self.assertEqual(self.commands[2][0][1], "clippy")
            self.assertIn("--locked", self.commands[2][0])
            for _, kwargs in self.commands:
                env = kwargs["env"]
                self.assertEqual(env["CASS_EXCLUDE_PATHS"], "")
                self.assertNotIn("CASS_OTHER", env)
                self.assertIn("PATH", env)

    def test_failure_and_zero_tests_propagate_nonzero(self):
        self.assertEqual(self.run_runner([str(RUNNER)], self.fake_run(rc=7)), 7)
        self.assertEqual(len(self.commands), 1)
        self.commands.clear()
        self.assertEqual(self.run_runner([str(RUNNER)], self.fake_run(output="test result: ok. 0 passed; 0 failed;")), 1)

    def test_runner_does_not_stage_or_mutate_lock(self):
        self.assertEqual(self.run_runner([str(RUNNER)], self.fake_run()), 0)
        joined = "\n".join(" ".join(command) for command, _ in self.commands)
        self.assertNotIn("--manifest-path", joined)
        self.assertNotIn("cass-raw-mirror-contract", joined)


if __name__ == "__main__":
    unittest.main()
