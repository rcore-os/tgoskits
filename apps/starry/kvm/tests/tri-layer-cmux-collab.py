#!/usr/bin/env python3
"""Three-tier cross-VM multi-agent collaboration test on StarryOS pure-Rust /dev/kvm.

Topology:
  - L0 (Linux Host): Runs durable `cmux-tui server` (--remote-ws on 127.0.0.1)
    with two split Ghostty VT panes:
      * Left pane  -> SSH into L1 StarryOS (outer KVM), running `claude` (Claude Code 2.1.331)
      * Right pane -> SSH into L2 StarryOS (inner pure-Rust /dev/kvm), running `codex` (Codex CLI 0.115.0)
  - L1 & L2 both bridge their local `CMUX_TUI_SOCKET` back to L0's `cmux-tui`
    daemon via `cmux-tui remote connect`, sharing one agent registry, notification
    ledger, and bidirectional terminal bus across three virtualization layers.
"""

from __future__ import annotations

import base64
import errno
import http.server
import json
import os
import pty
import re
import select
import shutil
import socket
import socketserver
import subprocess
import sys
import tempfile
import threading
import time
from pathlib import Path


WORKSPACE = Path(__file__).resolve().parents[4]
CMUX_ASSETS = WORKSPACE / "target/cmux-tui/assets/0.13.4-x86_64"
CMUX_BIN = CMUX_ASSETS / "cmux-tui"
CMUX_HOOK_BIN = CMUX_ASSETS / "cmux-tui-hook"
PTY_PROBE_BIN = CMUX_ASSETS / "pty-attach-probe"
ROOTFS_IMG = WORKSPACE / "target/axbuild/rootfs/rootfs-x86_64-kvm.img"
KERNEL_BIN = WORKSPACE / "target/x86_64-unknown-none/release/starryos.bin"
PREPARED_ESP = WORKSPACE / "target/x86_64-unknown-none/release/starryos.esp"


def pick_free_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


def find_ovmf() -> tuple[Path, Path]:
    candidates = [
        (Path("/tmp/ostool/ovmf/x64/code.fd"), WORKSPACE / "target/x86_64-unknown-none/release/starryos.vars.fd"),
        (Path("/usr/share/OVMF/OVMF_CODE_4M.fd"), Path("/usr/share/OVMF/OVMF_VARS_4M.fd")),
        (Path("/usr/share/OVMF/OVMF_CODE.fd"), Path("/usr/share/OVMF/OVMF_VARS.fd")),
    ]
    for code, vars_fd in candidates:
        if code.is_file() and vars_fd.is_file():
            return code, vars_fd
    raise FileNotFoundError("Could not locate OVMF code.fd / vars.fd on host")


class ThreadingTcpServer(socketserver.ThreadingMixIn, http.server.HTTPServer):
    daemon_threads = True
    allow_reuse_address = True


def start_raw_connect_proxy(port: int) -> socket.socket:
    """Raw HTTP/1.1 CONNECT tunnel on 127.0.0.1 without BufferedReader swallowing TLS bytes."""
    srv = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    srv.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    srv.bind(("127.0.0.1", port))
    srv.listen(64)

    def handle_client(cli: socket.socket) -> None:
        upstream: socket.socket | None = None
        try:
            cli.settimeout(15.0)
            hdr = b""
            while b"\r\n\r\n" not in hdr and len(hdr) < 16384:
                chunk = cli.recv(4096)
                if not chunk:
                    return
                hdr += chunk
            head, _, leftover = hdr.partition(b"\r\n\r\n")
            first_line = head.splitlines()[0].decode("latin1", errors="replace")
            parts = first_line.split()
            if len(parts) < 2 or parts[0].upper() != "CONNECT":
                cli.sendall(b"HTTP/1.1 405 Method Not Allowed\r\n\r\n")
                return
            host, _, port_s = parts[1].partition(":")
            upstream = socket.create_connection((host, int(port_s or "443")), timeout=20.0)
            cli.sendall(b"HTTP/1.1 200 Connection Established\r\n\r\n")
            if leftover:
                upstream.sendall(leftover)
            cli.settimeout(None)
            upstream.settimeout(None)
            conns = [cli, upstream]
            while True:
                rlist, _, _ = select.select(conns, [], [], 90.0)
                if not rlist:
                    break
                for src in rlist:
                    dst = upstream if src is cli else cli
                    data = src.recv(32768)
                    if not data:
                        return
                    dst.sendall(data)
        except OSError:
            pass
        finally:
            try:
                cli.close()
            except OSError:
                pass
            if upstream is not None:
                try:
                    upstream.close()
                except OSError:
                    pass

    def accept_loop() -> None:
        while True:
            try:
                cli, _ = srv.accept()
            except OSError:
                break
            threading.Thread(target=handle_client, args=(cli,), daemon=True).start()

    threading.Thread(target=accept_loop, daemon=True).start()
    return srv


def extract_prompt_text(messages: list[dict]) -> str:
    parts: list[str] = []
    for msg in messages:
        role = msg.get("role", "user")
        content = msg.get("content", "")
        if isinstance(content, str):
            parts.append(f"[{role}] {content}")
        elif isinstance(content, list):
            texts = [
                blk.get("text", "")
                for blk in content
                if isinstance(blk, dict) and blk.get("type") == "text"
            ]
            if texts:
                parts.append(f"[{role}] " + "\n".join(texts))
    return "\n".join(parts)


def run_host_codex_completion(prompt: str) -> str:
    codex_host = shutil.which("codex") or str(Path.home() / ".local/bin/codex")
    if not Path(codex_host).is_file():
        raise FileNotFoundError(f"Host codex binary not found at {codex_host}")
    res = subprocess.run(
        [
            codex_host,
            "exec",
            "-s",
            "read-only",
            "-c",
            'model_reasoning_effort="low"',
            "--skip-git-repo-check",
            (
                "Respond concisely in plain text only without running shell commands:\n"
                + prompt
            ),
        ],
        capture_output=True,
        text=True,
        timeout=90,
    )
    if res.returncode != 0 or not res.stdout.strip():
        raise RuntimeError(f"Live host LLM bridge call failed (rc={res.returncode}): {res.stderr[-400:]}")
    lines = [ln.strip() for ln in res.stdout.strip().splitlines() if ln.strip()]
    return lines[-1]


class AnthropicBridgeHandler(http.server.BaseHTTPRequestHandler):
    """Loopback Anthropic /v1/messages bridge on L0 so L1 `claude -p` runs live."""

    def log_message(self, fmt: str, *args: object) -> None:
        pass

    def do_POST(self) -> None:
        clean_path = self.path.split("?", 1)[0]
        length = int(self.headers.get("Content-Length", "0"))
        raw = self.rfile.read(length) if length > 0 else b"{}"
        if not clean_path.endswith("/v1/messages"):
            body = b"{}"
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)
            return

        req = json.loads(raw.decode("utf-8", errors="replace"))
        model = req.get("model", "claude-sonnet-4-6")
        max_tokens = int(req.get("max_tokens", 256))
        prompt_text = extract_prompt_text(req.get("messages", []))

        if max_tokens <= 4 or "is_new_topic" in prompt_text.lower():
            reply_text = '{"isNewTopic": false, "title": null}'
        else:
            reply_text = run_host_codex_completion(prompt_text)

        if req.get("stream", False):
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            self.send_header("Cache-Control", "no-cache")
            self.end_headers()
            events = [
                (
                    "message_start",
                    {
                        "type": "message_start",
                        "message": {
                            "id": "msg_01TriLayerBridge",
                            "type": "message",
                            "role": "assistant",
                            "model": model,
                            "content": [],
                            "stop_reason": None,
                            "stop_sequence": None,
                            "usage": {"input_tokens": 48, "output_tokens": 1},
                        },
                    },
                ),
                (
                    "content_block_start",
                    {
                        "type": "content_block_start",
                        "index": 0,
                        "content_block": {"type": "text", "text": ""},
                    },
                ),
                (
                    "content_block_delta",
                    {
                        "type": "content_block_delta",
                        "index": 0,
                        "delta": {"type": "text_delta", "text": reply_text},
                    },
                ),
                ("content_block_stop", {"type": "content_block_stop", "index": 0}),
                (
                    "message_delta",
                    {
                        "type": "message_delta",
                        "delta": {"stop_reason": "end_turn", "stop_sequence": None},
                        "usage": {"output_tokens": max(8, len(reply_text.split()))},
                    },
                ),
                ("message_stop", {"type": "message_stop"}),
            ]
            for ev_name, payload in events:
                chunk = f"event: {ev_name}\ndata: {json.dumps(payload)}\n\n".encode("utf-8")
                self.wfile.write(chunk)
            self.wfile.flush()
        else:
            resp = json.dumps(
                {
                    "id": "msg_01TriLayerBridge",
                    "type": "message",
                    "role": "assistant",
                    "model": model,
                    "content": [{"type": "text", "text": reply_text}],
                    "stop_reason": "end_turn",
                    "stop_sequence": None,
                    "usage": {"input_tokens": 48, "output_tokens": 32},
                }
            ).encode("utf-8")
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(resp)))
            self.end_headers()
            self.wfile.write(resp)


def cmux_cmd(env: dict[str, str], *args: str, check: bool = True) -> subprocess.CompletedProcess[str]:
    for attempt in range(12):
        res = subprocess.run(
            [str(CMUX_BIN), *args],
            env=env,
            capture_output=True,
            text=True,
        )
        if res.returncode == 0:
            return res
        if "Resource temporarily unavailable" in res.stderr or "(os error 11)" in res.stderr:
            time.sleep(0.1)
            continue
        if check:
            raise RuntimeError(f"cmux-tui {' '.join(args)} failed (rc={res.returncode}): {res.stderr}")
        return res
    if check:
        raise RuntimeError(f"cmux-tui {' '.join(args)} exhausted EAGAIN retries")
    return res


def cmux_send_line(env: dict[str, str], session: str, term_id: str, line: str) -> None:
    b64 = base64.b64encode((line + "\r").encode("utf-8")).decode("ascii")
    cmux_cmd(env, "--quiet", "--session", session, "terminal", term_id, "write", "--bytes-base64", b64)


def cmux_wait_screen(
    env: dict[str, str],
    session: str,
    term_id: str,
    pattern: str,
    timeout_ms: int = 120000,
) -> str:
    res = cmux_cmd(
        env,
        "--session",
        session,
        "--json",
        "terminal",
        term_id,
        "screen",
        "wait",
        "--pattern",
        pattern,
        "--timeout-ms",
        str(timeout_ms),
        check=False,
    )
    scr = cmux_cmd(env, "--session", session, "--json", "terminal", term_id, "screen", "read").stdout
    if res.returncode != 0 or '"matched":true' not in res.stdout.replace(" ", ""):
        raise RuntimeError(
            f"Timeout waiting for pattern {pattern!r} on {term_id}.\nwait={res.stdout}\nstderr={res.stderr}\nscreen={scr}"
        )
    return scr


def ssh_run(
    key_path: Path,
    port: int,
    remote_cmd: str,
    stdin_bytes: bytes | None = None,
    timeout: int = 60,
) -> subprocess.CompletedProcess[bytes]:
    return subprocess.run(
        [
            "ssh",
            "-i",
            str(key_path),
            "-p",
            str(port),
            "-o",
            "BatchMode=yes",
            "-o",
            "StrictHostKeyChecking=no",
            "-o",
            "UserKnownHostsFile=/dev/null",
            "-o",
            "ConnectTimeout=5",
            "root@127.0.0.1",
            remote_cmd,
        ],
        input=stdin_bytes,
        capture_output=True,
        timeout=timeout,
    )


def wait_ssh_ready(key_path: Path, port: int, label: str, timeout_s: float = 150.0) -> str:
    deadline = time.monotonic() + timeout_s
    last_err = ""
    while time.monotonic() < deadline:
        try:
            res = ssh_run(key_path, port, "uname -a", timeout=10)
            if res.returncode == 0:
                return res.stdout.decode("utf-8", errors="replace").strip()
            last_err = res.stderr.decode("utf-8", errors="replace").strip()
        except Exception as exc:
            last_err = str(exc)
        time.sleep(1.0)
    raise RuntimeError(f"{label} SSH on 127.0.0.1:{port} did not become ready: {last_err}")


L1_RELAY_SCRIPT = """#!/usr/bin/env python3
import select, socket, sys, threading

MAPPINGS = [
    (2224, "127.0.0.1", 2223),
    (17789, "10.0.2.2", int(sys.argv[1])),
    (18080, "10.0.2.2", int(sys.argv[2])),
]

def pipe_pair(a, b):
    conns = [a, b]
    try:
        while True:
            r, _, _ = select.select(conns, [], [], 120.0)
            if not r:
                break
            for s in r:
                d = b if s is a else a
                buf = s.recv(32768)
                if not buf:
                    return
                d.sendall(buf)
    except OSError:
        pass
    finally:
        try: a.close()
        except OSError: pass
        try: b.close()
        except OSError: pass

def serve_one(listen_port, dst_host, dst_port):
    srv = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    srv.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    srv.bind(("0.0.0.0", listen_port))
    srv.listen(32)
    while True:
        cli, _ = srv.accept()
        try:
            up = socket.create_connection((dst_host, dst_port), timeout=10.0)
        except OSError:
            cli.close()
            continue
        threading.Thread(target=pipe_pair, args=(cli, up), daemon=True).start()

for lp, dh, dp in MAPPINGS:
    threading.Thread(target=serve_one, args=(lp, dh, dp), daemon=True).start()

threading.Event().wait()
"""


L2_CODEX_WORKER_SH = r"""#!/bin/sh
set -eu
export PATH="/tmp/tri-l2-bin:/usr/local/bin:/usr/sbin:/usr/bin:/bin:/sbin"
[ -f /etc/profile.d/cmux-node.sh ] && . /etc/profile.d/cmux-node.sh

TERM_ID="$1"
WORK="/tmp/tri-l2-codex"
rm -rf "$WORK"
mkdir -p -m 0700 "$WORK" /root/.local/state/cmux-l2

echo "=== [L2 Double-Layer KVM Guest] Environment ==="
uname -a
df -m / | tail -n 1
codex --version

cmux-tui remote connect "ws://10.0.2.2:17789/v1/link" \
    --carrier \
    --headless \
    --local-socket "$WORK/l0-cmux.sock" \
    --state-dir /root/.local/state/cmux-l2 \
    >"$WORK/remote.log" 2>&1 &
REM_PID=$!

i=0
while [ "$i" -lt 150 ]; do
    if [ -S "$WORK/l0-cmux.sock" ] && cmux-tui --socket "$WORK/l0-cmux.sock" --json terminal list >/dev/null 2>&1; then
        break
    fi
    i=$((i + 1))
    usleep 100000 2>/dev/null || sleep 1
done
test -S "$WORK/l0-cmux.sock"

export CMUX_TUI_SOCKET="$WORK/l0-cmux.sock"
export CMUX_TUI_TERMINAL_ID="$TERM_ID"
cmux-tui --json agent hook install codex >/dev/null
export CMUX_TUI_HOOK="/root/.local/share/cmux-tui/bin/cmux-tui-hook"

printf '{"session_id":"l2-codex-nested-01"}' | "$CMUX_TUI_HOOK" codex SessionStart >/dev/null
echo "L2_CODEX_READY_FOR_TASK"

while IFS=' ' read -r tag task_id reply_term spec_b64; do
    tag="$(printf '%s' "$tag" | tr -d '\r')"
    if [ "$tag" = "TASK_REQ" ]; then
        task_id="$(printf '%s' "$task_id" | tr -d '\r')"
        reply_term="$(printf '%s' "$reply_term" | tr -d '\r')"
        spec_b64="$(printf '%s' "$spec_b64" | tr -d '\r')"
        break
    fi
done

printf '{"session_id":"l2-codex-nested-01","prompt":"write Node.js sum 1 to 100"}' | "$CMUX_TUI_HOOK" codex UserPromptSubmit >/dev/null

mkdir -p "$WORK/proj"
cd "$WORK/proj"
printf '%s' "$spec_b64" | base64 -d > "$WORK/proj/SPEC.txt"
SPEC_INLINE="$(tr '\n' ' ' < "$WORK/proj/SPEC.txt")"

test -f /root/.codex/auth.json
SSL_CERT_FILE="/etc/ssl/certs/ca-certificates.crt" \
HTTPS_PROXY="http://10.0.2.2:18080" https_proxy="http://10.0.2.2:18080" \
HTTP_PROXY="http://10.0.2.2:18080" http_proxy="http://10.0.2.2:18080" \
    codex exec -s read-only -c 'model_reasoning_effort="low"' \
    --skip-git-repo-check -o "$WORK/proj/codex_raw.js" \
    "Output ONLY raw Node.js JavaScript code (no markdown code fences, no backticks, no explanation) without running shell commands. Task from L1 Claude: ${SPEC_INLINE}" \
    >"$WORK/codex-exec.log" 2>&1

test -s "$WORK/proj/codex_raw.js"
node --jitless --single-threaded -e '
  const fs = require("fs");
  let s = fs.readFileSync(process.argv[1], "utf8");
  const m = s.match(/```(?:javascript|js)?\s*([\s\S]*?)```/i);
  if (m) s = m[1];
  fs.writeFileSync(process.argv[2], s.trim() + "\n");
' "$WORK/proj/codex_raw.js" "$WORK/proj/sum100.js"

echo "=== [L2 Codex Generated sum100.js] ==="
cat "$WORK/proj/sum100.js"

L2_SUM_OUT="$(node --jitless --single-threaded "$WORK/proj/sum100.js" | tr -d '\r\n ')"
echo "L2_NODE_SUM100_OUTPUT=$L2_SUM_OUT"
test "$L2_SUM_OUT" = "5050"
echo "L2_CODEX_EXEC_MODE=live-codex-exec"

SHA="$(sha256sum "$WORK/proj/sum100.js" | awk '{print $1}')"
CODE_B64="$(base64 < "$WORK/proj/sum100.js" | tr -d '\n\r ')"

cmux-tui --quiet --socket "$CMUX_TUI_SOCKET" notification create \
    --title "l2-codex-done" \
    --body "task=${task_id};mode=live-codex-exec;result=${L2_SUM_OUT};sha=${SHA}"

# Stream base64 lines in <=180-char chunks so PTY canonical line buffers never truncate.
for chunk in $(printf '%s' "$CODE_B64" | fold -w 180); do
    CB64="$(printf 'TASK_CHUNK %s\r' "$chunk" | base64 | tr -d '\n\r ')"
    cmux-tui --quiet --socket "$CMUX_TUI_SOCKET" terminal "$reply_term" write --bytes-base64 "$CB64"
done
END_B64="$(printf 'TASK_REPLY_END %s %s\r' "$task_id" "$SHA" | base64 | tr -d '\n\r ')"
cmux-tui --quiet --socket "$CMUX_TUI_SOCKET" terminal "$reply_term" write --bytes-base64 "$END_B64"

printf '{"session_id":"l2-codex-nested-01"}' | "$CMUX_TUI_HOOK" codex Stop >/dev/null
SHORT_SHA="$(printf '%.16s' "$SHA")"
echo "L2_CODEX_WORKER_DONE:${SHORT_SHA}"
"""


L1_CLAUDE_DRIVER_SH = r"""#!/bin/sh
set -eu
export PATH="/usr/local/bin:/usr/sbin:/usr/bin:/bin:/sbin"
[ -f /etc/profile.d/cmux-node.sh ] && . /etc/profile.d/cmux-node.sh

TERM_ID="$1"
L0_WS_PORT="$2"
L0_ANTHROPIC_PORT="$3"
WORK="/tmp/tri-l1-claude"
rm -rf "$WORK"
mkdir -p -m 0700 "$WORK" /root/.local/state/cmux-l1

echo "=== [L1 Outer KVM Guest] Environment ==="
uname -a
ls -l /dev/kvm
claude --version

cmux-tui remote connect "ws://10.0.2.2:${L0_WS_PORT}/v1/link" \
    --carrier \
    --headless \
    --local-socket "$WORK/l0-cmux.sock" \
    --state-dir /root/.local/state/cmux-l1 \
    >"$WORK/remote.log" 2>&1 &
REM_PID=$!

i=0
while [ "$i" -lt 150 ]; do
    if [ -S "$WORK/l0-cmux.sock" ] && cmux-tui --socket "$WORK/l0-cmux.sock" --json terminal list >/dev/null 2>&1; then
        break
    fi
    i=$((i + 1))
    usleep 100000 2>/dev/null || sleep 1
done
test -S "$WORK/l0-cmux.sock"

export CMUX_TUI_SOCKET="$WORK/l0-cmux.sock"
export CMUX_TUI_TERMINAL_ID="$TERM_ID"
cmux-tui --json agent hook install claude >/dev/null
export CMUX_TUI_HOOK="/root/.local/share/cmux-tui/bin/cmux-tui-hook"
export ANTHROPIC_BASE_URL="http://10.0.2.2:${L0_ANTHROPIC_PORT}"
export ANTHROPIC_API_KEY="sk-ant-api03-trilayer-local-bridge-00000000"
export DISABLE_AUTOUPDATER=1
export CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC=1
export DISABLE_TELEMETRY=1

printf '{"session_id":"l1-claude-outer-01"}' | "$CMUX_TUI_HOOK" claude SessionStart >/dev/null

# Discover L2 Codex terminal ID from L0 Host's shared cmux-tui agent registry.
PEER_TERM=""
tries=0
while [ "$tries" -lt 150 ]; do
    agents_json="$(cmux-tui --socket "$CMUX_TUI_SOCKET" --json agent list)"
    for t in $(printf '%s\n' "$agents_json" | grep -o 'term_[0-9a-f]\{32\}'); do
        if [ "$t" != "$CMUX_TUI_TERMINAL_ID" ]; then
            PEER_TERM="$t"
            break
        fi
    done
    [ -n "$PEER_TERM" ] && break
    tries=$((tries + 1))
    usleep 100000 2>/dev/null || sleep 1
done
test -n "$PEER_TERM"
echo "L1_DISCOVERED_L2_PEER=$PEER_TERM"

SPEC_NOTE="$(claude -p --output-format text "Write one concise English sentence asking a peer agent to write a standalone Node.js script that sums the integers from 1 to 100 using a loop and prints only the final integer sum via console.log." | tr '\n' ' ' | cut -c1-220)"
test -n "$SPEC_NOTE"
echo "L1_CLAUDE_SPEC=$SPEC_NOTE"

SPEC_B64="$(printf '%s\n' "$SPEC_NOTE" | base64 | tr -d '\n\r ')"
TASK_ID="sum-1-to-100"
REQ_B64="$(printf 'TASK_REQ %s %s %s\r' "$TASK_ID" "$CMUX_TUI_TERMINAL_ID" "$SPEC_B64" | base64 | tr -d '\n\r ')"
cmux-tui --quiet --socket "$CMUX_TUI_SOCKET" terminal "$PEER_TERM" write --bytes-base64 "$REQ_B64"

: > "$WORK/reply.b64"
while IFS=' ' read -r rtag rarg1 rarg2; do
    rtag="$(printf '%s' "$rtag" | tr -d '\r')"
    if [ "$rtag" = "TASK_CHUNK" ]; then
        printf '%s' "$rarg1" | tr -d '\r\n ' >> "$WORK/reply.b64"
    elif [ "$rtag" = "TASK_REPLY_END" ]; then
        rtask="$(printf '%s' "$rarg1" | tr -d '\r')"
        rsha="$(printf '%s' "$rarg2" | tr -d '\r')"
        break
    fi
done
test "$rtask" = "$TASK_ID"

mkdir -p "$WORK/verify"
base64 -d < "$WORK/reply.b64" > "$WORK/verify/sum100.js"
LOCAL_SHA="$(sha256sum "$WORK/verify/sum100.js" | awk '{print $1}')"
test "$LOCAL_SHA" = "$rsha"

echo "=== [L1 Received sum100.js from L2 Codex] ==="
cat "$WORK/verify/sum100.js"

L1_SUM_OUT="$(node --jitless --single-threaded "$WORK/verify/sum100.js" | tr -d '\r\n ')"
echo "L1_NODE_SUM100_VERIFY=$L1_SUM_OUT"
test "$L1_SUM_OUT" = "5050"

CODE_SNIPPET="$(tr '\n' ' ' < "$WORK/verify/sum100.js" | cut -c1-360)"
AUDIT_NOTE="$(claude -p --output-format text "Review this Node.js 1-to-100 summation script in one short line starting with AUDIT_PASS: ${CODE_SNIPPET}" | tr '\n' ' ' | cut -c1-180)"
test -n "$AUDIT_NOTE"
echo "L1_CLAUDE_AUDIT=$AUDIT_NOTE"

notifs="$(cmux-tui --socket "$CMUX_TUI_SOCKET" --json notification list)"
printf '%s\n' "$notifs" | grep -q '"title":"l2-codex-done"'
printf '%s\n' "$notifs" | grep -q 'mode=live-codex-exec'
printf '%s\n' "$notifs" | grep -q "sha=${LOCAL_SHA}"

cmux-tui --quiet --socket "$CMUX_TUI_SOCKET" notification create \
    --title "l1-claude-accepted" \
    --body "task=${TASK_ID};mode=live-claude-and-codex;result=${L1_SUM_OUT};sha=${LOCAL_SHA};status=verified"

printf '{"session_id":"l1-claude-outer-01"}' | "$CMUX_TUI_HOOK" claude Stop >/dev/null
SHORT_SHA="$(printf '%.16s' "$LOCAL_SHA")"
echo "TRI_LAYER_L1_CLAUDE_OK:${SHORT_SHA}"
"""


def main() -> int:
    t_start = time.monotonic()
    if not os.access("/dev/kvm", os.R_OK | os.W_OK):
        raise PermissionError(
            "/dev/kvm is not readable/writable by current process groups; "
            "run 'sudo chmod 0666 /dev/kvm' (or 'sudo setfacl -m u:$USER:rw /dev/kvm') or start from a login shell with the 'kvm' group active."
        )
    for required in (CMUX_BIN, CMUX_HOOK_BIN, PTY_PROBE_BIN, ROOTFS_IMG, KERNEL_BIN):
        if not required.is_file():
            raise FileNotFoundError(f"Missing required artifact: {required}")

    ovmf_code, ovmf_vars_src = find_ovmf()
    l0_ws_port = pick_free_port()
    l1_ssh_port = pick_free_port()
    l2_ssh_port = pick_free_port()
    l0_proxy_port = pick_free_port()
    l0_anthropic_port = pick_free_port()

    work = Path(tempfile.mkdtemp(prefix="starry-trilayer-cmux-"))
    os.chmod(work, 0o700)
    slug = re.sub(r"[^a-z0-9]", "", work.name.split("-")[-1].lower()) or "run"
    session = f"trilayer-{slug}"

    proxy_sock = start_raw_connect_proxy(l0_proxy_port)
    anth_srv = ThreadingTcpServer(("127.0.0.1", l0_anthropic_port), AnthropicBridgeHandler)
    threading.Thread(target=anth_srv.serve_forever, daemon=True).start()

    cmux_srv_proc: subprocess.Popen[bytes] | None = None
    qemu_proc: subprocess.Popen[bytes] | None = None
    qemu_master_fd: int | None = None

    cmux_home = work / "l0-home"
    sstate = work / "sstate"
    rstate = work / "rstate"
    for d in (cmux_home, cmux_home / ".local/state", sstate, rstate):
        d.mkdir(parents=True, exist_ok=True)
        os.chmod(d, 0o700)

    cmux_env = os.environ.copy()
    cmux_env.update(
        {
            "HOME": str(cmux_home),
            "TMPDIR": str(work),
            "XDG_STATE_HOME": str(cmux_home / ".local/state"),
            "XDG_DATA_HOME": str(cmux_home / ".local/share"),
            "XDG_CONFIG_HOME": str(cmux_home / ".config"),
            "TERM": "xterm-256color",
        }
    )

    try:
        print(f"[1/6] Starting L0 Host cmux-tui server (session={session}, ws=127.0.0.1:{l0_ws_port})...")
        cmux_log = (work / "l0-cmux-server.log").open("wb")
        cmux_srv_proc = subprocess.Popen(
            [
                str(CMUX_BIN),
                "server",
                "start",
                "--session",
                session,
                "--state",
                str(sstate),
                "--remote",
                "--remote-ws",
                f"127.0.0.1:{l0_ws_port}",
                "--remote-ws-trusted-carrier",
                "--remote-state-dir",
                str(rstate),
            ],
            env=cmux_env,
            stdout=cmux_log,
            stderr=subprocess.STDOUT,
        )

        ready = False
        for _ in range(150):
            st = cmux_cmd(cmux_env, "--session", session, "--json", "server", "status", check=False)
            if st.returncode == 0 and '"status":"running"' in st.stdout.replace(" ", ""):
                wl = cmux_cmd(cmux_env, "--session", session, "--json", "workspace", "list", check=False)
                if wl.returncode == 0:
                    ready = True
                    break
            time.sleep(0.1)
        if not ready:
            raise RuntimeError("L0 Host cmux-tui server failed to start")

        ws_out = cmux_cmd(
            cmux_env,
            "--session",
            session,
            "--json",
            "workspace",
            "create",
            "--name",
            "tri-layer-agents",
            "--correlation-key",
            f"ws-{session}",
        ).stdout
        pane_l1 = re.search(r"pane_[0-9a-f]{32}", ws_out).group(0)
        term_l1 = re.search(r"term_[0-9a-f]{32}", ws_out).group(0)

        sp_out = cmux_cmd(
            cmux_env,
            "--session",
            session,
            "--json",
            "pane",
            pane_l1,
            "split",
            "--right",
            "--correlation-key",
            f"split-{session}",
        ).stdout
        pane_l2 = re.search(r"pane_[0-9a-f]{32}", sp_out).group(0)
        term_l2 = re.search(r"term_[0-9a-f]{32}", sp_out).group(0)

        cmux_wait_screen(cmux_env, session, term_l1, r"[#$%>]", timeout_ms=20000)
        cmux_wait_screen(cmux_env, session, term_l2, r"[#$%>]", timeout_ms=20000)
        print(f"      L0 split topology ready: Left(L1 Claude)=({pane_l1},{term_l1}) Right(L2 Codex)=({pane_l2},{term_l2})")

        print(f"[2/6] Booting L1 Outer KVM StarryOS (ssh=127.0.0.1:{l1_ssh_port}, l2_ssh_fwd=127.0.0.1:{l2_ssh_port})...")
        key_path = work / "tri_ed25519"
        subprocess.run(
            ["ssh-keygen", "-q", "-t", "ed25519", "-N", "", "-f", str(key_path)],
            check=True,
        )
        pub_key = (work / "tri_ed25519.pub").read_text(encoding="utf-8").strip()

        shutil.copytree(PREPARED_ESP, work / "esp")
        shutil.copy2(KERNEL_BIN, work / "esp/EFI/BOOT/BOOTX64.EFI")
        vars_copy = work / "l1-vars.fd"
        shutil.copy2(ovmf_vars_src, vars_copy)

        qemu_master_fd, slave_fd = pty.openpty()
        qemu_cmd = [
            "qemu-system-x86_64",
            "-machine",
            "q35",
            "-enable-kvm",
            "-cpu",
            "host",
            "-smp",
            "4",
            "-m",
            "16G",
            "-nographic",
            "-no-reboot",
            "-device",
            "nvme,drive=disk0,serial=tgoskits,max_ioqpairs=64,msix_qsize=65",
            "-drive",
            f"id=disk0,if=none,format=raw,file={ROOTFS_IMG},snapshot=on",
            "-device",
            "virtio-net-pci,netdev=net0",
            "-netdev",
            f"user,id=net0,hostfwd=tcp:127.0.0.1:{l1_ssh_port}-:22,hostfwd=tcp:127.0.0.1:{l2_ssh_port}-:2224",
            "-drive",
            f"if=pflash,format=raw,unit=0,readonly=on,file={ovmf_code}",
            "-drive",
            f"if=pflash,format=raw,unit=1,file={vars_copy}",
            "-drive",
            f"format=raw,file=fat:rw:{work / 'esp'}",
        ]
        qemu_proc = subprocess.Popen(
            qemu_cmd,
            stdin=slave_fd,
            stdout=slave_fd,
            stderr=slave_fd,
            close_fds=True,
        )
        os.close(slave_fd)

        serial_log = (work / "l1-serial.log").open("wb")
        serial_buf = b""
        l1_prompt_seen = False
        deadline = time.monotonic() + 120.0
        while time.monotonic() < deadline:
            r, _, _ = select.select([qemu_master_fd], [], [], 0.5)
            if qemu_master_fd in r:
                try:
                    chunk = os.read(qemu_master_fd, 16384)
                except OSError as exc:
                    if exc.errno == errno.EIO:
                        break
                    raise
                if not chunk:
                    break
                serial_log.write(chunk)
                serial_log.flush()
                serial_buf = (serial_buf + chunk)[-8192:]
                if b"root@starry:" in serial_buf:
                    l1_prompt_seen = True
                    break
        if not l1_prompt_seen:
            diag = serial_buf.decode("utf-8", errors="replace")
            raise RuntimeError(f"L1 StarryOS did not reach root@starry: prompt. Output:\n{diag}")

        pub_b64 = base64.b64encode((pub_key + "\n").encode("utf-8")).decode("ascii")
        boot_ssh_cmd = (
            "mkdir -p /root/.ssh /etc/dropbear && chmod 700 /root /root/.ssh && "
            f"printf '%s' '{pub_b64}' | base64 -d > /root/.ssh/authorized_keys && "
            "chmod 600 /root/.ssh/authorized_keys && "
            "(pkill dropbear 2>/dev/null || true) && dropbear -R -p 22 && echo L1_DROPBEAR_UP\r"
        )
        os.write(qemu_master_fd, boot_ssh_cmd.encode("utf-8"))

        def drain_serial() -> None:
            while qemu_proc and qemu_proc.poll() is None and qemu_master_fd is not None:
                try:
                    r, _, _ = select.select([qemu_master_fd], [], [], 0.5)
                    if r:
                        data = os.read(qemu_master_fd, 16384)
                        if not data:
                            break
                        serial_log.write(data)
                        serial_log.flush()
                except OSError:
                    break

        threading.Thread(target=drain_serial, daemon=True).start()

        l1_uname = wait_ssh_ready(key_path, l1_ssh_port, "L1 StarryOS", timeout_s=45.0)
        print(f"      L1 SSH ready: {l1_uname}")

        # Stage ephemeral Codex credentials into L1 RAM overlay (snapshot=on) if present on host,
        # so `run-inner-starry --kvm --with-agents` forwards them into L2 RAM automatically.
        host_codex_dir = Path.home() / ".codex"
        if (host_codex_dir / "auth.json").is_file():
            ssh_run(key_path, l1_ssh_port, "mkdir -p -m 0700 /root/.codex")
            for fname in ("auth.json", "config.toml"):
                fpath = host_codex_dir / fname
                if fpath.is_file():
                    ssh_run(
                        key_path,
                        l1_ssh_port,
                        f"umask 077 && cat > /root/.codex/{fname}",
                        stdin_bytes=fpath.read_bytes(),
                    )

        # Install L1 TCP relay + scripts and boot L2 Double-Layer KVM StarryOS inside L1.
        ssh_run(
            key_path,
            l1_ssh_port,
            "cat > /tmp/l1_relay.py && chmod 0755 /tmp/l1_relay.py",
            stdin_bytes=L1_RELAY_SCRIPT.encode("utf-8"),
        )
        ssh_run(
            key_path,
            l1_ssh_port,
            "cat > /tmp/l1_claude_driver.sh && chmod 0755 /tmp/l1_claude_driver.sh",
            stdin_bytes=L1_CLAUDE_DRIVER_SH.encode("utf-8"),
        )

        print("[3/6] Launching L2 Double-Layer KVM StarryOS inside L1 via /dev/kvm...")
        l2_launcher = f"""python3 -c '
import os, pty, select, subprocess
m, s = pty.openpty()
p = subprocess.Popen(
    ["/usr/local/bin/run-inner-starry", "--kvm", "--with-agents", "--smp", "2", "--mem", "4G"],
    stdin=s, stdout=s, stderr=s, close_fds=True,
)
os.close(s)
injected = False
buf = b""
with open("/tmp/l2-console.log", "wb") as f:
    while p.poll() is None:
        r, _, _ = select.select([m], [], [], 1.0)
        if r:
            try:
                d = os.read(m, 16384)
            except OSError:
                break
            if not d:
                break
            f.write(d)
            f.flush()
            if not injected:
                buf = (buf + d)[-8192:]
                if b"node / claude / codex / cmux-tui ready" in buf:
                    injected = True
                    cmd = (
                        "mkdir -p /root/.ssh && chmod 700 /root /root/.ssh && "
                        "printf \\"%s\\" \\"{pub_b64}\\" | base64 -d > /root/.ssh/authorized_keys && "
                        "chmod 600 /root/.ssh/authorized_keys && echo L2_AUTHKEY_INSTALLED\\r"
                    )
                    os.write(m, cmd.encode("utf-8"))
' >/tmp/l2-bg.out 2>&1 &
python3 /tmp/l1_relay.py {l0_ws_port} {l0_proxy_port} >/tmp/l1-relay.log 2>&1 &
"""
        ssh_run(key_path, l1_ssh_port, l2_launcher)

        l2_banner_ok = False
        t_l2 = time.monotonic()
        for _ in range(150):
            chk = ssh_run(
                key_path,
                l1_ssh_port,
                "grep -q 'L2_AUTHKEY_INSTALLED' /tmp/l2-console.log 2>/dev/null",
            )
            if chk.returncode == 0:
                l2_banner_ok = True
                break
            time.sleep(1.0)
        if not l2_banner_ok:
            log_tail = ssh_run(key_path, l1_ssh_port, "tail -n 40 /tmp/l2-console.log 2>/dev/null || true").stdout.decode(
                "utf-8", errors="replace"
            )
            raise RuntimeError(f"L2 StarryOS did not reach ready state inside L1:\n{log_tail}")

        l2_uname = wait_ssh_ready(key_path, l2_ssh_port, "L2 Nested StarryOS", timeout_s=30.0)
        print(f"      L2 Nested KVM SSH ready in {time.monotonic() - t_l2:.1f}s: {l2_uname}")

        # If host has a newer static-musl `codex` binary matching its live ChatGPT model catalog
        # (e.g. codex-cli 0.179.0 for gpt-6.3-astra), stage it and models_cache.json into L2 RAM.
        host_codex_bin = shutil.which("codex") or str(Path.home() / ".local/bin/codex")
        host_codex_real = Path(host_codex_bin).resolve() if Path(host_codex_bin).exists() else None
        if host_codex_real and host_codex_real.is_file() and "musl" in str(host_codex_real):
            ssh_run(
                key_path,
                l2_ssh_port,
                "mkdir -p /tmp/tri-l2-bin && cat > /tmp/tri-l2-bin/codex && chmod 0755 /tmp/tri-l2-bin/codex",
                stdin_bytes=host_codex_real.read_bytes(),
                timeout=120,
            )
        models_cache = host_codex_dir / "models_cache.json"
        if models_cache.is_file():
            ssh_run(
                key_path,
                l2_ssh_port,
                "mkdir -p -m 0700 /root/.codex && cat > /root/.codex/models_cache.json",
                stdin_bytes=models_cache.read_bytes(),
                timeout=60,
            )

        ssh_run(
            key_path,
            l2_ssh_port,
            "cat > /tmp/l2_codex_worker.sh && chmod 0755 /tmp/l2_codex_worker.sh",
            stdin_bytes=L2_CODEX_WORKER_SH.encode("utf-8"),
        )

        print("[4/6] Connecting L0 cmux-tui Right Pane -> L2 Codex and Left Pane -> L1 Claude...")
        ssh_base = (
            f"ssh -tt -i {key_path} -o StrictHostKeyChecking=no "
            "-o UserKnownHostsFile=/dev/null"
        )
        cmux_send_line(
            cmux_env,
            session,
            term_l2,
            f"{ssh_base} -p {l2_ssh_port} root@127.0.0.1 '/tmp/l2_codex_worker.sh {term_l2}'",
        )
        cmux_wait_screen(cmux_env, session, term_l2, r"(?m)^L2_CODEX_READY_FOR_TASK$", timeout_ms=60000)
        print("      Right Pane (L2 Codex) registered with L0 cmux-tui and listening for tasks!")

        cmux_send_line(
            cmux_env,
            session,
            term_l1,
            f"{ssh_base} -p {l1_ssh_port} root@127.0.0.1 '/tmp/l1_claude_driver.sh {term_l1} {l0_ws_port} {l0_anthropic_port}'",
        )

        print("[5/6] Waiting for L1 Claude <-> L0 cmux-tui <-> L2 Codex bidirectional coding & verification...")
        scr_l2 = cmux_wait_screen(
            cmux_env,
            session,
            term_l2,
            r"(?m)^L2_CODEX_WORKER_DONE:[0-9a-f]{16}$",
            timeout_ms=180000,
        )
        scr_l1 = cmux_wait_screen(
            cmux_env,
            session,
            term_l1,
            r"(?m)^TRI_LAYER_L1_CLAUDE_OK:[0-9a-f]{16}$",
            timeout_ms=120000,
        )

        m_l2 = re.search(r"L2_CODEX_WORKER_DONE:([0-9a-f]{16})", scr_l2)
        m_l1 = re.search(r"TRI_LAYER_L1_CLAUDE_OK:([0-9a-f]{16})", scr_l1)
        assert m_l1 and m_l2 and m_l1.group(1) == m_l2.group(1), (
            f"SHA mismatch between L1 Claude ({m_l1}) and L2 Codex ({m_l2})"
        )
        shared_short_sha = m_l1.group(1)

        print("[6/6] Auditing L0 Host cmux-tui agent registry, notifications, and live TUI PTY attach...")
        idle_ok = False
        agents_json = ""
        for _ in range(100):
            agents_json = cmux_cmd(cmux_env, "--session", session, "--json", "agent", "list").stdout
            if agents_json.count('"state":"idle"') >= 2 and term_l1 in agents_json and term_l2 in agents_json:
                idle_ok = True
                break
            time.sleep(0.1)
        if not idle_ok:
            raise RuntimeError(f"Expected both L1 Claude and L2 Codex agents idle on L0 cmux-tui, got: {agents_json}")

        notifs_json = cmux_cmd(cmux_env, "--session", session, "--json", "notification", "list").stdout
        assert '"title":"l2-codex-done"' in notifs_json, f"Missing l2-codex-done notification: {notifs_json}"
        assert '"title":"l1-claude-accepted"' in notifs_json, f"Missing l1-claude-accepted notification: {notifs_json}"

        for probe_marker, target_term in (
            ("TRI_LAYER_L1_CLAUDE_OK", term_l1),
            ("L2_CODEX_WORKER_DONE", term_l2),
        ):
            subprocess.run(
                [str(PTY_PROBE_BIN), str(CMUX_BIN), session, probe_marker, target_term],
                env=cmux_env,
                check=True,
                timeout=30,
            )

        l1_text = json.loads(scr_l1).get("text", scr_l1) if scr_l1.strip().startswith("{") else scr_l1
        l2_text = json.loads(scr_l2).get("text", scr_l2) if scr_l2.strip().startswith("{") else scr_l2
        print("\n--- L0 cmux-tui Left Pane Snapshot (L1 StarryOS + Claude Code) ---")
        for ln in l1_text.splitlines():
            if ln.strip():
                print("  " + ln)
        print("\n--- L0 cmux-tui Right Pane Snapshot (L2 Pure-Rust KVM StarryOS + Codex CLI) ---")
        for ln in l2_text.splitlines():
            if ln.strip():
                print("  " + ln)
        print("\n--- L0 cmux-tui Shared Agent Registry ---")
        print("  " + agents_json.strip())
        print("\n--- L0 cmux-tui Cross-Layer Notifications ---")
        print("  " + notifs_json.strip())

        total_s = time.monotonic() - t_start
        print(
            f"\nTRI_LAYER_CMUX_COLLAB_PASSED session={session} sha16={shared_short_sha} elapsed_s={total_s:.2f}"
        )
        return 0
    finally:
        try:
            ssh_run(work / "tri_ed25519", l2_ssh_port, "poweroff", timeout=5)
        except Exception:
            pass
        try:
            ssh_run(work / "tri_ed25519", l1_ssh_port, "poweroff", timeout=5)
        except Exception:
            pass
        if cmux_srv_proc is not None:
            cmux_cmd(cmux_env, "--session", session, "server", "stop", check=False)
            try:
                cmux_srv_proc.wait(timeout=5)
            except subprocess.TimeoutExpired:
                cmux_srv_proc.kill()
        if qemu_master_fd is not None:
            try:
                os.close(qemu_master_fd)
            except OSError:
                pass
        if qemu_proc is not None and qemu_proc.poll() is None:
            qemu_proc.terminate()
            try:
                qemu_proc.wait(timeout=5)
            except subprocess.TimeoutExpired:
                qemu_proc.kill()
        proxy_sock.close()
        anth_srv.server_close()
        shutil.rmtree(work, ignore_errors=True)


if __name__ == "__main__":
    sys.exit(main())
