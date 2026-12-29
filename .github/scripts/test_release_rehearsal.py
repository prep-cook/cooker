from contextlib import closing, redirect_stdout
import importlib.util
import io
import json
from pathlib import Path
import sqlite3
import subprocess
import tempfile
import unittest
from unittest.mock import DEFAULT, patch

spec = importlib.util.spec_from_file_location("rehearsal", Path(__file__).with_name("release-rehearsal.py"))
rehearsal = importlib.util.module_from_spec(spec)
spec.loader.exec_module(rehearsal)


class RehearsalTests(unittest.TestCase):
    def test_image_that_never_gets_healthy_fails_at_deadline(self):
        run = rehearsal.Rehearsal(".")
        with patch.object(run, "probe", return_value=(503, {}, b"{}")) as probe, \
             patch.object(rehearsal.time, "monotonic", side_effect=(0, 0, rehearsal.READY_SECONDS)), \
             patch.object(rehearsal.time, "sleep"), \
             self.assertRaisesRegex(rehearsal.Violation, "did not become healthy"):
            run.healthy()
        probe.assert_called_once_with("/healthz", timeout=5)

    def test_health_timeout_does_not_extend_deadline(self):
        run = rehearsal.Rehearsal(".")
        near_deadline = rehearsal.READY_SECONDS - 1
        with patch.object(rehearsal.subprocess, "run", side_effect=subprocess.TimeoutExpired("docker", 1)) as docker, \
             patch.object(rehearsal.time, "monotonic", side_effect=(0, near_deadline, rehearsal.READY_SECONDS)), \
             self.assertRaisesRegex(rehearsal.Violation, "did not become healthy"):
            run.healthy()
        self.assertEqual(docker.call_args.kwargs["timeout"], 1)

    def test_healthy_response_passes(self):
        run = rehearsal.Rehearsal(".")
        with patch.object(run, "probe", return_value=(200, {}, b'{"status":"ok"}')):
            run.healthy()

    def test_slow_exec_retries_health_and_ordinary_probes_get_thirty_seconds(self):
        run = rehearsal.Rehearsal(".")
        healthy = subprocess.CompletedProcess([], 0, b'[200, {}, "eyJzdGF0dXMiOiJvayJ9"]', b"")
        with patch.object(rehearsal.subprocess, "run", side_effect=[
            subprocess.TimeoutExpired("docker", 5), healthy, healthy,
        ]) as docker, patch.object(rehearsal.time, "sleep"):
            run.healthy()
            run.request("/healthz")
        self.assertEqual([call.kwargs["timeout"] for call in docker.call_args_list], [5, 5, 30])

    def test_lost_usage_blocks_upgrade_before_another_request(self):
        run = rehearsal.Rehearsal(".")
        usage = {"client_keys": [{"id": "rehearsal", "tokens": {"used": 0, "limit": 100}}]}
        with patch.object(run, "start"), patch.object(run, "configuration"), \
             patch.object(run, "request", return_value=({}, json.dumps(usage).encode())), \
             patch.object(run, "completion") as completion, patch.object(rehearsal, "step"), \
             self.assertRaisesRegex(rehearsal.Violation, "expected 7 saved tokens, found 0"):
            run.upgrade("new", "old", "original", ("path", "digest"))
        completion.assert_not_called()

    def stub_install(self, *backups):
        run = rehearsal.Rehearsal(".")
        self.enterContext(patch.multiple(
            run, setup=DEFAULT, start=DEFAULT, stop=DEFAULT, set_resources=DEFAULT,
            configuration=DEFAULT, completion=DEFAULT, dashboard=DEFAULT,
            volume=lambda label: label, remove=DEFAULT, backup=DEFAULT, upgrade=DEFAULT,
        ))
        run.backup.side_effect = backups
        self.enterContext(patch.object(rehearsal, "docker"))
        return run

    def test_matching_schema_runs_upgrade_and_rollback(self):
        run = self.stub_install((8, None, None), (8, None, None), (8, "path", "digest"))
        run.run("new", "old")
        run.upgrade.assert_called_once_with("new", "old", "previous", ("path", "digest"))

    def test_no_previous_image_runs_only_fresh_installation(self):
        run = self.stub_install((8, None, None))
        with redirect_stdout(io.StringIO()) as out:
            run.run("new", "")
        self.assertIn("No previous image given", out.getvalue())
        run.start.assert_called_once_with("new", "fresh", bootstrap=True)
        run.upgrade.assert_not_called()
        rehearsal.docker.assert_not_called()

    def test_different_schema_runs_only_fresh_installation(self):
        run = self.stub_install((8, None, None), (3, None, None))
        with redirect_stdout(io.StringIO()) as out:
            run.run("new", "old")
        self.assertIn("schema 3: incompatible with schema 8", out.getvalue())
        self.assertIn("fresh installation only", out.getvalue())
        run.set_resources.assert_called_once()
        run.upgrade.assert_not_called()

    def test_failed_pull_runs_only_fresh_installation(self):
        run = self.stub_install((8, None, None))
        rehearsal.docker.side_effect = rehearsal.DockerFailure("docker pull failed (exit 1)")
        with redirect_stdout(io.StringIO()) as out:
            run.run("new", "old")
        self.assertIn("docker pull failed", out.getvalue())
        self.assertIn("fresh installation only", out.getvalue())
        rehearsal.docker.assert_called_once_with("pull", "old")
        run.start.assert_called_once_with("new", "fresh", bootstrap=True)
        run.upgrade.assert_not_called()

    def test_old_bootstrap_refusal_warns_once(self):
        run = self.stub_install((8, None, None), (8, None, None))
        cases = [(run.start, [None, rehearsal.Violation("not healthy")], "Start previous image"),
                 (run.set_resources, [None, rehearsal.Violation("HTTP 404")], "Configure previous image")]
        for action, results, step in cases:
            with self.subTest(step=step):
                run.backup.side_effect = [(8, None, None), (8, None, None)]
                action.side_effect = results
                with redirect_stdout(io.StringIO()) as out:
                    run.run("new", "old")
                warnings = [line for line in out.getvalue().splitlines() if line.startswith("::warning::")]
                self.assertEqual(len(warnings), 1)
                self.assertIn(step, warnings[0])
                self.assertIn("fresh installation only", warnings[0])
                run.completion.assert_called_once_with(7)
                run.completion.reset_mock()
                run.upgrade.assert_not_called()
                action.side_effect = None

    def test_new_setup_and_old_post_setup_failures_are_fatal(self):
        run = self.stub_install((8, None, None), (8, None, None))
        run.set_resources.side_effect = rehearsal.Violation("fresh setup failed")
        with self.assertRaisesRegex(rehearsal.Violation, "fresh setup failed"):
            run.run("new", "old")
        run.set_resources.side_effect = None
        run.completion.side_effect = [None, rehearsal.Violation("old request failed")]
        with self.assertRaisesRegex(rehearsal.Violation, "old request failed"):
            run.run("new", "old")
        run.upgrade.assert_not_called()

    def test_cold_backup_reads_schema_and_rejects_a_changed_copy(self):
        with tempfile.TemporaryDirectory() as tmp:
            source = Path(tmp) / "source.db"
            with closing(sqlite3.connect(source)) as db:
                db.execute("PRAGMA user_version = 8")
            run = rehearsal.Rehearsal(tmp)
            with patch.object(run, "storage", return_value=source.read_bytes()):
                schema, path, digest = run.backup("image", "original")
            self.assertEqual(schema, 8)
            path.write_bytes(b"not the backup")
            with self.assertRaisesRegex(rehearsal.Violation, "checksum differs"):
                run.restore("image", path, digest)

    def test_cleanup_runs_on_failure_in_reverse_creation_order(self):
        def fail(run, *_args):
            run.create("network", "test-network", "--internal")
            run.create("volume", "test-volume")
            run.create("container", "test-container", "test-image")
            raise rehearsal.Violation("planted unhealthy image")

        with patch.object(rehearsal.Rehearsal, "run", fail), \
             patch.object(rehearsal.sys, "argv", ["release-rehearsal.py", "new"]), \
             patch.object(rehearsal.signal, "signal"), patch.object(rehearsal, "step"), \
             patch.object(rehearsal, "docker") as docker:
            self.assertEqual(rehearsal.main(), 1)
        self.assertEqual([call.args for call in docker.call_args_list[-3:]], [
            ("container", "rm", "-f", "test-container"),
            ("volume", "rm", "test-volume"), ("network", "rm", "test-network")])

    def test_cleanup_attempts_failed_creation_and_tolerates_missing_resources(self):
        run = rehearsal.Rehearsal(".")
        cases = (("container", b"No such container: disposable"),
                 ("volume", b"get disposable: no such volume"),
                 ("network", b"network disposable not found"))
        for kind, missing in cases:
            with self.subTest(kind=kind), patch.object(rehearsal.subprocess, "run", side_effect=[
                subprocess.TimeoutExpired("docker", 120),
                subprocess.CompletedProcess([], 1, b"", missing),
            ]) as docker:
                with self.assertRaises(rehearsal.CannotRun):
                    run.create(kind, "disposable")
                run.cleanup()
                self.assertEqual(docker.call_count, 2)
                self.assertEqual(docker.call_args.args[0][-1], "disposable")
                self.assertEqual(run.resources, [])

    def test_cleanup_still_fails_if_docker_cannot_remove_resource(self):
        run = rehearsal.Rehearsal(".")
        run.resources.append(("volume", "test-volume"))
        busy = subprocess.CompletedProcess([], 1, b"", b"volume is in use")
        with patch.object(rehearsal.subprocess, "run", return_value=busy), \
             self.assertRaisesRegex(rehearsal.CannotRun, "cleanup failed for: volume"):
            run.cleanup()

    def test_failure_logs_redact_generated_keys_before_cleanup(self):
        run = rehearsal.Rehearsal(".")
        run.resources.append(("container", run.server))
        planted = (f"management={run.management} client={run.client} upstream={run.upstream}\n").encode()
        with patch.object(rehearsal, "Rehearsal", return_value=run), \
             patch.object(run, "run", side_effect=rehearsal.Violation("planted unhealthy image")), \
             patch.object(rehearsal.sys, "argv", ["release-rehearsal.py", "new"]), \
             patch.object(rehearsal.signal, "signal"), redirect_stdout(io.StringIO()) as out, \
             patch.object(rehearsal.subprocess, "run", side_effect=[
                 subprocess.CompletedProcess([], 0, b"17\n", b""),
                 subprocess.CompletedProcess([], 0, planted, None),
                 subprocess.CompletedProcess([], 0, b"", b""),
             ]) as docker:
            self.assertEqual(rehearsal.main(), 1)
        self.assertIn("Server container exit code: 17", out.getvalue())
        self.assertIn("management=*** client=*** upstream=***", out.getvalue())
        for key in (run.management, run.client, run.upstream):
            self.assertNotIn(key, out.getvalue())
        self.assertEqual(docker.call_args_list[1].args[0], ["docker", "logs", "--tail", "40", run.server])
        self.assertEqual(docker.call_args_list[1].kwargs["stderr"], subprocess.STDOUT)
        self.assertEqual(docker.call_args_list[2].args[0], ["docker", "container", "rm", "-f", run.server])
