#!/usr/bin/env python3
"""Exercise installation, replacement and cold restore against a local mock."""
import argparse
import base64
from contextlib import closing
from datetime import datetime, timezone
import hashlib
import json
import os
from pathlib import Path
import secrets
import signal
import sqlite3
import subprocess
import sys
import tempfile
import time

ROOT = Path(__file__).resolve().parents[2]
PYTHON_IMAGE = ("mirror.gcr.io/library/python:3.13.18-slim-bookworm@sha256:"
                "a5a7017efc5969e00ae2b91c8eb0631049a569652aa4ffc4501769049ae45c72")
CONFIG = "/admin/v0/config"
MODEL = "rehearsal-model"
READY_SECONDS = 30

# The helper reaches the server through the private network, with the documented local Host.
HTTP = """
import base64, http.client, json, sys
method, path, headers, data = json.load(sys.stdin)
conn = http.client.HTTPConnection('cooker', 8317, timeout=2)
try:
    conn.request(method, path, data, {'Host': '127.0.0.1:8317', **headers})
    response = conn.getresponse()
    print(json.dumps([response.status, dict(response.headers),
                      base64.b64encode(response.read()).decode()]))
except (OSError, http.client.HTTPException):
    print('[0, {}, ""]')
"""
# The fixture normally logs requests. Here it must check the fake key without logging it.
MOCK = """
import contextlib, http.server, os, runpy
mock = runpy.run_path('/mock-openai.py')
class Handler(mock['Handler']):
    def do_POST(self):
        if self.headers.get('Authorization') != 'Bearer ' + os.environ['REHEARSAL_UPSTREAM_KEY']:
            self._json(401, {'error': 'unexpected test credential'})
            return
        super().do_POST()
with open(os.devnull, 'w') as sink, contextlib.redirect_stderr(sink):
    http.server.ThreadingHTTPServer(('0.0.0.0', 8080), Handler).serve_forever()
"""


class Violation(Exception):
    pass


class CannotRun(Exception):
    pass


class DockerFailure(CannotRun):
    pass


class DockerTimeout(DockerFailure):
    pass


def require(condition, message):
    if not condition:
        raise Violation(message)


def step(message):
    print(f"{datetime.now(timezone.utc).isoformat(timespec='seconds')} {message}", flush=True)


def docker(*args, data=None, env=None, timeout=120, missing_ok=False):
    try:
        result = subprocess.run(["docker", *args], input=data, stdout=subprocess.PIPE,
                                stderr=subprocess.STDOUT if args[0] == "logs" else subprocess.PIPE,
                                env=env, timeout=timeout)
    except subprocess.TimeoutExpired:
        raise DockerTimeout(f"docker {args[0]} could not run") from None
    except OSError:
        raise CannotRun(f"docker {args[0]} could not run") from None
    if result.returncode:
        if missing_ok:
            error = result.stderr.lower()
            if (f"no such {args[0]}".encode() in error
                    or args[0] == "network" and f"network {args[-1]} not found".encode() in error):
                return b""
        # Docker errors can contain process arguments or HTTP data. Do not relay them.
        raise DockerFailure(f"docker {args[0]} failed (exit {result.returncode})")
    return result.stdout


class Rehearsal:
    def __init__(self, directory):
        self.directory = Path(directory)
        self.network = "cooker-rehearsal-" + secrets.token_hex(8)
        self.mock = self.network + "-mock"
        self.server = self.network + "-server"
        self.management, self.client, self.upstream = (secrets.token_hex(24) for _ in range(3))
        self.resources = []

    def create(self, kind, name, *args, env=None):
        self.resources.append((kind, name))
        if kind == "container":
            docker("create", "--name", name, *args, env=env)
        else:
            docker(kind, "create", *args, name)

    def remove(self, kind, name, *, missing_ok=False):
        docker(kind, "rm", *(["-f"] if kind == "container" else []), name, missing_ok=missing_ok)
        self.resources.remove((kind, name))

    def cleanup(self):
        failed = []
        for kind, name in reversed(self.resources[:]):
            try:
                self.remove(kind, name, missing_ok=True)
            except CannotRun:
                failed.append(kind)
        if failed:
            raise CannotRun(f"cleanup failed for: {', '.join(failed)}")
        step("Removed rehearsal containers, volumes and network")

    def server_diagnostics(self):
        if ("container", self.server) not in self.resources:
            return
        try:
            code = docker("inspect", "--format", "{{.State.ExitCode}}", self.server, timeout=5).strip()
            step(f"Server container exit code: {int(code)}")
            logs = docker("logs", "--tail", "40", self.server, timeout=5).decode(errors="replace")
        except (CannotRun, ValueError):
            step("Server container diagnostics unavailable")
            return
        for key in (self.management, self.client, self.upstream):
            logs = logs.replace(key, "***")
        print(logs, end="" if logs.endswith("\n") else "\n", flush=True)

    def setup(self):
        step("Create private network and start mock upstream")
        self.create("network", self.network, "--internal")
        self.create("container", self.mock, "--network", self.network, "--network-alias", "mock",
                    "-e", "REHEARSAL_UPSTREAM_KEY", PYTHON_IMAGE, "python3", "-I", "-c", MOCK,
                    env={**os.environ, "REHEARSAL_UPSTREAM_KEY": self.upstream})
        docker("cp", str(ROOT / "tools/mock-openai.py"), f"{self.mock}:/mock-openai.py")
        docker("start", self.mock)

    def volume(self, purpose):
        name = f"{self.network}-{purpose}"
        self.create("volume", name)
        return name

    def probe(self, path, *, key=None, method="GET", body=None, headers=None, timeout=30):
        headers = dict(headers or {})
        if key:
            headers["Authorization"] = f"Bearer {key}"
        if body is not None:
            headers["Content-Type"] = "application/json"
        query = json.dumps([method, path, headers, json.dumps(body) if body is not None else None])
        result = docker("exec", "-i", self.mock, "python3", "-I", "-c", HTTP,
                        data=query.encode(), timeout=timeout)
        status, headers, encoded = json.loads(result)
        return status, {key.lower(): value for key, value in headers.items()}, base64.b64decode(encoded)

    def request(self, path, **kwargs):
        status, headers, body = self.probe(path, **kwargs)
        require(status == 200, f"{kwargs.get('method', 'GET')} {path}: expected HTTP 200, got {status}")
        return headers, body

    def healthy(self):
        deadline = time.monotonic() + READY_SECONDS
        while (remaining := deadline - time.monotonic()) > 0:
            try:
                status, _, body = self.probe("/healthz", timeout=min(5, remaining))
            except DockerTimeout:
                pass
            else:
                if status == 200 and body.strip() == b'{"status":"ok"}' and time.monotonic() <= deadline:
                    return
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                break
            time.sleep(min(0.5, remaining))
        raise Violation(f"image did not become healthy within {READY_SECONDS}s")

    def start(self, image, volume, bootstrap=False):
        env = {**os.environ, "CK_MANAGEMENT_PASSWORD": self.management} if bootstrap else None
        password = ["-e", "CK_MANAGEMENT_PASSWORD"] if bootstrap else []
        self.create("container", self.server, "--network", self.network, "--network-alias", "cooker",
                    "--stop-timeout", "40", "-v", f"{volume}:/data", "--tmpfs",
                    "/run/cooker-runtime:rw,noexec,nosuid,mode=0700,uid=10001,gid=10001",
                    *password, image, env=env)
        docker("start", self.server)
        self.healthy()

    def stop(self):
        docker("stop", self.server, timeout=50)
        require(docker("wait", self.server).strip() == b"0", "cooker did not drain on SIGTERM")
        self.remove("container", self.server)

    def set_resources(self):
        headers, _ = self.request(f"{CONFIG}/effective", key=self.management)
        etag = headers.get("etag")
        require(etag, "effective configuration has no ETag")
        provider = {"type": "openai-compatibility", "name": "rehearsal", "base-url": "http://mock:8080/v1",
                    "keys": [{"api-key": self.upstream}], "models": [{"name": "up-model", "alias": MODEL}]}
        specs = [("setting", "management", {"secret-key": self.management, "allow-remote": True}),
                 ("provider", "rehearsal", provider),
                 ("client-key", "rehearsal", {"key": self.client, "limit": {"tokens": 100, "reset": "never"}})]
        ops = [{"op": "put", "kind": kind, "id": name, "spec": spec} for kind, name, spec in specs]
        _, body = self.request(f"{CONFIG}/apply", key=self.management, method="POST",
                               body={"ops": ops}, headers={"If-Match": etag})
        receipt = json.loads(body)
        require(isinstance(receipt, dict) and receipt.get("written") is True
                and type(receipt.get("revision")) is int,
                "configuration was not committed")

    def configuration(self):
        _, data = self.request(f"{CONFIG}/resources/provider/rehearsal", key=self.management)
        spec = json.loads(data)["spec"]
        require(spec["base-url"] == "http://mock:8080/v1" and spec["models"][0]["alias"] == MODEL,
                "upstream configuration did not survive")
        _, models = self.request("/v1/models", key=self.client)
        require(any(model["id"] == MODEL for model in json.loads(models)["data"]),
                "client key cannot see the configured model")

    def usage(self):
        _, body = self.request("/admin/v0/usage/client-keys", key=self.management)
        for key in json.loads(body)["client_keys"]:
            if key["id"] == "rehearsal" and key["tokens"] is not None:
                used = key["tokens"]["used"]
                require(type(used) is int and used >= 0, "limited client key has invalid usage")
                return used
        raise Violation("limited client key is missing from usage")

    def expect_usage(self, expected):
        used = self.usage()
        require(used == expected, f"expected {expected} saved tokens, found {used}")

    def completion(self, expected):
        _, data = self.request("/v1/chat/completions", method="POST", key=self.client,
                               body={"model": MODEL, "messages": [{"role": "user", "content": "Hi"}]})
        response = json.loads(data)
        require(response["choices"][0]["message"]["content"] == "Hello"
                and response["usage"]["total_tokens"] == 7, "wrong completion or usage from mock upstream")
        deadline = time.monotonic() + 10
        while time.monotonic() < deadline:
            if self.usage() == expected:
                return
            time.sleep(0.25)
        self.expect_usage(expected)

    def dashboard(self):
        headers, body = self.request("/management.html")
        require(headers.get("content-type", "").startswith("text/html") and b"<script" in body,
                "embedded dashboard page was not served")

    def storage(self, image, volume, command, *, data=None):
        name = self.network + "-storage"
        mode = "ro" if data is None else "rw"
        self.create("container", name, "-i", "--network", "none", "-v", f"{volume}:/data:{mode}",
                    "--entrypoint", "sh", image, "-eu", "-c", command)
        result = docker("start", "-ai", name, data=data or b"")
        self.remove("container", name)
        return result

    def backup(self, image, volume):
        data = self.storage(image, volume, """
            [ -f /data/cooker.db ]
            for suffix in -wal -shm -journal; do [ ! -e "/data/cooker.db$suffix" ]; done
            cat /data/cooker.db
        """)
        require(data, "cold backup is empty")
        path = self.directory / "cooker.db"
        with path.open("wb") as out:
            path.chmod(0o600)
            out.write(data)
            out.flush()
            os.fsync(out.fileno())
        fd = os.open(self.directory, os.O_DIRECTORY)
        try:
            os.fsync(fd)
        finally:
            os.close(fd)
        with closing(sqlite3.connect(path.as_uri() + "?mode=ro")) as db:
            require(db.execute("PRAGMA integrity_check").fetchall() == [("ok",)], "cold backup is corrupt")
            version, = db.execute("PRAGMA user_version").fetchone()
        require(version > 0, "cold backup has no schema version")
        return version, path, hashlib.sha256(data).digest()

    def restore(self, image, path, digest):
        data = path.read_bytes()
        require(hashlib.sha256(data).digest() == digest, "cold backup checksum differs")
        volume = self.volume("restore")
        self.storage(image, volume, "umask 077; cat > /data/cooker.db; sync /data/cooker.db /data", data=data)
        copy = self.storage(image, volume, "cat /data/cooker.db")
        require(hashlib.sha256(copy).digest() == digest, "restored database checksum differs")
        return volume

    def upgrade(self, new, old, volume, backup):
        step("Start candidate on the original volume without a bootstrap password")
        self.start(new, volume)
        self.configuration()
        self.expect_usage(7)
        self.completion(14)
        self.dashboard()
        self.stop()

        step("Restore cold backup to a separate volume and start the previous image")
        restored = self.restore(old, *backup)
        self.start(old, restored)
        self.configuration()
        self.expect_usage(7)
        self.completion(14)
        self.stop()
        step("Upgrade and rollback passed")

    def bootstrap_previous(self, image, volume, *, configure=False):
        action = "Start previous image with bootstrap settings"
        try:
            self.start(image, volume, bootstrap=True)
            if configure:
                action = "Configure previous image"
                self.set_resources()
        except (DockerFailure, Violation, ValueError) as error:
            reason = "invalid response" if isinstance(error, ValueError) else str(error)
            print(f"::warning::{action}: {reason}; fresh installation only", flush=True)
            return False
        return True

    def run(self, new, old):
        self.setup()
        step("Rehearse fresh installation of candidate")
        fresh = self.volume("fresh")
        self.start(new, fresh, bootstrap=True)
        self.set_resources()
        self.configuration()
        self.completion(7)
        self.dashboard()
        self.stop()
        schema, _, _ = self.backup(new, fresh)
        self.remove("volume", fresh)
        step("Fresh installation passed")
        if not old:
            step("No previous image given: fresh installation only")
            return
        step(f"Check published image {old} for schema {schema}")
        try:
            docker("pull", old)
        except DockerFailure as error:
            step(f"Cannot pull previous image: {error}; fresh installation only")
            return
        volume = self.volume("previous")
        if not self.bootstrap_previous(old, volume):
            return
        self.stop()
        old_schema, _, _ = self.backup(old, volume)
        if old_schema != schema:
            step(f"Skip schema {old_schema}: incompatible with schema {schema}; fresh installation only")
            return
        step("Configure previous image, send a request and take a cold backup")
        if not self.bootstrap_previous(old, volume, configure=True):
            return
        self.configuration()
        self.completion(7)
        self.stop()
        _, path, digest = self.backup(old, volume)
        self.upgrade(new, old, volume, (path, digest))


def interrupted(signum, _frame):
    raise CannotRun(f"interrupted by signal {signum}")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("new")
    parser.add_argument("old", nargs="?")
    args = parser.parse_args()
    for sig in (signal.SIGHUP, signal.SIGINT, signal.SIGTERM):
        signal.signal(sig, interrupted)
    try:
        with tempfile.TemporaryDirectory(prefix="cooker-rehearsal-") as tmp:
            rehearsal = Rehearsal(tmp)
            try:
                rehearsal.run(args.new, args.old)
            except Exception:
                rehearsal.server_diagnostics()
                raise
            finally:
                rehearsal.cleanup()
    except Violation as error:
        step(f"Rehearsal failed: {error}")
        return 1
    except CannotRun as error:
        step(f"Could not rehearse: {error}")
        return 2
    except (OSError, ValueError, TypeError, KeyError, IndexError, sqlite3.Error):
        step("Could not read a rehearsal response or database")
        return 2
    return 0


if __name__ == "__main__":
    sys.exit(main())
