import json
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

SCRIPT = Path(__file__).with_name("test-counts.py")
SUMMARY = "    Summary [ 0.123s] 1 tests run: 1 passed, 0 failed, 0 skipped\n"


class CountsTests(unittest.TestCase):
    def run_gate(self, mode, *texts, status=0):
        with tempfile.TemporaryDirectory() as tmp:
            args = [mode, "1"] if mode == "shard" else [mode]
            for n, text in enumerate(texts):
                path = Path(tmp) / str(n)
                path.write_text(text if isinstance(text, str) else json.dumps(text))
                args.append(str(path))
            result = subprocess.run([sys.executable, "-I", str(SCRIPT), *args], capture_output=True, text=True)
        self.assertEqual(result.returncode, status, result.stdout + result.stderr)
        return result.stdout

    def test_shard_rejects_no_list_no_summary_duplicate_summary_and_wrong_count(self):
        case = {"ignored": False, "filter-match": {"status": "matches"}}
        listed = {"rust-suites": {"crate": {"testcases": {"test": case}}}}
        self.assertEqual(json.loads(self.run_gate("shard", listed, SUMMARY))["ran"], 1)
        for log in ("", SUMMARY * 2, SUMMARY.replace("1 tests run", "2 tests run")):
            self.run_gate("shard", listed, log, status=1)
        self.run_gate("shard", {"rust-suites": {}}, SUMMARY, status=1)
        self.run_gate("shard", "", SUMMARY, status=1)
        self.run_gate("shard", "not JSON", SUMMARY, status=2)

    def test_total_rejects_missing_shard_different_lists_and_unaccounted_tests(self):
        first = {"shard": 1, "listed": 3, "listed_ignored": 1, "ran": 1,
                 "passed": 1, "failed": 0, "cargo_ignored": 0}
        second = {**first, "shard": 2}
        self.assertIn("2 passed, 0 failed, 1 ignored", self.run_gate("total", first, second))
        for changes in ({"shard": 3}, {"listed": 4}, {"ran": 0}, {"failed": 1}):
            self.run_gate("total", first, {**second, **changes}, status=1)
        all_ignored = {**first, "listed_ignored": 3, "ran": 0, "passed": 0}
        self.run_gate("total", all_ignored, {**all_ignored, "shard": 2}, status=1)
        self.run_gate("total", first, "", status=1)
