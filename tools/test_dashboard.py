"""Tests for tools/dashboard.py. Run: python3 -I -m unittest discover -s tools"""

import contextlib
import hashlib
import io
import json
import tarfile
import tempfile
import unittest
import unittest.mock
import urllib.error
from pathlib import Path

import dashboard

PAGE = {"index.html": b"<html></html>", "assets/app.js": b"app()"}


def digest(data):
    return hashlib.sha256(data).hexdigest()


def manifest(files, version="1.2.3", api="0.7"):
    listed = {name: digest(data) for name, data in files.items()}
    return json.dumps({"version": version, "contract": {"apiVersion": api}, "files": listed}).encode()


def pack(entries):
    """entries: [(name or TarInfo, content)]"""
    buffer = io.BytesIO()
    with tarfile.open(fileobj=buffer, mode="w:gz") as tar:
        for name, data in entries:
            info = name if isinstance(name, tarfile.TarInfo) else tarfile.TarInfo(name)
            info.size = len(data)
            tar.addfile(info, io.BytesIO(data))
    return buffer.getvalue()


def package(files=PAGE, listed=PAGE, **fields):
    return pack([*files.items(), ("manifest.json", manifest(listed, **fields))])


class Package(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name)
        self.out = self.root / "dashboard"
        (self.root / "api").mkdir()
        (self.root / "api/openapi.json").write_text('{"info": {"version": "0.7"}}')

    def run_tool(self, archive, *args, **lock):
        """Lock `archive` (unless `lock` says otherwise), unpack it; (exit code, stderr)."""
        fields = {"repository": "o/r", "version": "1.2.3", "tag": "v1.2.3", "asset": "p.tar.gz",
                  "sha256": digest(archive), "api_version": "0.7", **lock}
        (self.root / "dashboard.lock").write_text("".join(f'{k} = "{v}"\n' for k, v in fields.items()))
        (self.root / "p.tar.gz").write_bytes(archive)
        errors = io.StringIO()
        with contextlib.redirect_stderr(errors), contextlib.redirect_stdout(io.StringIO()):
            code = dashboard.main(args or ["--archive", str(self.root / "p.tar.gz")], self.root)
        return code, errors.getvalue()

    def refused(self, archive, message, **lock):
        code, errors = self.run_tool(archive, **lock)
        self.assertEqual(code, 1, errors)
        self.assertIn(message, errors)
        self.assertFalse(self.out.exists(), "a refused package was written")

    def test_unpacks_the_locked_package(self):
        self.assertEqual(self.run_tool(package()), (0, ""))
        found = {str(p.relative_to(self.out)): p.read_bytes() for p in self.out.rglob("*") if p.is_file()}
        self.assertEqual(found, {**PAGE, "manifest.json": manifest(PAGE)})

    def test_refuses_another_archive(self):
        archive = bytearray(package())
        locked = digest(bytes(archive))
        archive[-1] ^= 1
        self.refused(bytes(archive), "sha256", sha256=locked)
        self.refused(package(), "sha256", sha256="0" * 64)

    def test_refuses_files_that_differ_from_the_manifest(self):
        self.refused(package({**PAGE, "assets/app.js": b"App()"}), "changed: assets/app.js")
        self.refused(package({**PAGE, "assets/more.js": b""}), "not in manifest.json: assets/more.js")
        self.refused(package({"index.html": PAGE["index.html"]}), "missing: assets/app.js")
        self.refused(pack(PAGE.items()), "manifest.json is missing")

    def test_refuses_paths_outside_the_directory(self):
        for name in ("../x.js", "assets/../../x.js", "/x.js", "./x.js", "a\\..\\x.js"):
            with self.subTest(name=name):
                files = {**PAGE, name: b""}
                self.refused(package(files, files), "is not a plain relative path")

    def test_refuses_links_directories_and_repeated_files(self):
        for kind in (tarfile.SYMTYPE, tarfile.LNKTYPE, tarfile.DIRTYPE):
            with self.subTest(kind=kind):
                entry = tarfile.TarInfo("assets/link")
                entry.type, entry.linkname = kind, "/etc/passwd"
                self.refused(pack([(entry, b"")]), "is not a regular file")
        self.refused(pack([*PAGE.items(), ("index.html", b"")]), "twice")

    def test_refuses_another_version(self):
        self.refused(package(version="1.2.4"), "version 1.2.4")

    def test_refuses_another_api_version(self):
        self.refused(package(api="0.6"), "built for management API 0.6")
        self.refused(package(), "dashboard.lock has 0.6", api_version="0.6")
        (self.root / "api/openapi.json").write_text('{"info": {"version": "0.8"}}')
        self.refused(package(), "the server speaks 0.8")

    def test_downloads_the_locked_asset_and_checks_it(self):
        urls, archive = [], package()

        def urlopen(url, timeout):
            urls.append(url)
            return io.BytesIO(archive)
        with unittest.mock.patch.object(dashboard.urllib.request, "urlopen", urlopen):
            code, errors = self.run_tool(archive, "--out", str(self.out), sha256="0" * 64)
            self.assertEqual((code, self.out.exists()), (1, False), errors)
            self.assertEqual(self.run_tool(archive, "--out", str(self.out))[0], 0)
        self.assertEqual(set(urls), {"https://github.com/o/r/releases/download/v1.2.3/p.tar.gz"})

    def download(self, *answers):
        """Exit code, errors and the pauses taken when GitHub gives these answers in turn."""
        archive = package()
        answers = [io.BytesIO(archive) if answer == "package" else answer for answer in answers]
        with (unittest.mock.patch.object(dashboard.urllib.request, "urlopen", side_effect=answers),
              unittest.mock.patch.object(dashboard.time, "sleep") as sleep):
            code, errors = self.run_tool(archive, "--out", str(self.out))
        return code, errors, [call.args[0] for call in sleep.call_args_list]

    def test_failed_download_writes_nothing(self):
        code, errors, pauses = self.download(*[OSError("offline")] * 3)
        self.assertEqual((code, self.out.exists(), pauses), (2, False, [2, 10]))
        self.assertIn("offline", errors)

    def test_asks_again_after_a_server_error_only(self):
        def refusal(code):
            return urllib.error.HTTPError("https://github.com", code, "refused", {}, None)
        self.assertEqual(self.download(refusal(404))[::2], (2, []))
        self.assertEqual(self.download(refusal(503), refusal(504), "package")[::2], (0, [2, 10]))

    def test_keeps_a_directory_that_is_not_empty(self):
        self.out.mkdir()
        (self.out / "old.js").write_text("old")
        self.assertEqual(self.run_tool(package())[0], 2)
        self.assertEqual([p.name for p in self.out.iterdir()], ["old.js"])

    def test_refuses_an_incomplete_lock(self):
        self.assertEqual(self.run_tool(package(), sha256="")[0], 2)
        self.assertEqual(self.run_tool(package(), extra="x")[0], 2)

    def test_the_committed_lock_names_one_release(self):
        lock = dashboard.read_lock((dashboard.ROOT / "dashboard.lock").read_text())
        self.assertEqual(lock["tag"], f"v{lock['version']}")
        self.assertIn(lock["version"], lock["asset"])


if __name__ == "__main__":
    unittest.main()
