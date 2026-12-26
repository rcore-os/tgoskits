#!/usr/bin/env python3
"""Independent Linux/StarryOS harness-facing functional test suite.

The suite runs the same loopback mock-server scenarios on both operating
systems. DSH, Codex CLI and Claude Code are represented by protocol-level
mock adapters, so no external account, model service, or network access is
required. The checks exercise file writes, reads, shell execution, file
search, and failure propagation through a subprocess boundary.
"""

import json
import pathlib
import subprocess
import sys
import tempfile
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer


HARNESSES = ("dsh", "codex", "claude-code")
PASS = 0
FAIL = 0
MATRIX = []


def check(name, condition, detail=""):
    global PASS, FAIL
    if condition:
        PASS += 1
        print("PASS %s" % name)
    else:
        FAIL += 1
        print("FAIL %s%s" % (name, (" | " + detail) if detail else ""))


class Handler(BaseHTTPRequestHandler):
    def log_message(self, format, *args):
        return

    def do_POST(self):
        length = int(self.headers.get("Content-Length", "0"))
        body = json.loads(self.rfile.read(length).decode("utf-8"))
        if self.path == "/v1/run":
            if body.get("scenario") == "error_propagation":
                self.send_json(503, {"error": "mock failure propagated"})
                return
            harness = body["harness"]
            self.send_json(200, {
                "actions": [
                    {"kind": "write_file", "path": "alpha.txt", "content": "alpha-" + harness},
                    {"kind": "write_file", "path": "nested/beta.txt", "content": "beta-" + harness},
                    {"kind": "read_file", "path": "alpha.txt"},
                    {"kind": "shell", "command": "printf 'shell-ok'"},
                    {"kind": "search", "pattern": "*.txt"},
                ],
                "final": "completed-" + harness,
            })
        elif self.path == "/v1/complete":
            self.send_json(200, {"ok": True})
        else:
            self.send_json(404, {"error": "unknown endpoint"})

    def send_json(self, status, payload):
        encoded = json.dumps(payload).encode("utf-8")
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(encoded)))
        self.end_headers()
        self.wfile.write(encoded)


def run_mock_harness(endpoint, harness, scenario, workdir):
    script = pathlib.Path(__file__).with_name("mock_harness.py")
    return subprocess.run(
        [
            sys.executable,
            str(script),
            "--harness", harness,
            "--scenario", scenario,
            "--endpoint", endpoint,
            "--workdir", workdir,
        ],
        cwd=workdir,
        capture_output=True,
        text=True,
        timeout=30,
    )


def run_case(endpoint, harness, scenario):
    workdir = tempfile.mkdtemp(prefix="harness-functional-")
    try:
        completed = run_mock_harness(endpoint, harness, scenario, workdir)
        if scenario == "error_propagation":
            check(
                "%s:%s" % (harness, scenario),
                completed.returncode != 0
                and "mock failure propagated" in (completed.stderr + completed.stdout),
                "returncode=%d" % completed.returncode,
            )
            return

        if completed.returncode != 0:
            check("%s:%s:process" % (harness, scenario), False, completed.stderr[-300:])
            return
        result = json.loads(completed.stdout)
        observations = result.get("observations", [])
        read_values = [item.get("content") for item in observations if item.get("kind") == "read_file"]
        shell_values = [item for item in observations if item.get("kind") == "shell"]
        search_values = [item for item in observations if item.get("kind") == "search"]
        files = pathlib.Path(workdir)
        content_ok = (files / "alpha.txt").read_text(encoding="utf-8") == "alpha-" + harness
        content_ok = content_ok and (files / "nested/beta.txt").read_text(encoding="utf-8") == "beta-" + harness
        check("%s:%s:files" % (harness, scenario), content_ok,
              "alpha=%r beta=%r" % (
                  (files / "alpha.txt").read_text(encoding="utf-8"),
                  (files / "nested/beta.txt").read_text(encoding="utf-8"),
              ))
        check("%s:%s:read" % (harness, scenario), read_values == ["alpha-" + harness], repr(read_values))
        check("%s:%s:shell" % (harness, scenario),
              bool(shell_values) and shell_values[0]["stdout"] == "shell-ok", repr(shell_values))
        search_ok = bool(search_values) and sorted(search_values[0]["matches"]) == ["alpha.txt", "nested/beta.txt"]
        check("%s:%s:search" % (harness, scenario), search_ok, repr(search_values))
        check("%s:%s:final" % (harness, scenario),
              result.get("final") == "completed-" + harness, repr(result.get("final")))
    finally:
        import shutil
        shutil.rmtree(workdir, ignore_errors=True)


def main():
    print("HARNESS_SUITE_PYTHON=%s" % sys.version.split()[0])
    print("HARNESS_SUITE_PLATFORM=%s" % sys.platform)
    server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    server.daemon_threads = True
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    endpoint = "http://127.0.0.1:%d" % server.server_address[1]
    try:
        for harness in HARNESSES:
            before_fail = FAIL
            run_case(endpoint, harness, "file_shell_search")
            run_case(endpoint, harness, "error_propagation")
            MATRIX.append("%s=%s" % (harness, "pass" if FAIL == before_fail else "fail"))
        print("HARNESS_SUITE_RESULT PASS=%d FAIL=%d TOTAL=%d" % (PASS, FAIL, PASS + FAIL))
        print("HARNESS_SUITE_MATRIX=%s" % ";".join(MATRIX))
        if FAIL:
            print("HARNESS_FUNCTIONAL_SUITE_FAILED")
            return 1
        print("HARNESS_FUNCTIONAL_SUITE_PASSED")
        return 0
    finally:
        server.shutdown()
        server.server_close()
        thread.join(timeout=5)


if __name__ == "__main__":
    sys.exit(main())
