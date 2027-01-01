"""Send probes to one origin and bound their response reads and diagnostics."""

import http.client
import json
import math
import re
import time
from contextlib import closing
from email.utils import parsedate_to_datetime
from threading import Lock
from urllib.parse import urlsplit


LIMIT = 16 * 1024 * 1024


class CheckError(Exception):
    """A check failure with a diagnostic for the operator."""


def require(condition, detail):
    if not condition:
        raise CheckError(detail)


def read(reply):
    data = reply.read(LIMIT + 1)
    require(len(data) <= LIMIT, "response exceeds the read limit")
    return data


def retry_delay(value, limit=20):
    if not value:
        return None
    try:
        if re.fullmatch(r"[0-9]+", value):
            delay = int(value)
        else:
            delay = max(0, math.ceil(parsedate_to_datetime(value).timestamp() - time.time()))
    except (ValueError, TypeError, OverflowError):
        return None
    return delay if delay <= limit else None


class Client:
    def __init__(self, url, key):
        origin = urlsplit(url)
        require(origin.scheme in ("http", "https") and origin.hostname and not origin.username
                and not origin.password and "@" not in origin.netloc and origin.path in ("", "/")
                and not origin.query and not origin.fragment, "use an HTTP(S) origin with no credentials or path")
        self.hostname = origin.hostname
        self.port = origin.port
        self.connection_type = http.client.HTTPSConnection if origin.scheme == "https" else http.client.HTTPConnection
        self.key = key
        self.auth = {"Authorization": "Bearer " + key}
        self.requests = 0
        self.tokens = 0
        self.lock = Lock()

    def safe_detail(self, text):
        text = re.sub(r"\S{40,}", "<redacted>", text)
        text = "".join(char if char.isprintable() else " " for char in text)
        text = re.sub(r"\bbearer\s+\S+", "Bearer <redacted>", text, flags=re.I)
        text = re.sub(r"[^\s<>@]+@[^\s<>@]+", "<redacted>", text)
        text = text.replace(self.key, "<redacted>")
        return " ".join(text.split())[:200]

    def connection(self):
        return self.connection_type(self.hostname, self.port, timeout=120)

    def exchange(self, attempt):
        for turn in range(2):
            with self.lock:
                self.requests += 1
            status, headers, data = attempt()
            delay = retry_delay(headers.get("Retry-After")) if status == 429 and turn == 0 else None
            if delay is None:
                return status, headers, data
            time.sleep(delay)

    def http(self, path, body=None, headers=None):
        headers = {**(headers or {}), **self.auth}
        if isinstance(body, dict):
            body = json.dumps(body).encode()
            headers["Content-Type"] = "application/json"
        with closing(self.connection()) as conn:
            conn.request("GET" if body is None else "POST", path, body, headers)
            with conn.getresponse() as reply:
                return reply.status, reply.headers, read(reply)

    def account(self, tokens):
        with self.lock:
            self.tokens += tokens


ERRORS = (
    ("retired", r"\b(?:model_not_found|model_retired|unknown_model|model_not_available)\b|"
     r"unknown (?:provider for )?model|no such model|(?:model|models)\b[^\n]{0,180}"
     r"(?:not found|does not exist|doesn't exist|has been (?:retired|deprecated|decommissioned)|no longer available|"
     r"not (?:available|enabled) for (?:this |your )?(?:account|project|organization)|"
     r"do not have access|you (?:do not|don't) have access)"),
    ("held", r"\bauth_unavailable\b|\bservice unavailable\b"),
    ("realtime-stub", r"\brealtime_capability_not_supported\b"),
    ("no-count", r"\bno token[- ]counting endpoint\b|"
     r"\b(?:count[ _-]*tokens|counting tokens|token[- ]count(?:ing)?)[^\n.]*"
     r"\b(?:not supported|unsupported|not available|not implemented)\b|"
     r"(?:does not|doesn't|do not) support (?:count[ _-]*tokens|counting tokens|token[- ]count(?:ing)?)\b"),
    ("unsupported", r"\b(?:unsupported_(?:feature|modality)|not_supported(?:_error)?|unimplemented)\b|"
     r"\b(?:does not|doesn't|do not|cannot) support\b|\b(?:not supported|unsupported|not implemented)\b"),
)


def error_info(data):
    try:
        root = json.loads(data)
    except ValueError:
        root = data.decode("utf-8", "replace")
    error = (root.get("error") or root.get("incomplete_details") or root) if isinstance(root, dict) else root
    if isinstance(error, dict):
        fields = [value for field in ("message", "detail", "reason", "code", "type", "status")
                  if isinstance(value := error.get(field), str) and value]
    else:
        fields = [str(error)] if error is not None else []
    text = "\n".join(fields)
    code = next((code for code, pattern in ERRORS if re.search(pattern, text, re.I)), "other")
    return code, fields[0] if fields else "server returned no error message"
