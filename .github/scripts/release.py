#!/usr/bin/env python3
"""Check release inputs. A failed check exits 1; unreadable inputs or bad usage exit 2."""
import argparse
import json
import re
import sys

TAG = re.compile(r"v[0-9]+\.[0-9]+\.[0-9]+(?:-[0-9A-Za-z.]+)?")
HASH = r"[0-9a-f]{64}"
DIGEST = rf"sha256:{HASH}"
COMMIT = r"[0-9a-f]{40}"
PREFIX = "Image candidate: "
NOTE = re.compile(rf"{PREFIX}([^ @]+)@({DIGEST}), built from ({COMMIT})")


class Violation(Exception):
    pass


def version(tag):
    if not TAG.fullmatch(tag):
        raise Violation(f"{tag} is not a release tag such as v0.1.0")
    return tag[1:]


def digest(text):
    if not re.fullmatch(DIGEST, text):
        raise Violation("no valid image digest")
    return text


def from_draft(tag, image, tagged, text):
    version(tag)
    draft = json.loads(text) if text.strip() else {}
    if draft.get("isDraft") is not True:
        raise Violation(f"{tag} has no draft release to publish")
    body = draft.get("body") or ""
    line = next((line for line in body.splitlines() if line.startswith(PREFIX)), "")
    match = NOTE.fullmatch(line)
    if not match:
        raise Violation(f"the draft release of {tag} records no image candidate")
    recorded_image, recorded_digest, commit = match.groups()
    if recorded_image != image:
        raise Violation(f"the candidate {recorded_image} is not {image}")
    if tagged != commit:
        raise Violation(f"{tag} points at {tagged}, the candidate was built from {commit}")
    return recorded_digest


def previous(text):
    if not text.strip():
        raise Violation("no release list")
    releases = (r for page in json.loads(text) for r in page
                if not r["draft"] and r["published_at"] and TAG.fullmatch(r["tag_name"]))
    newest = max(releases, key=lambda r: r["published_at"], default=None)
    return newest["tag_name"][1:] if newest else ""


def run(args):
    match args.check:
        case "tag":
            number = version(args.tag)
            return f"version={number}\nprerelease={'true' if '-' in number else 'false'}"
        case "version":
            expected = f"cooker {version(args.tag)}"
            reported = sys.stdin.read().removesuffix("\n").split("\n")[-1]
            if reported != expected:
                raise Violation(f"tag {args.tag} does not match the binary version ({reported})")
            return reported
        case "digest":
            return digest(sys.stdin.read().rstrip("\n"))
        case "note":
            if not re.fullmatch(COMMIT, args.commit) or not re.fullmatch(r"[^\s@]+", args.image):
                raise Violation("no valid candidate image or commit")
            return f"{PREFIX}{args.image}@{digest(args.digest)}, built from {args.commit}"
        case "draft":
            return from_draft(args.tag, args.image, args.commit, sys.stdin.read())
        case "previous":
            return previous(sys.stdin.read())
        case "binary":
            if not all(re.fullmatch(HASH, value) for value in (args.candidate, args.rebuilt)):
                raise Violation("missing or invalid binary SHA-256")
            if args.candidate != args.rebuilt:
                raise Violation(f"binary SHA-256 differs: candidate {args.candidate}, rebuilt {args.rebuilt}")
            return f"Reproducible binary SHA-256: {args.candidate}"
        case "startup":
            line = next((line for line in sys.stdin if f"commit={args.commit} " in line), "")
            if args.status != "124" or not re.fullmatch(COMMIT, args.commit) or not line:
                raise Violation("the image did not stay up and report the expected commit")
            return line.rstrip("\n")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    checks = parser.add_subparsers(dest="check", required=True)
    for check, params in {
        "tag": ("tag",), "version": ("tag",), "digest": (), "previous": (),
        "note": ("image", "digest", "commit"), "draft": ("tag", "image", "commit"),
        "binary": ("candidate", "rebuilt"), "startup": ("commit", "status"),
    }.items():
        command = checks.add_parser(check)
        for param in params:
            command.add_argument(param)
    try:
        print(run(parser.parse_args()))
    except Violation as error:
        print(f"::error::{error}", file=sys.stderr)
        return 1
    except (OSError, ValueError, KeyError, TypeError, AttributeError) as error:
        print(f"::error::could not read release inputs: {error}", file=sys.stderr)
        return 2
    return 0


if __name__ == "__main__":
    sys.exit(main())
