"""Exercise the Jenkins adapter with the repository's independent catalogs."""

from contextlib import chdir
import json
import os
import shutil
import signal
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch
import xml.etree.ElementTree as ET

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "planning"))
sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "runtime"))
from layout import AGENT_POOL
import docker_run
import matrix
import resources
import run_check

ROOT = Path(__file__).resolve().parents[3]


class PipelineTest(unittest.TestCase):
    def plan(self, mode, root=ROOT, **env):
        with tempfile.TemporaryDirectory() as tmp:
            result = subprocess.run(
                [sys.executable, "scripts/jenkins/planning/matrix.py", mode, "--output", tmp],
                cwd=root, env={"PATH": os.environ["PATH"], **env}, capture_output=True, text=True,
            )
            self.assertEqual(result.returncode, 0, result.stderr)
            return [json.loads(path.read_text()) for path in Path(tmp).glob("*.json")]

    def test_standalone_catalog(self):
        # Only shared analysis helpers are available, with no Actions checkout.
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "tools/ci").mkdir(parents=True)
            for path in ("tools/ci/ci_suite.py", "tools/ci/ci_impact.py", "tools/ci/ci_suite_paths.py"):
                (root / path).symlink_to(ROOT / path)
            for path in ("scripts/jenkins/checks", "scripts/jenkins/planning"):
                shutil.copytree(ROOT / path, root / path)
            for mode in ("main", "starry-apps", "axvisor-nightly", "benchmarks"):
                with self.subTest(mode=mode):
                    self.assertTrue(self.plan(mode, root=root))

            # A handoff manifest in the checkout cannot narrow a standalone build.
            handoff = root / ".github/ci/jenkins.toml"
            handoff.parent.mkdir(parents=True)
            rows = self.plan("main", root=root)
            phases = {row["phase"]: row["id"] for row in rows}
            handoff.write_text("[checks]\n" + "".join(f'{phase} = ["{key}"]\n' for phase, key in phases.items()))
            for hybrid in ("", "full"):
                output = subprocess.check_output(
                    [sys.executable, "scripts/jenkins/planning/plan.py"], cwd=root, text=True,
                    env=dict(PATH=os.environ["PATH"], PLAN_MODE="main", TG_HYBRID_PLAN=hybrid),
                )
                expected = set(phases.values()) if hybrid else {row["id"] for row in rows}
                self.assertEqual({line.split("\t")[1] for line in output.splitlines()}, expected)

            # Retain the builder but remove all measurements from this fixture.
            for file in (root / "scripts/jenkins/checks/benchmarks").rglob("*.toml"):
                if file.relative_to(root).as_posix() != "scripts/jenkins/checks/benchmarks/starry/host.toml":
                    file.unlink()
            (root / "scripts/jenkins/checks/benchmarks/extra.toml").write_text('[[check]]\ncommand = "run-bench"\n')
            self.assertEqual([r["command"] for r in self.plan("benchmarks", root=root)], ["run-bench"])
            nightly = root / "scripts/jenkins/checks/apps/axvisor"
            commands = {
                "test-suit/arceos/boards": 'cargo xtask arceos test board --board demo-board --test-case boot --server "$OSTOOL_SERVER"',
                "test-suit/starryos/network": "cargo xtask starry test qemu --arch riscv64 --test-case sample",
            }
            for name, command in commands.items():
                with (root / f"scripts/jenkins/checks/{name}.toml").open("a") as f:
                    f.write(f'\n[[check]]\ncommand = {json.dumps(command)}\n')
            (nightly / "extra.toml").write_text('[[check]]\ncommand = "run-extra"\n')
            by_command = {r["command"]: r for r in self.plan("main", root=root)}
            board = by_command[commands["test-suit/arceos/boards"]]
            self.assertIn("board", board["runs_on"])
            self.assertEqual(board["phase"], "arceos")
            qemu = by_command[commands["test-suit/starryos/network"]]
            self.assertEqual(qemu["phase"], "starry")
            self.assertEqual(qemu["label"], AGENT_POOL)
            self.assertNotEqual(board["id"], qemu["id"])
            self.assertEqual(qemu["name"], qemu["id"])
            nightly_rows = self.plan("axvisor-nightly", root=root)
            extra = next(r for r in nightly_rows if r["command"] == "run-extra")
            self.assertEqual(extra["timeout_minutes"], 120)
            self.assertNotIn("run-extra", by_command)
            (nightly / "duplicate.toml").write_text('[[check]]\nid = "' + extra["id"] + '"\ncommand = "other"\n')
            result = subprocess.run([sys.executable, "scripts/jenkins/planning/matrix.py", "axvisor-nightly"],
                                    cwd=root, capture_output=True, text=True)
            self.assertNotEqual(result.returncode, 0)
            self.assertIn("duplicate check ID", result.stderr)

    def test_retry_pins_original_plan_and_selects_one_std_check(self):
        rows = self.plan("main")
        original = dict(PLAN_BUILD="20", PLAN_SHA="a"*40, PLAN_REQUEST="gh-42-1",
                        CI_EVENT="pull_request", TEST_SCOPE="ci", SINCE_REF="b"*40)
        current = dict(original, PLAN_BUILD="25", PLAN_REQUEST="gh-42-3")
        bundle = dict(identity=original, rows=rows)
        with patch.dict(os.environ, current):
            selected = matrix.retry_rows(bundle, "20.1.std-tests")
            self.assertEqual([r["id"] for r in selected], ["std-tests"])
            self.assertEqual(selected[0]["command"], "cargo xtask test")
            with tempfile.TemporaryDirectory() as tmp:
                folder = Path(tmp)
                row = dict(selected[0], name="private token")
                matrix.write_report(folder, dict(strategy="retry", selected=[row], skipped=[]), [row])
                public, = json.loads((folder / "selected-checks.json").read_text())
                self.assertEqual(public["name"], "std-tests")
                self.assertEqual(row["name"], "private token")
            for key, wrong in (("PLAN_SHA", "c"*40), ("PLAN_BUILD", "12"), ("SINCE_REF", ""),
                               ("PLAN_REQUEST", "gh-41-1"), ("TEST_SCOPE", "qemu"), ("CI_EVENT", "push")):
                with patch.dict(original, {key: wrong}), self.assertRaises(ValueError):
                    matrix.retry_rows(bundle, "20.1.clippy")
            with self.assertRaises(ValueError):
                matrix.retry_rows(bundle, "20.1.unknown")

    def test_main_preserves_non_cargo_and_board_checks(self):
        rows = self.plan("main")
        self.assertEqual({r["phase"] for r in rows},
                         {"static", "workspace", "arceos", "starry", "axvisor"})
        by_id = {row["id"]: row for row in rows}
        self.assertIn("python3 -m unittest discover -s scripts/jenkins/tests -v",
                      [r["command"] for r in rows if r["phase"] == "static"])
        config = by_id["ci-config"]
        self.assertEqual(config["phase"], "static")
        self.assertIn("tools/ci/check_ci_routing.py", config["command"])
        self.assertIn("discover -s tools/ci -p 'test_ci_*.py'", config["command"])
        guests = [row for row in rows if row.get("virq_guest")]
        self.assertTrue(guests)
        for row in guests:
            self.assertIn("--test vcpu_runtime --arch aarch64", row["command"])
        self.assertIn("posix-abi", by_id)
        self.assertEqual(by_id["clippy"]["command"],
                         'cargo xtask clippy --since "$SINCE_REF" --fallback-full --jobs 4')
        self.assertIn("axvisor-lvz", by_id["arceos-qemu-cpu-loongarch64"]["container_image"])
        self.assertNotIn("axvisor-qemu-svm-x86-64", by_id)
        with tempfile.TemporaryDirectory() as home, patch.dict(os.environ, CARGO_HOME=home, clear=True):
            os.environ["PATH"] = os.defpath
            for key in ("std-tests", "axloader-qemu-x86-64"):
                with patch.dict(os.environ):
                    probe = ('test "$CARGO_PROFILE_TEST_DEBUG" = line-tables-only && '
                             'test -z "${CARGO_PROFILE_RELEASE_DEBUG+x}${CARGO_PROFILE_TEST_DEBUG_ASSERTIONS+x}"')
                    self.assertEqual(run_check.execute(dict(by_id[key], command=probe)), 0)
                    os.environ["CARGO_PROFILE_TEST_DEBUG"] = "2"
                    probe = 'test "$CARGO_PROFILE_TEST_DEBUG" = 2'
                    self.assertEqual(run_check.execute(dict(by_id[key], command=probe)), 0)
            row = by_id["starry-qemu-riscv64"]
            for case in (row, dict(row, id="suite-openrc", template=row["id"])):
                with patch.dict(os.environ):
                    self.assertEqual(run_check.execute(dict(case, command='test "$AXBUILD_DISABLE_ROOTFS_CACHE" = 1')), 0)
            kernel = by_id["starry-ktest-riscv64"]
            self.assertEqual(run_check.execute(dict(kernel, command='test -z "${AXBUILD_DISABLE_ROOTFS_CACHE+x}"')), 0)
            probe = 'test "$CARGO_PROFILE_DEV_DEBUG" = 0 && test -z "${CARGO_PROFILE_RELEASE_DEBUG+x}"'
            self.assertEqual(run_check.execute(dict(row, command=probe)), 0)
            os.environ["CARGO_PROFILE_DEV_DEBUG"] = "1"
            self.assertEqual(run_check.execute(dict(row, command='test "$CARGO_PROFILE_DEV_DEBUG" = 1')), 0)
            os.environ["OUT"] = home
            probe = 'test "$TG_EXECUTION_DIR" = "$OUT"'
            self.assertEqual(run_check.execute(dict(by_id["clippy"], command=probe)), 0)
        for row in rows:
            self.assertNotIn("require_kvm", row)
            self.assertEqual(row["label"], AGENT_POOL)
        self.assertEqual(len(rows), len(by_id))
        self.assertTrue(all(0 < r["timeout_minutes"] <= (60 if r["phase"] == "static" else 120)
                            for r in rows))
        boards = [r for r in rows if "board" in r["runs_on"]]
        self.assertTrue(boards)
        for row in boards:
            self.assertTrue(row["board_events"], row["id"])
            self.assertEqual(row["command"].count('--server "$OSTOOL_SERVER"'), 1, row["id"])
        for row in rows:
            if " test board " in row["command"]:
                self.assertIn("board", row["runs_on"], row["id"])

    def test_preflight_tool_reuse_and_fallback(self):
        row = next(r for r in self.plan("main") if r["id"] == "starry-qemu-aarch64")
        with tempfile.TemporaryDirectory() as tmp, chdir(tmp), patch.dict(
                os.environ, PATH=os.defpath, CARGO_HOME=tmp, clear=True):
            cargo = Path("bin/cargo")
            cargo.parent.mkdir()
            cargo.write_text('#!/bin/bash\necho "cargo $*" >> calls\n')
            cargo.chmod(0o755)
            binary = Path("target/jenkins/prepared/tg-xtask")
            binary.parent.mkdir(parents=True)
            lint = dict(row, phase="static", id="sync-lint", command="true")
            self.assertEqual(run_check.execute(lint), 0)
            self.assertFalse(binary.exists())
            self.assertEqual(run_check.execute(dict(lint, command="exit 7")), 7)
            build = dict(lint, id="bench-starry-build-xtask", phase="starry_build")
            self.assertNotEqual(run_check.execute(build), 0)
            command = 'cargo xtask starry --arch "$STARRY_APK_REGION"\ncargo metadata'
            os.environ["STARRY_APK_REGION"] = "aarch64"
            def execute():
                Path("calls").write_text("")
                status = run_check.execute(dict(row, command=command))
                return status, Path("calls").read_text().splitlines()
            fallback = (0, ["cargo xtask starry --arch aarch64", "cargo metadata"])
            self.assertEqual(execute(), fallback)
            binary.write_text("#!/bin/bash\nexit 127\n")
            self.assertEqual(execute(), fallback)
            binary.write_text('#!/bin/bash\n[[ "$1" == --help ]] && exit 0\necho "$*" >> calls\n')
            self.assertEqual(execute(), (0, ["starry --arch aarch64", "cargo metadata"]))
            # A cross-node restore can lose the executable bit.
            binary.chmod(0o644)
            benchmark = dict(row, phase="starry_performance", command=f"{binary} starry app qemu")
            self.assertEqual(run_check.execute(benchmark), 0)
            self.assertEqual(Path("calls").read_text().splitlines()[-1], "starry app qemu")
            with binary.open("a") as stream:
                stream.write("exit 9\n")
            self.assertEqual(execute(), (9, ["starry --arch aarch64"]))

    def test_disabled_board_templates_can_be_enabled(self):
        # Validate opt-in templates in a disposable catalog without reserving any board.
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            shutil.copytree(ROOT / "scripts/jenkins/checks", root / "scripts/jenkins/checks")
            for file in (root / "scripts/jenkins/checks").rglob("boards.toml"):
                lines = file.read_text().splitlines()
                enabled = False
                for i, line in enumerate(lines):
                    if line in ("# [[check]]", "[[check]]"):
                        enabled = line.startswith("#")
                    if enabled and line.startswith("#"):
                        lines[i] = line[1:].removeprefix(" ")
                file.write_text("\n".join(lines) + "\n")
            with patch.object(matrix, "ROOT", root):
                for mode in ("main", "axvisor-nightly", "benchmarks"):
                    with self.subTest(mode=mode):
                        checks = matrix.catalog(mode)
                        for item in checks:
                            if not item.get("board"):
                                continue
                            self.assertEqual(item["command"].count('--server "$OSTOOL_SERVER"'), 1, item["id"])
                            for suite in item.get("suite", []):
                                if suite["kind"] == "ktest-board":
                                    for key in ("config", "board_config"):
                                        self.assertTrue((ROOT / suite[key]).is_file(), suite[key])

    def test_board_command_validation(self):
        command = "cargo xtask starry test board --board a"
        check = dict(id="board", phase="starry", board=True, timeout_minutes=30)
        matrix.validate([dict(check, command="cargo xtask image pull rootfs && " + command)])
        matrix.validate([dict(check, board=False, command="echo xtask board; cargo xtask starry test qemu --arch riscv64")])
        with self.assertRaisesRegex(ValueError, "board"):
            matrix.validate([dict(check, command=command + "; echo release#1; " + command)])
        with self.assertRaisesRegex(ValueError, "board"):
            matrix.validate([dict(check, command=command, board=False)])
        with self.assertRaisesRegex(ValueError, "board"):
            matrix.validate([dict(check, command="cargo xtask axvisor test board --board a")])
        for script in (command + " && cargo --quiet xtask starry test board --board b",
                       command + " && cargo +nightly xtask starry test board --board b",
                       command + " && cargo --unknown xtask starry test board --board b",
                       command + " && env FOO=1 " + command, command + "\nFOO=bar " + command,
                       command + " && env -u FOO " + command, command[:-1] + '"$BOARD"',
                       command + " && " + command, command + ",b", command + " --board=b",
                       "cargo xtask starry test board"):
            with self.subTest(script=script), self.assertRaisesRegex(ValueError, "board"):
                matrix.validate([dict(check, command=script)])
        with self.assertRaisesRegex(ValueError, "board"):
            matrix.validate([dict(check, phase="arceos", command="cargo xtask arceos test board --board=a,b")])

    def test_board_server_and_logs(self):
        [row] = self.plan("main", TEST_SCOPE="sg2002")
        with tempfile.TemporaryDirectory() as tmp:
            cargo = Path(tmp) / "bin/cargo"
            cargo.parent.mkdir()
            cargo.write_text("""#!/bin/bash
printf '%s\\n' "$@" > "$CARGO_HOME/args"
echo "$OSTOOL_SERVER" >&2
echo board.example.invalid
exit 7
""")
            cargo.chmod(0o700)
            env = {"PATH": os.environ["PATH"], "CARGO_HOME": tmp, "OUT": tmp}
            record = Path(tmp) / "check.json"
            record.write_text(json.dumps(row))

            def run():
                return subprocess.run([sys.executable, "scripts/jenkins/runtime/run_check.py",
                                       record, "--inside"], text=True,
                                      capture_output=True, env=env)

            args = Path(tmp) / "args"
            self.assertNotEqual(run().returncode, 0)
            self.assertFalse(args.exists())
            env["OSTOOL_SERVER"] = "https://board.example.invalid:2999"
            result = run()
            self.assertEqual(result.returncode, 7)
            argv = args.read_text().splitlines()
            self.assertEqual(argv.count("--server"), 1)
            self.assertEqual(argv[argv.index("--server") + 1], env["OSTOOL_SERVER"])
            self.assertNotIn("board.example.invalid", result.stdout + result.stderr)

    def test_board_events_and_command_status_both_gate_junit(self):
        [row] = self.plan("main", TEST_SCOPE="sg2002")
        with tempfile.TemporaryDirectory() as tmp:
            out = Path(tmp)
            record = out / "check.json"
            env = dict(PATH=os.environ["PATH"], CARGO_HOME=tmp, OUT=tmp,
                       OSTOOL_SERVER="https://lab.invalid", JOB_KEY="checks/demo", DURATION="2", NODE_NAME="qcls1-03")
            record.write_text(json.dumps(row))

            def event(name, status, total=1):
                return json.dumps(dict(name=name, status=status, total=total)) + "\n"

            def publish(events, exit_code=0, stopped_by=""):
                (out / "events.jsonl").unlink(missing_ok=True)
                (out / "report.xml").unlink(missing_ok=True)
                if events is not None:
                    (out / "events.jsonl").write_text(events)
                result = subprocess.run(
                    [sys.executable, "scripts/jenkins/reports/junit.py", record],
                    env=dict(env, RUN_STATUS=str(exit_code), STOPPED_BY=stopped_by), capture_output=True, text=True,
                )
                report = ET.parse(out / "report.xml").getroot()
                return result.returncode, report

            boot = "boot/licheerv-nano-sg2002"
            for wrong in ("boot/visionfive2", "other/licheerv-nano-sg2002", "boot"):
                with self.subTest(wrong=wrong):
                    code, report = publish(event(wrong, "running") + event(wrong, "passed"))
                    self.assertNotEqual(code, 0)
                    self.assertIn("mismatch", report.find("testcase/failure").get("message"))
            start = event(boot, "running")
            passed = event(boot, "passed")
            self.assertEqual(publish(start + passed)[0], 0)
            for incomplete in (None, "", start):
                with self.subTest(interrupted=incomplete):
                    code, report = publish(incomplete, -1)
                    self.assertNotEqual(code, 0)
                    self.assertEqual(report.get("failures"), "1")
                    failure = report.find("testcase/failure")
                    self.assertIn("interrupted or timed out", failure.get("message"))
                    self.assertTrue(failure.get("message").endswith("[node=qcls1-03]"))
            # A sibling stopped this check before it could finish its board events.
            code, report = publish(start, -1, "other-check")
            self.assertNotEqual(code, 0)
            self.assertEqual(report.get("failures"), "0")
            self.assertEqual(report.get("skipped"), "1")
            self.assertIn("other-check", report.find("testcase/skipped").get("message"))
            self.assertEqual(publish(start, 1, "other-check")[1].get("failures"), "1")
            for invalid in (None, "", start, passed, start + passed + passed, "bad-json",
                            start + event(boot, "passed", 2),
                            event(boot, "running", 2) + event(boot, "passed", 2),
                            start + event("other", "passed"), start + event(boot, "failed")):
                with self.subTest(events=invalid):
                    code, report = publish(invalid)
                    self.assertNotEqual(code, 0)
                    self.assertIsNotNone(report.find("testcase/failure"))
            code, report = publish(start + event(boot, "skipped"))
            self.assertNotEqual(code, 0)
            self.assertEqual(report.get("skipped"), "1")
            self.assertIsNotNone(report.find("testcase/skipped"))
            self.assertEqual([report.get(k) for k in ("tests", "failures")], ["2", "1"])
            self.assertIn("No board group executed", report.find("testcase/failure").get("message"))
            code, report = publish(start + passed, 7)
            self.assertNotEqual(code, 0)
            self.assertIsNotNone(report.find("testcase/failure"))

            (out / "test.log").write_text(
                "[ 25.44 1:4294967360 starry_kernel::task::signal:944] "
                "Synchronous-exception fatal signal SIGILL on tid=2\n")
            code, report = publish(start + event(boot, "failed"), 1)
            self.assertEqual(code, 1)
            self.assertEqual(report.find("testcase/failure").get("message"),
                             "Board group failed (SIGILL) [node=qcls1-03]")

            (out / "test.log").write_text(
                "failed: board/nuc/linux: serial websocket cleanup failed: "
                "ostool-server serial websocket error: private host: "
                "shell check sequence ended before shell_check_steps[0] completed\n")
            code, report = publish(start + event(boot, "failed"), 1)
            self.assertEqual(code, 1)
            self.assertEqual(report.find("testcase/failure").get("message"),
                             "Board group failed (serial connection failed) [node=qcls1-03]")

            (out / "test.log").write_text(
                "ARCEOS_PANIC_EMERGENCY\n"
                "backend console cleanup failed: ostool-server serial websocket error: "
                "Fail pattern matched 'panic'\n")
            code, report = publish(start + event(boot, "failed"), 1)
            self.assertEqual(code, 1)
            self.assertEqual(report.find("testcase/failure").get("message"),
                             "Board group failed [node=qcls1-03]")

            [vision] = self.plan("main", TEST_SCOPE="visionfive2")
            env.update(PUBLIC_CHECK="true", CONTROL_DIR=tmp)
            record.write_text(json.dumps(vision))
            boot = "boot/visionfive2"
            events = (event(boot, "running", 2) + event("wifi/visionfive2", "running", 2)
                      + event("wifi/visionfive2", "skipped", 2) + event(boot, "passed", 2))
            code, report = publish(events)
            self.assertEqual(code, 0)
            self.assertEqual([report.get(k) for k in ("tests", "failures", "skipped")], ["2", "0", "1"])
            self.assertIsNotNone(report.find("testcase[@name='wifi/visionfive2']/skipped"))
            self.assertIsNotNone(report.find("testcase[@name='boot/visionfive2']"))
            self.assertEqual(report.get("time"), "2")
            self.assertFalse(any(case.get("time") for case in report.findall("testcase")))
            (out / "test.log").write_text("Synchronous-exception fatal signal SIGILL on tid=2\n")
            code, report = publish(events.replace("skipped", "failed"), 1)
            self.assertEqual(code, 1)
            note = (out / "check-note").read_text()
            self.assertIn("wifi/visionfive2", note.splitlines()[0])
            self.assertNotIn("boot/visionfive2", note)
            self.assertNotIn("SIGILL", note)
            code, report = publish(events.replace("passed", "failed"), 1)
            self.assertEqual(code, 1)
            self.assertEqual(report.find("testcase/failure").get("message"),
                             "Board group failed [node=qcls1-03]")

            vision["command"] = 'cp "$OUT/input" "$TG_EXECUTION_DIR/events.jsonl"'
            record.write_text(json.dumps(vision))
            (out / "events.jsonl").unlink()
            (out / "input").write_text(events)
            result = subprocess.run([sys.executable, "scripts/jenkins/runtime/run_check.py", record,
                                     "--inside"], env=env, capture_output=True, text=True)
            self.assertEqual(result.returncode, 0, result.stderr + result.stdout)
            self.assertEqual((out / "events.jsonl").read_text(), events)

    def test_axvisor_retries_only_transient_npm_installs(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            npm = root / "npm"
            npm.write_text("""#!/bin/sh
echo "$*" >> calls
if [ ! -e retried ]; then
    touch retried
    echo "npm error code $FIRST" >&2
    exit 152
fi
exit "$SECOND"
""")
            npm.chmod(0o700)
            row = dict(phase="axvisor", host_only=True, runs_on=[], board_events=False,
                       performance_report=False)
            for command, first, second, expected, attempts in (
                ("ci --no-audit", "ECONNRESET", 0, 0, 2),
                ("ci", "ETIMEDOUT", 17, 17, 2),
                ("ci", "EINTEGRITY", 0, 152, 1),
                ("test", "ECONNRESET", 0, 152, 1),
            ):
                with self.subTest(command=command, error=first):
                    (root / "retried").unlink(missing_ok=True)
                    (root / "calls").unlink(missing_ok=True)
                    (root / "row").write_text(json.dumps(dict(row, command=f"npm {command}")))
                    result = subprocess.run(
                        [sys.executable, ROOT / "scripts/jenkins/runtime/run_check.py", "row", "--inside"],
                        cwd=root, capture_output=True, text=True, timeout=15,
                        env=dict(PATH=tmp + ":" + os.environ["PATH"], CARGO_HOME=tmp, FIRST=first, SECOND=str(second)))
                    self.assertEqual(result.returncode, expected, result.stderr)
                    self.assertEqual((root / "calls").read_text().splitlines(), [command] * attempts)
                    if attempts == 2:
                        self.assertNotIn("npm error code", result.stderr)

    def test_required_tool_transfer_gates_successful_command(self):
        with tempfile.TemporaryDirectory() as tmp:
            env = dict(OUT=tmp, JOB_KEY="checks/bench-starry-build-xtask", RUN_STATUS="0",
                       DURATION="4", NODE_NAME="worker", XTASK_STASH_FAILED="true")
            result = subprocess.run([sys.executable, ROOT / "scripts/jenkins/reports/junit.py"], env=env)
            self.assertEqual(result.returncode, 1)
            report = ET.parse(Path(tmp, "report.xml"))
            self.assertEqual(len(report.findall("testcase")), 1)
            self.assertEqual(report.find("testcase/failure").get("message"),
                             "Infrastructure failure during xtask stash [node=worker]")

    def test_annotations_use_only_the_tested_revision(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            def git(*args):
                return subprocess.check_output(["git", *args], cwd=root, text=True).strip()
            git("init", "-q")
            src = root / "tools/example.rs"
            src.parent.mkdir()
            src.write_text("fn main() {}\n")
            git("add", "tools/example.rs")
            git("-c", "user.name=test", "-c", "user.email=test@example.org", "commit", "-qm", "fixture")
            src.write_text("changed\nextra line\n")
            (root / "test.log").write_text(
                "error[E0308]: mismatched types\n --> tools/example.rs:1:3\n" * 2
                + "warning: unrelated\n --> tools/example.rs:1:1\n"
                + "error: unrelated\n --> tools/example.rs:2:1\n"
                + "error: unrelated\n --> tools/unknown.rs:1:1\n"
                + "error: unrelated\n --> /tmp/tools/example.rs:1:1\n")
            env = dict(PATH=os.environ["PATH"], CONTROL_DIR=temp, OUT=temp, PUBLIC_CHECK="true",
                       CHECK_ID="clippy", JOB_KEY="checks/clippy", DURATION="12", RUN_STATUS="1",
                       CI_CHECKOUT_SHA=git("rev-parse", "HEAD"))
            script = ROOT / "scripts/jenkins/reports/junit.py"
            self.assertEqual(subprocess.run([sys.executable, script], cwd=root, env=env).returncode, 1)
            rows = (root / "check-note").read_text().splitlines()
            self.assertEqual([line for line in rows if line.startswith("@")], ["@E0308 tools/example.rs:1"])

    def test_public_diagnostics_only_publish_structured_test_evidence(self):
        with tempfile.TemporaryDirectory() as tmp:
            folder = Path(tmp)
            env = dict(PATH=os.environ["PATH"], OUT=tmp, CONTROL_DIR=tmp, PUBLIC_CHECK="true",
                       JOB_KEY="checks/std-tests", CHECK_ID="std-tests", DURATION="21", RUN_STATUS="1")
            log = folder / "test.log"
            script = ROOT / "scripts/jenkins/reports/junit.py"
            log.write_text("warning: unused import\n  --> tools/app/src/unrelated.rs:1:1\n"
                           "test net::tests::can_connect ... FAILED\n"
                           "thread 'net' panicked at components/net/src/test.rs:82:9:\n"
                           "Attempted to kill init! exitcode=0x0000008b\n"
                           "the secret is never public\n"
                           "error[E0308]: https://internal.invalid/secret\n"
                           "  --> tools/app/src/compiler.rs:18:8\n"
                           "failed: board/secret-one: the board preset DTB is read-only (HTTP 403 Forbidden)\n"
                           "ok: helpers\n"
                           "failed: 10.3.10.38\nfailed: ghp_abcdefghijklmnopqrstuvwxyz1234567890\n"
                           "failed: /home/worker/password\nfailed: net-driver\n")
            self.assertEqual(subprocess.run([sys.executable, script], env=env).returncode, 1)
            note = folder / "check-note"
            text = note.read_text()
            for evidence in ("net::tests::can_connect", "components/net/src/test.rs:82:9", "E0308", "net-driver",
                             "compiler.rs:18:8", "0x0000008b", "DTB is read-only", "HTTP 403", "helpers"):
                self.assertIn(evidence, text)
            self.assertNotRegex(text, r"ghp_|internal|10\.3|worker|secret|password|unrelated")
            log.write_text("test net::tests::bind ... FAILED\n"
                           "thread 'net::tests::bind' panicked at tools/app/src/test.rs:82:9:\n"
                           "the port must be reusable after guard teardown\n"
                           "left: /home/private/secret\n")
            self.assertEqual(subprocess.run([sys.executable, script], env=env).returncode, 1)
            text = note.read_text()
            self.assertIn("port not reusable after guard teardown", text.splitlines()[0])
            self.assertIn("tools/app/src/test.rs:82:9", text)
            self.assertNotIn("private", text)
            log.write_text("error[E0308]: mismatched types\n  --> components/net/src/lib.rs:15:3\n"
                           "error: could not compile `driver` due to 1 previous error\n")
            self.assertEqual(subprocess.run([sys.executable, script], env=env).returncode, 1)
            self.assertIn("E0308 mismatched types, components/net/src/lib.rs:15:3", note.read_text().splitlines()[0])

            log.write_text("ok: alpha\nok: beta\nok: gamma\nok: delta\n"
                           "test result: ok. 25 passed; 0 failed; 2 ignored; 0 measured; 3 filtered out\n"
                           "STD_TEST_TIMING package=alpha elapsed_ms=1250\n"
                           "ok: github_pat_DONOTPRINT\n")
            subprocess.run([sys.executable, script], env=dict(env, RUN_STATUS="0"), check=True)
            text = note.read_text()
            self.assertNotIn("DONOTPRINT", text)
            self.assertNotIn("can_connect", text)
            self.assertIn("25 passed, 0 failed, 2 ignored", text)
            self.assertIn("alpha, beta, delta, gamma", text)
            self.assertIn("alpha 1.25s", text)

            log.write_text("[1/2] starry qemu pid1-exit\n"
                           "panicked at kernels/starry/src/task/ops.rs:644:13:\n"
                           "Attempted to kill init! exitcode=0x00002500\n"
                           "ok: pid1-exit\n"
                           "[2/2] starry qemu system\n"
                           "panicked at kernels/starry/src/task/user.rs:83:4:\n"
                           "Attempted to kill init! exitcode=0x0000008b\n"
                           "failed: system: starry qemu test failed for case `system`\n")
            starry = dict(env, CHECK_ID="starry-qemu-riscv64", JOB_KEY="checks/starry-qemu-riscv64")
            self.assertEqual(subprocess.run([sys.executable, script], env=starry).returncode, 1)
            text = note.read_text()
            self.assertIn("case system", text.splitlines()[0])
            self.assertIn("kernels/starry/src/task/user.rs:83:4", text)
            self.assertIn("0x0000008b", text)
            self.assertNotRegex(text, r"ops\.rs|0x00002500")

            log.write_text("Cannot prepare image on qcls1-01: /private/checkout\n"
                           "Docker image preparation failed\n")
            self.assertEqual(subprocess.run([sys.executable, script], env=dict(starry, RUN_STATUS="125")).returncode, 1)
            self.assertIn("Docker image preparation failed", note.read_text().splitlines()[0])
            self.assertNotRegex(note.read_text(), r"qcls1|/private")

            log.write_text("[2/12] starry qemu kexec-abi\n"
                           "failed: kexec-abi: starry qemu test failed for case `kexec-abi`: "
                           "QEMU preflight for /private/qemu-riscv64.toml: python3 failed (exit status: 1): "
                           "missing or symlinked installation receipt: /usr/local/lib/tgoskits/qemu.version\n")
            self.assertEqual(subprocess.run([sys.executable, script], env=starry).returncode, 1)
            self.assertIn("QEMU image receipt", note.read_text().splitlines()[0])
            self.assertNotRegex(note.read_text(), r"private|/usr/local")

            log.write_text("[1/1] starry qemu system\n"
                           "Attempted to kill init! exitcode=0x0000008b\n"
                           "STARRY_SYSTEM_TEST_FAILED: /usr/bin/starry-test-suit/secret-token status=1 elapsed_s=0.000\n"
                           "STARRY_SYSTEM_TEST_FAILED: /usr/bin/starry-test-suit/ltp-syscalls-io_destroy02 status=2 elapsed_s=0.941\n"
                           "STARRY_SYSTEM_TEST_ABORTED: status=2 not_run=6 reason=case failed\n"
                           "STARRY_SYSTEM_TEST_SUMMARY: total=4 passed=3 failed=1 elapsed_s=3.124\n"
                           "STARRY_GROUPED_TEST_FAILED: one or more system tests failed\n"
                           "failed: system: starry qemu test failed for case `system`\n")
            self.assertEqual(subprocess.run([sys.executable, script], env=starry).returncode, 1)
            text = note.read_text()
            self.assertIn("ltp-syscalls-io_destroy02 (status 2, 0.941s)", text.splitlines()[0])
            self.assertIn("0x0000008b", text)
            errors, metrics = text.split("\n---\n")
            self.assertIn("3 passed, 1 failed", errors)
            self.assertIn("6 not run", errors)
            self.assertNotIn("ltp-syscalls", metrics)
            self.assertNotRegex(text, r"secret|/usr/bin")
            self.assertRegex(text.splitlines()[0], r"^[a-zA-Z0-9_./,:() -]{1,280}$")

            board = dict(env, CHECK_ID="board-linux", JOB_KEY="checks/board-linux")
            log.write_text("ARCEOS_PANIC_EMERGENCY\n"
                           "panicked at kernels/axvisor/src/run.rs:57:33:\n"
                           "failed to prepare Axvisor boot resources: install built-in guest package: "
                           "resolve guest boot asset /userdata/rootfs_overlay/guest/linux/roc-rk3568-pc: "
                           "filesystem object was not found\n"
                           "backend console cleanup failed: ostool-server serial websocket error: "
                           "Fail pattern matched 'panic'\n")
            self.assertEqual(subprocess.run([sys.executable, script], env=board).returncode, 1)
            text = note.read_text()
            self.assertIn("guest boot asset not found", text.splitlines()[0])
            self.assertIn("kernels/axvisor/src/run.rs:57:33", text.splitlines()[0])
            self.assertIn("kernel panic", text)
            self.assertIn("console cleanup warning", text)
            self.assertNotRegex(text, r"serial connection failed|/userdata")

            log.write_text("qemu-system-x86_64: -accel kvm: failed to initialize kvm: Permission denied\n")
            self.assertEqual(subprocess.run([sys.executable, script], env=board).returncode, 1)
            self.assertIn("KVM access denied", note.read_text().splitlines()[0])
            self.assertIn("L1 ERROR QEMU - KVM access denied", note.read_text())
            log.write_text("ERROR: No space left on device\n" + "\n" * 40 + "fatal: GnuTLS recv error (-110)\n")
            self.assertEqual(subprocess.run([sys.executable, script], env=board).returncode, 1)
            self.assertIn("Log markers - ERROR 2", note.read_text())
            self.assertIn("L42 ERROR TLS connection interrupted", note.read_text())
            log.write_text("npm error code ECONNRESET\nnpm error network read ECONNRESET\n"
                           "npm error private https://internal.invalid/secret\n"
                           "Error: npm ci --no-fund --no-audit in /private/agent failed with exit status: 152\n")
            self.assertEqual(subprocess.run([sys.executable, script], env=board).returncode, 1)
            self.assertIn("npm ci · ECONNRESET", note.read_text().splitlines()[0])
            self.assertNotRegex(note.read_text(), "internal|secret|private|agent")
            log.write_text("npm error code PRIVATE_CODE\nnpm error code ECONNRESET private\n")
            self.assertEqual(subprocess.run([sys.executable, script], env=board).returncode, 1)
            self.assertEqual(note.read_text().splitlines()[0], "cause unconfirmed")
            log.write_text("unexpected output from /home/private\n")
            self.assertEqual(subprocess.run([sys.executable, script], env=board).returncode, 1)
            self.assertEqual(note.read_text().splitlines()[0], "cause unconfirmed")
            self.assertEqual(subprocess.run([sys.executable, script], env=dict(board, RUN_STATUS="124")).returncode, 1)
            self.assertEqual(note.read_text().splitlines()[0], "command timed out")

    def test_failure_context_keeps_log_coordinates_and_bounds(self):
        with tempfile.TemporaryDirectory() as tmp:
            folder = Path(tmp)
            env = dict(PATH=os.environ["PATH"], OUT=tmp, CONTROL_DIR=tmp, PUBLIC_CHECK="true",
                       JOB_KEY="checks/demo", CHECK_ID="demo", DURATION="1", RUN_STATUS="1")

            def publish(lines):
                (folder / "test.log").write_text("\n".join(lines) + "\n")
                script = ROOT / "scripts/jenkins/reports/junit.py"
                self.assertEqual(subprocess.run([sys.executable, script], env=env).returncode, 1)
                return (folder / "check-note").read_text()

            lines = ["test net::case ... ok"] * 180
            lines[1] = "x" * 16384 + "error: truncated fragment"
            lines[7] = "boot_mode: uboot"
            lines[8] = "Converting ELF to BIN format..."
            lines[9] = "warning: private text"
            lines[10] = "\x1b[31merror[E0308]: mismatched types\x1b[0m"
            lines[11] = "   --> components/net/src/lib.rs:15:3"
            lines[12] = "Authorization: Bearer private"
            lines[13] = "test ghp_private ... ok"
            lines[14] = "error: could not compile `net` due to 1 previous error"
            lines[60] = "[ 1.234] [CRITICAL] internal 10.3.10.38"
            lines[100] = "thread 'task' panicked at tools/app/src/test.rs:82:9:"
            lines[101] = "assertion failed: secret"
            lines[150] = "ERROR: password private"
            text = publish(lines)
            self.assertIn("WARN 1, ERROR 3, CRITICAL 1, PANIC 1", text)
            self.assertIn("L8 boot_mode: uboot", text)
            self.assertIn("L9 Converting ELF to BIN format...", text)
            self.assertIn("L11 ERROR rustc E0308 mismatched types", text)
            self.assertIn("L12 components/net/src/lib.rs:15:3", text)
            self.assertIn("L101 PANIC tools/app/src/test.rs:82:9", text)
            self.assertNotRegex(text, r"private|secret|internal|10\.3|password|ghp_|Authorization")
            numbers = [int(line.split()[0][1:]) for line in text.splitlines() if line.startswith("L") and line[1].isdigit()]
            self.assertEqual(numbers, sorted(set(numbers)))
            self.assertTrue({1, 35, 51, 81, 91, 121} <= set(numbers))
            self.assertFalse({36, 50, 82, 90, 122, 151} & set(numbers))

            tail = publish(["test net::case ... ok"] * 31 + ["unknown private text"])
            self.assertNotIn("L1 ", tail)
            self.assertIn("L2 test net::case ... ok", tail)
            self.assertIn("L31 test net::case ... ok", tail)
            self.assertNotIn("private", tail)

            long_log = publish(["error[E0308]: mismatched types " + "private" * 5000 + " (HTTP 403 Forbidden)",
                                " --> components/net/src/lib.rs:9:4"])
            self.assertIn("rustc E0308 mismatched types", long_log)
            self.assertIn("HTTP 403", long_log)
            self.assertIn("L2 components/net/src/lib.rs:9:4", long_log)
            self.assertNotIn("private", long_log)

            env["CHECK_ID"] = "ci-config"
            failure = publish([
                "FAIL: test_topic_history (test_ci_push_base.PushBaseTests.test_topic_history) (private='value')",
                '  File "/home/private/tools/ci/test_ci_push_base.py", line 278, in test_topic_history',
                "AssertionError: private values differ",
                "ERROR: test_token (test_ignored.Example.test_token)",
                '  File "/home/private/scripts/jenkins/tests/test_token.py", line 3, in test_token',
            ])
            self.assertIn("test_topic_history", failure.splitlines()[0])
            self.assertIn("tools/ci/test_ci_push_base.py:278", failure)
            self.assertNotIn("private", failure)
            self.assertNotIn("token", failure)

            env["CHECK_ID"] = "clippy"
            clippy = publish(["CLIPPY_PROGRESS 1/1 FAIL net worker=1 workers=1 check=1 elapsed_ms=1200"])
            self.assertIn("L1 ERROR Clippy net", clippy)

            env["CHECK_ID"] = "axvisor-qemu-ipi-riscv64"
            case = "qemu/riscv64/aplic-passthrough"
            failure = (f"failed: {case}: axvisor qemu test failed for case `{case}`: "
                       r"Fail pattern matched '(?m)^APLIC_PASSTHROUGH_FAILED\s*$': /home/private")
            summary = ["axvisor qemu test summary:", "PASS qemu/riscv64/smoke (178.24s)",
                       f"FAIL {case} (59.91s)", "result: 1/2 case(s) passed"]
            text = publish(["echo APLIC_PASSTHROUGH_FAILED", failure] + [""] * 40 + summary)
            self.assertIn(case, text.splitlines()[0])
            self.assertIn("APLIC_PASSTHROUGH_FAILED", text.splitlines()[0])
            self.assertIn("L2 ERROR", text)
            self.assertIn("1/2 cases passed", text)
            self.assertIn(summary[1], text)
            self.assertIn(summary[2], text)
            self.assertNotRegex(text, r"private|echo |cause unconfirmed")
            text = publish([failure.replace("APLIC_PASSTHROUGH", "SECRET_TOKEN"), summary[0],
                            "PASS qemu/riscv64/secret (1.03s)", summary[2], summary[3]])
            self.assertNotRegex(text, r"(?i)secret|private")
            self.assertIn(summary[2], text)
            # A truncated log may have only the runner's final case summary.
            passes = [f"PASS qemu/riscv64/test-{i} (1.00s)" for i in range(20)]
            text = publish([summary[0], *passes, summary[2], "result: 20/21 case(s) passed"])
            self.assertIn(case, text.splitlines()[0])
            self.assertIn(summary[2], text)
            self.assertEqual(text.count("PASS qemu/"), 15)
            self.assertNotIn("APLIC_PASSTHROUGH_FAILED", text)

    def test_check_metrics_preserve_missing_measurements(self):
        with tempfile.TemporaryDirectory() as tmp:
            out = Path(tmp)
            env = dict(PATH=os.environ["PATH"], OUT=tmp, JOB_KEY="checks/demo",
                       NODE_NAME="worker", DURATION="82", RUN_STATUS="0", CARGO_BUILD_JOBS="4",
                       CI_QUEUE_MS="1250", CI_CHECKOUT_MS="450")

            def metrics(*expected):
                result = subprocess.run([sys.executable, ROOT / "scripts/jenkins/reports/junit.py"],
                                        env=env, check=True, text=True, stdout=subprocess.PIPE)
                self.assertIn("queue=1.25s checkout=0.45s command=82.00s", result.stdout)
                for fragment in expected:
                    self.assertIn(fragment, result.stdout)
                return json.loads((out / "metrics.json").read_text())

            env["CONTROL_DIR"] = tmp
            empty = metrics()
            self.assertIsNone(empty["docker_image_id"])
            (out / "image-id").write_text("sha256:" + "a" * 64)
            self.assertEqual(ET.parse(out / "report.xml").find("testcase").get("time"), "82")
            self.assertIsNone(empty["sccache_hit_rate"])
            self.assertIsNone(empty["sccache_key"])
            self.assertIsNone(empty["sccache_write_errors"])
            env["EXECUTOR_NUMBER"] = "0"
            (out / "sccache-key").write_text("b" * 64)
            self.assertIsNone(empty["memory_peak_bytes"])
            self.assertEqual(empty["axbuild_seconds"], {})
            self.assertNotIn("qemu_asset_seconds", empty)
            self.assertNotIn("host_load", empty)
            (out / "test.log").write_text("Benchmark host load: 2.50 3.00 1.25 cpus=16\n")
            sample = metrics()["host_load"]
            self.assertEqual(sample["start"], [2.5, 3.0, 1.25])
            self.assertEqual(sample["cpus"], 16)
            self.assertEqual(len(sample["end"]), 3)
            (out / "cpu.stat").write_text("usage_usec 5230000\nsystem_usec 30000\n")
            (out / "memory.peak").write_text("1048576\n")
            (out / "io.pressure").write_text("some avg10=0.00 total=40000\nfull avg10=0.00 total=90\n")
            (out / "cgroup").write_text("0::/user.slice/shared.scope\n")
            self.assertIsNone(run_check.container_usage(out, out / "cgroup"))
            (out / "cgroup").write_text("0::/\n")
            (out / "test.log").write_text(
                "    Finished `dev` profile [unoptimized] target(s) in 1m 02.1s\n"
                "AXBUILD_TIMING: scope=starry-qemu build_group=standard phase=build elapsed_s=10.000\n"
                "AXBUILD_TIMING: scope=qemu-case case=a phase=prepare-assets pipeline=c cache=hit elapsed_s=1.200\n"
                "AXBUILD_TIMING: scope=qemu-asset phase=copy-shared-rootfs elapsed_s=0.113\n"
                "AXBUILD_TIMING: scope=qemu-asset phase=copy-shared-rootfs elapsed_s=0.107\n"
                "AXBUILD_TIMING: scope=qemu-asset phase=pipeline-prepare elapsed_s=0.900\n"
                "AXBUILD_TIMING: scope=qemu-asset-grouped phase=inject-overlay elapsed_s=0.200\n"
                "AXBUILD_TIMING: scope=grouped-c phase=compile-total elapsed_s=0.500\n"
                "AXBUILD_TIMING: scope=grouped-c phase=build-all elapsed_s=0.350\n"
                "AXBUILD_TIMING: scope=grouped-c phase=prebuild elapsed_s=invalid\n"
                "AXBUILD_TIMING: scope=qemu-asset phase=save-rootfs-cache elapsed_s=0.000\n"
                "AXBUILD_TIMING: scope=qemu-case case=qemu/a phase=qemu-run elapsed_s=7.253\n"
                "AXBUILD_TIMING: scope=qemu-case case=b phase=qemu-run elapsed_s=2.647\n"
                "AXBUILD_TIMING: scope=qemu-case case=b phase=qemu-run elapsed_s=invalid\n"
                "AXBUILD_TIMING: scope=starry-qemu phase=read-qemu-config elapsed_s=0.050\n"
                "Clippy Cargo jobs: 6\n"
                "Cache read errors 99\nStopping sccache server...\n"
                "Cache hits                     9\nCache misses                   3\n"
                "Cache write errors 0\nCache errors 2\nCache timeouts 1\n"
                "Base directories /workspace/private/\nCache size 512 MiB\nMax cache size 5 GiB\n"
                + run_check.container_usage(out, out / "cgroup") + "\n")
            env["PUBLIC_CHECK"] = "true"
            data = metrics("build=10.00s", "qemu-run=9.90s", "cargo-sum=62.10s")
            note = (out / "check-note").read_text()
            self.assertIn("queue 1.25s, checkout 0.45s, command 82.00s", note)
            self.assertIn("QEMU - a 7.25s, b 2.65s", note)
            self.assertIn("Asset steps - compile-total 0.50s, copy-shared-rootfs 0.22s, inject-overlay 0.20s", note)
            self.assertEqual(data["qemu_asset_seconds"], {
                "copy-shared-rootfs": 0.22, "inject-overlay": 0.2, "compile-total": 0.5, "save-rootfs-cache": 0,
            })
            env["REPLAY_CHECK"] = "true"
            metrics("build=10.00s")
            self.assertEqual((out / "replay.txt").read_text(), note)
            del env["REPLAY_CHECK"]
            self.assertIn("sccache hits 9, misses 3", note)
            self.assertNotIn("/workspace", note)
            self.assertEqual(data["docker_image_id"], "sha256:" + "a" * 64)
            self.assertEqual(data["node"], "worker")
            self.assertEqual(data["requested_cargo_jobs"], 4)
            self.assertEqual(data["cpu_seconds"], 5.23)
            self.assertEqual(data["memory_peak_bytes"], 1048576)
            self.assertEqual(data["io_stall_seconds"], 0.04)
            self.assertEqual(data["queue_seconds"], 1.25)
            self.assertEqual(data["checkout_seconds"], 0.45)
            self.assertEqual(data["command_seconds"], 82)
            self.assertEqual(data["cargo_reported_seconds"], [62.1])
            self.assertEqual(data["axbuild_seconds"], {"build": 10, "prepare-assets": 1.2, "qemu-run": 9.9})
            self.assertEqual(data["qemu_slowest"], [
                {"case": "qemu/a", "seconds": 7.253}, {"case": "b", "seconds": 2.647},
            ])
            self.assertEqual(data["sccache_hit_rate"], 0.75)
            self.assertEqual(data["executor"], "0")
            self.assertEqual(data["sccache_key"], "b" * 64)
            self.assertEqual(data["sccache_size"], "512 MiB")
            self.assertEqual(data["sccache_max_size"], "5 GiB")
            self.assertTrue(data["sccache_basedirs"])
            self.assertEqual(data["sccache_write_errors"], 0)
            self.assertIsNone(data["sccache_read_errors"])
            self.assertEqual(data["sccache_errors"], 2)
            self.assertEqual(data["sccache_timeouts"], 1)
            (out / "io.pressure").unlink()
            (out / "memory.peak").write_text("unavailable")
            env["CHECK_ID"] = "std-tests"
            (out / "test.log").write_text("STD_TEST_TIMING package=alpha elapsed_ms=1250\n"
                                          "STD_TEST_TIMING package=beta elapsed_ms=80\n")
            self.assertEqual(metrics()["std_package_ms"], {"alpha": 1250, "beta": 80})
            env["CHECK_ID"] = "clippy"
            (out / "test.log").write_text("Clippy Cargo jobs: 2\n" + run_check.container_usage(out, out / "cgroup"))
            partial = metrics()
            self.assertEqual(partial["requested_cargo_jobs"], 2)
            self.assertNotIn("clippy", partial)
            (out / "test.log").write_text(
                "CLIPPY_PROGRESS 1/3 PASS one worker=2 workers=2 check=2 elapsed_ms=1200\n"
                "CLIPPY_PROGRESS 2/3 FAIL two worker=1 workers=2 check=1 elapsed_ms=2300\n"
                "CLIPPY_PROGRESS 3/3 PASS three worker=2 workers=2 check=3 elapsed_ms=100\n"
            )
            stats = metrics()["clippy"]
            self.assertIn("Clippy - two 2.30s, one 1.20s, three 0.10s", (out / "check-note").read_text())
            self.assertEqual((stats["completed"], stats["total"], stats["workers"]), (3, 3, 2))
            self.assertEqual(stats["worker_ms"], {"1": 2300, "2": 1300})
            self.assertEqual(stats["slowest"][0]["package"], "two")
            self.assertEqual(stats["missing_records"], 0)
            # A lost line must not hide the remaining samples or double-count a replay.
            first, _, last = (out / "test.log").read_text().splitlines()
            (out / "test.log").write_text("\n".join([first, last, last, first]))
            stats = metrics()["clippy"]
            self.assertEqual((stats["completed"], stats["missing_records"]), (3, 1))
            self.assertEqual(stats["worker_ms"], {"2": 1300})
            self.assertEqual([item["package"] for item in stats["slowest"]], ["one", "three"])
            self.assertEqual(partial["cpu_seconds"], 5.23)
            self.assertIsNone(partial["io_stall_seconds"])
            self.assertIsNone(partial["memory_peak_bytes"])

    def test_plan_freezes_docker_digests(self):
        env = dict(TGOSKITS_STANDARD_DIGEST="sha256:" + "a" * 64,
                   TGOSKITS_LVZ_DIGEST="sha256:" + "b" * 64)
        rows = self.plan("main", **env)
        matrix.validate(rows, archived=True)
        images = {r["container_image"] for r in rows}
        base = "ghcr.io/rcore-os/tgoskits-container"
        self.assertEqual(images, {base + "@" + env["TGOSKITS_STANDARD_DIGEST"],
                                  base + "-axvisor-lvz@" + env["TGOSKITS_LVZ_DIGEST"]})
        with self.assertRaisesRegex(AssertionError, "Invalid TGOSKITS_LVZ_DIGEST"):
            self.plan("main", TGOSKITS_LVZ_DIGEST="latest")

    def test_long_checks_start_first_without_changing_selection(self):
        with patch.dict(os.environ, {}, clear=True):
            report = {}
            rows = matrix.plan("main", report)
            self.assertEqual([r["id"] for r in rows], [r["id"] for r in report["selected"]])
            for phase, first in {
                "workspace": ["std-tests", "clippy"],
                "starry": ["starry-qemu-riscv64", "starry-qemu-aarch64", "starry-qemu-x86-64"],
                "axvisor": ["axvisor-qemu-axtest-aarch64", "axloader-qemu-x86-64"],
            }.items():
                ids = [row["id"] for row in rows if row["phase"] == phase]
                self.assertEqual(ids[:len(first)], first)
            # A suite-only selection can produce a different order from the catalog.
            checks = {c["id"]: c for c in matrix.catalog("main")}
            subset = [checks[key] for key in ("starry-ktest-x86-64", "starry-qemu-aarch64",
                                              "starry-ktest-aarch64")]
            with patch.dict(os.environ, CI_EVENT="pull_request", SINCE_REF="a" * 40), \
                    patch("changes.comparison_base", return_value="a" * 40), \
                    patch("changes.incremental", return_value=subset):
                self.assertEqual([r["id"] for r in matrix.plan("main")],
                                 ["starry-qemu-aarch64", "starry-ktest-x86-64", "starry-ktest-aarch64"])
            os.environ["CHECK_ID"] = "starry-board-k3"
            self.assertEqual([r["id"] for r in matrix.plan("main")], ["starry-board-k3"])

    def test_std_tests_run_once_with_configured_cargo_jobs(self):
        with patch.dict(os.environ, {"CHECK_ID": "std-tests", "CARGO_BUILD_JOBS": "2"}, clear=True):
            report = {}
            rows = matrix.plan("main", report)
            self.assertEqual([row["id"] for row in rows], ["std-tests"])
            self.assertEqual([item["id"] for item in report["selected"]], ["std-tests"])
            matrix.validate(rows, archived=True)
            for invalid in (True, 0, -1, "2", 10000):
                with self.assertRaises(ValueError):
                    matrix.validate([dict(rows[0], cargo_jobs=invalid)], archived=True)
            run_check.configure_jobs(rows[0]["id"], rows[0]["cargo_jobs"])
            self.assertEqual(os.environ["CARGO_BUILD_JOBS"], "4")

    def test_clippy_job_budget(self):
        for env, jobs in (({}, "4"), ({"CARGO_BUILD_JOBS": "2"}, "2"), ({"CARGO_BUILD_JOBS": "16"}, "4"),
                          ({"CARGO_BUILD_JOBS": "2", "TGOSKITS_CLIPPY_JOBS": "6"}, "6")):
            with patch.dict(os.environ, env, clear=True):
                run_check.configure_jobs("clippy")
                self.assertEqual(os.environ["CARGO_BUILD_JOBS"], jobs)
        with patch.dict(os.environ, TGOSKITS_CLIPPY_JOBS="0", clear=True):
            run_check.configure_jobs("std-tests")
            self.assertNotIn("CARGO_BUILD_JOBS", os.environ)
            with self.assertRaises(SystemExit):
                run_check.configure_jobs("clippy-all")

    def test_manual_scope(self):
        for scope in ("sg2002", "visionfive2"):
            with patch.dict(os.environ, TEST_SCOPE=scope, clear=True):
                rows = matrix.plan("main", hybrid="full")
                self.assertEqual([row["id"] for row in rows], [f"starry-board-{scope}"])
        for command, expected in (
            ("  cargo xtask starry test \\\n  qemu --arch aarch64", True),
            ("echo 'first\nsecond'\ncargo xtask starry test qemu --arch riscv64", True),
            ("echo start && cargo xtask ktest qemu -p kernel", True),
            ("echo release#1; cargo xtask ktest qemu -p kernel", True),
            ("echo '# not a comment'; cargo xtask ktest qemu -p kernel", True),
            ("echo release # ignore; cargo xtask ktest qemu -p kernel", False),
            ("# ignored " + chr(92) + "\ncargo xtask ktest qemu -p kernel", True),
            ("env RUST_LOG=info cargo +nightly --quiet xtask starry test qemu --arch riscv64", True),
            ("cargo xtask image pull qemu-test", False),
            ("cargo xtask image pull foo # qemu", False),
            ("echo 'cargo xtask starry test qemu'", False),
        ):
            with self.subTest(command=command):
                check = dict(phase="starry", command=command)
                self.assertEqual(bool(matrix.manual(check, "qemu")), expected)
        board = self.plan("main", TEST_SCOPE="sg2002")
        self.assertEqual([r["id"] for r in board], ["starry-board-sg2002"])
        cargo = self.plan("main", TEST_SCOPE="cargo")
        self.assertEqual({r["phase"] for r in cargo}, {"static", "workspace"})
        qemu = self.plan("main", TEST_SCOPE="qemu")
        for arch in ("riscv64", "aarch64", "loongarch64", "x86_64"):
            guest = f"cargo xtask starry test qemu --arch {arch}"
            kernel = f"cargo xtask ktest qemu -p starry --arch {arch}"
            suites = [r for r in qemu if guest in r["command"]]
            tests = [r for r in qemu if kernel in r["command"]]
            self.assertEqual((len(suites), len(tests)), (1, 1))
            self.assertNotEqual(suites[0]["id"], tests[0]["id"])
            if arch == "aarch64":
                self.assertIn("--config tests/system/starry/qemu/standard/build-aarch64-", tests[0]["command"])
        standard = self.plan("main", TEST_SCOPE="qemu-standard")
        self.assertTrue(standard)
        self.assertFalse(any("board" in r["runs_on"] for r in qemu))
        self.assertEqual({r["id"] for r in standard}, {
            r["id"] for r in qemu
            if "axvisor-lvz" not in r["container_image"]
        })
        self.assertLess(len(standard), len(qemu))

    def test_manual_app_selection_stops_at_application_root(self):
        [app] = self.plan("starry-apps", APPS="linux-perf")
        self.assertIn("--arch aarch64", app["command"])
        with self.assertRaisesRegex(AssertionError, "venus-regression.*virgl"):
            self.plan("starry-apps", APPS="venus-regression")
        for nested in ("linux-perf/rust", "qemu/dual-net/c"):
            with self.subTest(app=nested), self.assertRaisesRegex(AssertionError, "Unknown Starry application"):
                self.plan("starry-apps", APPS=nested)

    def test_benchmark_requires_its_own_metrics(self):
        rows = self.plan("benchmarks")
        for case in ("block-io", "netstress"):
            [row] = [r for r in rows if r["performance_report"] == case]
            segment = "LTP_NETSTRESS_ENV mode=bench topology=loopback requests_per_client=5 rounds=3\n"
            segment += "".join(f"LTP_NETSTRESS_RESULT case={key} median_ms=2\n" for key in (
                "tcp-rr", "tcp-rr-parallel", "tcp-large", "tcp-connect-rr", "udp-rr", "udp-rr-parallel"))
            row["command"] = "cat <<'LOG'\n" + "".join(
                f"TG_BENCH_BEGIN os={system} case=benchmark/qemu/ltp-netstress\n{segment}"
                f"TG_BENCH_END os={system} case=benchmark/qemu/ltp-netstress\n"
                for system in ("linux", "starry")) + "LOG"
            with self.subTest(case=case), tempfile.TemporaryDirectory() as tmp:
                result = subprocess.run(
                    [sys.executable, "-c", "import json,sys,run_check; sys.exit(run_check.execute(json.load(sys.stdin)))"],
                    input=json.dumps(row), cwd=ROOT, capture_output=True, text=True,
                    env=dict(os.environ, PYTHONPATH="scripts/jenkins/runtime", OUT=tmp, CARGO_HOME=tmp),
                )
                if case == "netstress":
                    self.assertEqual(result.returncode, 0, result.stderr)
                    self.assertTrue(Path(tmp, "performance.json").is_file())
                else:
                    self.assertNotEqual(result.returncode, 0)
                    self.assertIn("block-io", result.stderr)
                    self.assertFalse(Path(tmp, "performance.json").exists())

    def test_specialized_plans(self):
        apps = self.plan("starry-apps", ARCHES="riscv64")
        self.assertEqual([a["id"] for a in apps], ["starry-qemu-apps-riscv64"])
        scheduled = self.plan("starry-apps", CI_EVENT="schedule")
        main = self.plan("main")
        self.assertEqual({r["id"] for r in scheduled if r.get("host_only")},
                         {"clippy-all", "linux-perf-download"})
        daily = {r["id"] for r in main}
        self.assertIn("qperf", daily)
        self.assertIn("linux-perf-download", {r["id"] for r in scheduled})
        manual = self.plan("starry-apps", RUN_CLIPPY_ALL="true")
        self.assertNotIn("linux-perf-download", {r["id"] for r in manual})
        stress = [r["command"] for r in scheduled if "stress/system-concurrency" in r["command"]]
        self.assertCountEqual(stress, [
            f"cargo xtask starry app qemu -t stress/system-concurrency --arch {arch}"
            for arch in ("x86_64", "aarch64", "riscv64", "loongarch64")
        ])
        self.assertFalse(any(r["command"] in stress for r in main + manual))
        for plan in (scheduled, manual):
            self.assertEqual([r["command"] for r in plan if r["id"] == "clippy-all"],
                             ["cargo xtask clippy --all"])
        nightly = self.plan("axvisor-nightly")
        self.assertTrue(nightly and all("board" not in r["runs_on"] for r in nightly))
        rows = self.plan("benchmarks")
        self.assertTrue(daily.isdisjoint(r["id"] for r in scheduled + nightly + rows))
        self.assertEqual({r["phase"] for r in rows}, {"starry_build", "starry_performance", "benchmark"})
        self.assertTrue(any(r["performance_report"] and r["command"] == "cargo xtask benchmark --os arceos --test runtime-memory" for r in rows))
        self.assertTrue(all(r["performance_report"] for r in rows if r["phase"] == "starry_performance"))
        self.assertEqual([r["command"] for r in rows if r["phase"] == "starry_build"], ["cargo build -p tg-xtask"])
        for command, expected in (
            ("-p task-switch --no-default-features", "workspace"),
            ("--test board_profiles", "workspace"),
            ("-p arceos-component-bench", "arceos"),
            ("tests/benchmarks/arceos/component-bench/module/Cargo.toml", "arceos"),
        ):
            [owner] = [r for r in main if command in r["command"]]
            self.assertEqual(owner["phase"], expected)
            self.assertEqual(owner["runs_on"], ["linux"])
            self.assertTrue(owner["host_only"])
            self.assertFalse(owner["benchmark"] or owner["performance_report"])
            self.assertFalse(any(command in row["command"] for row in rows + scheduled + nightly))

    def test_nixos_requires_explicit_managed_image(self):
        with self.assertRaisesRegex(ValueError, "Nix"):
            matrix.validate([dict(id="nixos-qemu-x86-64", phase="starry_apps",
                                  command="nix develop", timeout_minutes=45)])

    def test_nixos_uses_managed_container_and_propagates_cancellation(self):
        [row] = self.plan("starry-apps", APPS="nixos")
        self.assertEqual(row["id"], "nixos-qemu-x86-64")

        def cancel(args, cancelled):
            self.assertFalse(cancelled())
            signal.getsignal(signal.SIGTERM)(signal.SIGTERM, None)
            self.assertTrue(cancelled())
            return 0

        with (tempfile.TemporaryDirectory() as tmp, tempfile.TemporaryDirectory() as workspace, chdir(workspace),
              patch.dict(os.environ, clear=True, BUILD_TAG="jenkins-apps-5", CI_EVENT="schedule",
                         TGOSKITS_CACHE_DIR=tmp + "/cache"),
              patch.object(sys, "path", sys.path.copy()),
              patch.object(sys, "argv", ["run_check.py", "check.json"]),
              patch.object(resources, "admit"),
              patch.object(os, "execlp", side_effect=AssertionError("unmanaged host command")),
              patch.object(os, "execv", side_effect=AssertionError("unexpected launcher")),
              patch.object(docker_run, "image_id", return_value="sha256:" + "a" * 64) as cached,
              patch.object(docker_run, "run_container", side_effect=cancel) as run):
            objects = Path(tmp) / "cache/git/tgoskits.git/objects"
            objects.mkdir(parents=True)
            alternate = Path(".git/objects/info/alternates")
            alternate.parent.mkdir(parents=True)
            alternate.write_text(str(objects) + "\n")
            for event, phase in (("pull_request", "starry_apps"), ("schedule", "workspace")):
                Path("check.json").write_text(json.dumps(dict(row, phase=phase)))
                with patch.dict(os.environ, CI_EVENT=event), self.assertRaises(SystemExit):
                    run_check.main()
            run.assert_not_called()
            Path("check.json").write_text(json.dumps(row))
            with self.assertRaises(SystemExit) as stopped:
                run_check.main()
            self.assertEqual(stopped.exception.code, 143)
            run.assert_called_once()
            args = run.call_args.args[0]
            self.assertEqual(args.count("--device=/dev/kvm"), 1)
            self.assertIn("--pull=never", args)
            cached.assert_called_with(row["container_image"])
            self.assertIn(f"org.tgoskits.jenkins.workspace={Path.cwd()}", args)
            self.assertIn("org.tgoskits.jenkins.owner=jenkins-apps-5", args)
            self.assertIn(f"type=bind,src={objects},dst={objects},readonly", args)
            self.assertIn(f"{Path.cwd()}:/workspace", args)
            self.assertEqual(args[-4:-1], ["sha256:" + "a" * 64, "sh", "-lc"])
            self.assertIn("cargo xtask starry app qemu -t nixos", args[-1])
            self.assertNotIn("docker run", args[-1])
            # Exercise the launcher's shell without running the real app.
            payload = args[-1].replace(row["command"], "false\ntrue")
            self.assertIn("false\ntrue", payload)
            self.assertNotEqual(subprocess.run(["/bin/sh", args[-2], payload]).returncode, 0)

    def test_replay_before_checkout(self):
        # Only the trusted reader and archived matrix exist in the control directory.
        script = ROOT / "scripts/jenkins/planning/archived_plan.py"
        env = dict(PATH=os.environ["PATH"], PLAN_PHASE="starry", PARENT_BUILD="7", CHECK_ID="leaf")
        identity = dict(PLAN_SHA="a"*40, PLAN_BUILD="7", PLAN_REQUEST="original", TEST_SCOPE="ci",
                        CI_EVENT="pull_request", SINCE_REF="b"*40)
        with tempfile.TemporaryDirectory() as tmp:
            reader = Path(tmp) / script.name
            reader.write_bytes(script.read_bytes())
            plan = Path(tmp) / "target/jenkins/report/matrix.json"
            plan.parent.mkdir(parents=True)
            plan.write_text(json.dumps(dict(identity=identity, rows=[dict(phase="starry", id="leaf")])))

            def read(**params):
                return subprocess.run([sys.executable, reader], cwd=tmp, env=env | params, capture_output=True, text=True)

            result = read()
            self.assertEqual(result.returncode, 0, result.stderr)
            sha, *context = result.stdout.splitlines()
            self.assertEqual(sha, identity["PLAN_SHA"])
            self.assertIn("CI_EVENT=pull_request", context)
            self.assertEqual(read(CHECK_ID="").stdout, result.stdout)
            del env["CHECK_ID"]  # Jenkins unsets empty parameters in withEnv.
            self.assertEqual(read().stdout, result.stdout)
            self.assertNotEqual(read(CHECK_ID="", PLAN_PHASE="static").returncode, 0)
            for bad in (dict(PARENT_BUILD="8"), dict(PLAN_PHASE="static"),
                        dict(CHECK_ID="other")):
                with self.subTest(bad=bad):
                    result = read(**bad)
                    self.assertNotEqual(result.returncode, 0)
                    self.assertFalse(result.stdout)
            bundle = json.loads(plan.read_text())
            bundle["rows"] *= 2
            plan.write_text(json.dumps(bundle))
            self.assertNotEqual(read(CHECK_ID="leaf").returncode, 0)
            bundle["identity"]["SINCE_REF"] = "a" * 40 + "\nOTHER=value"
            plan.write_text(json.dumps(bundle))
            result = read()
            self.assertNotEqual(result.returncode, 0)
            self.assertFalse(result.stdout)

    def test_parent_plan_reuse(self):
        with tempfile.TemporaryDirectory() as tmp:
            base = Path(tmp)
            env = dict(PATH=os.environ["PATH"], PLAN_SHA="a"*40, PLAN_BUILD="7",
                       PLAN_REQUEST="request", TEST_SCOPE="sg2002")
            cmd = [sys.executable, str(ROOT / "scripts/jenkins/planning/matrix.py"), "main"]
            subprocess.run(cmd + ["--output", base / "parent", "--report", base / "report"],
                           env=env, cwd=ROOT, check=True, capture_output=True)
            plan = base / "report/matrix.json"
            selected = json.loads((base / "report/selected-checks.json").read_text())
            skipped = json.loads((base / "report/skipped-checks.json").read_text())
            self.assertEqual([s["id"] for s in selected], ["starry-board-sg2002"])
            self.assertEqual(selected[0]["name"], "Board · SG2002")
            self.assertTrue(skipped and all(s["reason"] for s in skipped))
            cmd += ["--reuse", plan, "--output", base / "child"]
            # No catalog or Cargo metadata exists on the receiving side.
            result = subprocess.run(cmd, cwd=base, env=env, capture_output=True, check=True)
            self.assertNotIn(b"\txtask", result.stdout)
            # A board-only plan has no producer. A full plan can request the optional tool.
            bundle = json.loads(plan.read_text())
            for change in (dict(label="linux"), dict(container_image=""), dict(container_image=matrix.NIX),
                           dict(container_image=matrix.BASE + "-invalid"), dict(phase="starry_apps"),
                           dict(board_events=False), dict(runs_on=["linux"]),
                           dict(board_selection={"boards": ["other"], "cases": []})):
                with self.subTest(change=change), patch.dict(bundle["rows"][0], change):
                    plan.write_text(json.dumps(bundle))
                    invalid = subprocess.run(cmd, cwd=base, env=env, capture_output=True)
                    self.assertNotEqual(invalid.returncode, 0)
                    self.assertFalse(invalid.stdout)
            bundle["rows"].append(next(row for row in self.plan("main") if row["id"] == "sync-lint"))
            plan.write_text(json.dumps(bundle))
            result = subprocess.run(cmd, cwd=base, env=dict(env, PLAN_PHASE="starry"),
                                    capture_output=True, check=True)
            self.assertIn(b"\txtask", result.stdout)
            self.assertEqual(result.stdout.decode().split("\t")[2], AGENT_POOL)
            self.assertNotIn(b"sync-lint", result.stdout)
            # A child absent from the parent plan must not receive another phase's checks.
            result = subprocess.run(cmd, cwd=base, env=dict(env, PLAN_PHASE="workspace"),
                                    capture_output=True)
            self.assertNotEqual(result.returncode, 0)
            self.assertFalse(result.stdout)
            self.assertEqual(next((base / "child").glob("*.json")).read_bytes(),
                             next((base / "parent").glob("*.json")).read_bytes())
            leaf = dict(bundle["rows"][0], id="suite-starry-qemu-aarch64-qemu-pid1",
                        command="cargo xtask starry test qemu --arch aarch64 --test-case qemu/pid1",
                        runs_on=["linux"], board_events=False, board_selection=None)
            bundle["rows"].append(leaf)
            plan.write_text(json.dumps(bundle))
            replay = dict(env, PLAN_PHASE="starry", CHECK_ID=leaf["id"])
            result = subprocess.run(cmd, cwd=base, env=replay, capture_output=True, check=True)
            self.assertEqual([line.split()[1] for line in result.stdout.decode().splitlines()], [leaf["id"]])
            self.assertEqual(json.loads((base / "child" / (leaf["id"] + ".json")).read_text())["command"],
                             leaf["command"])
            for override in (dict(CHECK_ID="missing"), dict(PLAN_PHASE="static"), dict(PLAN_SHA="b"*40),
                             dict(CI_EVENT="pull_request")):
                result = subprocess.run(cmd, cwd=base, env=replay | override, capture_output=True)
                self.assertNotEqual(result.returncode, 0)
                self.assertFalse(result.stdout)
            for key in ("PLAN_SHA", "PLAN_BUILD", "PLAN_REQUEST", "TEST_SCOPE", "SINCE_REF", "CI_EVENT"):
                wrong = {"PLAN_SHA": "b"*40, "PLAN_BUILD": "8"}.get(key, "wrong")
                result = subprocess.run(cmd, cwd=base, env=dict(env, **{key: wrong}),
                                        capture_output=True)
                self.assertNotEqual(result.returncode, 0)
