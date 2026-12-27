#!/usr/bin/env python3
"""Deterministic Cursor CLI scenarios beyond the single shell-task smoke.

The TUI scenario checks two interactive turns.  The suite scenario drives one
model session through the D1_FS..D5_NET dimensions and turns every shell
result into a per-dimension verdict.  All assertions are made from the
protocol data the client sends back after the OS executed the command; the
mock never invents a result.
"""
from __future__ import annotations

import threading

from mock_api import _shell_message, _shell_result

TUI_PROMPTS = ("CURSOR_TUI_FIRST_PROMPT", "CURSOR_TUI_SECOND_PROMPT")
TUI_REPLIES = ("CURSOR_TUI_FIRST_REPLY", "CURSOR_TUI_SECOND_REPLY")
SUITE_DIMENSIONS = ("D1_FS", "D2_SHELL", "D3_SEARCH", "D4_GIT", "D5_NET")


class TuiScenario:
    """Two turns in the same interactive process, each with a unique reply."""

    def __init__(self, token: str):
        self.token = token
        self.turns = 0
        self.errors: list[str] = []
        self.lock = threading.Lock()
        self._reply = ""

    @property
    def prompt_seen(self) -> bool:
        return self.turns > 0

    def accept_prompt(self, text: str) -> bool:
        with self.lock:
            if self.turns >= len(TUI_PROMPTS):
                self.errors.append("received an extra TUI prompt: %r" % text[:200])
                self._reply = "STARRY_CURSOR_CLI_TUI_FAILED"
                return False
            expected = TUI_PROMPTS[self.turns]
            if text != expected:
                self.errors.append(
                    "turn %d prompt: expected %r, got %r" % (
                        self.turns + 1, expected, text[:200]))
                self._reply = "STARRY_CURSOR_CLI_TUI_FAILED"
                self.turns += 1
                return False
            self._reply = TUI_REPLIES[self.turns]
            self.turns += 1
            return True

    def next_action(self) -> None:
        return None

    def record_result(self, data: bytes) -> None:
        with self.lock:
            self.errors.append("unexpected shell action in the TUI scenario")

    def success_text(self) -> str:
        with self.lock:
            return self._reply

    def failure_text(self) -> str:
        return "STARRY_CURSOR_CLI_TUI_FAILED"

    def passed(self, exit_status: int, marker: bool) -> bool:
        return (
            exit_status == 0
            and marker
            and self.turns == len(TUI_PROMPTS)
            and not self.errors
        )

    def summary(self, platform: str, exit_status: int, marker: bool) -> dict:
        return {
            "platform": platform,
            "exit_status": exit_status,
            "success_marker_seen": marker,
            "prompt_seen": self.prompt_seen,
            "turns": self.turns,
            "expected_turns": len(TUI_PROMPTS),
            "replies": list(TUI_REPLIES[:self.turns]),
            "errors": self.errors,
        }


class SuiteScenario:
    """One non-interactive session that exercises the D1..D5 dimensions."""

    def __init__(self, token: str, workdir: str, prompt: str):
        self.token = token
        self.workdir = workdir
        self.prompt = prompt
        self.endpoint = ""
        self.steps: list[dict] = []
        self._build_steps()
        self.step = 0
        self.prompt_seen = False
        self.results: list[dict] = []
        self.errors: list[str] = []
        self.errors_by_dimension = {name: [] for name in SUITE_DIMENSIONS}
        self.net_hits = 0
        self._inflight: dict | None = None
        self.lock = threading.Lock()

    def _add(self, dimension, command, stdout, exit_code=0):
        self.steps.append({
            "dimension": dimension,
            "command": command,
            "stdout": stdout,
            "exit_code": exit_code,
        })

    def _build_steps(self):
        token = self.token
        add = self._add

        # D1_FS: create, read, edit in place, append and remove a file.
        add("D1_FS", "printf 'alpha\\nbeta\\n' > d1.txt && cat d1.txt",
            "alpha\nbeta")
        add("D1_FS", "sed -i 's/alpha/gamma/' d1.txt && cat d1.txt",
            "gamma\nbeta")
        add("D1_FS", "printf 'tail\\n' >> d1.txt && cat d1.txt",
            "gamma\nbeta\ntail")
        add("D1_FS",
            "touch d1-delete.txt && test -f d1-delete.txt && echo present && "
            "rm d1-delete.txt && test ! -e d1-delete.txt && echo removed",
            "present\nremoved")

        # D2_SHELL: pipelines, cwd, environment, redirection and exit status.
        add("D2_SHELL", "printf 'c\\na\\nb\\n' | sort | tr '\\n' ','",
            "a,b,c,")
        add("D2_SHELL",
            'mkdir -p d2/sub && cd d2/sub && '
            'test "$(basename "$PWD")" = sub && echo cwd-ok',
            "cwd-ok")
        add("D2_SHELL", "FOO=bar sh -c 'printf \"%s\" \"$FOO\"'", "bar")
        add("D2_SHELL", "printf 'line\\n' > d2-out.txt && cat d2-out.txt",
            "line")
        add("D2_SHELL", "sh -c 'exit 7'", "", exit_code=7)
        add("D2_SHELL",
            "printf '%s\\n' '#!/bin/sh' "
            "'for i in 1 2 3; do printf \"%s\" \"$i\"; done' > d2.sh && "
            "chmod +x d2.sh && ./d2.sh",
            "123")

        # D3_SEARCH: recursive grep, find and a hit-count assertion.
        add("D3_SEARCH",
            "mkdir -p d3/a d3/b && "
            f"printf 'needle_{token}\\n' > d3/a/target.txt && "
            "printf 'decoy\\n' > d3/b/decoy.txt && "
            f"printf 'needle_{token} twice\\nnoise\\n' > d3/c.txt",
            "")
        add("D3_SEARCH",
            f"grep -rl 'needle_{token}' d3 | sort | tr '\\n' ','",
            "d3/a/target.txt,d3/c.txt,")
        add("D3_SEARCH",
            "find d3 -type f -name '*.txt' | sort | tr '\\n' ','",
            "d3/a/target.txt,d3/b/decoy.txt,d3/c.txt,")
        add("D3_SEARCH",
            f"grep -c 'needle_{token}' d3/a/target.txt", "1")
        add("D3_SEARCH",
            f"grep -rn 'needle_{token}' d3 | wc -l | tr -d ' '", "2")

        # D4_GIT: two real commits, a diff and a clean work tree.
        add("D4_GIT",
            "rm -rf d4-repo && mkdir d4-repo && cd d4-repo && "
            "git init --quiet && git config user.email fixture@example.com && "
            "git config user.name Fixture && "
            "printf 'one\\n' > tracked.txt && git add tracked.txt && "
            "git commit --quiet -m 'first commit' && git log --format=%s",
            "first commit")
        add("D4_GIT",
            "cd d4-repo && printf 'two\\n' >> tracked.txt && "
            "git diff --name-only",
            "tracked.txt")
        add("D4_GIT",
            "cd d4-repo && git add tracked.txt && "
            "git commit --quiet -m 'second commit' && "
            "git log --format=%s | tr '\\n' ','",
            "second commit,first commit,")
        add("D4_GIT",
            'cd d4-repo && test -z "$(git status --porcelain)" && echo clean',
            "clean")

        # D5_NET: the guest fetches a fixture from the host mock server.
        add("D5_NET",
            f"wget -q -O d5.txt \"@ENDPOINT@/fixture/{token}\" && cat d5.txt",
            f"NET_FIXTURE_{token}")

    def accept_prompt(self, text: str) -> bool:
        with self.lock:
            if self.prompt_seen:
                self.errors.append("received a second user prompt")
                return False
            self.prompt_seen = True
            if text != self.prompt or self.token not in text:
                self.errors.append("unexpected prompt: %r" % text[:300])
                return False
            return True

    def next_action(self):
        with self.lock:
            if self.step >= len(self.steps):
                return None
            step = self.steps[self.step]
            self._inflight = step
            self.step += 1
            command = step["command"].replace("@ENDPOINT@", self.endpoint)
            return _shell_message(command, self.workdir, self.step)

    def record_result(self, data: bytes) -> None:
        result = _shell_result(data)
        with self.lock:
            step = self._inflight
            if result is None:
                self.errors.append("missing shell result in client message")
                if step is not None:
                    self.errors_by_dimension[step["dimension"]].append(
                        "missing shell result")
                return
            if step is not None:
                result["dimension"] = step["dimension"]
            self.results.append(result)
            if step is None:
                self.errors.append("shell result without an in-flight step")
                return
            dimension = step["dimension"]
            stdout = result["stdout"].replace("\r\n", "\n").strip()
            problems = []
            if result["exit_code"] != step["exit_code"]:
                problems.append(
                    "exit %s, expected %s" % (
                        result["exit_code"], step["exit_code"]))
            if stdout != step["stdout"]:
                problems.append(
                    "stdout %r, expected %r" % (stdout, step["stdout"]))
            for problem in problems:
                self.errors.append("%s: %s" % (dimension, problem))
                self.errors_by_dimension[dimension].append(problem)

    def success_text(self) -> str:
        with self.lock:
            if self.errors or self.step != len(self.steps) or \
                    len(self.results) != len(self.steps):
                return "SUITE_FAILED_" + self.token
            return "SUITE_DONE_" + self.token

    def failure_text(self) -> str:
        return "STARRY_CURSOR_CLI_SUITE_FAILED"

    def dimensions(self) -> dict:
        with self.lock:
            out = {}
            for name in SUITE_DIMENSIONS:
                expected = sum(
                    1 for step in self.steps if step["dimension"] == name)
                got = sum(
                    1 for result in self.results
                    if result.get("dimension") == name)
                errors = list(self.errors_by_dimension[name])
                out[name] = {
                    "passed": not errors and got == expected,
                    "actions": expected,
                    "results": got,
                    "errors": errors,
                }
            return out

    def passed(self, exit_status: int, marker: bool) -> bool:
        return (
            exit_status == 0
            and marker
            and self.prompt_seen
            and self.step == len(self.steps)
            and len(self.results) == len(self.steps)
            and not self.errors
            and self.net_hits >= 1
            and all(item["passed"] for item in self.dimensions().values())
        )

    def summary(self, platform: str, exit_status: int, marker: bool) -> dict:
        return {
            "platform": platform,
            "exit_status": exit_status,
            "success_marker_seen": marker,
            "prompt_seen": self.prompt_seen,
            "actions_sent": self.step,
            "actions_with_result": len(self.results),
            "net_hits": self.net_hits,
            "dimensions": self.dimensions(),
            "errors": self.errors,
        }
