#!/usr/bin/env python3
"""Run Cursor CLI fixtures against the local mock API.

The same scripts drive the real Cursor CLI on Linux and in StarryOS.  The host
Python process owns the fake Cursor API and, on StarryOS, the QEMU run.  The
--case selector chooses the single shell task, the D1..D5 functional suite or
the PTY-driven TUI session.
"""
from __future__ import annotations

import argparse
import json
import os
import shutil
import subprocess
import sys
import time
import uuid
from pathlib import Path

from mock_api import MockServer, TaskScenario
from scenarios import SuiteScenario, TuiScenario

DEFAULT_CONTAINER_IMAGE = "ghcr.io/rcore-os/tgoskits-container:starry-x86_64-dev"
CLI_VERSION = "2026.12.23-045d656"
SUCCESS_MARKERS = {
    "task": "STARRY_CURSOR_CLI_TASK_PASSED",
    "suite": "STARRY_CURSOR_CLI_SUITE_PASSED",
    "tui": "STARRY_CURSOR_CLI_TUI_PASSED",
}
STARRY_ROOTS = {
    "task": "/tmp/cursor-cli-task",
    "suite": "/tmp/cursor-cli-suite",
    "tui": "/tmp/cursor-cli-tui",
}


def task_prompt(token: str) -> str:
    return (
        "Use your shell tool to create hello.sh in the current workspace, run it, "
        "save its output to result.txt, edit note.txt, and finish with "
        f"TASK_DONE_{token}."
    )


def suite_prompt(token: str) -> str:
    return (
        "Use your shell tool to complete the workspace checks for file I/O, "
        "shell commands, search, git and HTTP. Finish with "
        f"SUITE_DONE_{token}."
    )


def package_dir(repo: Path) -> Path:
    return repo / "target/cursor-cli/assets" / f"package-{CLI_VERSION}"


def ensure_linux_assets(repo: Path) -> Path:
    package = package_dir(repo)
    if not (package / "cursor-agent").is_file() or not (package / "node").is_file():
        subprocess.run(
            [str(repo / "apps/starry/cursor-cli/prepare_cursor_assets.sh")],
            cwd=repo,
            check=True,
        )
    return package


def run_logged(command, env, cwd, log_path, timeout):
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
    lines = []
    deadline = time.monotonic() + timeout if timeout is not None else None
    timed_out = False
    with log_path.open("w", encoding="utf-8") as log:
        while True:
            line = proc.stdout.readline()
            if not line:
                break
            lines.append(line)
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
    text = "".join(lines)
    if timed_out:
        text += f"\ntransport timeout after {timeout}s\n"
    return (124 if timed_out else proc.returncode), text


def inside_container() -> bool:
    return (
        os.environ.get("CURSOR_CLI_TEST_IN_CONTAINER") == "1"
        or os.environ.get("TGOSKITS_PREBUILT_CONTAINER") == "1"
    )


def run_in_container(args, repo: Path) -> int:
    docker = shutil.which("docker")
    if docker is None:
        print("cursor-cli: StarryOS tests need Docker on a normal host", file=sys.stderr)
        return 2
    image = (
        args.container_image
        or os.environ.get("CURSOR_CLI_TEST_CONTAINER_IMAGE")
        or DEFAULT_CONTAINER_IMAGE
    )
    if subprocess.run(
        [docker, "image", "inspect", image],
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    ).returncode != 0:
        print(
            f"cursor-cli: missing container image {image}; pull "
            "ghcr.nju.edu.cn/rcore-os/tgoskits-container:starry-x86_64-dev",
            file=sys.stderr,
        )
        return 2

    output_root = (args.output_dir or (repo / "target/cursor-cli/test-results/starry")).resolve()
    extra_mounts = []
    if output_root == repo or repo in output_root.parents:
        relative = output_root.relative_to(repo)
        output_inside = "/workspace" + (f"/{relative.as_posix()}" if relative.as_posix() != "." else "")
    else:
        output_inside = str(output_root)
        extra_mounts = ["-v", f"{output_root}:{output_root}"]

    command = [
        docker,
        "run",
        "--rm",
        "--name",
        f"cursor-cli-{args.case}-{uuid.uuid4().hex[:12]}",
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
        "CURSOR_CLI_TEST_IN_CONTAINER=1",
        "-e",
        "CARGO_BUILD_JOBS=" + os.environ.get("CARGO_BUILD_JOBS", "8"),
        *extra_mounts,
        image,
        "python3",
        "apps/starry/cursor-cli/tests/run.py",
        "--platform",
        "starry",
        "--case",
        args.case,
        "--output-dir",
        output_inside,
    ]
    print(f"host output dir: {output_root}", flush=True)
    return subprocess.call(command)


def run_linux(args, repo: Path, run_dir: Path, scenario, prompt: str) -> tuple[int, str]:
    package = ensure_linux_assets(repo)
    tests_dir = repo / "apps/starry/cursor-cli/tests"
    env = os.environ.copy()
    for key in (
        "http_proxy", "https_proxy", "all_proxy",
        "HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY",
    ):
        env.pop(key, None)
    env.update({
        "CURSOR_CLI_TEST_ROOT": str(run_dir / args.case),
        "CURSOR_CLI_TEST_ENDPOINT": f"http://127.0.0.1:{scenario.server.port}",
        "CURSOR_CLI_TEST_TOKEN": scenario.token,
        "CURSOR_CLI_TEST_AGENT": str(package / "cursor-agent"),
        "NO_PROXY": "127.0.0.1,localhost",
        "no_proxy": "127.0.0.1,localhost",
    })
    if prompt:
        env["CURSOR_CLI_TEST_PROMPT"] = prompt
    if args.case == "tui":
        driver = run_dir / "cursor-tui-drive"
        subprocess.run(
            [
                "cc", "-O2", "-Wall", "-Wextra", "-Werror",
                str(tests_dir / "tui.c"), "-lutil", "-o", str(driver),
            ],
            check=True,
            timeout=60,
        )
        env["CURSOR_CLI_TEST_TUI_DRIVER"] = str(driver)
    timeout = 300 if args.case == "suite" else 180
    return run_logged(
        ["sh", str(tests_dir / f"{args.case}.sh")],
        env,
        repo,
        run_dir / "run.log",
        timeout,
    )


def run_starry(args, repo: Path, run_dir: Path, scenario, prompt: str) -> tuple[int, str]:
    root = STARRY_ROOTS[args.case]
    scenario.workdir = f"{root}/work"
    env = os.environ.copy()
    env.update({
        "CURSOR_CLI_TEST_ROOT": root,
        "CURSOR_CLI_TEST_ENDPOINT": f"http://10.0.2.2:{scenario.server.port}",
        "CURSOR_CLI_TEST_TOKEN": scenario.token,
        "CURSOR_CLI_TEST_MODE": args.case,
    })
    if prompt:
        env["CURSOR_CLI_TEST_PROMPT"] = prompt
    return run_logged(
        [
            "cargo", "xtask", "starry", "app", "qemu",
            "-t", "cursor-cli", "--arch", "x86_64",
            "--qemu-config", f"qemu-x86_64-{args.case}.toml",
        ],
        env,
        repo,
        run_dir / "run.log",
        None,
    )


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--platform", choices=("linux", "starry"), required=True)
    parser.add_argument("--case", choices=("task", "suite", "tui"), default="task")
    parser.add_argument("--output-dir", type=Path, default=None)
    parser.add_argument("--container-image", default=None)
    args = parser.parse_args()

    repo = Path(__file__).resolve().parents[4]
    if args.platform == "starry" and not inside_container():
        return run_in_container(args, repo)

    output_base = (args.output_dir or (repo / "target/cursor-cli/test-results" / args.platform)).resolve()
    run_dir = output_base / uuid.uuid4().hex
    run_dir.mkdir(parents=True)

    token = uuid.uuid4().hex
    prompt = {
        "task": task_prompt,
        "suite": suite_prompt,
        "tui": lambda _token: "",
    }[args.case](token)
    if args.platform == "linux":
        workdir = str(run_dir / args.case / "work")
    else:
        workdir = f"{STARRY_ROOTS[args.case]}/work"

    if args.case == "task":
        scenario = TaskScenario(token, workdir, prompt)
    elif args.case == "suite":
        scenario = SuiteScenario(token, workdir, prompt)
    else:
        scenario = TuiScenario(token)
    server = MockServer(scenario)
    scenario.server = server  # type: ignore[attr-defined]
    if args.case == "suite":
        host = "127.0.0.1" if args.platform == "linux" else "10.0.2.2"
        scenario.endpoint = f"http://{host}:{server.port}"
    server.start()
    print(f"OUTPUT_DIR={run_dir}", flush=True)
    print(f"mock API: http://127.0.0.1:{server.port} (guest: 10.0.2.2)", flush=True)

    try:
        if args.platform == "linux":
            exit_status, log_text = run_linux(args, repo, run_dir, scenario, prompt)
        else:
            exit_status, log_text = run_starry(args, repo, run_dir, scenario, prompt)
    finally:
        server.stop()

    marker = SUCCESS_MARKERS[args.case] in log_text
    passed = scenario.passed(exit_status, marker)
    result = scenario.summary(args.platform, exit_status, marker)
    result["case"] = args.case
    result["passed"] = passed
    (run_dir / "result.json").write_text(json.dumps(result, indent=2) + "\n", encoding="utf-8")
    label = args.case.upper()
    if passed:
        print(f"CURSOR_CLI_{label}_PASSED platform={args.platform}", flush=True)
        return 0
    print(f"CURSOR_CLI_{label}_FAILED platform={args.platform}", flush=True)
    print(json.dumps(result, indent=2), flush=True)
    return 1


if __name__ == "__main__":
    raise SystemExit(main())
