import importlib.util
import json
import pathlib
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


if __name__ == "__main__":
    unittest.main()
