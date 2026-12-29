#!/usr/bin/env python3
"""Exercise the shared shell's worker ownership with real child processes."""

import json
import os
import signal
import socketserver
import subprocess
import tempfile
import threading
import unittest
from pathlib import Path


SMOKE = (
    Path(__file__).resolve().parents[2]
    / "tests/system/starry/common/network/curl-smoke.sh"
)

# External I/O fixtures supply bytes, endpoint records and terminal results.
# The actual repository shell owns all sequencing, validation, kill and wait.
COMMAND = r'''#!/usr/bin/env python3
import json, os, signal, socket, sys
from pathlib import Path

def request(kind, **fields):
    connection = socket.socket(socket.AF_UNIX)
    connection.connect(os.environ["SMOKE_CONTROL"])
    stream = connection.makefile("rwb", buffering=0)
    stream.write((json.dumps(dict(kind=kind, pid=os.getpid(), **fields)) + "\n").encode())
    response = json.loads(stream.readline())
    stream.close()
    connection.close()
    return response

name = Path(sys.argv[0]).name
if name == "sleep":
    request("sample")
elif name == "upload-source":
    signal.signal(signal.SIGTERM, signal.SIG_IGN)
    result = request("source")
    os.write(1, b"x" * 4096)
    print("BYTES=4096\nELAPSED_MS=4000\nsource fixture terminal", file=sys.stderr, flush=True)
    sys.exit(result["exit"])
else:
    args = sys.argv[1:]
    if "-X" in args:
        print('{"test_id":"abc-123"}')
    elif any(arg.endswith("/upload") for arg in args):
        signal.signal(signal.SIGTERM, signal.SIG_IGN)
        result = request("upload")
        if result["exit"] == 0:
            payload = sys.stdin.buffer.read()
            request("eof", count=len(payload))
        print("upload fixture terminal", file=sys.stderr, flush=True)
        print('{"received":4096}')
        sys.exit(result["exit"])
    elif any("/download?" in arg for arg in args):
        signal.signal(signal.SIGTERM, signal.SIG_IGN)
        result = request("download")
        print("download fixture terminal", file=sys.stderr, flush=True)
        print("4096", end="")
        sys.exit(result["exit"])
    else:
        result = request("record")
        if "error" in result:
            print("record fixture transport failure", file=sys.stderr, flush=True)
            sys.exit(22)
        print(json.dumps(result, separators=(",", ":")))
'''


class Endpoint(socketserver.ThreadingUnixStreamServer):
    daemon_threads = True

    def __init__(self, path, scenario):
        self.scenario = scenario
        self.lock = threading.Lock()
        self.workers = {}
        self.ready = threading.Event()
        self.record_started = threading.Event()
        self.query_release = threading.Event()
        self.release = threading.Event()
        self.eof = threading.Event()
        self.record_count = 0
        self.payload_bytes = None
        super().__init__(str(path), EndpointRequest)

    def reply(self, message):
        kind = message["kind"]
        if kind in ("source", "upload", "download"):
            with self.lock:
                self.workers[kind] = message["pid"]
                if len(self.workers) == 3:
                    self.ready.set()
            if self.scenario in ("query_error", "cancel", "spawn_cancel", "stall") or (
                    self.scenario == "upload_error" and kind == "source"):
                if not self.release.wait(10):
                    raise AssertionError("fixture worker was neither canceled nor released")
            return {"exit": 7 if self.scenario == "source_error" and kind == "source"
                    else 23 if self.scenario == "upload_error" and kind == "upload"
                    else 24 if self.scenario == "download_error" and kind == "download"
                    else 0}
        if kind == "eof":
            self.payload_bytes = message["count"]
            self.eof.set()
            return {}
        if kind == "sample":
            return {}
        if not self.ready.wait(10):
            raise AssertionError("all three real worker processes must have started")
        self.record_started.set()
        if self.scenario == "cancel":
            if not self.query_release.wait(10):
                raise AssertionError("cancellation was not issued")
        if self.scenario == "query_error":
            return {"error": True}
        self.record_count += 1
        # Provider observations are inputs; the shell decides progress/stall.
        completed = self.record_count >= 3 and self.scenario != "stall"
        count = min(self.record_count, 3) * 1024
        if completed:
            count = 4096
        if self.scenario == "stall":
            count = 1024
        state = "completed" if completed else "running"
        return {direction: {"status": state, "bytes": count, "elapsed_ms": 4000}
                for direction in ("upload", "download")}


class EndpointRequest(socketserver.StreamRequestHandler):
    def handle(self):
        message = json.loads(self.rfile.readline())
        reply = self.server.reply(message)
        try:
            self.wfile.write((json.dumps(reply) + "\n").encode())
        except BrokenPipeError:
            pass  # An intentionally canceled fixture has already closed its socket.


class NetworkSmokeTests(unittest.TestCase):
    def test_worker_results_eof_and_cancellation_are_owned_by_real_shell(self):
        # Start with the historically hidden producer result, so the unchanged
        # shell fails deterministically before the cancellation controls run.
        for scenario in ("source_error", "success", "upload_error", "download_error",
                         "query_error", "cancel", "spawn_cancel", "stall"):
            self.exercise_scenario(scenario)

    def exercise_scenario(self, scenario):
        with tempfile.TemporaryDirectory(prefix="smoke-contract-") as temporary:
            root = Path(temporary)
            commands = root / "bin"
            commands.mkdir()
            for name in ("curl", "upload-source", "sleep"):
                path = commands / name
                path.write_text(COMMAND)
                path.chmod(0o755)
            endpoint = Endpoint(root / "control", scenario)
            server = threading.Thread(target=endpoint.serve_forever, daemon=True)
            server.start()
            command = ["sh", str(SMOKE), "fixture.invalid", "4", "1", "SMOKE"]
            if scenario == "spawn_cancel":
                # DEBUG is a host-only fault-injection point: signal the real
                # shell after each launch but before its following assignment.
                # Only the first signal is sent. No production file is copied
                # or changed and no fake kill/wait implementation is involved.
                command = ["bash", "-c", r'''set -T
sent=0
trap 'case "$BASH_COMMAND" in
    "upload_pid=\$!"|"source_pid=\$!"|"download_pid=\$!")
        printf "%s\n" "$!" >>"$SMOKE_SPAWN_PIDS"
        if [ "$sent" = 0 ]; then sent=1; kill -TERM "$$"; fi ;;
esac' DEBUG
. "$1" fixture.invalid 4 1 SMOKE
''', "smoke-spawn-boundary", str(SMOKE)]
            process = subprocess.Popen(
                command,
                env=dict(os.environ, PATH=str(commands) + os.pathsep + os.environ["PATH"],
                         SMOKE_CONTROL=str(root / "control"),
                         SMOKE_SPAWN_PIDS=str(root / "spawn-pids"), TMPDIR=str(root)),
                stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True,
                start_new_session=True,
            )
            try:
                if scenario == "cancel":
                    self.assertTrue(
                        endpoint.record_started.wait(10),
                        "all worker PIDs owned before query",
                    )
                    process.terminate()
                    endpoint.query_release.set()
                output, _ = process.communicate(timeout=15)
                context = f"{scenario}: exit={process.returncode}\n{output}"
                if scenario == "success":
                    self.assertEqual(process.returncode, 0, context)
                    self.assertIn("SMOKE_PASSED", output, context)
                    self.assertNotIn("SMOKE_FAILED", output, context)
                else:
                    self.assertNotEqual(process.returncode, 0, context)
                    self.assertIn("SMOKE_FAILED", output, context)
                    self.assertNotIn("SMOKE_PASSED", output, context)
                    self.assertIn("worker results:", output, context)
                    if scenario == "source_error":
                        self.assertIn("source=7", output, context)
                        self.assertIn("source fixture terminal", output, context)
                        self.assertIn('"status":"completed"', output, context)
                    self.assertLess(
                        output.index("worker results:"), output.index("SMOKE_FAILED"), context
                    )
                    if scenario == "upload_error":
                        self.assertIn("upload=23", output, context)
                    if scenario == "download_error":
                        self.assertIn("download=24", output, context)
                    if scenario == "query_error":
                        self.assertIn("record fixture transport failure", output, context)
                    if scenario == "stall":
                        self.assertEqual(endpoint.record_count, 4, context)
                pids = set(endpoint.workers.values())
                if scenario == "spawn_cancel":
                    launched = (root / "spawn-pids").read_text().splitlines()
                    self.assertTrue(launched, "the launch/registration fault point was reached")
                    pids.update(map(int, launched))
                else:
                    self.assertEqual(len(endpoint.workers), 3, context)
                for pid in pids:
                    self.assertFalse(
                        Path(f"/proc/{pid}").exists(), f"unreaped pid {pid}: {context}"
                    )
                if scenario in ("success", "source_error"):
                    self.assertTrue(endpoint.eof.is_set(), context)
                    self.assertEqual(endpoint.payload_bytes, 4096, context)
                self.assertFalse(list(root.glob("tmp.*")), context)
            finally:
                # Only this test's new session: never leave a failed fixture
                # running, including when testing the unrepaired shell.
                try:
                    os.killpg(process.pid, signal.SIGKILL)
                except ProcessLookupError:
                    pass
                process.communicate(timeout=5)
                endpoint.release.set()
                endpoint.query_release.set()
                endpoint.shutdown()
                endpoint.server_close()
                server.join(timeout=5)


if __name__ == "__main__":
    unittest.main()
