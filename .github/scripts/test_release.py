import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

SCRIPT = Path(__file__).with_name("release.py")
TAG = "v0.1.0-alpha.1"
IMAGE = "ghcr.io/prep-cook/cooker"
DIGEST = "sha256:" + "a" * 64
COMMIT = "b" * 40
NOTE = f"Image candidate: {IMAGE}@{DIGEST}, built from {COMMIT}"


class ReleaseTests(unittest.TestCase):
    def check(self, *args, text="", status=0):
        result = subprocess.run([sys.executable, "-I", str(SCRIPT), *args],
                                input=text, capture_output=True, text=True)
        self.assertEqual(result.returncode, status, result.stderr)
        return result.stdout.rstrip("\n")

    def test_stable_tags_move_latest_and_prereleases_do_not(self):
        self.assertEqual(self.check("tag", "v0.1.0"), "version=0.1.0\nprerelease=false")
        self.assertEqual(self.check("tag", TAG), "version=0.1.0-alpha.1\nprerelease=true")
        for bad in ("", "0.1.0", "v0.1", "v0.1.0-", "v0.1.0+x", "v0.1.0\n"):
            with self.subTest(bad=bad):
                self.check("tag", bad, status=1)

    def test_reports_exact_version_on_last_line(self):
        self.assertEqual(self.check("version", TAG, text="banner\ncooker 0.1.0-alpha.1\n"),
                         "cooker 0.1.0-alpha.1")
        for bad in ("", "cooker 0.1.0", "other 0.1.0-alpha.1", "cooker 0.1.0-alpha.1\n\n"):
            with self.subTest(bad=bad):
                self.check("version", TAG, text=bad, status=1)

    def test_requires_lowercase_sha256_digest(self):
        self.assertEqual(self.check("digest", text=DIGEST + "\n"), DIGEST)
        for bad in ("", DIGEST[:-1], DIGEST.upper(), DIGEST.replace("sha256:", "sha512:")):
            self.check("digest", text=bad, status=1)

    def test_draft_note_round_trip_keeps_alpha_format(self):
        self.assertEqual(self.check("note", IMAGE, DIGEST, COMMIT), NOTE)
        draft = json.dumps({"isDraft": True, "body": NOTE + "\r\n\r\nNotes"})
        self.assertEqual(self.check("draft", TAG, IMAGE, COMMIT, text=draft), DIGEST)
        draft = json.dumps({"isDraft": False, "body": NOTE})
        self.check("draft", TAG, IMAGE, COMMIT, text=draft, status=1)
        self.check("draft", TAG, IMAGE, COMMIT, status=1)
        self.check("draft", TAG, IMAGE, COMMIT, text='{"isDraft": true, "body": null}', status=1)

    def test_rejects_incomplete_or_changed_candidate(self):
        for bad in ("", NOTE.replace(IMAGE, "other/image"), NOTE.replace(DIGEST, "sha256:no"),
                    NOTE.replace(COMMIT, "123"), NOTE.replace(COMMIT, "c" * 40), " " + NOTE,
                    "Image candidate: invalid\n" + NOTE):
            with self.subTest(bad=bad):
                self.check("draft", TAG, IMAGE, COMMIT, text=json.dumps({"isDraft": True, "body": bad}), status=1)
        for inputs in (("", DIGEST, COMMIT), (IMAGE, "", COMMIT), (IMAGE, DIGEST, "")):
            self.check("note", *inputs, status=1)
        self.check("draft", TAG, IMAGE, "", text=json.dumps({"isDraft": True, "body": NOTE}), status=1)

    def test_only_newest_published_release_is_selected(self):
        def release(tag, time, draft=False):
            return {"tag_name": tag, "published_at": time, "draft": draft}

        text = json.dumps([[release("v1.0.0", "2026-01-01"), release("v2.0.0", None, True)],
                           [release(TAG, "2026-01-02"), release("not-a-tag", "2026-01-03")]])
        self.assertEqual(self.check("previous", text=text), "0.1.0-alpha.1")
        self.assertEqual(self.check("previous", text="[[]]"), "")
        self.check("previous", status=1)

    def test_binary_must_be_present_and_identical(self):
        sha = "a" * 64
        self.assertEqual(self.check("binary", sha, sha), f"Reproducible binary SHA-256: {sha}")
        self.check("binary", sha, "b" * 64, status=1)
        self.check("binary", "", "", status=1)

    def test_repro_cleans_up_names_even_if_creation_fails(self):
        with tempfile.TemporaryDirectory() as tmp:
            log = Path(tmp) / "docker.log"
            docker = Path(tmp) / "docker"
            docker.write_text("""#!/bin/sh
printf '%s\\n' "$*" >> "$DOCKER_LOG"
case "$1 $2" in
    'create --name') [ "$FAIL_CREATE" != container ] ;;
    'buildx create') exit 2 ;;
    'rm '*|'buildx rm') exit 1 ;;
esac
""")
            docker.chmod(0o700)
            env = {**os.environ, "PATH": f"{tmp}:{os.environ['PATH']}", "TMPDIR": tmp,
                   "DOCKER_LOG": str(log)}
            for kind in ("container", "builder"):
                with self.subTest(kind=kind):
                    log.write_text("")
                    result = subprocess.run(["sh", str(SCRIPT.with_name("release-repro.sh")), IMAGE,
                                             COMMIT, "2026-12-29T00:00:00Z"],
                                            env={**env, "FAIL_CREATE": kind}, capture_output=True)
                    self.assertEqual(result.returncode, 2, result.stderr)
                    calls = log.read_text().splitlines()
                    self.assertTrue(calls[0].startswith("create --name cooker-repro-"))
                    name = calls[0].split()[2]
                    self.assertEqual(calls[-1], f"rm {name}")
                    if kind == "container":
                        self.assertEqual(len(calls), 2)
                    else:
                        self.assertTrue(calls[-3].startswith(f"buildx create --name {name} "))
                        self.assertIn("image=mirror.gcr.io/moby/buildkit:buildx-stable-1", calls[-3])
                        self.assertEqual(calls[-2], f"buildx rm {name}")

    def test_startup_requires_commit_and_running_process(self):
        line = f"startup commit={COMMIT} version=0.1.0"
        self.assertEqual(self.check("startup", COMMIT, "124", text=line + "\n"), line)
        self.check("startup", COMMIT, "0", text=line, status=1)
        self.check("startup", COMMIT, "124", text="commit=wrong ", status=1)
        self.check("startup", COMMIT, "124", status=1)

    def test_invalid_invocation_and_unreadable_inputs_exit_two(self):
        self.check(status=2)
        self.check("draft", TAG, IMAGE, COMMIT, text="not JSON", status=2)
        self.check("previous", text="not JSON", status=2)
