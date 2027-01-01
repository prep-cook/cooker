"""Run the live checker and report only safe, bounded diagnostics."""

import argparse
from concurrent.futures import ThreadPoolExecutor, as_completed
from dataclasses import asdict
from fnmatch import fnmatchcase
from functools import partial
import json
import os
from pathlib import Path
import re
import sys

from . import checks, media, realtime
from .catalog import Model
from .transport import CheckError, Client, require


TEXT_CHECKS = {
    "chat": {"chat": partial(checks.answer, protocol="Chat", stream=False),
             "chat-stream": partial(checks.answer, protocol="Chat", stream=True)},
    "responses": {"responses": partial(checks.answer, protocol="Responses", stream=False),
                  "responses-stream": partial(checks.answer, protocol="Responses", stream=True)},
    "messages": {"messages": partial(checks.answer, protocol="Messages", stream=False),
                 "messages-stream": partial(checks.answer, protocol="Messages", stream=True)},
    "gemini": {"gemini": partial(checks.answer, protocol="Gemini", stream=False),
               "gemini-stream": partial(checks.answer, protocol="Gemini", stream=True)},
    "tools": {"tools": partial(checks.tools, slots=[1]), "parallel-tools": partial(checks.tools, slots=[1, 2]),
              "tools-stream": partial(checks.tools, slots=[1], stream=True), "messages-tools": checks.messages_tools},
    "effort-minimal": {"effort-minimal": checks.effort_minimal},
    "schema": {"schema": checks.schema},
    "vision": {"vision": checks.vision},
    "replay": {"responses-replay": checks.responses_replay, "messages-replay": checks.messages_replay},
    "compact": {"compact-trigger": partial(checks.compact, trigger=True),
                "compact-endpoint": partial(checks.compact, trigger=False)},
    "count": {"count": checks.count},
    "search": {"search": checks.search},
}


class ArgumentParser(argparse.ArgumentParser):
    def error(self, _):
        self.exit(2, "invalid arguments; see --help\n")


def parse_args(argv):
    parser = ArgumentParser(description="Check a running gateway through its client API.", allow_abbrev=False)
    parser.add_argument("--url", required=True, metavar="ORIGIN", help="gateway origin, not an API path")
    parser.add_argument("--key-file", type=Path, help="read the client key from this file instead of COOKER_API_KEY")
    parser.add_argument("--models", default="*", help="comma-separated model globs (default: *)")
    parser.add_argument("--only", help="comma-separated checks: " + ", ".join(
        [*TEXT_CHECKS, "tools-stream", "messages-tools", "picture", "speech", "realtime"]))
    parser.add_argument("--voice", action="store_true", help="also check listed voice models and try Grok voice for xAI")
    parser.add_argument("--cheap", action="store_true", help="check at most one matching model per catalog owner")
    parser.add_argument("--parallel", type=int, choices=range(1, 5), default=1, help="concurrent probes (default: 1)")
    parser.add_argument("--json", type=Path, help="also write a JSON report to this file")
    return parser.parse_args(argv)


def csv(value):
    return [part.strip() for part in value.split(",") if part.strip()]


def fetch_catalog(client):
    models = []

    def get(probe):
        data = probe.send("Catalog", "GET /v1/models", lambda: client.http("/v1/models"))
        rows = json.loads(data)["data"]
        require(isinstance(rows, list) and rows, "empty or invalid model catalog")
        models.extend(Model.from_row(row) for row in rows)

    result = checks.Probe(client, None, "catalog").run(get)
    return list({model.id: model for model in models}.values()) if result.state == "ok" else [], result


def runnable(model, selected, voice, transcriber):
    if model.kind == "text":
        return {name: check for group, group_checks in TEXT_CHECKS.items() for name, check in group_checks.items()
                if not selected or name in selected or group in selected}
    if model.kind == "voice":
        return {"realtime": realtime.check} if voice and (not selected or "realtime" in selected) else {}
    media_checks = {"picture": media.picture, "speech": partial(media.speech, transcriber=transcriber)}
    return {model.kind: media_checks[model.kind]} if model.kind in media_checks and (
        not selected or model.kind in selected) else {}


def make_plan(models, args):
    patterns = csv(args.models)
    selected = set(csv(args.only or ""))
    if args.voice and any(m.provider == "xai" for m in models) and not any(m.family == "grok-voice" for m in models):
        models = [*models, Model.from_row({"id": "grok-voice-latest"})]
    match = [m for m in models if any(fnmatchcase(m.id, pattern) for pattern in patterns)]
    transcriber = next((m for m in models if m.family == "grok-stt"), None)
    if transcriber is None:
        transcriber = next((m for m in models if m.kind == "text" and m.audio_input
                           and (m.family or "").startswith("gemini")), None)
    plans = [(m, runnable(m, selected, args.voice, transcriber)) for m in match]
    if args.cheap:
        by_owner = {}
        for model, plan in sorted(plans, key=lambda entry: (not entry[1], entry[0].kind != "text")):
            by_owner.setdefault(model.provider, (model, plan))
        plans = list(by_owner.values())
    return [(m, plan) for m, plan in plans if not selected or plan or ("realtime" in selected and m.kind == "voice")]


def run_model(client, entry):
    model, plan = entry
    if plan:
        results, failed = [], None
        for name, check in plan.items():
            result = checks.Probe(client, model, name, failed).run(check)
            if result.state == "FAIL":
                failed = name
            results.append(result)
        return model, results
    detail = "enable --voice to check Realtime" if model.kind == "voice" else "model modality is outside this check"
    return model, [checks.Result(model.kind, "n/a", "-", "-", None, detail)]


def safe_model_id(identifier, key):
    if (not re.fullmatch(r"[a-zA-Z0-9][a-zA-Z0-9._:/+-]{0,199}", identifier) or key in identifier
            or "://" in identifier or re.search(r"(?:^|/)(?:sk[-_]|ek_|xai-|eyJ|ya29\.|gh[pousr]_|hf_)", identifier)):
        return "<redacted model>"
    return identifier


def model_line(label, entries):
    print(label + " " + " ".join(f"{item['name']}={item['state']}" for item in entries), flush=True)
    return {"model": label, "checks": entries}


def report(client, models, out):
    failures, notices = [], []
    for row in models:
        label, entries = row["model"], row["checks"]
        for item in entries:
            if item["state"] != "ok" and item["detail"]:
                status = item["status"] or "-"
                line = (f"{label} {item['name']} {item['state']}: {item['protocol']} {item['request']}; "
                        f"status {status}; {item['detail']}")
                (failures if item["state"] == "FAIL" else notices).append(line)
            notices.extend(f"{label} {item['name']} warning: {warning}" for warning in item["warnings"])
    for line in failures + list(dict.fromkeys(notices)):
        print(line)
    print(f"{client.requests} requests, {client.tokens} reported tokens")
    if out is not None:
        try:
            out.write_text(json.dumps({"models": models, "requests": client.requests, "tokens": client.tokens},
                                      indent=2) + "\n", encoding="utf-8")
        except OSError:
            print("FAIL: cannot write the JSON report", file=sys.stderr)
            return 1
    return int(bool(failures))


def main(argv=None):
    args = parse_args(argv)
    names = set(TEXT_CHECKS) | {name for group in TEXT_CHECKS.values() for name in group} | {"picture", "speech", "realtime"}
    try:
        require(csv(args.models) and (args.only is None or (csv(args.only) and set(csv(args.only)) <= names)),
                "supply nonempty model patterns and known check names")
        key = (args.key_file.read_text(encoding="utf-8") if args.key_file else os.environ.get("COOKER_API_KEY", "")).strip()
        require(re.fullmatch(r"[!-~]+", key), "supply a client key via COOKER_API_KEY or --key-file")
        client = Client(args.url, key)
    except CheckError as fault:
        print(f"FAIL: {fault}", file=sys.stderr)
        return 1
    except (OSError, ValueError):
        print("FAIL: invalid origin or unreadable key file", file=sys.stderr)
        return 1
    models, status = fetch_catalog(client)
    plans = make_plan(models, args)
    if status.state == "ok" and not any(plan for _, plan in plans):
        status = checks.Result("selection", "FAIL", status.protocol, status.request, status.status,
                               "no matching checks; use --voice for Realtime")
    if status.state == "FAIL":
        return report(client, [model_line("catalog", [asdict(status)])], args.json)
    results = []
    with ThreadPoolExecutor(max_workers=args.parallel) as pool:
        futures = [pool.submit(run_model, client, plan) for plan in plans]
        for future in as_completed(futures):
            model, entries = future.result()
            results.append(model_line(safe_model_id(model.id, key), [asdict(entry) for entry in entries]))
    return report(client, results, args.json)
