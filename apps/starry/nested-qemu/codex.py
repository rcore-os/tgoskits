#!/usr/bin/env python3
"""Have the real CLI run the inner VM with a local, deterministic Responses endpoint."""
import http.server
import json
import os
from pathlib import Path
import re
import secrets
import subprocess
import sys
import tempfile
import threading

# Reuse the endpoint and SSE framing used by the existing CLI regression.
sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "codex-cli/tests"))
from run import Scenario, handler_for, message


class Boot(Scenario):
    def __init__(self, token, output):
        super().__init__(token, output)
        self.tail = None
        self.verified_id = None

    def command(self, cmd):
        return self.tool("exec_command", cmd=cmd, shell="/bin/sh", login=False, tty=False)

    def tool(self, name, **args):
        args["yield_time_ms"] = 30000
        return {"type": "function_call", "name": name, "call_id": f"boot-{self.step}",
                "arguments": json.dumps(args)}

    def next_item(self, request):
        if self.verified_id or self.step > 36:
            raise ValueError("unexpected extra model request")
        if not self.step:
            return self.command("sh /usr/libexec/nested-qemu/boot.sh > boot.log 2>&1")

        replies = [i.get("output") for i in request["input"]
                   if i.get("type") == "function_call_output"
                   and i.get("call_id") == f"boot-{self.step - 1}"]
        if len(replies) != 1 or not isinstance(replies[0], str):
            raise ValueError("missing or ambiguous command result")
        status, _, output = replies[0].replace("\r\n", "\n").partition("\nOutput:\n")
        if self.tail is not None:
            self.tail += output
        running = re.search(r"Process running with session ID (\d+)", status)
        if running:
            return self.tool("write_stdin", session_id=int(running[1]), chars="")
        if re.findall(r"^Process exited with code (.+)$", status, re.M) != ["0"]:
            raise ValueError(f"unexpected command status: {status[:300]}")
        if self.tail is None:
            # Read a bounded result only after the boot command has finished.
            self.tail = ""
            return self.command("tail -n 2 boot.log")
        boot_id = Path(os.environ["NESTED_ASSETS"], "boot-id").read_text()
        if self.tail.splitlines() != ["NESTED_QEMU_EXIT 0", f"NESTED_RETURNED boot={boot_id}"]:
            raise ValueError(f"unexpected boot result: {self.tail[-300:]}")
        self.verified_id = boot_id
        return message(f"BootVerified-{boot_id}")


def main():
    token = secrets.token_hex(16)
    prefix = "/" + token
    with tempfile.TemporaryDirectory() as scratch:
        scenario = Boot(token, Path(scratch))
        handler = handler_for({"boot": scenario}, prefix)
        with http.server.ThreadingHTTPServer(("127.0.0.1", 0), handler) as server:
            env = dict(os.environ, CODEX_TEST_TOKEN=token, CODEX_TEST_SUITE="noninteractive",
                       CODEX_TEST_API_BASE=f"http://10.0.2.2:{server.server_port}{prefix}")
            thread = threading.Thread(target=server.serve_forever, daemon=True)
            thread.start()
            try:
                subprocess.run(["cargo", "xtask", "starry", "app", "qemu",
                                "-t", "nested-qemu", "--arch", "x86_64"], env=env, check=True)
            finally:
                server.shutdown()
                thread.join()
                if scenario.error:
                    print(f"Boot request failed: {scenario.error}", file=sys.stderr)
        if not scenario.verified_id or scenario.error:
            raise SystemExit(f"No verified boot reply: {scenario.error}")
        # Wait for the serial console to close before writing host diagnostics.
        print(f"CODEX_RECEIVED_BOOT_RESULT {scenario.verified_id}")
        print(f"NESTED_CODEX_PASSED requests={scenario.step}")


if __name__ == "__main__":
    main()
