#!/usr/bin/env python3
"""Run PicoClaw's non-interactive agent against a deterministic mock model API.

The Linux path executes the pinned PicoClaw binary directly on the host.  The
StarryOS path runs the same agent command inside QEMU through the normal app
entry point.  In both cases the runner owns a small OpenAI-compatible HTTP
endpoint, verifies the request shape and authentication, and requires the mock
reply to reach the agent output.
"""
from __future__ import annotations

import argparse
import http.server
import json
import os
import shutil
import subprocess
import sys
import threading
import time
import uuid
from pathlib import Path

API_KEY = "starry-mock-key"
MODEL_NAME = "starry-smoke"
MODEL_ID = "mock-model"
REPLY_PREFIX = "STARRY_PICOCLAW_AGENT_OK"
SUCCESS_MARKER = "STARRY_PICOCLAW_AGENT_PASSED"
DEFAULT_CONTAINER_IMAGE = "ghcr.io/rcore-os/tgoskits-container:starry-x86_64-dev"


def make_prompt(token: str) -> str:
    return f"Reply with exactly: {REPLY_PREFIX} {token}"


def message_text(message: dict) -> str:
    content = message.get("content")
    if isinstance(content, str):
        return content
    if isinstance(content, list):
        return "".join(
            part.get("text", "")
            for part in content
            if isinstance(part, dict) and isinstance(part.get("text"), str)
        )
    return ""


class MockState:
    def __init__(self, output_dir: Path, token: str):
        self.output_dir = output_dir
        self.token = token
        self.prompt = make_prompt(token)
        self.reply = f"{REPLY_PREFIX} {token}"
        self.requests = 0
        self.errors: list[str] = []
        self.lock = threading.Lock()

    def record(self, entry: dict) -> None:
        with self.lock:
            self.requests += 1
            with (self.output_dir / "requests.jsonl").open(
                "a", encoding="utf-8"
            ) as trace:
                trace.write(json.dumps(entry, ensure_ascii=False) + "\n")

    def fail(self, message: str) -> None:
        with self.lock:
            self.errors.append(message)

    def validate(
        self, method: str, path: str, headers: dict, request: dict, body: bytes
    ) -> tuple[list[str], bool, bool]:
        messages = request.get("messages")
        if not isinstance(messages, list):
            messages = []
        prompt_ok = any(
            isinstance(message, dict)
            and message.get("role") == "user"
            and self.prompt in message_text(message)
            for message in messages
        )
        auth_ok = headers.get("Authorization") == f"Bearer {API_KEY}"
        problems = []
        if method != "POST":
            problems.append(f"unexpected method {method}")
        if path.split("?", 1)[0] != "/v1/chat/completions":
            problems.append(f"unexpected path {path}")
        if not auth_ok:
            problems.append("authorization header did not carry the mock key")
        if request.get("model") != MODEL_ID:
            problems.append(f"unexpected model {request.get('model')!r}")
        if not prompt_ok:
            problems.append("user prompt with the expected token was not found")

        self.record(
            {
                "method": method,
                "path": path,
                "authorization_ok": auth_ok,
                "model": request.get("model"),
                "stream": bool(request.get("stream")),
                "prompt_ok": prompt_ok,
                "message_count": len(messages),
                "request_bytes": len(body),
                "problems": problems,
                "request": request,
            }
        )
        return problems, auth_ok, prompt_ok


class MockHandler(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    @property
    def state(self) -> MockState:
        return self.server.state

    def log_message(self, fmt, *args):  # keep serial output focused on the test
        return

    def _send(self, status: int, body: bytes, content_type: str) -> None:
        self.send_response(status)
        self.send_header("Content-Type", content_type)
        self.send_header("Content-Length", str(len(body)))
        self.send_header("Connection", "close")
        self.end_headers()
        self.wfile.write(body)
        self.wfile.flush()

    def _send_json(self, status: int, value: object) -> None:
        self._send(status, json.dumps(value).encode("utf-8"), "application/json")

    def do_GET(self):
        if self.path.split("?", 1)[0] == "/v1/models":
            self._send_json(
                200,
                {
                    "object": "list",
                    "data": [{"id": MODEL_ID, "object": "model"}],
                },
            )
        else:
            self._send_json(404, {"error": {"message": "not found"}})

    def do_POST(self):
        length = int(self.headers.get("Content-Length", "0") or "0")
        body = self.rfile.read(length) if length else b""
        try:
            request = json.loads(body) if body else {}
            if not isinstance(request, dict):
                raise ValueError("request body is not an object")
            parse_error = None
        except ValueError as error:
            request = {}
            parse_error = f"invalid JSON request body: {error}"

        state = self.state
        problems, _, _ = state.validate(
            "POST", self.path, self.headers, request, body
        )
        if parse_error is not None:
            problems.insert(0, parse_error)
        if problems:
            for problem in problems:
                state.fail(problem)
            self._send_json(
                400, {"error": {"message": "; ".join(problems)}}
            )
            return

        model = request.get("model", MODEL_ID)
        content = state.reply
        if request.get("stream"):
            chunks = []
            def chunk(delta: dict, finish: str | None = None) -> str:
                return "data: " + json.dumps(
                    {
                        "id": "chatcmpl-starry-mock",
                        "object": "chat.completion.chunk",
                        "created": int(time.time()),
                        "model": model,
                        "choices": [
                            {"index": 0, "delta": delta, "finish_reason": finish}
                        ],
                    }
                ) + "\n\n"
            chunks.append(chunk({"role": "assistant", "content": content}))
            chunks.append(chunk({}, "stop"))
            chunks.append("data: [DONE]\n\n")
            self._send(
                200,
                "".join(chunks).encode("utf-8"),
                "text/event-stream",
            )
        else:
            self._send_json(
                200,
                {
                    "id": "chatcmpl-starry-mock",
                    "object": "chat.completion",
                    "created": int(time.time()),
                    "model": model,
                    "choices": [
                        {
                            "index": 0,
                            "message": {
                                "role": "assistant",
                                "content": content,
                            },
                            "finish_reason": "stop",
                        }
                    ],
                    "usage": {
                        "prompt_tokens": 1,
                        "completion_tokens": 1,
                        "total_tokens": 2,
                    },
                },
            )


def write_linux_home(home: Path, api_base: str) -> None:
    workspace = home / "workspace"
    workspace.mkdir(parents=True, exist_ok=True)
    config = {
        "version": 3,
        "agents": {
            "defaults": {
                "model_name": MODEL_NAME,
                "workspace": str(workspace),
                "restrict_to_workspace": True,
                "max_tool_iterations": 3,
            }
        },
        "model_list": [
            {
                "model_name": MODEL_NAME,
                "provider": "openai",
                "model": MODEL_ID,
                "api_base": api_base,
                "enabled": True,
            }
        ],
        "gateway": {
            "host": "127.0.0.1",
            "port": 18790,
            "hot_reload": False,
            "log_level": "warn",
        },
    }
    (home / "config.json").write_text(
        json.dumps(config, indent=2) + "\n", encoding="utf-8"
    )
    (home / ".security.yml").write_text(
        "model_list:\n"
        f'  "{MODEL_NAME}":\n'
        "    api_keys:\n"
        f'      - "{API_KEY}"\n',
        encoding="utf-8",
    )


def clean_credentials(env: dict[str, str]) -> None:
    for name in (
        "OPENAI_API_KEY",
        "ANTHROPIC_AUTH_TOKEN",
        "ANTHROPIC_BASE_URL",
        "PICOCLAW_CONFIG_JSON",
        "PICOCLAW_SECURITY_YML",
        "PICOCLAW_ONLINE_ENV_FILE",
        "PICOCLAW_ONLINE_PROXY",
    ):
        env.pop(name, None)


def run_linux(
    binary: Path,
    run_dir: Path,
    state: MockState,
    port: int,
    timeout: int,
) -> tuple[int, str]:
    home = run_dir / "home"
    write_linux_home(home, f"http://127.0.0.1:{port}/v1")
    env = {
        "PATH": "/usr/local/bin:/usr/bin:/bin",
        "HOME": str(home),
        "USER": "root",
        "SHELL": "/bin/sh",
        "NO_COLOR": "1",
        "NO_PROXY": "*",
        "no_proxy": "*",
        "PICOCLAW_HOME": str(home),
        "PICOCLAW_CONFIG": str(home / "config.json"),
        "TMPDIR": str(run_dir / "tmp"),
    }
    (run_dir / "tmp").mkdir(exist_ok=True)
    command = [
        str(binary),
        "--no-color",
        "agent",
        "-m",
        state.prompt,
    ]
    return run_logged(command, env, run_dir, run_dir / "run.log", timeout)


def run_starry(
    repo: Path, run_dir: Path, state: MockState, port: int
) -> tuple[int, str]:
    env = os.environ.copy()
    clean_credentials(env)
    env.update(
        {
            "PICOCLAW_API_BASE": f"http://10.0.2.2:{port}/v1",
            "PICOCLAW_API_KEY": API_KEY,
            "PICOCLAW_MODEL": MODEL_ID,
            "PICOCLAW_MODEL_NAME": MODEL_NAME,
            "PICOCLAW_PROVIDER": "openai",
            "PICOCLAW_TEST_TOKEN": state.token,
            "PICOCLAW_TEST_PROMPT": state.prompt,
        }
    )
    command = [
        "cargo",
        "xtask",
        "starry",
        "app",
        "qemu",
        "-t",
        "picoclaw-cli",
        "--arch",
        "x86_64",
        "--qemu-config",
        "qemu-x86_64-picoclaw-mock-agent.toml",
    ]
    return run_logged(command, env, repo, run_dir / "run.log", None)


def run_logged(
    command: list[str],
    env: dict[str, str],
    cwd: Path,
    log_path: Path,
    timeout: int | None,
) -> tuple[int, str]:
    print("+", " ".join(command), flush=True)
    proc = subprocess.Popen(
        command,
        cwd=str(cwd),
        env=env,
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        text=True,
        errors="replace",
        bufsize=1,
    )
    assert proc.stdout is not None
    chunks: list[str] = []
    deadline = time.monotonic() + timeout if timeout is not None else None
    timed_out = False
    with log_path.open("w", encoding="utf-8") as log:
        while True:
            line = proc.stdout.readline()
            if not line:
                break
            chunks.append(line)
            log.write(line)
            log.flush()
            sys.stdout.write(line)
            sys.stdout.flush()
            if deadline is not None and time.monotonic() > deadline:
                timed_out = True
                proc.kill()
                break
        try:
            proc.wait(timeout=5)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait()
    text = "".join(chunks)
    if timed_out:
        text += f"\ntransport timeout after {timeout}s\n"
        print(f"transport timeout after {timeout}s", flush=True)
    return (124 if timed_out else proc.returncode), text


def inside_prebuilt_container() -> bool:
    return (
        os.environ.get("PICOCLAW_TEST_IN_CONTAINER") == "1"
        or os.environ.get("TGOSKITS_PREBUILT_CONTAINER") == "1"
    )


def run_in_container(args, repo: Path) -> int:
    """Run the StarryOS path in the published CI image from a normal host.

    The CI image carries the pinned QEMU, Rust targets and host build
    dependencies required by axbuild.  Keep the mock server inside that same
    container so the guest can reach it through QEMU user networking at
    10.0.2.2:127.0.0.1.
    """
    docker = shutil.which("docker")
    if docker is None:
        print(
            "PICOCLAW_MOCK_AGENT_FAILED: 需要 CI 容器中执行 StarryOS 测试，"
            "但当前环境找不到 docker。请安装 Docker，或进入 "
            f"{DEFAULT_CONTAINER_IMAGE} 容器后重跑。",
            file=sys.stderr,
        )
        return 2

    image = (
        args.container_image
        or os.environ.get("PICOCLAW_TEST_CONTAINER_IMAGE")
        or DEFAULT_CONTAINER_IMAGE
    )
    checked = subprocess.run(
        [docker, "image", "inspect", image],
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    if checked.returncode != 0:
        print(
            f"缺少 CI 容器镜像 {image}。可先拉取镜像：\n"
            f"  docker pull ghcr.nju.edu.cn/rcore-os/tgoskits-container:starry-x86_64-dev\n"
            f"  docker tag ghcr.nju.edu.cn/rcore-os/tgoskits-container:starry-x86_64-dev {image}",
            file=sys.stderr,
        )
        return 2

    output_root = (args.output_dir or (repo / "target/picoclaw/test-results")).resolve()
    extra_mounts: list[str] = []
    if output_root == repo or repo in output_root.parents:
        relative = output_root.relative_to(repo)
        output_inside = "/workspace" + (f"/{relative.as_posix()}" if str(relative) != "." else "")
    else:
        output_inside = str(output_root)
        extra_mounts = ["-v", f"{output_root}:{output_root}"]

    jobs = os.environ.get("CARGO_BUILD_JOBS", "8")
    command = [
        docker,
        "run",
        "--rm",
        "--name",
        f"picoclaw-mock-agent-{uuid.uuid4().hex[:12]}",
        "-v",
        f"{repo}:/workspace",
        "-w",
        "/workspace",
        "-e",
        "GIT_CONFIG_COUNT=1",
        "-e",
        "GIT_CONFIG_KEY_0=safe.directory",
        "-e",
        "GIT_CONFIG_VALUE_0=/workspace",
        "-e",
        "PICOCLAW_TEST_IN_CONTAINER=1",
        "-e",
        f"CARGO_BUILD_JOBS={jobs}",
        "-e",
        "RUST_BACKTRACE=1",
        *extra_mounts,
        image,
        "python3",
        "apps/starry/picoclaw-cli/tests/run.py",
        "--platform",
        "starry",
        "--output-dir",
        output_inside,
    ]
    print(f"host output dir: {output_root}", flush=True)
    print("+ " + " ".join(command), flush=True)
    return subprocess.call(command)


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--platform", choices=("linux", "starry"), required=True)
    parser.add_argument(
        "--binary",
        type=Path,
        default=None,
        help="Linux PicoClaw binary (default: target/picoclaw/assets/picoclaw)",
    )
    parser.add_argument(
        "--output-dir",
        type=Path,
        default=None,
        help="base directory for the unique run directory (default: target/picoclaw/test-results)",
    )
    parser.add_argument(
        "--container-image",
        default=None,
        help="Docker image for the StarryOS path when run from the host",
    )
    args = parser.parse_args()

    app = Path(__file__).resolve().parents[1]
    repo = app.parents[2]
    if args.platform == "starry" and not inside_prebuilt_container():
        return run_in_container(args, repo)
    run_dir = (args.output_dir or (repo / "target/picoclaw/test-results")).resolve() / uuid.uuid4().hex
    run_dir.mkdir(parents=True)
    print(f"OUTPUT_DIR={run_dir}", flush=True)

    token = uuid.uuid4().hex
    state = MockState(run_dir, token)
    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), MockHandler)
    server.state = state
    server.daemon_threads = True
    server.timeout = 0.2
    server_thread = threading.Thread(target=server.serve_forever, daemon=True)
    server_thread.start()
    port = server.server_port
    print(f"mock API: http://127.0.0.1:{port}/v1", flush=True)

    try:
        if args.platform == "linux":
            binary = (
                args.binary
                if args.binary is not None
                else repo / "target/picoclaw/assets/picoclaw"
            ).resolve()
            if not binary.is_file() or not os.access(binary, os.X_OK):
                raise SystemExit(
                    f"PicoClaw binary not found or not executable: {binary}; "
                    "run apps/starry/picoclaw-cli/prepare_picoclaw_assets.sh first"
                )
            exit_status, log_text = run_linux(binary, run_dir, state, port, 120)
        else:
            exit_status, log_text = run_starry(repo, run_dir, state, port)
    finally:
        server.shutdown()
        server.server_close()
        server_thread.join(timeout=5)

    marker_ok = (
        (state.reply in log_text and SUCCESS_MARKER in log_text)
        if args.platform == "starry"
        else state.reply in log_text
    )
    passed = (
        exit_status == 0
        and marker_ok
        and state.requests >= 1
        and not state.errors
    )
    result = {
        "platform": args.platform,
        "exit_status": exit_status,
        "mock_requests": state.requests,
        "mock_errors": state.errors,
        "reply_seen": state.reply in log_text,
        "success_marker_seen": SUCCESS_MARKER in log_text,
        "passed": passed,
    }
    (run_dir / "result.json").write_text(
        json.dumps(result, indent=2) + "\n", encoding="utf-8"
    )
    if passed:
        print(f"PICOCLAW_MOCK_AGENT_PASSED platform={args.platform}", flush=True)
        return 0
    print(f"PICOCLAW_MOCK_AGENT_FAILED platform={args.platform}", flush=True)
    print(json.dumps(result, indent=2), flush=True)
    return 1


if __name__ == "__main__":
    raise SystemExit(main())
