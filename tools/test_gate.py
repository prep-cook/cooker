"""Planted violations for bench/gate.sh; the scripts stage of the Dockerfile runs them.

Every measuring tool is a stub, so no binary, toolchain or server is needed.
"""
import os
import pathlib
import shutil
import subprocess
import tempfile
import unittest

GATE = pathlib.Path(__file__).resolve().parent.parent / "bench" / "gate.sh"
TARGET = "x86_64-unknown-linux-gnu"
KEYS = [f"size.{TARGET}.{name}_bytes" for name in ("binary", "text", "rodata")]
SECTIONS = ".text 20\n.rodata 30\n"
# The measured values are 10, 20 and 30: every ceiling is met exactly.
AT_CEILING = dict(zip(KEYS, (10, 20, 30)))
# What CI gates, by the arguments of the run; the stubs measure 0 duplicates and 1 of the rest.
GATED = [
    (["size", TARGET, "BINARY"], AT_CEILING),
    (["deps", TARGET], {f"deps.{TARGET}.duplicate_crates": 0}),
    *((["idle", "linux", "BINARY", files],
       {f"idle.linux.{files}.{name}": 1 for name in ("wakeups", "cpu_ticks", "threads", "memory_kb")})
      for files in ("1", "2000")),
]


class Gate(unittest.TestCase):
    def gate(self, args, budgets, sections=SECTIONS, size_status=0):
        with tempfile.TemporaryDirectory() as directory:
            root = pathlib.Path(directory)
            # A copy, so that the stub idle.sh stands beside it.
            shutil.copy(GATE, root / "gate.sh")
            (root / "binary").write_bytes(b"x" * 10)
            # Not the default name, so that a run which ignores BENCH_BUDGETS fails.
            (root / "ceilings.txt").write_text("".join(f"{k} {v} 0\n" for k, v in budgets.items()))
            for name, output in (("size", sections), ("cargo", ""), ("jq", "1\n"), ("idle.sh", "{}\n")):
                stub = root / name
                status = size_status if name == "size" else 0
                stub.write_text(f"#!/bin/sh\ncat <<'EOF'\n{output}EOF\nexit {status}\n")
                stub.chmod(0o755)
            env = dict(os.environ, PATH=f"{root}{os.pathsep}{os.environ['PATH']}",
                       BENCH_BUDGETS=str(root / "ceilings.txt"))
            env.pop("GITHUB_STEP_SUMMARY", None)
            args = [str(root / "binary") if arg == "BINARY" else arg for arg in args]
            return subprocess.run(["bash", str(root / "gate.sh"), *args], env=env,
                                  capture_output=True, text=True, timeout=60)

    def size(self, budgets, **stub):
        return self.gate(["size", TARGET, "BINARY"], budgets, **stub)

    def test_a_value_at_its_ceiling_passes(self):
        run = self.size(AT_CEILING)
        self.assertEqual(run.returncode, 0, run.stdout + run.stderr)

    def test_a_value_above_its_ceiling_fails(self):
        run = self.size(AT_CEILING | {KEYS[0]: 9})
        self.assertEqual(run.returncode, 1, run.stdout + run.stderr)
        self.assertIn("OVER", run.stdout)

    def test_a_failed_measurement_fails(self):
        run = self.size(AT_CEILING, sections=".text 20\n")
        self.assertEqual(run.returncode, 1, run.stdout + run.stderr)
        self.assertIn("NOT MEASURED", run.stdout)

    def test_a_tool_that_fails_after_its_output_fails_the_gate(self):
        run = self.size(AT_CEILING, size_status=2)
        self.assertNotEqual(run.returncode, 0, run.stdout + run.stderr)

    def test_each_line_of_what_ci_gates_is_required(self):
        for args, budgets in GATED:
            run = self.gate(args, budgets)
            self.assertEqual(run.returncode, 0, run.stdout + run.stderr)
            for key in budgets:
                with self.subTest(key=key):
                    run = self.gate(args, {k: v for k, v in budgets.items() if k != key})
                    self.assertEqual(run.returncode, 1, run.stdout + run.stderr)
                    self.assertRegex(run.stdout, rf"(?m)^{key} .*BUDGET MISSING$")

    def test_a_missing_line_of_anything_else_is_only_reported(self):
        for args in (["size", "aarch64-unknown-linux-gnu", "BINARY"],
                     ["idle", "linux", "BINARY", "10"]):
            with self.subTest(args=args):
                run = self.gate(args, {})
                self.assertEqual(run.returncode, 0, run.stdout + run.stderr)
                self.assertIn("(no budget)", run.stdout)


if __name__ == "__main__":
    unittest.main()
