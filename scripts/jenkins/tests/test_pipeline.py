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

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "pipeline"))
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
                [sys.executable, "scripts/jenkins/pipeline/matrix.py", mode, "--output", tmp],
                cwd=root, env={"PATH": os.environ["PATH"], **env}, capture_output=True, text=True,
            )
            self.assertEqual(result.returncode, 0, result.stderr)
            return [json.loads(path.read_text()) for path in Path(tmp).glob("*.json")]

    def test_standalone_catalog(self):
        # Only shared analysis helpers are available, with no Actions checkout.
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "scripts/test").mkdir(parents=True)
            for path in ("scripts/test/ci_suite.py", "scripts/test/ci_impact.py"):
                (root / path).symlink_to(ROOT / path)
            for path in ("jenkins", "scripts/jenkins/pipeline"):
                shutil.copytree(ROOT / path, root / path)
            for mode in ("main", "starry-apps", "axvisor-nightly", "benchmarks"):
                with self.subTest(mode=mode):
                    self.assertTrue(self.plan(mode, root=root))

            (root / "jenkins/checks/benchmarks/starry/qemu.toml").unlink()
            hosts = self.plan("benchmarks", root=root)
            self.assertEqual({r["phase"] for r in hosts}, {"arceos_host", "starry_host", "axvisor_host"})
            nightly = root / "jenkins/checks/apps/axvisor"
            commands = {
                "test-suit/arceos/boards": 'cargo xtask arceos test board --board demo-board --test-case boot --server "$OSTOOL_SERVER"',
                "test-suit/starryos/network": "cargo xtask starry test qemu --arch riscv64 --test-case sample",
            }
            for name, command in commands.items():
                with (root / f"jenkins/checks/{name}.toml").open("a") as f:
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
            result = subprocess.run([sys.executable, "scripts/jenkins/pipeline/matrix.py", "axvisor-nightly"],
                                    cwd=root, capture_output=True, text=True)
            self.assertNotEqual(result.returncode, 0)
            self.assertIn("duplicate check ID", result.stderr)

    def test_main_preserves_non_cargo_and_board_checks(self):
        rows = self.plan("main")
        self.assertEqual({r["phase"] for r in rows},
                         {"static", "workspace", "arceos", "starry", "axvisor"})
        by_id = {row["id"]: row for row in rows}
        self.assertIn("python3 -m unittest discover -s scripts/jenkins/tests -v",
                      [r["command"] for r in rows if r["phase"] == "static"])
        config = by_id["ci-config"]
        self.assertEqual(config["phase"], "static")
        self.assertIn("scripts/test/check_ci_routing.py", config["command"])
        for module in ("ci_impact", "ci_suite", "ci_perf_report"):
            self.assertIn(f"scripts/test/test_{module}.py", config["command"])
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
            row = by_id["starry-qemu-riscv64"]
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
                return subprocess.run([sys.executable, "scripts/jenkins/pipeline/run_check.py",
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

            def publish(events, exit_code=0):
                (out / "events.jsonl").unlink(missing_ok=True)
                (out / "report.xml").unlink(missing_ok=True)
                if events is not None:
                    (out / "events.jsonl").write_text(events)
                result = subprocess.run(
                    [sys.executable, "scripts/jenkins/runtime/junit.py", record],
                    env=dict(env, RUN_STATUS=str(exit_code)), capture_output=True, text=True,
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

            [vision] = self.plan("main", TEST_SCOPE="visionfive2")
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
            code, report = publish(events.replace("passed", "failed"), 1)
            self.assertEqual(code, 1)
            self.assertEqual(report.find("testcase/failure").get("message"),
                             "Board group failed [node=qcls1-03]")

            vision["command"] = 'cp "$OUT/input" "$TG_EXECUTION_DIR/events.jsonl"'
            record.write_text(json.dumps(vision))
            (out / "events.jsonl").unlink()
            (out / "input").write_text(events)
            result = subprocess.run([sys.executable, "scripts/jenkins/pipeline/run_check.py", record,
                                     "--inside"], env=env, capture_output=True, text=True)
            self.assertEqual(result.returncode, 0, result.stderr + result.stdout)
            self.assertEqual((out / "events.jsonl").read_text(), events)

    def test_required_tool_transfer_gates_successful_command(self):
        with tempfile.TemporaryDirectory() as tmp:
            env = dict(OUT=tmp, JOB_KEY="checks/bench-starry-build-xtask", RUN_STATUS="0",
                       DURATION="4", NODE_NAME="worker", XTASK_STASH_FAILED="true")
            result = subprocess.run([sys.executable, ROOT / "scripts/jenkins/runtime/junit.py"], env=env)
            self.assertEqual(result.returncode, 1)
            report = ET.parse(Path(tmp, "report.xml"))
            self.assertEqual(len(report.findall("testcase")), 1)
            self.assertEqual(report.find("testcase/failure").get("message"),
                             "Infrastructure failure during xtask stash [node=worker]")

    def test_check_metrics_preserve_missing_measurements(self):
        with tempfile.TemporaryDirectory() as tmp:
            out = Path(tmp)
            env = dict(PATH=os.environ["PATH"], OUT=tmp, JOB_KEY="checks/demo",
                       NODE_NAME="worker", DURATION="82", RUN_STATUS="0", CARGO_BUILD_JOBS="4",
                       CI_QUEUE_MS="1250", CI_CHECKOUT_MS="450")

            def metrics():
                subprocess.run([sys.executable, ROOT / "scripts/jenkins/runtime/junit.py"], env=env, check=True)
                return json.loads((out / "metrics.json").read_text())

            env["CONTROL_DIR"] = tmp
            empty = metrics()
            self.assertIsNone(empty["docker_image_id"])
            (out / "image-id").write_text("sha256:" + "a" * 64)
            self.assertEqual(ET.parse(out / "report.xml").find("testcase").get("time"), "82")
            self.assertIsNone(empty["sccache_hit_rate"])
            self.assertIsNone(empty["memory_peak_bytes"])
            self.assertEqual(empty["axbuild_seconds"], {})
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
                "AXBUILD_TIMING: scope=qemu-case case=a phase=qemu-run elapsed_s=7.253\n"
                "AXBUILD_TIMING: scope=qemu-case case=b phase=qemu-run elapsed_s=2.647\n"
                "AXBUILD_TIMING: scope=qemu-case case=b phase=qemu-run elapsed_s=invalid\n"
                "AXBUILD_TIMING: scope=starry-qemu phase=read-qemu-config elapsed_s=0.050\n"
                "Clippy Cargo jobs: 6\n"
                "Cache hits                     9\nCache misses                   3\n"
                + run_check.container_usage(out, out / "cgroup") + "\n")
            data = metrics()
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
            self.assertEqual(data["sccache_hit_rate"], 0.75)
            (out / "io.pressure").unlink()
            (out / "memory.peak").write_text("unavailable")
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
            self.assertEqual((stats["completed"], stats["total"], stats["workers"]), (3, 3, 2))
            self.assertEqual(stats["worker_ms"], {"1": 2300, "2": 1300})
            self.assertEqual(stats["slowest"][0]["package"], "two")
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
            kernel = f"cargo xtask ktest qemu -p starry-kernel --arch {arch}"
            suites = [r for r in qemu if guest in r["command"]]
            tests = [r for r in qemu if kernel in r["command"]]
            self.assertEqual((len(suites), len(tests)), (1, 1))
            self.assertNotEqual(suites[0]["id"], tests[0]["id"])
            if arch == "aarch64":
                self.assertIn("--config test-suit/starryos/qemu/standard/build-aarch64-", tests[0]["command"])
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
            [row] = [r for r in rows if f"bench-qemu-{case}-" in r["id"]]
            row["command"] = "echo 'LTP_NETSTRESS_RESULT case=tcp-rr median_ms=2'"
            with self.subTest(case=case), tempfile.TemporaryDirectory() as tmp:
                result = subprocess.run(
                    [sys.executable, "-c", "import json,sys,run_check; sys.exit(run_check.execute(json.load(sys.stdin)))"],
                    input=json.dumps(row), cwd=ROOT, capture_output=True, text=True,
                    env=dict(os.environ, PYTHONPATH="scripts/jenkins/pipeline", OUT=tmp, CARGO_HOME=tmp),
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
        for plan in (scheduled, manual):
            self.assertEqual([r["command"] for r in plan if r["id"] == "clippy-all"],
                             ["cargo xtask clippy --all"])
        nightly = self.plan("axvisor-nightly")
        self.assertTrue(nightly and all("board" not in r["runs_on"] for r in nightly))
        rows = self.plan("benchmarks")
        self.assertTrue(daily.isdisjoint(r["id"] for r in scheduled + nightly + rows))
        self.assertEqual({r["phase"] for r in rows}, {
            "starry_build", "arceos_host", "starry_host", "axvisor_host", "starry_performance",
        })
        self.assertTrue(all(r["performance_report"] for r in rows if r["phase"] == "starry_performance"))
        for command, expected in (
            ("cargo build -p tg-xtask", "starry_build"),
            ("-p task-switch --no-default-features", "axvisor_host"),
            ("--test board_profiles", "starry_host"),
            ("-p arceos-component-bench", "arceos_host"),
            ("apps/arceos/component-bench/module/Cargo.toml", "arceos_host"),
        ):
            [owner] = [r for r in rows if command in r["command"]]
            self.assertEqual(owner["phase"], expected)
            self.assertEqual(owner["runs_on"], ["linux"])
            self.assertFalse(owner["performance_report"])
            self.assertFalse(any(command in row["command"] for row in main + scheduled))

    def test_legacy_nixos_plan_keeps_the_payload_inside_the_managed_image(self):
        # Keep the old catalog independent of the Git history available on the agent.
        legacy = r"""docker run --rm --device=/dev/kvm \
  --label "org.tgoskits.jenkins.workspace=$PWD" \
  --label "org.tgoskits.jenkins.owner=$BUILD_TAG" \
  --env NIX_CONFIG=$'experimental-features = nix-command flakes\nsandbox = false' \
  ${GIT_REFERENCE_MOUNT:+--mount "$GIT_REFERENCE_MOUNT"} \
  --volume "$PWD:/workspace" \
  --workdir /workspace \
  docker.io/nixos/nix:2.33.1 \
  sh -lc '
    git config --global --add safe.directory /workspace
    nix develop --accept-flake-config -c \
      cargo xtask starry app qemu -t nixos --arch x86_64 --cap nix
  '"""
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            catalog = root / "jenkins/checks/starryos/apps.toml"
            catalog.parent.mkdir(parents=True)
            shutil.copytree(ROOT / "scripts/jenkins/pipeline", root / "scripts/jenkins/pipeline")
            prefix = """[[check]]
id = "regular-app"
arch = "x86_64"
command = "cargo xtask starry app qemu --all --arch x86_64"

[[check]]
id = "starry-nixos-x86-64-qemu"
"""
            catalog.write_text(prefix + "command = " + json.dumps(legacy))
            rows = {r["id"]: r for r in self.plan("starry-apps", root, CI_EVENT="schedule")}
            self.assertEqual(set(rows), {"regular-app", "starry-nixos-x86-64-qemu"})
            nix = rows["starry-nixos-x86-64-qemu"]
            self.assertEqual(nix["container_image"], "docker.io/nixos/nix:2.33.1")
            self.assertNotIn("docker run", nix["command"])
            self.assertIn("cargo xtask starry app qemu -t nixos --arch x86_64 --cap nix", nix["command"])
            self.assertEqual(self.plan("starry-apps", root, APPS="nixos"), [nix])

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
        # No repository helpers exist at bootstrap. Exercise the inline reader
        # with only the archived matrix and Jenkins parameters available.
        pipeline = (ROOT / "jenkins/pipelines/pipeline.groovy").read_text()
        script = pipeline.split("def replayContext()", 1)[1].split("'''", 2)[1]
        env = dict(PATH=os.environ["PATH"], PLAN_PHASE="starry", PARENT_BUILD="7", CHECK_ID="leaf")
        identity = dict(PLAN_SHA="a"*40, PLAN_BUILD="7", PLAN_REQUEST="original", TEST_SCOPE="ci",
                        CI_EVENT="pull_request", SINCE_REF="b"*40)
        with tempfile.TemporaryDirectory() as tmp:
            plan = Path(tmp) / "target/jenkins/report/matrix.json"
            plan.parent.mkdir(parents=True)
            plan.write_text(json.dumps(dict(identity=identity, rows=[dict(phase="starry", id="leaf")])))

            def read(**params):
                return subprocess.run(["sh", "-c", script], cwd=tmp, env=env | params, capture_output=True, text=True)

            result = read()
            self.assertEqual(result.returncode, 0, result.stderr)
            sha, *context = result.stdout.splitlines()
            self.assertEqual(sha, identity["PLAN_SHA"])
            self.assertIn("CI_EVENT=pull_request", context)
            self.assertEqual(read(EXPECTED_SHA=sha).stdout, result.stdout)
            for bad in (dict(EXPECTED_SHA="c"*40), dict(PARENT_BUILD="8"), dict(PLAN_PHASE="static"),
                        dict(CHECK_ID="other")):
                with self.subTest(bad=bad):
                    result = read(**bad)
                    self.assertNotEqual(result.returncode, 0)
                    self.assertFalse(result.stdout)

    def test_parent_plan_reuse(self):
        with tempfile.TemporaryDirectory() as tmp:
            base = Path(tmp)
            env = dict(PATH=os.environ["PATH"], PLAN_SHA="a"*40, PLAN_BUILD="7",
                       PLAN_REQUEST="request", TEST_SCOPE="sg2002")
            cmd = [sys.executable, str(ROOT / "scripts/jenkins/pipeline/matrix.py"), "main"]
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
            for change in (dict(container_image=""), dict(container_image=matrix.NIX),
                           dict(container_image=matrix.BASE + "-invalid"), dict(phase="starry_apps"),
                           dict(board_events=False), dict(runs_on=["linux"]),
                           dict(board_selection={"boards": ["other"], "cases": []})):
                with self.subTest(change=change), patch.dict(bundle["rows"][0], change):
                    plan.write_text(json.dumps(bundle))
                    invalid = subprocess.run(cmd, cwd=base, env=env, capture_output=True)
                    self.assertNotEqual(invalid.returncode, 0)
                    self.assertFalse(invalid.stdout)
            # Older controllers serialized a generic label. Scheduling belongs to the current lab.
            bundle["rows"][0]["label"] = "linux"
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
