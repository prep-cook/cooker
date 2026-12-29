from contextlib import redirect_stdout
import importlib.util
import io
import json
import pathlib
import sys
import tempfile
import types
import unittest
import unittest.mock

spec = importlib.util.spec_from_file_location(
    "third_party_notices", pathlib.Path(__file__).with_name("third-party-notices.py"))
notices = importlib.util.module_from_spec(spec)
spec.loader.exec_module(notices)

ROOT = pathlib.Path(__file__).resolve().parent.parent
FEATURE = "ck-server/media-relay"
BUILD = "cargo build --release --locked -p cooker --features ck-server/media-relay ${BUILD_JOBS:+--jobs \"$BUILD_JOBS\"}"


class ReleaseFeatureTest(unittest.TestCase):
    def test_reads_the_release_build_feature(self):
        self.assertEqual(notices.release_features(f"before\n{BUILD}\nafter\n"), FEATURE)

    def test_requires_exactly_one_featured_release_build(self):
        for text in (
            "",
            "cargo build --release --locked -p cooker\n",
            f"{BUILD}\n{BUILD}\n",
        ):
            with self.subTest(text=text), self.assertRaises(SystemExit):
                notices.release_features(text)

    def test_cargo_about_uses_the_dockerfile_release_feature(self):
        commands = []

        def fake_run(cmd, **kwargs):
            commands.append(cmd)
            if cmd[:2] == ["cargo", "tree"]:
                return types.SimpleNamespace(stdout="cooker v0.0.0\n")
            if cmd[0] == "cargo":
                return types.SimpleNamespace(stdout="")
            payload = {
                "crates": [
                    {"package": {"name": "cooker", "version": "0.0.0", "manifest_path": "/tree/crates/cooker/Cargo.toml"}}
                ],
                "licenses": [],
            }
            return types.SimpleNamespace(stdout=json.dumps(payload))

        with unittest.mock.patch.dict(notices.os.environ, {"CARGO_ABOUT": "cargo-about"}), \
             unittest.mock.patch.object(notices, "BUNDLED", {}), \
             unittest.mock.patch.object(notices, "run", fake_run):
            self.assertEqual(notices.rust_entries(), ([], []))
        scans = [cmd for cmd in commands if str(cmd[0]).endswith("cargo-about")]
        self.assertEqual(len(scans), 2)
        self.assertNotIn("--features", scans[0])
        self.assertEqual(scans[1][scans[1].index("--features") + 1], "media-relay")
        self.assertIn(pathlib.Path(ROOT / "crates/ck-server/Cargo.toml"), scans[1])
        trees = [cmd for cmd in commands if cmd[:2] == ["cargo", "tree"]]
        self.assertEqual(len(trees), 2)
        for tree in trees:
            self.assertEqual(tree[tree.index("--features") + 1], FEATURE)
        self.assertEqual(notices.release_features((ROOT / "Dockerfile").read_text()), FEATURE)

    def test_dockerfile_check_runs_this_guard(self):
        dockerfile = (ROOT / "Dockerfile").read_text()
        self.assertIn("python3 -I -m unittest discover -s tools -p 'test_*.py'", dockerfile)


class DashboardLicensesTest(unittest.TestCase):
    def render(self, packages):
        with tempfile.TemporaryDirectory() as tmp:
            path = pathlib.Path(tmp) / "licenses.json"
            path.write_text(json.dumps(packages))
            with unittest.mock.patch.object(notices, "rust_entries", lambda: ([("a 1", "A")], [("c", "C")])):
                return notices.render(path)

    def test_the_dashboard_part_is_the_package_list(self):
        text = self.render([
            {"name": "@lobehub/icons-static-svg", "version": "1", "license": "MIT", "text": "marks text"},
            {"name": "react", "version": "2", "license": "MIT", "text": "react text"},
        ])
        self.assertIn("PART 3: NPM PACKAGES IN THE DASHBOARD (2)", text)
        self.assertIn("react text", text)
        self.assertEqual(text.count("@lobehub/icons-static-svg"), 1)

    def test_a_package_without_a_text_fails(self):
        for packages in ([], [{"name": "react", "version": "2", "license": "MIT", "text": ""}]):
            with self.subTest(packages=packages), self.assertRaises(SystemExit):
                self.render(packages)


class NoticesCheckTest(unittest.TestCase):
    def test_check_rejects_stale_or_missing_notices(self):
        with tempfile.TemporaryDirectory() as tmp, redirect_stdout(io.StringIO()):
            path = pathlib.Path(tmp) / "THIRD-PARTY-NOTICES"
            with unittest.mock.patch.object(notices, "OUTPUT", path), \
                 unittest.mock.patch.object(notices, "render", return_value="current licenses\n"), \
                 unittest.mock.patch.object(sys, "argv", ["third-party-notices.py", "--check"]):
                with self.assertRaisesRegex(SystemExit, "is stale"):
                    notices.main()
                path.write_text("outdated licenses\n")
                with self.assertRaisesRegex(SystemExit, "is stale"):
                    notices.main()
                path.write_text("current licenses\n")
                notices.main()


if __name__ == "__main__":
    unittest.main()
