#!/usr/bin/env python3
"""Get the dashboard package that dashboard.lock pins, check it and unpack it.

    python3 -I tools/dashboard.py [--archive FILE] [--out DIR]

Without --archive, the package is downloaded from the locked release. --out (default
`dashboard` under the repository root) must be missing or empty; build with
CK_DASHBOARD_DIR=<DIR> to embed it. The checks are the same for both sources, and nothing is
written before all of them pass:

- the archive has the sha256 in dashboard.lock
- it holds regular files only, each at a relative path without `..`, each once
- its files are exactly those manifest.json lists, each with the listed sha256
- its version is the locked one, and the API version it was built for is the lock's and that of
  api/openapi.json. The dashboard names that version in its requests, and the server answers any
  other than its own with 406, so only the same version fits.

Exit codes: 0 unpacked, 1 a check failed, 2 could not run. Standard library only.
"""

import argparse
import hashlib
import io
import json
import re
import sys
import tarfile
import time
import tomllib
import urllib.request
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
FIELDS = {"repository", "version", "tag", "asset", "sha256", "api_version"}
MANIFEST = "manifest.json"


class Refused(Exception):
    """The package fails a check. Maps to exit code 1."""


class CannotRun(Exception):
    """The lock, the archive or the output directory is unusable. Maps to exit code 2."""


def read_lock(text):
    try:
        lock = tomllib.loads(text)
    except tomllib.TOMLDecodeError as error:
        raise CannotRun(f"dashboard.lock: {error}")
    if set(lock) != FIELDS or not all(isinstance(value, str) for value in lock.values()):
        raise CannotRun(f"dashboard.lock: expected exactly these strings: {', '.join(sorted(FIELDS))}")
    if not re.fullmatch(r"[0-9a-f]{64}", lock["sha256"]):
        raise CannotRun("dashboard.lock: sha256 is not 64 lowercase hex digits")
    return lock


def download(lock):
    url = f"https://github.com/{lock['repository']}/releases/download/{lock['tag']}/{lock['asset']}"
    for pause in (2, 10, None):
        try:
            with urllib.request.urlopen(url, timeout=60) as response:
                return response.read()
        except OSError as error:
            # A 5xx or a broken connection may pass; a 4xx says the lock is wrong.
            if pause is None or getattr(error, "code", 500) < 500:
                raise CannotRun(f"{url}: {error}")
        time.sleep(pause)


def sha256(data):
    return hashlib.sha256(data).hexdigest()


def unpack(archive):
    """{path: content} of every file in the archive."""
    files = {}
    try:
        with tarfile.open(fileobj=io.BytesIO(archive), mode="r:gz") as tar:
            for member in tar:
                name = member.name
                if not member.isreg():
                    raise Refused(f"{name!r} is not a regular file")
                if "\\" in name or any(part in ("", ".", "..") for part in name.split("/")):
                    raise Refused(f"{name!r} is not a plain relative path")
                if name in files:
                    raise Refused(f"{name!r} is in the archive twice")
                files[name] = tar.extractfile(member).read()
    except (tarfile.TarError, EOFError, OSError) as error:
        raise Refused(f"the archive cannot be read: {error}")
    return files


def check_files(files):
    """Compare the files with manifest.json; return the manifest."""
    try:
        manifest = json.loads(files[MANIFEST])
        listed = dict(manifest["files"])
        manifest["version"], manifest["contract"]["apiVersion"]
    except (KeyError, TypeError, ValueError) as error:
        raise Refused(f"{MANIFEST} is missing or malformed: {error!r}")
    found = set(files) - {MANIFEST}
    problems = [f"not in {MANIFEST}: {name}" for name in sorted(found - set(listed))]
    problems += [f"missing: {name}" for name in sorted(set(listed) - found)]
    problems += [f"changed: {name}" for name in sorted(found & set(listed)) if sha256(files[name]) != listed[name]]
    if problems:
        raise Refused("\n".join(problems))
    return manifest


def check_package(archive, lock, server_api):
    """Every check on the archive; returns its files."""
    actual = sha256(archive)
    if actual != lock["sha256"]:
        raise Refused(f"the archive's sha256 is {actual}, dashboard.lock has {lock['sha256']}")
    files = unpack(archive)
    manifest = check_files(files)
    if manifest["version"] != lock["version"]:
        raise Refused(f"the package is version {manifest['version']}, dashboard.lock has {lock['version']}")
    built_for = manifest["contract"]["apiVersion"]
    if not built_for == lock["api_version"] == server_api:
        raise Refused(
            f"the package was built for management API {built_for}, dashboard.lock has "
            f"{lock['api_version']} and the server speaks {server_api}: pin a dashboard built for {server_api}"
        )
    return files


def write(files, out):
    if out.exists() and (not out.is_dir() or any(out.iterdir())):
        raise CannotRun(f"{out} is not an empty directory: remove it first")
    for name, data in files.items():
        path = out / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_bytes(data)


def main(argv=None, root=ROOT):
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--archive", type=Path, help="a local copy of the locked package")
    parser.add_argument("--out", type=Path, default=root / "dashboard")
    args = parser.parse_args(argv)
    try:
        lock = read_lock((root / "dashboard.lock").read_text())
        server_api = json.loads((root / "api/openapi.json").read_text())["info"]["version"]
        archive = args.archive.read_bytes() if args.archive else download(lock)
        files = check_package(archive, lock, server_api)
        write(files, args.out)
    except Refused as error:
        print(f"dashboard package refused: {error}", file=sys.stderr)
        return 1
    except (CannotRun, OSError) as error:
        print(f"dashboard package: {error}", file=sys.stderr)
        return 2
    print(f"gnocchi {lock['version']}, API {server_api}: {len(files)} files in {args.out}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
