import json
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

SCRIPT = Path(__file__).with_name("test-counts.py")
SUMMARY = "    Summary [ 31.123s] 1 tests run: 1 passed, 0 failed, 0 skipped\n"
PASS = "        PASS [   0.012s] (   1/1) crate test\n"
CASE = {"ignored": False, "filter-match": {"status": "matches"}}
LISTED = {"rust-suites": {"crate": {"testcases": {"test": CASE}}}}


class CountsTests(unittest.TestCase):
    def run_gate(self, mode, *texts, status=0, stderr=False):
        with tempfile.TemporaryDirectory() as tmp:
            args = [mode, "1"] if mode == "shard" else [mode]
            for n, text in enumerate(texts):
                path = Path(tmp) / str(n)
                path.write_text(text if isinstance(text, str) else json.dumps(text))
                args.append(str(path))
            result = subprocess.run([sys.executable, "-I", str(SCRIPT), *args], capture_output=True, text=True)
        self.assertEqual(result.returncode, status, result.stdout + result.stderr)
        return result.stderr if stderr else result.stdout

    def test_shard_rejects_no_list_no_summary_duplicate_summary_and_wrong_count(self):
        self.assertEqual(json.loads(self.run_gate("shard", LISTED, PASS + SUMMARY))["ran"], 1)
        for log in ("", PASS + SUMMARY * 2, PASS + SUMMARY.replace("1 tests run", "2 tests run"), SUMMARY):
            self.run_gate("shard", LISTED, log, status=1)
        self.run_gate("shard", {"rust-suites": {}}, SUMMARY, status=1)
        self.run_gate("shard", "", SUMMARY, status=1)
        self.run_gate("shard", "not JSON", SUMMARY, status=2)

    def test_shard_rejects_a_test_over_twenty_seconds(self):
        line = PASS.replace("PASS", "\x1b[32mPASS\x1b[0m").replace("crate test", "crate::suite module::test")
        log = line.replace("0.012", "20.000") + SUMMARY
        self.run_gate("shard", LISTED, log)
        error = self.run_gate("shard", LISTED, log.replace("20.000", "20.001"), status=1, stderr=True)
        self.assertIn("::error::shard 1: crate::suite module::test took 20.001s (limit 20s)", error)
        leaky = (PASS + SUMMARY).replace("PASS", "LEAK").replace("1 passed", "1 passed (1 leaky)")
        self.run_gate("shard", LISTED, leaky)

    def test_shard_prints_only_the_ten_slowest_in_descending_order(self):
        tests = {f"test_{n}": CASE for n in range(1, 12)}
        listed = {"rust-suites": {"crate": {"testcases": tests}}}
        log = "".join(f"        PASS [   {n}.000s] ( {n}/11) crate test_{n}\n" for n in range(1, 12))
        log += SUMMARY.replace("1 tests run: 1 passed", "11 tests run: 11 passed")
        report = self.run_gate("shard", listed, log, stderr=True)
        self.assertEqual(report.splitlines()[1:], [f"{n:7.3f}s crate test_{n}" for n in range(11, 1, -1)])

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
