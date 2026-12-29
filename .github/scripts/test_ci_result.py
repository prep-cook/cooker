import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

SCRIPT = Path(__file__).with_name("ci-result.py")


class CIResultTests(unittest.TestCase):
    def run_gate(self, needs):
        with tempfile.TemporaryDirectory() as tmp:
            return subprocess.run([sys.executable, "-I", str(SCRIPT)], capture_output=True, text=True,
                                  env={**os.environ, "NEEDS": needs, "GITHUB_STEP_SUMMARY": str(Path(tmp) / "summary")})

    def test_rejects_failed_selection_requirements_and_wrong_job_results(self):
        success = {job: {"result": result} for job, result in
                   [("changes", "success"), ("requirements", "success"), ("check", "skipped"),
                    ("test", "success"), ("test-counts", "success"), ("image", "skipped")]}
        success["changes"]["outputs"] = {"lanes": '["test"]'}
        self.assertEqual(self.run_gate(json.dumps(success)).returncode, 0)
        for job, result in [("changes", "failure"), ("requirements", "failure"), ("check", "success"),
                            ("test", "skipped"), ("test-counts", "failure"), ("image", "cancelled")]:
            with self.subTest(job=job, result=result):
                violated = {**success, job: {**success[job], "result": result}}
                self.assertEqual(self.run_gate(json.dumps(violated)).returncode, 1)
        success["changes"]["outputs"]["lanes"] = ""
        self.assertEqual(self.run_gate(json.dumps(success)).returncode, 1)

    def test_no_results_is_not_a_pass(self):
        self.assertEqual(self.run_gate("").returncode, 2)
