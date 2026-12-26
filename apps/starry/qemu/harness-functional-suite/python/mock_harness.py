#!/usr/bin/env python3
"""Protocol-level mock harness used by the functional suite.

The real DSH/Codex/Claude Code CLIs require external services or accounts.
This script keeps the harness-facing boundary deterministic: it speaks a
small JSON protocol to a loopback mock server, executes the returned tool
actions in a private work directory, and reports observations as JSON.
"""

import argparse
import json
import os
import pathlib
import subprocess
import sys
import urllib.error
import urllib.request


def post_json(url, payload):
    request = urllib.request.Request(
        url,
        data=json.dumps(payload).encode("utf-8"),
        headers={"Content-Type": "application/json"},
    )
    with urllib.request.urlopen(request, timeout=15) as response:
        return json.loads(response.read().decode("utf-8"))


def safe_path(workdir, relative):
    root = pathlib.Path(workdir).resolve()
    target = (root / relative).resolve()
    if target != root and root not in target.parents:
        raise ValueError("path escapes work directory: %s" % relative)
    return target


def execute_actions(workdir, actions):
    observations = []
    for action in actions:
        kind = action["kind"]
        if kind == "write_file":
            target = safe_path(workdir, action["path"])
            target.parent.mkdir(parents=True, exist_ok=True)
            target.write_text(action["content"], encoding="utf-8")
            observations.append({"kind": kind, "path": action["path"], "ok": True})
        elif kind == "read_file":
            target = safe_path(workdir, action["path"])
            observations.append({
                "kind": kind,
                "path": action["path"],
                "content": target.read_text(encoding="utf-8"),
            })
        elif kind == "shell":
            completed = subprocess.run(
                ["/bin/sh", "-c", action["command"]],
                cwd=workdir,
                capture_output=True,
                text=True,
                timeout=15,
            )
            observations.append({
                "kind": kind,
                "command": action["command"],
                "returncode": completed.returncode,
                "stdout": completed.stdout,
                "stderr": completed.stderr,
            })
        elif kind == "search":
            root = pathlib.Path(workdir)
            matches = []
            for directory, _, names in os.walk(root):
                for name in names:
                    if pathlib.PurePath(name).match(action["pattern"]):
                        path = pathlib.Path(directory) / name
                        matches.append(path.relative_to(root).as_posix())
            observations.append({
                "kind": kind,
                "pattern": action["pattern"],
                "matches": sorted(matches),
            })
        else:
            raise ValueError("unknown action kind: %s" % kind)
    return observations


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--harness", required=True)
    parser.add_argument("--scenario", required=True)
    parser.add_argument("--endpoint", required=True)
    parser.add_argument("--workdir", required=True)
    args = parser.parse_args()

    try:
        reply = post_json(
            args.endpoint.rstrip("/") + "/v1/run",
            {"harness": args.harness, "scenario": args.scenario},
        )
        if "error" in reply:
            print("mock harness error: %s" % reply["error"], file=sys.stderr)
            return 1

        observations = execute_actions(args.workdir, reply.get("actions", []))
        result = {
            "harness": args.harness,
            "scenario": args.scenario,
            "observations": observations,
            "final": reply.get("final", ""),
        }
        post_json(
            args.endpoint.rstrip("/") + "/v1/complete",
            {"harness": args.harness, "scenario": args.scenario, "result": result},
        )
        print(json.dumps(result, sort_keys=True))
        return 0
    except urllib.error.HTTPError as exc:
        body = exc.read().decode("utf-8", "replace")
        print("mock harness HTTP error: %s %s" % (exc.code, body), file=sys.stderr)
        return 1
    except Exception as exc:
        print("mock harness error: %s: %s" % (type(exc).__name__, exc), file=sys.stderr)
        return 1


if __name__ == "__main__":
    sys.exit(main())
