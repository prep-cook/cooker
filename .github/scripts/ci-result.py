#!/usr/bin/env python3
"""Check the CI jobs against the lane selection in NEEDS."""
import json
import os
import sys

JOBS = {"check": ["check"], "test": ["test", "test-counts"], "image": ["image"]}


def check(needs):
    selection = needs["changes"]
    selected_ok = selection["result"] == "success"
    selected = json.loads(selection["outputs"]["lanes"] or "null") if selected_ok else list(JOBS)
    if not isinstance(selected, list) or any(lane not in JOBS for lane in selected):
        print("::error::lane selection is missing or invalid", file=sys.stderr)
        return 1, []
    expected = [("changes", "lane selection", "success"), ("requirements", "every run", "success")]
    for lane, jobs in JOBS.items():
        expected.extend((job, lane, "success" if lane in selected else "skipped") for job in jobs)
    rows = []
    ok = True
    for job, lane, want in expected:
        got = needs[job]["result"]
        ok &= got == want
        rows.append(f"| {job} | {lane} | {got} | {want} |")
    if not ok:
        print("::error::A selected lane did not pass, or an unselected lane did not skip", file=sys.stderr)
    return int(not ok), rows


def main():
    try:
        status, rows = check(json.loads(os.environ["NEEDS"]))
        if rows:
            print("\n".join(rows))
            with open(os.environ["GITHUB_STEP_SUMMARY"], "a") as out:
                out.write("### CI result\n\n| Job | Lane | Result | Expected |\n| --- | --- | --- | --- |\n")
                out.write("\n".join(rows) + "\n")
        return status
    except (KeyError, OSError, ValueError, TypeError) as error:
        print(f"::error::could not read CI results: {error}", file=sys.stderr)
        return 2


if __name__ == "__main__":
    sys.exit(main())
