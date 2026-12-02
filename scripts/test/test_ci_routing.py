#!/usr/bin/env python3

import json
import os
import re
import shlex
import signal
import shutil


import socket


import subprocess
import tempfile
import textwrap
import time
import tomllib
import unittest
from pathlib import Path

from scripts.test.check_ci_routing import (
    check_mirrored_payload_consistency,
    list_items_in_order,
    mapping_block,
    named_step_block,
)
WORKSPACE_ROOT = Path(__file__).resolve().parents[2]
CI_WORKFLOW = WORKSPACE_ROOT / ".github/workflows/ci.yml"
STARRY_APPS_WORKFLOW = WORKSPACE_ROOT / ".github/workflows/starry-apps.yml"
AXVISOR_NIGHTLY_WORKFLOW = WORKSPACE_ROOT / ".github/workflows/axvisor-nightly.yml"
BENCHMARKS_WORKFLOW = WORKSPACE_ROOT / ".github/workflows/benchmarks.yml"
DOCS_WORKFLOW = WORKSPACE_ROOT / ".github/workflows/docs.yml"
REUSABLE_CHECK_MATRIX = (
    WORKSPACE_ROOT / ".github/workflows/reusable-check-matrix.yml"
)
PR_CLEANUP_WORKFLOW = WORKSPACE_ROOT / ".github/workflows/ci-pr-cleanup.yml"
AXVISOR_NIGHTLY_WORKFLOW = WORKSPACE_ROOT / ".github/workflows/axvisor-nightly.yml"


class MirroredPayloadTests(unittest.TestCase):
    def test_current_shared_payloads_are_consistent(self) -> None:
        self.assertEqual(check_mirrored_payload_consistency(WORKSPACE_ROOT), [])

    def test_shared_payload_discovery_does_not_need_case_names(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            smoke = root / "apps/starry/generated-case"
            benchmark = root / "benchmarks/starry/generated-case"
            smoke.mkdir(parents=True)
            benchmark.mkdir(parents=True)
            (smoke / "payload.sh").write_text("same\n", encoding="utf-8")
            (benchmark / "payload.sh").write_text("same\n", encoding="utf-8")
            self.assertEqual(check_mirrored_payload_consistency(root), [])
            (benchmark / "payload.sh").write_text("changed\n", encoding="utf-8")
            errors = check_mirrored_payload_consistency(root)
            self.assertEqual(len(errors), 1)
            self.assertIn("generated-case/payload.sh", errors[0])

            (smoke / "payload.sh").unlink()
            errors = check_mirrored_payload_consistency(root)
            self.assertEqual(len(errors), 1)
            self.assertIn("missing mirrored benchmark payload file", errors[0])

    def test_shared_build_configuration_must_remain_consistent(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            smoke = root / "apps/starry/generated-case"
            benchmark = root / "benchmarks/starry/generated-case"
            smoke.mkdir(parents=True)
            benchmark.mkdir(parents=True)
            (smoke / "build-x86_64-unknown-none.toml").write_text(
                "features = []\n", encoding="utf-8"
            )
            (benchmark / "build-x86_64-unknown-none.toml").write_text(
                "features = []\n", encoding="utf-8"
            )
            (smoke / "qemu-x86_64.toml").write_text("{}\n", encoding="utf-8")
            (benchmark / "qemu-x86_64-benchmark.toml").write_text(
                "{}\n", encoding="utf-8"
            )

            self.assertEqual(check_mirrored_payload_consistency(root), [])
            (benchmark / "build-x86_64-unknown-none.toml").write_text(
                "features = ['changed']\n", encoding="utf-8"
            )
            errors = check_mirrored_payload_consistency(root)
            self.assertEqual(len(errors), 1)
            self.assertIn("build-x86_64-unknown-none.toml", errors[0])
            (benchmark / "build-x86_64-unknown-none.toml").unlink()
            errors = check_mirrored_payload_consistency(root)
            self.assertEqual(len(errors), 1)
            self.assertIn("missing mirrored benchmark payload file", errors[0])


class GuestCommandBudgetTests(unittest.TestCase):
    def _guest_commands(self):
        manifest = WORKSPACE_ROOT / ".github/ci/checks/axvisor.toml"
        with manifest.open("rb") as source:
            checks = tomllib.load(source)["check"]
        commands = []
        for check in checks:
            for line in check["command"].splitlines():
                if "apps/arceos/" not in line or "/run.sh" not in line:
                    continue
                for argument in shlex.split(line, comments=True):
                    if argument.startswith("apps/arceos/") and argument.endswith("/run.sh"):
                        commands.append((line, Path(argument)))
        return commands

    def _run_guest_command(self, command, script, build_exit, run_exit):
        import socket

        with tempfile.TemporaryDirectory(prefix="guest-budget-") as temporary:
            root = Path(temporary)
            entry = root / script
            entry.parent.mkdir(parents=True)
            entry.write_bytes((WORKSPACE_ROOT / script).read_bytes())
            entry.chmod(0o755)
            tools = root / "bin"
            tools.mkdir()
            cargo = tools / "cargo"
            cargo.write_text(textwrap.dedent("""\
                #!/usr/bin/env python3
                import json, os, pathlib, socket, sys
                args = sys.argv[1:]
                phase = "build" if args[:3] == ["xtask", "arceos", "build"] else "run"
                with socket.socket(socket.AF_UNIX) as connection:
                    connection.connect(os.environ["GUEST_BUDGET_SOCKET"])
                    connection.sendall((json.dumps({"phase": phase, "pid": os.getpid(), "args": args}) + "\\n").encode())
                    assert connection.recv(1) == b"G"
                code = int(os.environ["BUILD_EXIT" if phase == "build" else "RUN_EXIT"])
                if code:
                    raise SystemExit(code)
                if phase == "build":
                    package = args[args.index("-p") + 1]
                    output = pathlib.Path("target/aarch64-unknown-linux-musl/release") / package
                    output.parent.mkdir(parents=True, exist_ok=True)
                    output.write_bytes(b"fixture guest artifact")
                else:
                    assert args[:3] == ["xtask", "axvisor", "qemu"], args
                """))
            cargo.chmod(0o755)
            objcopy = tools / "objcopy"
            objcopy.write_text(
                "#!/usr/bin/env python3\nimport shutil, sys\n"
                "shutil.copyfile(sys.argv[-2], sys.argv[-1])\n"
            )
            objcopy.chmod(0o755)
            address = root / "control.sock"
            events = []
            with socket.socket(socket.AF_UNIX) as listener:
                listener.bind(str(address))
                listener.listen()
                listener.settimeout(0.1)
                process = subprocess.Popen(
                    ["bash", "-e", "-o", "pipefail", "-c", command], cwd=root,
                    env=dict(os.environ, PATH=f"{tools}:{os.environ['PATH']}",
                             LLVM_OBJCOPY=str(objcopy), GUEST_BUDGET_SOCKET=str(address),
                             BUILD_EXIT=str(build_exit), RUN_EXIT=str(run_exit)),
                    stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
                    start_new_session=True,
                )
                groups = {process.pid}
                deadline = time.monotonic() + 15
                try:
                    while process.poll() is None:
                        self.assertLess(time.monotonic(), deadline, "guest command did not finish")
                        try:
                            connection, _ = listener.accept()
                        except TimeoutError:
                            continue
                        with connection:
                            connection.settimeout(5)
                            with connection.makefile("rb") as stream:
                                event = json.loads(stream.readline())
                            events.append(event)
                            if event["phase"] == "build":
                                # Hold the real entry script at its external builder boundary.
                                # Inspect only this private session while the builder is parked;
                                # no scheduling delay or compiler-cache state is needed to expose
                                # a command timer that incorrectly encloses source preparation.
                                pid = event["pid"]
                                timers = []
                                while True:
                                    proc = Path("/proc") / str(pid)
                                    argv = (proc / "cmdline").read_bytes().split(b"\0")
                                    self.assertEqual(os.getsid(pid), process.pid)
                                    groups.add(os.getpgid(pid))
                                    if argv and Path(os.fsdecode(argv[0])).name == "timeout":
                                        timers.append(pid)
                                    if pid == process.pid:
                                        break
                                    pid = int((proc / "stat").read_text().rsplit(")", 1)[1].split()[1])
                                self.assertEqual(timers, [], "guest build is inside an outer command timeout")
                            else:
                                arguments = event["args"]
                                config = WORKSPACE_ROOT / arguments[arguments.index("--qemu-config") + 1]
                                with config.open("rb") as source:
                                    runtime = tomllib.load(source)
                                self.assertGreater(runtime["timeout"], 0,
                                                   "guest execution must keep its own finite QEMU budget")
                            connection.sendall(b"G")
                    stdout, stderr = process.communicate(timeout=5)
                    return process.returncode, events, stdout + stderr
                finally:
                    for group in groups:
                        try:
                            os.killpg(group, signal.SIGTERM)
                        except ProcessLookupError:
                            pass
                    process.communicate(timeout=5)

    @unittest.skipUnless(Path("/proc/self/stat").is_file(), "requires Linux process ancestry")
    def test_guest_builds_are_outside_runtime_timers_and_failures_propagate(self):
        commands = self._guest_commands()
        self.assertTrue(commands, "no source-guest CI entry scripts were exercised")
        for command, script in commands:
            for build_exit, run_exit in ((0, 0), (17, 0), (0, 23)):
                with self.subTest(script=str(script), build_exit=build_exit, run_exit=run_exit):
                    code, events, output = self._run_guest_command(
                        command, script, build_exit, run_exit
                    )
                    self.assertEqual(code, build_exit or run_exit, output)
                    self.assertTrue(events)
                    self.assertEqual(events[0]["phase"], "build")
                    runs = [event for event in events if event["phase"] == "run"]
                    self.assertEqual(len(runs), 0 if build_exit else 1, output)


class ReleasePrerequisiteTests(unittest.TestCase):
    def test_semver_checks_install_libudev_before_release_plz(self) -> None:
        workflow = (
            WORKSPACE_ROOT / ".github/workflows/release-plz.yml"
        ).read_text(encoding="utf-8")
        job = mapping_block(workflow, "release-plz-pr", 2)
        setup = named_step_block(job, "Install semver-check system dependencies")

        self.assertTrue(setup, "semver checks require the libudev development files")
        self.assertIn("sudo apt-get update", setup)
        self.assertRegex(
            setup,
            r"sudo apt-get install --yes (?:pkg-config libudev-dev|libudev-dev pkg-config)",
        )
        self.assertLess(job.index(setup), job.index("- name: Run release-plz"))


class IncrementalHistoryTests(unittest.TestCase):
    def _git(self, directory, *arguments, check=True):
        return subprocess.run(
            ["git", "-C", str(directory), *arguments],
            text=True, capture_output=True, check=check,
        )

    def _upstream(self, root):
        upstream = root / "upstream"
        upstream.mkdir()
        self._git(upstream, "init", "--quiet", "--initial-branch=dev")
        self._git(upstream, "config", "user.name", "History test")
        self._git(upstream, "config", "user.email", "history@example.invalid")
        for name in ("early", "late", "unrelated"):
            (upstream / name).write_text("baseline\n")
        self._git(upstream, "add", ".")
        self._git(upstream, "commit", "--quiet", "-m", "baseline")
        base = self._git(upstream, "rev-parse", "HEAD").stdout.strip()
        self._git(upstream, "switch", "--quiet", "-c", "topic")
        for name in ("early", "late"):
            (upstream / name).write_text("changed\n")
            self._git(upstream, "commit", "--quiet", "-am", name)
        self._git(upstream, "switch", "--quiet", "dev")
        (upstream / "unrelated").write_text("base branch advanced\n")
        self._git(upstream, "commit", "--quiet", "-am", "advance base")
        divergent = self._git(upstream, "rev-parse", "HEAD").stdout.strip()
        return upstream, base, divergent

    def _prepare(self, checkout, base):
        workflow = REUSABLE_CHECK_MATRIX.read_text()
        name = "Prepare incremental Git history"
        script = (
            workflow_step_script_in(workflow, name)
            if named_step_block(workflow, name) else ""
        )
        return subprocess.run(
            ["bash", "-c", script], cwd=checkout,
            env=dict(os.environ, SINCE_REF=base),
            text=True, capture_output=True,
        )

    def test_consumers_recover_the_complete_range_from_shallow_checkouts(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            upstream, base, divergent = self._upstream(root)
            for depth, since in ((1, base), (2, divergent)):
                with self.subTest(depth=depth):
                    checkout = root / f"checkout-{depth}"
                    self._git(
                        root, "clone", "--quiet", f"--depth={depth}",
                        "--branch=topic", upstream.as_uri(), str(checkout),
                    )
                    if depth == 2:
                        # Having the base object alone does not restore its ancestry.
                        self._git(
                            checkout, "fetch", "--quiet", "--depth=1", "origin", since
                        )
                    head = self._git(checkout, "rev-parse", "HEAD").stdout
                    before = self._git(
                        checkout, "diff", "--name-only", f"{since}...HEAD", check=False
                    )
                    self.assertNotEqual(before.returncode, 0)
                    prepared = self._prepare(checkout, since)
                    self.assertEqual(prepared.returncode, 0, prepared.stderr)
                    after = self._git(
                        checkout, "diff", "--name-only", f"{since}...HEAD", check=False
                    )
                    self.assertEqual(after.returncode, 0, after.stderr)
                    self.assertEqual(set(after.stdout.splitlines()), {"early", "late"})
                    self.assertEqual(
                        self._git(checkout, "rev-parse", "HEAD").stdout, head
                    )

    def test_complete_history_needs_no_network_and_missing_base_fails(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            upstream, base, _ = self._upstream(root)
            checkout = root / "checkout"
            self._git(
                root, "clone", "--quiet", "--branch=topic",
                upstream.as_uri(), str(checkout),
            )
            self._git(checkout, "remote", "set-url", "origin", str(root / "unavailable"))
            head = self._git(checkout, "rev-parse", "HEAD").stdout
            self.assertEqual(self._prepare(checkout, base).returncode, 0)
            self.assertNotEqual(self._prepare(checkout, "12" * 20).returncode, 0)
            self.assertEqual(self._git(checkout, "rev-parse", "HEAD").stdout, head)


class CheckoutMaintenanceTests(unittest.TestCase):
    def test_checkout_fetch_cannot_race_with_incremental_history(self):
        # Exercise the job environment from the first checkout fetch onward.
        job = mapping_block(REUSABLE_CHECK_MATRIX.read_text(), "run", 2)
        job_env = mapping_block(job, "env", 4)
        git_env = dict(re.findall(
            r"(?m)^      (GIT_CONFIG_\w+): [\"']?([^\"'\n]+)", job_env
        ))
        real_git = shutil.which("git")
        self.assertIsNotNone(real_git)
        fixture_env = dict(os.environ, GIT_CONFIG_COUNT="1",
                           GIT_CONFIG_KEY_0="maintenance.auto",
                           GIT_CONFIG_VALUE_0="false")

        def git(directory, *arguments):
            return subprocess.run(
                [real_git, "-C", str(directory), *arguments],
                env=fixture_env, text=True, capture_output=True,
                check=True, timeout=20,
            ).stdout.strip()

        with tempfile.TemporaryDirectory(prefix="ci-history-") as temporary:
            root = Path(temporary)
            upstream, checkout, shim = (root / name for name in (
                "upstream", "checkout", "shim"
            ))
            git(root, "init", "--quiet", str(upstream))
            git(upstream, "config", "user.name", "History test")
            git(upstream, "config", "user.email", "history@example.invalid")
            for name in ("early", "late"):
                (upstream / name).write_text("baseline\n")
            git(upstream, "add", ".")
            git(upstream, "commit", "--quiet", "-m", "baseline")
            base = git(upstream, "rev-parse", "HEAD")
            for name in ("early", "late"):
                (upstream / name).write_text("changed\n")
                git(upstream, "commit", "--quiet", "-am", name)
            head = git(upstream, "rev-parse", "HEAD")
            git(root, "init", "--quiet", str(checkout))
            git(checkout, "remote", "add", "origin", upstream.as_uri())
            # Reach the real maintenance condition with a tiny fixture. Explicit
            # configuration also covers runners with a different default strategy.
            for key, value in (
                ("gc.auto", "0"), ("maintenance.auto", "true"),
                ("maintenance.strategy", "geometric"),
                ("maintenance.geometric-repack.auto", "-1"),
                ("core.multiPackIndex", "false"),
            ):
                git(checkout, "config", key, value)

            # The wrappers only schedule real Git commands. A repack spawned by
            # checkout waits until the next fetch has read .git/shallow, then
            # finishes before that fetch receives the remote's shallow response.
            shim.mkdir()
            wrapper = textwrap.dedent("""\
                #!/usr/bin/env python3
                import os, socket, subprocess, sys
                args = sys.argv[1:]
                if os.path.basename(sys.argv[0]) == "git-upload-pack":
                    args.insert(0, "upload-pack")
                role = ("repack" if args[0] == "repack" else
                        "upload" if args[0] == "upload-pack" and
                        os.getenv("BLOCK_UPLOAD") else None)
                if role:
                    with socket.socket(socket.AF_UNIX) as connection:
                        connection.settimeout(20)
                        connection.connect(os.environ["HISTORY_BARRIER"])
                        connection.sendall((role + "\\n").encode())
                        if connection.recv(1) != b"x":
                            raise RuntimeError("barrier was not released")
                        if role == "repack":
                            result = subprocess.run([os.environ["REAL_GIT"], *args])
                            connection.sendall(str(result.returncode).encode())
                            sys.exit(result.returncode)
                os.execv(os.environ["REAL_GIT"], [os.environ["REAL_GIT"], *args])
            """)
            for name in ("git", "git-upload-pack"):
                (shim / name).write_text(wrapper)
                (shim / name).chmod(0o755)
            with socket.socket(socket.AF_UNIX) as server:
                barrier = str(root / "barrier.sock")
                server.bind(barrier)
                server.listen()
                server.settimeout(20)
                trace = root / "trace.jsonl"
                env = {key: value for key, value in os.environ.items()
                       if not key.startswith("GIT_CONFIG_")}
                env.update(
                    git_env, GIT_EXEC_PATH=str(shim), REAL_GIT=real_git,
                    HISTORY_BARRIER=barrier, GIT_TRACE2_EVENT=str(trace),
                    GIT_CONFIG_GLOBAL=os.devnull, GIT_CONFIG_SYSTEM=os.devnull,
                )
                subprocess.run(
                    [real_git, "-C", str(checkout), "-c", "protocol.version=2",
                     "fetch", "--no-tags", "--prune", "--no-recurse-submodules",
                     "--depth=1", "origin", head],
                    env=env, text=True, capture_output=True, check=True, timeout=20,
                )
                git(checkout, "checkout", "--quiet", "--detach", head)
                events = [json.loads(line) for line in trace.read_text().splitlines()]
                maintenance = any(
                    event.get("event") == "child_start" and
                    event.get("argv", [])[:3] == ["git", "maintenance", "run"]
                    for event in events
                )
                repack = None
                if maintenance:
                    repack, _ = server.accept()
                    repack.settimeout(20)
                    self.assertEqual(repack.recv(20), b"repack\n")
                env.update(BLOCK_UPLOAD="1")
                with subprocess.Popen(
                    [real_git, "-C", str(checkout), "fetch", "--no-tags",
                     "--unshallow", "--", "origin", head, base],
                    env=env, text=True, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                ) as fetch:
                    with server.accept()[0] as upload:
                        upload.settimeout(20)
                        self.assertEqual(upload.recv(20), b"upload\n")
                        if repack:
                            with repack:
                                repack.sendall(b"x")
                                self.assertEqual(repack.recv(20), b"0")
                        upload.sendall(b"x")
                    _, stderr = fetch.communicate(timeout=20)
                    self.assertEqual(fetch.returncode, 0, stderr)
                self.assertEqual(git(checkout, "rev-parse", "HEAD"), head)
                self.assertEqual(git(checkout, "rev-parse", "--is-shallow-repository"), "false")
                self.assertEqual(
                    set(git(checkout, "diff", "--name-only", f"{base}...HEAD").splitlines()),
                    {"early", "late"},
                )


class RunnerTrustTests(unittest.TestCase):
    def test_public_job_images_do_not_require_registry_login(self) -> None:
        workflow = REUSABLE_CHECK_MATRIX.read_text(encoding="utf-8")
        job = mapping_block(workflow, "run", 2)
        container = mapping_block(job, "container", 4)
        credentials = mapping_block(container, "credentials", 6)

        # A nonempty username prevents the runner's implicit GITHUB_TOKEN
        # fallback; an omitted password makes ContainerRegistryLogin skip login.
        self.assertIn("        username: anonymous", credentials.splitlines())
        # Actions rejects an explicitly empty password before any job starts.
        self.assertNotRegex(credentials, r"(?m)^\s*password:")

    def test_container_preflight_persists_exact_checkout_trust_for_later_git(
        self,
    ) -> None:
        workflow = REUSABLE_CHECK_MATRIX.read_text(encoding="utf-8")
        preflight_script = workflow_step_script_in(workflow, "Preflight container")
        command_script = workflow_step_script_in(workflow, "Run command")
        self.assertTrue(preflight_script)
        self.assertTrue(command_script)

        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            checkout = root / "checkout"
            unrelated = root / "unrelated"
            home = root / "home"
            runner_temp = root / "runner-temp"
            bin_dir = root / "bin"
            checkout.mkdir()
            unrelated.mkdir()
            home.mkdir()
            runner_temp.mkdir()
            bin_dir.mkdir()

            env = os.environ.copy()
            for name in tuple(env):
                if name.startswith(
                    (
                        "GIT_CONFIG_",
                        "GIT_TEST_ASSUME_DIFFERENT_OWNER",
                        "XDG_CONFIG_HOME",
                    )
                ):
                    env.pop(name)
            env.update(
                {
                    "GIT_CONFIG_NOSYSTEM": "1",
                    "HOME": str(home),
                }
            )

            subprocess.run(
                ["git", "init", "--quiet", str(checkout)],
                env=env,
                check=True,
            )
            subprocess.run(
                ["git", "init", "--quiet", str(unrelated)],
                env=env,
                check=True,
            )
            (checkout / "tracked.txt").write_text("tracked\n", encoding="utf-8")
            subprocess.run(
                ["git", "-C", str(checkout), "add", "tracked.txt"],
                env=env,
                check=True,
            )

            emulators = sorted(
                set(re.findall(r"\bqemu-[a-z0-9_]+-static\b", preflight_script))
            )
            self.assertTrue(emulators)
            for emulator in emulators:
                executable = bin_dir / emulator
                executable.write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
                executable.chmod(0o755)

            env.update(
                {
                    "CONTAINER_PREFLIGHT": "qemu-user",
                    "GITHUB_WORKSPACE": str(checkout),
                    "GIT_TEST_ASSUME_DIFFERENT_OWNER": "1",
                    "PATH": f"{bin_dir}{os.pathsep}{env['PATH']}",
                    "PERFORMANCE_REPORT": "false",
                    "REUSABLE_COMMAND": (
                        "git ls-files --cached --others --exclude-standard"
                    ),
                    "RUNNER_TEMP": str(runner_temp),
                    "USE_XTASK_BIN": "false",
                    "WIFI_SECRETS": "false",
                }
            )

            # GIT_TEST_ASSUME_DIFFERENT_OWNER must make this checkout untrusted
            # before preflight, otherwise the test cannot detect a missing
            # persistent configuration.
            untrusted = subprocess.run(
                ["git", "ls-files", "--cached", "--others", "--exclude-standard"],
                cwd=checkout,
                env=env,
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(
                untrusted.returncode,
                128,
                "fixture did not trigger different-owner protection:\n"
                f"{untrusted.stderr}",
            )

            preflight = subprocess.run(
                ["bash", "-e", "-c", preflight_script],
                cwd=checkout,
                env=env,
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(
                preflight.returncode,
                0,
                f"container preflight failed:\n{preflight.stderr}",
            )

            command = subprocess.run(
                ["bash", "-e", "-c", command_script],
                cwd=checkout,
                env=env,
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(
                command.returncode,
                0,
                f"later Run command lost checkout trust:\n{command.stderr}",
            )
            self.assertEqual(command.stdout.splitlines(), ["tracked.txt"])

            unrelated_result = subprocess.run(
                ["git", "rev-parse", "--is-inside-work-tree"],
                cwd=unrelated,
                env=env,
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(
                unrelated_result.returncode,
                128,
                "container preflight must not trust repositories other than "
                "GITHUB_WORKSPACE",
            )

    def test_cleanup_reuses_planning_runner(self) -> None:
        self.assertFalse(
            PR_CLEANUP_WORKFLOW.exists(),
            "stale-run cleanup must not allocate a separate workflow runner",
        )
        workflow = CI_WORKFLOW.read_text(encoding="utf-8")
        job = mapping_block(workflow, "plan_ci", 2)
        cleanup = named_step_block(job, "Cancel older queued or running runs")
        self.assertTrue(cleanup)
        self.assertIn("actions: write", mapping_block(job, "permissions", 4))
        self.assertLess(
            job.index("- name: Cancel older queued or running runs"),
            job.index("- name: Checkout code"),
        )
        self.assertNotIn("steps.route.outputs.should_run", cleanup)

    def test_cross_repository_pr_can_enter_hosted_planning(self) -> None:
        workflow = CI_WORKFLOW.read_text(encoding="utf-8")
        job = mapping_block(workflow, "plan_ci", 2)
        condition = mapping_block(job.replace("if: >-", "if:"), "if", 4)
        self.assertIn("github.event_name == 'pull_request'", condition)

    def test_fork_pr_matrix_allows_only_upstream_secret_free_board_opt_in(self) -> None:
        workflow = REUSABLE_CHECK_MATRIX.read_text(encoding="utf-8")
        job = mapping_block(workflow, "run", 2)

        self.assertIn(
            "github.event_name == 'pull_request'",
            job,
        )
        self.assertIn(
            "github.event.pull_request.head.repo.full_name != github.repository",
            job,
        )
        self.assertIn("'ubuntu-latest' || matrix.runs_on", job)
        for fragment in (
            "!(github.repository == 'rcore-os/tgoskits' &&",
            "github.event.pull_request.head.repo.full_name &&",
            "matrix.allow_fork_pull_request &&",
            "contains(matrix.runs_on, 'self-hosted') &&",
            "contains(matrix.runs_on, 'board') &&",
            "!matrix.wifi_secrets)",
        ):
            self.assertIn(fragment, job)

    def test_fork_push_keeps_its_own_workflow_entry(self) -> None:
        workflow = CI_WORKFLOW.read_text(encoding="utf-8")
        triggers = mapping_block(workflow, "on", 0)
        push = mapping_block(triggers, "push", 2)
        self.assertTrue(push)
        self.assertFalse(mapping_block(push, "branches", 4))
        job = mapping_block(workflow, "plan_ci", 2)
        condition = mapping_block(job.replace("if: >-", "if:"), "if", 4)
        self.assertIn("github.event_name == 'push'", condition)
        self.assertNotIn("rcore-os", condition)


class PlannerContractTests(unittest.TestCase):
    def test_plan_inputs_are_bound_to_action_forwarding(self) -> None:
        workflow = CI_WORKFLOW.read_text(encoding="utf-8")
        plan_job = mapping_block(workflow, "plan_ci", 2)
        matrix_step = named_step_block(plan_job, "Plan check matrices")
        action = (WORKSPACE_ROOT / ".github/actions/ci-plan/action.yml").read_text(
            encoding="utf-8"
        )

        for fragment in (
            "repository-owner: ${{ github.repository_owner }}",
            "head-repository: ${{ github.event.pull_request.head.repo.full_name || '' }}",
            "base-ref: ${{ github.base_ref }}",
            "since-ref: ${{ steps.since.outputs.since_ref }}",
        ):
            with self.subTest(fragment=fragment):
                self.assertIn(fragment, matrix_step)
        for fragment in (
            '--repository-owner "$REPOSITORY_OWNER"',
            'args+=(--head-repository "$HEAD_REPOSITORY")',
            'args+=(--base-ref "$BASE_REF")',
            'args+=(--since-ref "$SINCE_REF")',
            'args+=(--summary-file "$GITHUB_STEP_SUMMARY")',
        ):
            with self.subTest(fragment=fragment):
                self.assertIn(fragment, action)

    def test_ci_test_discovery_rejects_a_zero_test_run(self) -> None:
        workflow = CI_WORKFLOW.read_text(encoding="utf-8")
        step = named_step_block(
            mapping_block(workflow, "plan_ci", 2), "Validate CI configuration"
        )
        self.assertIn('test_log="$RUNNER_TEMP/ci-tests.log"', step)
        self.assertRegex(step, r"grep -Eq '\^Ran \[1-9\]\[0-9\]\* tests\? in '")
        self.assertRegex(
            step,
            r"(?s)grep -Eq '\^Ran \[1-9\]\[0-9\]\* tests\? in '.*?\|\| \{.*?exit 1",
        )


class ConcurrencyRoutingTests(unittest.TestCase):
    def test_main_and_dev_use_distinct_fifo_groups(self) -> None:
        workflow = CI_WORKFLOW.read_text(encoding="utf-8")
        concurrency = mapping_block(workflow, "concurrency", 0)

        self.assertIn("github.event_name != 'pull_request'", concurrency)
        self.assertIn("github.ref == 'refs/heads/main'", concurrency)
        self.assertIn("github.ref == 'refs/heads/dev'", concurrency)
        self.assertIn(
            "format('ci-{0}-{1}', github.workflow, github.ref)", concurrency
        )
        self.assertIn(
            "format('ci-{0}-{1}', github.workflow, github.run_id)", concurrency
        )
        self.assertIn("queue: max", concurrency)

    def test_matrix_entries_use_distinct_concurrency_groups(self) -> None:
        workflow = REUSABLE_CHECK_MATRIX.read_text(encoding="utf-8")
        job = mapping_block(mapping_block(workflow, "jobs", 0), "run", 2)
        concurrency = mapping_block(job, "concurrency", 4)
        self.assertIn(
            "group: ci-resource-${{ format('run-{0}-{1}', github.run_id, matrix.id) }}",
            concurrency,
        )
        self.assertNotIn("matrix.resource_group", concurrency)

        def group(run_id: int, check_id: str = "check") -> str:
            return f"ci-resource-run-{run_id}-{check_id}"

        for run_id in (1, 2):
            self.assertEqual(group(run_id), f"ci-resource-run-{run_id}-check")
        self.assertNotEqual(group(1), group(1, check_id="other"))
        self.assertIn("queue: max", concurrency)
        self.assertIn("cancel-in-progress: false", concurrency)


class NightlyWorkflowRevisionTests(unittest.TestCase):
    def test_manual_dispatch_uses_the_selected_revision(self) -> None:
        for path, group in (
            (AXVISOR_NIGHTLY_WORKFLOW, "axvisor-nightly"),
            (STARRY_APPS_WORKFLOW, "starry-apps"),
        ):
            with self.subTest(workflow=path.name):
                workflow = path.read_text(encoding="utf-8")
                jobs = mapping_block(workflow, "jobs", 0)
                plan = mapping_block(jobs, "plan", 2)
                checks = mapping_block(jobs, "checks", 2)
                result = mapping_block(jobs, "result", 2)
                concurrency = mapping_block(workflow, "concurrency", 0)

                self.assertNotIn("ref: dev", plan)
                self.assertIn("- name: Pin triggering revision", plan)
                self.assertIn('echo "sha=$(git rev-parse HEAD)"', plan)
                self.assertIn(group + "-${{ github.ref }}", concurrency)
                self.assertIn(
                    "checkout_ref: ${{ needs.plan.outputs.revision }}", checks
                )
                self.assertIn("revision: ${{ needs.plan.outputs.revision }}", result)
                if path == STARRY_APPS_WORKFLOW:
                    self.assertIn(
                        "ref: ${{ github.event_name == 'schedule' && 'dev' || github.sha }}",
                        plan,
                    )
                    self.assertIn(
                        "revision-label: ${{ github.event_name == 'schedule' && 'dev revision' || 'tested revision' }}",
                        result,
                    )
                else:
                    self.assertIn("revision-label: tested revision", result)
                # Manual check runs must not publish benchmark history.
                self.assertNotIn("perf-history", workflow)


class NightlyResultPropagationTests(unittest.TestCase):
    def _result_scripts(self) -> dict[str, str]:
        # Verify each caller's with: mapping, then execute the actual shell body
        # from the composite action so its inputs and failure propagation stay
        # coupled to the implementation under test.
        action = (
            WORKSPACE_ROOT / ".github/actions/ci-result/action.yml"
        ).read_text(encoding="utf-8")
        action_step = named_step_block(action, "Render result")
        run_lines = action_step.splitlines()
        run_index = next(
            index for index, line in enumerate(run_lines) if line.strip() == "run: |"
        )
        action_script = textwrap.dedent("\n".join(run_lines[run_index + 1 :]))
        scripts = {}
        expected = (
            (
                "starry-apps",
                STARRY_APPS_WORKFLOW,
                ("Plan=${{ needs.plan.result }}", "Apps=${{ needs.checks.result }}"),
                ("Plan", "Apps"),
            ),
            (
                "axvisor-nightly",
                AXVISOR_NIGHTLY_WORKFLOW,
                ("Plan=${{ needs.plan.result }}", "Checks=${{ needs.checks.result }}"),
                ("Plan", "Checks"),
            ),
        )
        for label, workflow_path, stages, required in expected:
            workflow = workflow_path.read_text(encoding="utf-8")
            result_step = named_step_block(workflow, "Report result")
            self.assertIn("uses: ./.github/actions/ci-result", result_step)
            inputs = mapping_block(result_step, "with", 8)
            for stage in stages:
                self.assertIn(stage, inputs)
            for required_stage in required:
                self.assertIn(f"            {required_stage}", inputs)
            scripts[label] = (
                f"export STAGES=\"$(printf 'Plan=%s\\n{required[1]}=%s' "
                '"$PLAN_RESULT" "$CHECKS_RESULT")"\n'
                f"export REQUIRED_STAGES=\"$(printf 'Plan\\n{required[1]}')\"\n"
                + action_script
            )
        return scripts

    def test_result_jobs_propagate_a_failed_plan(self) -> None:
        for label, script in self._result_scripts().items():
            with self.subTest(workflow=label):
                completed = run_result_summary_step(
                    script, PLAN_RESULT="failure"
                )
                self.assertNotEqual(completed.returncode, 0)

    def test_result_jobs_propagate_failed_checks(self) -> None:
        for label, script in self._result_scripts().items():
            with self.subTest(workflow=label):
                completed = run_result_summary_step(
                    script, CHECKS_RESULT="failure"
                )
                self.assertNotEqual(completed.returncode, 0)

    def test_result_jobs_succeed_when_every_stage_passes(self) -> None:
        for label, script in self._result_scripts().items():
            with self.subTest(workflow=label):
                completed = run_result_summary_step(script)
                self.assertEqual(completed.returncode, 0)


class MatrixParallelismTests(unittest.TestCase):
    def test_self_hosted_matrix_waits_for_preflight_then_runs_in_parallel(
        self,
    ) -> None:
        ci_workflow = CI_WORKFLOW.read_text(encoding="utf-8")
        jobs = mapping_block(ci_workflow, "jobs", 0)

        for job_name in (
            "workspace_checks",
            "arceos_checks",
            "starry_checks",
            "axvisor_checks",
        ):
            with self.subTest(job_name=job_name):
                job = mapping_block(jobs, job_name, 2)
                needs = mapping_block(job, "needs", 4)
                self.assertIn("- plan_ci", needs)
                self.assertIn("- static_checks", needs)
                condition = mapping_block(job.replace("if: >-", "if:"), "if", 4)
                self.assertRegex(condition, r"^\s*!cancelled\(\)\s*&&")

        reusable_workflow = REUSABLE_CHECK_MATRIX.read_text(encoding="utf-8")
        strategy = mapping_block(reusable_workflow, "strategy", 4)
        self.assertIn("max-parallel: ${{ inputs.max_parallel }}", strategy)
        self.assertRegex(
            reusable_workflow,
            r"(?ms)^      max_parallel:\n.*?^        default: (?:[2-9]|[1-9][0-9]+)$",
        )


class ScheduledWorkflowOwnershipTests(unittest.TestCase):
    def test_ci_pull_request_paths_cover_daily_workflows(self) -> None:
        workflow = CI_WORKFLOW.read_text(encoding="utf-8")
        triggers = mapping_block(workflow, "on", 0)
        pull_request = mapping_block(triggers, "pull_request", 2)
        paths = list_items_in_order(pull_request, "paths", 4)

        for workflow_path in (
            ".github/workflows/starry-apps.yml",
            ".github/workflows/axvisor-nightly.yml",
            ".github/workflows/benchmarks.yml",
            ".github/workflows/docs.yml",
        ):
            self.assertIn(workflow_path, paths)

    def test_benchmarks_workflow_owns_every_performance_matrix(self) -> None:
        workflow = BENCHMARKS_WORKFLOW.read_text(encoding="utf-8")
        triggers = mapping_block(workflow, "on", 0)
        schedule = mapping_block(triggers, "schedule", 2)
        jobs = mapping_block(workflow, "jobs", 0)
        plan = mapping_block(jobs, "plan", 2)
        plan_step = named_step_block(plan, "Plan benchmark matrices")

        self.assertIn('cron: "40 21 * * *"', schedule)
        self.assertIn("workflow_dispatch:", triggers)
        self.assertIn("mode: benchmarks", plan_step)
        # Scheduled runs measure the latest dev, while a manual dispatch
        # measures the dispatched commit without publishing history.
        self.assertIn(
            "ref: ${{ github.event_name == 'schedule' && 'dev' || github.sha }}",
            plan,
        )
        matrix_names = sorted(
            set(re.findall(r"steps\.matrix\.outputs\.([a-z0-9_]+)", plan))
        )
        self.assertTrue(matrix_names)
        for matrix_name in matrix_names:
            with self.subTest(matrix_name=matrix_name):
                job_id = next(
                    job_id
                    for job_id in re.findall(r"^  ([a-z0-9_-]+):$", jobs, re.M)
                    if f"matrix_json: ${{{{ needs.plan.outputs.{matrix_name} }}}}"
                    in mapping_block(jobs, job_id, 2)
                )
                job = mapping_block(jobs, job_id, 2)
                self.assertTrue(job)
                self.assertIn("uses: ./.github/workflows/reusable-check-matrix.yml", job)
                self.assertIn(
                    f"matrix_json: ${{{{ needs.plan.outputs.{matrix_name} }}}}",
                    job,
                )

        board_job = mapping_block(jobs, "starry_board_performance", 2)
        self.assertIn(
            "revision-label: ${{ github.event_name == 'schedule' && 'dev revision' || 'tested revision' }}",
            workflow,
        )

        self.assertNotIn("perf-data", workflow)
        self.assertNotIn("perf-history-axvisor", workflow)
        self.assertNotIn("perf-history-starry", workflow)
        self.assertNotIn("git push", workflow)
        self.assertNotIn("push --force", workflow)
        self.assertNotIn("git commit-tree", workflow)
        self.assertNotIn("git mktree", workflow)

        benchmark_updates = mapping_block(jobs, "benchmark-updates", 2)
        self.assertTrue(benchmark_updates)
        benchmark_updates_condition = mapping_block(
            benchmark_updates.replace("if: >-", "if:"),
            "if",
            4,
        )
        self.assertIn("github.event_name == 'schedule'", benchmark_updates_condition)
        self.assertIn("axvisor-nightly-performance-*", benchmark_updates)
        self.assertIn("continue-on-error: true", benchmark_updates)
        self.assertIn("starry-apps-nightly-performance-*", benchmark_updates)
        benchmark_job_ids = re.findall(r"^  ([a-z0-9_-]+):$", jobs, re.M)
        performance_jobs = {
            job_id
            for job_id in benchmark_job_ids
            if re.search(
                r"matrix_json: \$\{\{ needs\.plan\.outputs\.[a-z0-9_-]*performance_matrix \}\}",
                mapping_block(jobs, job_id, 2),
            )
        }
        expected_jobs = {"plan", *performance_jobs}
        self.assertTrue(performance_jobs)
        update_needs = set(list_items_in_order(benchmark_updates, "needs", 4))
        self.assertTrue(expected_jobs <= update_needs)
        for job_id in sorted(expected_jobs):
            with self.subTest(job_id=job_id):
                self.assertIn(f"needs.{job_id}.result == 'success'", benchmark_updates_condition)
        self.assertIn(
            "INCLUDE_AXVISOR: ${{ needs.axvisor_performance.result == 'success' }}",
            benchmark_updates,
        )
        axvisor_download = named_step_block(
            benchmark_updates,
            "Download AxVisor performance reports",
        )
        self.assertIn(
            "if: needs.axvisor_performance.result == 'success'",
            axvisor_download,
        )
        self.assertIn(
            'if [ "${INCLUDE_AXVISOR}" = "true" ]; then',
            benchmark_updates,
        )
        self.assertIn("name: benchmark-updates", benchmark_updates)
        self.assertIn("retention-days: 30", benchmark_updates)
        self.assertIn(
            "steps.updates.outputs.has_updates == 'true'",
            benchmark_updates,
        )
        self.assertIn("gh workflow run docs.yml --ref dev", benchmark_updates)
        for dispatch_input in (
            "benchmark_run_id",
            "benchmark_revision",
            "benchmark_date",
        ):
            self.assertIn(f"-f {dispatch_input}=", benchmark_updates)

    def test_docs_workflow_is_the_only_published_benchmark_writer(self) -> None:
        workflow = DOCS_WORKFLOW.read_text(encoding="utf-8")
        self.assertNotIn("git push", workflow)
        self.assertNotIn("push --force", workflow)

        triggers = mapping_block(workflow, "on", 0)
        dispatch = mapping_block(triggers, "workflow_dispatch", 2)
        for input_name in (
            "benchmark_run_id",
            "benchmark_revision",
            "benchmark_date",
        ):
            self.assertIn(f"{input_name}:", dispatch)

        permissions = mapping_block(workflow, "permissions", 0)
        self.assertIn("actions: read", permissions)
        self.assertIn("contents: read", permissions)
        self.assertIn("pages: write", permissions)
        self.assertIn("id-token: write", permissions)

        concurrency = mapping_block(workflow, "concurrency", 0)
        self.assertIn("group: docs-pages", concurrency)
        self.assertIn("queue: max", concurrency)
        self.assertNotIn("cancel-in-progress", concurrency)

        jobs = mapping_block(workflow, "jobs", 0)
        build = mapping_block(jobs, "build", 2)
        pages = named_step_block(build, "Set up Pages")
        self.assertIn("id: pages", pages)
        self.assertIn("uses: actions/configure-pages@v6", pages)

        download = named_step_block(build, "Download benchmark updates")
        self.assertIn(
            "github.event_name == 'workflow_dispatch'",
            download,
        )
        self.assertIn("inputs.benchmark_run_id != ''", download)
        self.assertIn("name: benchmark-updates", download)
        self.assertIn("run-id: ${{ inputs.benchmark_run_id }}", download)
        self.assertIn("github-token: ${{ github.token }}", download)

        prepare = named_step_block(build, "Prepare performance dashboard")
        for fragment in (
            "PAGES_BASE_URL: ${{ steps.pages.outputs.base_url }}",
            "BENCHMARK_UPDATES: ${{ runner.temp }}/benchmark-updates",
            "python3 scripts/test/ci_perf_pages.py",
            '--base-url "${PAGES_BASE_URL}"',
            "--output-dir docs/build",
            '--updates-dir "${BENCHMARK_UPDATES}"',
            '--benchmark-run-id "${BENCHMARK_RUN_ID}"',
            '--benchmark-revision "${BENCHMARK_REVISION}"',
            '--benchmark-date "${BENCHMARK_DATE}"',
        ):
            with self.subTest(fragment=fragment):
                self.assertIn(fragment, prepare)
        # The fetch, cache-buster, legacy bootstrap and merge branches moved
        # into ci_perf_pages.py, so the workflow step must not keep them.
        for fragment in (
            "curl ",
            "--header 'Cache-Control: no-cache'",
            "cache_buster=${GITHUB_RUN_ID}-${GITHUB_RUN_ATTEMPT}",
            "git fetch --depth=1 origin perf-data",
            "git show FETCH_HEAD:history.json",
            "git show FETCH_HEAD:index.html",
            "::error::Failed to fetch",
            "::error::Unexpected published dashboard state",
            "docs/build/benchmark/index.html",
            "docs/build/benchmark/history.json",
        ):
            with self.subTest(removed_fragment=fragment):
                self.assertNotIn(fragment, prepare)
        self.assertNotIn("perf-data", workflow)
        self.assertLess(
            build.index("- name: Set up Pages"),
            build.index("- name: Prepare performance dashboard"),
        )
        self.assertLess(
            build.index("- name: Prepare performance dashboard"),
            build.index("- name: Upload Pages artifact"),
        )

        deploy = mapping_block(jobs, "deploy", 2)
        self.assertIn("name: github-pages", deploy)
        self.assertIn("uses: actions/deploy-pages@v5", deploy)

    def test_daily_workflows_do_not_own_benchmark_execution(self) -> None:
        starry_apps = STARRY_APPS_WORKFLOW.read_text(encoding="utf-8")
        axvisor_nightly = AXVISOR_NIGHTLY_WORKFLOW.read_text(encoding="utf-8")

        self.assertIn("mode: starry-apps", starry_apps)
        self.assertIn("mode: axvisor-nightly", axvisor_nightly)
        for workflow in (starry_apps, axvisor_nightly):
            self.assertNotIn("benchmarks.toml", workflow)
            self.assertNotIn("performance_matrix", workflow)
            self.assertNotIn("axvisor-nightly-performance", workflow)
            self.assertNotIn("starry-apps-nightly-performance", workflow)
            self.assertNotIn("--source axvisor", workflow)
            self.assertNotIn("--source starry", workflow)
            self.assertNotIn("perf-data-publish", workflow)
            # A failing independent nightly job must neither cancel siblings
            # nor prevent the final result from reporting its failure.
            jobs = mapping_block(workflow, "jobs", 0)
            checks = mapping_block(jobs, "checks", 2)
            self.assertIn("fail_fast: false", checks)
            result = mapping_block(jobs, "result", 2)
            self.assertIn("always()", result)


class CommandEnvironmentRoutingTests(unittest.TestCase):
    def test_matrix_environment_preserves_runner_defaults_and_explicit_overrides(self) -> None:
        import ci_plan

        workflow = REUSABLE_CHECK_MATRIX.read_text(encoding="utf-8")
        step = named_step_block(workflow, "Run command")
        script = workflow_step_script_in(workflow, "Run command")
        bindings = re.findall(
            r"^\s+([A-Z_]+): \$\{\{ matrix\.([a-z_]+) \}\}$", step, re.M
        )
        mirror_vars = (
            "STARRY_APK_MIRROR", "ALPINE_CDN", "ALPINE_MIRROR",
            "DNSMASQ_APK_MIRROR", "DROPBEAR_APK_MIRROR",
            "STARRYWRT_APK_MIRROR", "VISUAL_ALPINE_MIRROR",
        )
        tracked = ("STARRY_APK_REGION", *mirror_vars)
        command = "printf '%s\\n' " + " ".join(
            f'"${{{name}:-}}"' for name in tracked
        ) + ' "${STARRY_WIFI_SSID+set}" "${STARRY_WIFI_PASSWORD+set}"'
        runner = {name: "https://runner.example.test/alpine" for name in mirror_vars}
        runner.update(
            STARRY_APK_REGION="local", ALPINE_CDN="https://cdn.example.test/alpine"
        )
        explicit_mirror = "https://task.example.test/alpine"
        custom_mirrors = {name: explicit_mirror for name in mirror_vars}
        scenarios = (
            ("unconfigured", {}, {}, {"STARRY_APK_REGION": "china"}),
            ("runner defaults", {}, runner, runner),
            (
                "explicit mirror",
                {"apk_mirror": explicit_mirror, "wifi_secrets": True},
                runner,
                {"STARRY_APK_REGION": "local", **custom_mirrors},
            ),
            (
                "explicit region", {"apk_region": "us"}, runner,
                {"STARRY_APK_REGION": "us"},
            ),
            (
                "explicit region and mirror",
                {"apk_region": "us", "apk_mirror": explicit_mirror},
                runner,
                {"STARRY_APK_REGION": "us", **custom_mirrors},
            ),
            (
                "hosted fallback",
                {
                    "self_hosted_owner": "another-owner",
                    "fallback_environment": "host",
                    "apk_region": "local",
                    "apk_mirror": explicit_mirror,
                },
                runner,
                {"STARRY_APK_REGION": "us"},
            ),
        )
        context = ci_plan.PlanContext(
            repository="rcore-os/tgoskits", repository_owner="rcore-os",
            event_name="push",
        )
        common = {
            "name": "Synthetic check", "group": "Workspace",
            "command": command, "environment": "host", "source": "fixture.toml",
        }
        for name, options, inherited, expected in scenarios:
            with self.subTest(name=name), tempfile.TemporaryDirectory() as temporary:
                checks = [
                    dict(common, id="static", phase="static", runs_on=["ubuntu-latest"]),
                    dict(
                        common, id="probe", phase="test",
                        runs_on=["self-hosted", "linux", "board"], **options,
                    ),
                ]
                plan = ci_plan._build_main_plan(checks, context)
                row = plan["workspace_matrix"]["include"][0]
                environment = {key: value for key, value in os.environ.items() if key not in tracked}
                environment.update(inherited)
                # Apply the workflow's direct matrix bindings as Actions does,
                # including empty values that overwrite the runner environment.
                environment.update(
                    (key, str(row[field]).lower() if isinstance(row[field], bool) else row[field])
                    for key, field in bindings
                )
                environment.update(
                    RUNNER_TEMP=temporary,
                    STARRY_WIFI_SSID="fixture-ssid",
                    STARRY_WIFI_PASSWORD="fixture-password",
                )
                result = subprocess.run(
                    ["bash", "-e", "-o", "pipefail", "-c", script],
                    env=environment, capture_output=True, text=True, check=False,
                )
                self.assertEqual(result.returncode, 0, result.stderr)
                wifi = "set" if row["wifi_secrets"] else ""
                self.assertEqual(
                    result.stdout.splitlines(),
                    [expected.get(key, "") for key in tracked] + [wifi, wifi],
                )


class ForkCleanupPermissionTests(unittest.TestCase):
    def test_main_cleanup_skips_fork_pull_requests(self) -> None:
        workflow = CI_WORKFLOW.read_text(encoding="utf-8")
        cleanup_step = named_step_block(
            workflow,
            "Cancel older queued or running runs",
        )

        self.assertIn(
            "github.event.pull_request.head.repo.full_name == github.repository",
            cleanup_step,
        )
        self.assertIn("github.event_name != 'pull_request'", cleanup_step)


class DuplicateEventRoutingTests(unittest.TestCase):
    def test_push_event_always_runs_without_querying_pull_request_state(self) -> None:
        result = run_route(event_name="push")

        self.assertEqual(result.should_run, "true")
        self.assertEqual(result.gh_calls, [])

    def test_pull_request_skips_when_push_has_active_matrix(self) -> None:
        result = run_route(
            event_name="pull_request",
            push_runs="101\t11975\thttps://example.test/push/101",
            has_active_matrix="true",
        )

        self.assertEqual(result.should_run, "false")
        self.assertIn("Duplicate pull request CI skipped", result.summary)
        self.assertTrue(
            any("actions/workflows/ci.yml/runs" in call for call in result.gh_calls)
        )
        self.assertTrue(
            any("actions/runs/101/jobs" in call for call in result.gh_calls)
        )

    def test_in_progress_push_suppresses_pull_request_before_matrix_exists(
        self,
    ) -> None:
        result = run_route(
            event_name="pull_request",
            push_runs="101\t11975\thttps://example.test/push/101",
            push_run_status="in_progress",
        )

        self.assertEqual(result.should_run, "false")
        self.assertFalse(
            any("actions/runs/101/jobs" in call for call in result.gh_calls)
        )

    def test_pending_waiting_and_requested_pushes_suppress_pull_request(self) -> None:
        for status in ("pending", "waiting", "requested"):
            with self.subTest(status=status):
                result = run_route(
                    event_name="pull_request",
                    push_runs="101\t11975\thttps://example.test/push/101",
                    push_run_status=status,
                )

                self.assertEqual(result.should_run, "false")

    def test_unknown_push_status_does_not_suppress_pull_request(self) -> None:
        result = run_route(
            event_name="pull_request",
            push_runs="101\t11975\thttps://example.test/push/101",
            push_run_status="mystery",
        )

        self.assertEqual(result.should_run, "true")

    def test_pull_request_retries_until_push_run_is_visible(self) -> None:
        result = run_route(
            event_name="pull_request",
            push_runs="101\t11975\thttps://example.test/push/101",
            push_runs_after_query=2,
            push_run_status="queued",
        )

        self.assertEqual(result.should_run, "false")
        run_queries = [
            call
            for call in result.gh_calls
            if "actions/workflows/ci.yml/runs" in call
        ]
        self.assertGreaterEqual(len(run_queries), 2)

    def test_pull_request_runs_after_retry_when_no_push_appears(self) -> None:
        result = run_route(event_name="pull_request")

        self.assertEqual(result.should_run, "true")
        run_queries = [
            call
            for call in result.gh_calls
            if "actions/workflows/ci.yml/runs" in call
        ]
        self.assertEqual(len(run_queries), 10)

    def test_plan_only_push_does_not_suppress_pull_request(self) -> None:
        result = run_route(
            event_name="pull_request",
            push_runs="101\t11975\thttps://example.test/push/101",
            has_active_matrix="false",
        )

        self.assertEqual(result.should_run, "true")

    def test_later_active_push_suppresses_pull_request(self) -> None:
        result = run_route(
            event_name="pull_request",
            push_runs=(
                "101\t11975\thttps://example.test/push/101\n"
                "202\t11976\thttps://example.test/push/202"
            ),
            active_matrix_run_ids="202",
        )

        self.assertEqual(result.should_run, "false")
        self.assertTrue(any("actions/runs/101/jobs" in call for call in result.gh_calls))
        self.assertTrue(any("actions/runs/202/jobs" in call for call in result.gh_calls))

    def test_push_query_failure_runs_pull_request(self) -> None:
        result = run_route(event_name="pull_request", run_query_exit="1")

        self.assertEqual(result.should_run, "true")
        self.assertIn("Failed to query matching branch push runs", result.stdout)

    def test_push_job_query_failure_runs_pull_request(self) -> None:
        result = run_route(
            event_name="pull_request",
            push_runs="101\t11975\thttps://example.test/push/101",
            job_query_exit="1",
        )

        self.assertEqual(result.should_run, "true")
        self.assertIn("Failed to inspect branch push run", result.stdout)

    def test_push_cancelled_before_route_decision_does_not_suppress_pull_request(
        self,
    ) -> None:
        result = run_route(
            event_name="pull_request",
            push_runs="101\t11975\thttps://example.test/push/101",
            has_active_matrix="true",
            push_run_is_usable="false",
        )

        self.assertEqual(result.should_run, "true")
        self.assertTrue(
            any(
                "actions/runs/101" in call and "/jobs" not in call
                for call in result.gh_calls
            )
        )

    def test_push_recheck_failure_runs_pull_request(self) -> None:
        result = run_route(
            event_name="pull_request",
            push_runs="101\t11975\thttps://example.test/push/101",
            has_active_matrix="true",
            push_run_query_exit="1",
        )

        self.assertEqual(result.should_run, "true")
        self.assertIn("Failed to recheck branch push run", result.stdout)

    def test_any_push_recheck_failure_overrides_another_reusable_run(self) -> None:
        result = run_route(
            event_name="pull_request",
            push_runs=(
                "101\t11975\thttps://example.test/push/101\n"
                "202\t11976\thttps://example.test/push/202"
            ),
            push_run_query_fail_ids="202",
            push_run_status="in_progress",
        )

        self.assertEqual(result.should_run, "true")
        self.assertIn("Failed to recheck branch push run #11976", result.stdout)

    def test_fork_pull_request_runs_without_querying_base_pushes(self) -> None:
        result = run_route(
            event_name="pull_request",
            head_repository="contributor/tgoskits",
        )

        self.assertEqual(result.should_run, "true")
        self.assertEqual(result.gh_calls, [])


class StaleRunCancellationTests(unittest.TestCase):
    def test_stuck_stale_run_is_force_cancelled(self) -> None:
        result = run_cancellation()

        self.assertTrue(
            any("actions/runs/101/cancel" in call for call in result.gh_calls)
        )
        self.assertTrue(
            any("actions/runs/101/force-cancel" in call for call in result.gh_calls)
        )

    def test_pull_request_cancels_only_older_matching_head_runs(self) -> None:
        result = run_cancellation(
            event_name="pull_request",
            pr_number="2078",
            pr_head_ref="feat/axvisor-ai-rtos-integration",
            pr_head_repository_id="1329374417",
            runs=[
                fake_run(
                    run_id=101,
                    run_number=100,
                    event="pull_request",
                    head_branch="feat/axvisor-ai-rtos-integration",
                    head_repository_id=1329374417,
                ),
                fake_run(
                    run_id=102,
                    run_number=101,
                    event="pull_request",
                    head_branch="another-branch",
                    head_repository_id=1329374417,
                ),
                fake_run(
                    run_id=103,
                    run_number=102,
                    event="pull_request",
                    head_branch="feat/axvisor-ai-rtos-integration",
                    head_repository_id=999,
                ),
                fake_run(
                    run_id=104,
                    run_number=103,
                    event="push",
                    head_branch="feat/axvisor-ai-rtos-integration",
                    head_repository_id=1329374417,
                ),
                fake_run(
                    run_id=105,
                    run_number=200,
                    event="pull_request",
                    head_branch="feat/axvisor-ai-rtos-integration",
                    head_repository_id=1329374417,
                ),
                fake_run(
                    run_id=106,
                    run_number=104,
                    event="pull_request",
                    head_branch="feat/axvisor-ai-rtos-integration",
                    head_repository_id=1329374417,
                    pull_request_number=999,
                ),
            ],
        )

        cancelled_run_ids = cancelled_runs(result)
        self.assertEqual(cancelled_run_ids, {101})

    def test_pull_request_number_match_remains_supported(self) -> None:
        result = run_cancellation(
            event_name="pull_request",
            pr_number="2078",
            pr_head_ref="current-branch",
            pr_head_repository_id="42",
            runs=[
                fake_run(
                    run_id=107,
                    run_number=100,
                    event="pull_request",
                    head_branch="historical-branch-name",
                    head_repository_id=99,
                    pull_request_number=2078,
                )
            ],
        )

        self.assertEqual(cancelled_runs(result), {107})


class RouteResult:
    def __init__(
        self,
        output: str,
        summary: str,
        stdout: str,
        stderr: str,
        gh_calls: list[str],
    ):
        self.output = output
        self.summary = summary
        self.stdout = stdout
        self.stderr = stderr
        self.gh_calls = gh_calls

    @property
    def should_run(self) -> str:
        outputs = dict(line.split("=", maxsplit=1) for line in self.output.splitlines())
        return outputs["should_run"]


def run_route(
    *,
    event_name: str,
    head_repository: str = "rcore-os/tgoskits",
    push_runs: str = "",
    has_active_matrix: str = "false",
    active_matrix_run_ids: str = "",
    push_run_is_usable: str = "true",
    push_run_status: str = "completed",
    push_run_query_exit: str = "0",
    push_run_query_fail_ids: str = "",
    run_query_exit: str = "0",
    job_query_exit: str = "0",
    push_runs_after_query: int = 1,
) -> RouteResult:
    script = route_script()
    with tempfile.TemporaryDirectory() as temp_dir_name:
        temp_dir = Path(temp_dir_name)
        bin_dir = temp_dir / "bin"
        bin_dir.mkdir()
        fake_gh = bin_dir / "gh"
        fake_gh.write_text(FAKE_GH, encoding="utf-8")
        fake_gh.chmod(0o755)
        fake_sleep = bin_dir / "sleep"
        fake_sleep.write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
        fake_sleep.chmod(0o755)

        output_file = temp_dir / "output"
        summary_file = temp_dir / "summary"
        gh_log = temp_dir / "gh.log"
        env = os.environ.copy()
        env.update(
            {
                "EVENT_NAME": event_name,
                "GITHUB_OUTPUT": str(output_file),
                "GITHUB_REPOSITORY": "rcore-os/tgoskits",
                "GITHUB_STEP_SUMMARY": str(summary_file),
                "HEAD_REPOSITORY": head_repository,
                "HEAD_SHA": "fc2a957ef330a39ef673d7364db1909fdbfe2821",
                "PATH": f"{bin_dir}{os.pathsep}{env['PATH']}",
                "PR_HEAD_REF": "fix/qemu-forward-progress",
                "FAKE_ACTIVE_MATRIX_RUN_IDS": active_matrix_run_ids,
                "FAKE_GH_LOG": str(gh_log),
                "FAKE_HAS_ACTIVE_MATRIX": has_active_matrix,
                "FAKE_JOB_QUERY_EXIT": job_query_exit,
                "FAKE_PUSH_RUNS": push_runs,
                "FAKE_PUSH_RUN_IS_USABLE": push_run_is_usable,
                "FAKE_PUSH_RUN_STATUS": push_run_status,
                "FAKE_PUSH_RUN_QUERY_EXIT": push_run_query_exit,
                "FAKE_PUSH_RUN_QUERY_FAIL_IDS": push_run_query_fail_ids,
                "FAKE_RUN_QUERY_EXIT": run_query_exit,
                "FAKE_PUSH_RUNS_AFTER_QUERY": str(push_runs_after_query),
                "FAKE_STATE_DIR": str(temp_dir),
            }
        )
        completed = subprocess.run(
            ["bash", "-c", script],
            cwd=WORKSPACE_ROOT,
            env=env,
            capture_output=True,
            text=True,
            check=False,
        )
        if completed.returncode != 0:
            raise AssertionError(
                f"route script failed with {completed.returncode}:\n{completed.stderr}"
            )
        return RouteResult(
            output_file.read_text(encoding="utf-8"),
            summary_file.read_text(encoding="utf-8")
            if summary_file.exists()
            else "",
            completed.stdout,
            completed.stderr,
            gh_log.read_text(encoding="utf-8").splitlines()
            if gh_log.exists()
            else [],
        )


def route_script() -> str:
    return workflow_step_script("Route duplicate events")


def run_cancellation(
    *,
    event_name: str = "push",
    ref_name: str = "fix/qemu-forward-progress",
    pr_number: str = "",
    pr_head_ref: str = "",
    pr_head_repository_id: str = "",
    runs: list[dict[str, object]] | None = None,
) -> RouteResult:
    script = workflow_step_script("Cancel older queued or running runs")
    if runs is None:
        runs = [
            fake_run(
                run_id=101,
                run_number=100,
                event="push",
                head_branch=ref_name,
                head_repository_id=1,
            )
        ]
    with tempfile.TemporaryDirectory() as temp_dir_name:
        temp_dir = Path(temp_dir_name)
        bin_dir = temp_dir / "bin"
        bin_dir.mkdir()
        fake_gh = bin_dir / "gh"
        fake_gh.write_text(FAKE_CANCEL_GH, encoding="utf-8")
        fake_gh.chmod(0o755)
        fake_sleep = bin_dir / "sleep"
        fake_sleep.write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
        fake_sleep.chmod(0o755)

        gh_log = temp_dir / "gh.log"
        env = os.environ.copy()
        env.update(
            {
                "CURRENT_RUN_NUMBER": "200",
                "EVENT_NAME": event_name,
                "FAKE_CANCEL_RUNS": json.dumps(runs),
                "FAKE_GH_LOG": str(gh_log),
                "FAKE_RECHECK_STATUS": "queued",
                "GITHUB_REPOSITORY": "rcore-os/tgoskits",
                "PATH": f"{bin_dir}{os.pathsep}{env['PATH']}",
                "PR_HEAD_REF": pr_head_ref,
                "PR_HEAD_REPOSITORY_ID": pr_head_repository_id,
                "PR_NUMBER": pr_number,
                "REF_NAME": ref_name,
            }
        )
        completed = subprocess.run(
            ["bash", "-c", script],
            cwd=WORKSPACE_ROOT,
            env=env,
            capture_output=True,
            text=True,
            check=False,
        )
        if completed.returncode != 0:
            raise AssertionError(
                f"cancellation script failed with {completed.returncode}:\n"
                f"{completed.stderr}"
            )
        return RouteResult(
            "",
            "",
            completed.stdout,
            completed.stderr,
            gh_log.read_text(encoding="utf-8").splitlines(),
        )


def fake_run(
    *,
    run_id: int,
    run_number: int,
    event: str,
    head_branch: str,
    head_repository_id: int,
    pull_request_number: int | None = None,
) -> dict[str, object]:
    pull_requests = (
        [] if pull_request_number is None else [{"number": pull_request_number}]
    )
    return {
        "event": event,
        "head_branch": head_branch,
        "head_repository": {"id": head_repository_id},
        "html_url": f"https://example.test/runs/{run_id}",
        "id": run_id,
        "pull_requests": pull_requests,
        "run_number": run_number,
        "status": "queued",
    }


def cancelled_runs(result: RouteResult) -> set[int]:
    return {
        int(call.split("actions/runs/", maxsplit=1)[1].split("/cancel", maxsplit=1)[0])
        for call in result.gh_calls
        if "/cancel" in call and "/force-cancel" not in call
    }


def workflow_step_script(step_name: str) -> str:
    return workflow_step_script_in(
        CI_WORKFLOW.read_text(encoding="utf-8"), step_name
    )


def workflow_step_script_in(workflow: str, step_name: str) -> str:
    step = named_step_block(workflow, step_name)
    lines = step.splitlines()
    run_index = next(
        index for index, line in enumerate(lines) if line.strip() == "run: |"
    )
    return textwrap.dedent("\n".join(lines[run_index + 1 :]))


def run_result_summary_step(
    script: str, **env_overrides: str
) -> subprocess.CompletedProcess:
    """Execute a workflow's result-summary step against a temporary summary.

    The step only reads stage results from the environment and appends to
    ``GITHUB_STEP_SUMMARY``, so a local bash run reproduces the workflow's exit
    status without touching any external state.
    """
    with tempfile.TemporaryDirectory() as temp_dir_name:
        summary = Path(temp_dir_name) / "summary"
        env = os.environ.copy()
        env.update(
            {
                "GITHUB_STEP_SUMMARY": str(summary),
                "TITLE": "fixture",
                "REVISION_LABEL": "tested revision",
                "PLAN_RESULT": "success",
                "CHECKS_RESULT": "success",
                "REVISION": "fixture",
            }
        )
        env.update(env_overrides)
        # GitHub runs `run:` steps with `bash -e`, so a failing `test` aborts
        # the step even though the script does not set errexit itself.
        return subprocess.run(
            ["bash", "-e", "-c", script],
            cwd=WORKSPACE_ROOT,
            env=env,
            capture_output=True,
            text=True,
            check=False,
        )


FAKE_GH = r'''#!/usr/bin/env python3
import os
import sys
from pathlib import Path


arguments = " ".join(sys.argv[1:])
with Path(os.environ["FAKE_GH_LOG"]).open("a", encoding="utf-8") as log:
    log.write(arguments + "\n")

if "actions/workflows/ci.yml/runs" in arguments:
    query_count_file = Path(os.environ["FAKE_STATE_DIR"]) / "run-query-count"
    query_count = (
        int(query_count_file.read_text(encoding="utf-8"))
        if query_count_file.exists()
        else 0
    ) + 1
    query_count_file.write_text(str(query_count), encoding="utf-8")
    if query_count >= int(os.environ["FAKE_PUSH_RUNS_AFTER_QUERY"]):
        print(os.environ["FAKE_PUSH_RUNS"])
    sys.exit(int(os.environ["FAKE_RUN_QUERY_EXIT"]))
if "/actions/runs/" in arguments and "/jobs" in arguments:
    run_id = arguments.split("/actions/runs/", maxsplit=1)[1].split("/", maxsplit=1)[0]
    active_run_ids = os.environ["FAKE_ACTIVE_MATRIX_RUN_IDS"].split(",")
    if run_id in active_run_ids or os.environ["FAKE_HAS_ACTIVE_MATRIX"] == "true":
        print("501")
    sys.exit(int(os.environ["FAKE_JOB_QUERY_EXIT"]))
if "/actions/runs/" in arguments:
    run_id = arguments.split("/actions/runs/", maxsplit=1)[1].split()[0]
    print(
        f'{os.environ["FAKE_PUSH_RUN_STATUS"]}\t'
        f'{os.environ["FAKE_PUSH_RUN_IS_USABLE"]}'
    )
    if run_id in os.environ["FAKE_PUSH_RUN_QUERY_FAIL_IDS"].split(","):
        sys.exit(1)
    sys.exit(int(os.environ["FAKE_PUSH_RUN_QUERY_EXIT"]))

print(f"unexpected gh invocation: {arguments}", file=sys.stderr)
sys.exit(2)
'''


FAKE_CANCEL_GH = r'''#!/usr/bin/env python3
import json
import os
import re
import subprocess
import sys
from pathlib import Path


arguments = " ".join(sys.argv[1:])
with Path(os.environ["FAKE_GH_LOG"]).open("a", encoding="utf-8") as log:
    log.write(arguments + "\n")

if "actions/workflows/ci.yml/runs?status=" in arguments:
    status = re.search(r"status=([^& ]+)", arguments).group(1)
    runs = [
        run
        for run in json.loads(os.environ["FAKE_CANCEL_RUNS"])
        if run["status"] == status
    ]
    jq_index = sys.argv.index("--jq")
    completed = subprocess.run(
        ["jq", "-r", sys.argv[jq_index + 1]],
        input=json.dumps({"workflow_runs": runs}),
        capture_output=True,
        text=True,
        check=False,
    )
    sys.stdout.write(completed.stdout)
    sys.stderr.write(completed.stderr)
    sys.exit(completed.returncode)

cancel_match = re.search(r"actions/runs/(\d+)/(?:force-)?cancel", arguments)
if cancel_match:
    sys.exit(0)

run_match = re.search(r"actions/runs/(\d+)", arguments)
if run_match:
    print(os.environ["FAKE_RECHECK_STATUS"])
    sys.exit(0)

print(f"unexpected gh invocation: {arguments}", file=sys.stderr)
sys.exit(2)
'''


if __name__ == "__main__":
    unittest.main()
