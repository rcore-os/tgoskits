"""Exercise command-only Jenkins checks against repository suite discovery."""

import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "planning"))
import changes
import matrix
from ci_impact import CiImpact, analyze_changed_paths
from ci_suite import _discover_os_runtime_cases
from cargo_command import cargo_commands
from routing import route_checks

ROOT = Path(__file__).resolve().parents[3]
ASUS = "tests/system/axvisor/board/asus-nuc15crh/linux/board-asus-nuc15crh.toml"


class ChangesTest(unittest.TestCase):
    def setUp(self):
        self.board = dict(id="asus", name="ASUS", phase="axvisor", board=True,
                          command='cargo xtask axvisor test board --board asus-nuc15crh --test-case linux --server "$OSTOOL_SERVER"')
        self.cpu = dict(id="cpu", name="CPU", phase="arceos",
                        command="cargo xtask arceos test qemu --arch aarch64 --test-group cpu")
        self.checks = [self.board, self.cpu, dict(id="other", phase="axvisor",
                       command="run-other", impact_targets=["axvisor:aarch64"])]

    def select(self, changed_paths=(), **fields):
        impact = CiImpact(False, "fixture", changed_paths, **fields)
        self.report = {}
        rows = changes.select(ROOT, self.checks, impact, "base", self.report)
        return {row["id"]: row["command"] for row in rows}

    def test_hybrid_selection_is_independent_of_pr_isolation(self):
        with (
            patch.dict(os.environ, CI_EVENT="pull_request", clear=True),
            patch.object(matrix, "delegated_checks", side_effect=lambda rows: rows),
            patch.object(changes, "incremental", return_value=[]) as select,
        ):
            rows = matrix.plan("main", hybrid="full")
            self.assertTrue(rows)
            self.assertTrue(all(not row["since"] for row in rows))
            with self.assertRaisesRegex(ValueError, "Missing pull request"):
                matrix.plan("main")
            with patch.dict(os.environ, SINCE_REF="a" * 40), \
                    patch.object(changes, "comparison_base", return_value="a" * 40):
                for event, ref in (("pull_request", ""), ("push", "refs/heads/topic"), ("push", "refs/heads/dev")):
                    with patch.dict(os.environ, CI_EVENT=event, CI_REF=ref):
                        full = matrix.plan("main", hybrid="full")
                        self.assertEqual({r["id"] for r in full}, {r["id"] for r in rows})
                        by_id = {r["id"]: r for r in full}
                        self.assertEqual(by_id["clippy"]["since"], "a" * 40)
                        self.assertEqual(by_id["std-tests"]["command"], "cargo xtask test")
                select.assert_not_called()
                matrix.plan("main", hybrid="incremental")
                select.assert_called_once()

    def test_daily_qemu_coverage_matches_discovered_suites(self):
        checks, _, _ = route_checks(ROOT, matrix.catalog("main", workspace=ROOT))
        regression = next(c for c in checks if c["id"] == "jenkins-tests")
        for path in ("tests/system/arceos/qemu/drivers/suite.toml", "tests/system/axvisor/qemu/riscv64/aia/qemu-riscv64.toml"):
            impact = CiImpact(False, "suite", (path,))
            self.assertEqual(changes.match_reason(regression, impact, set()), "path")
        for system in ("arceos", "axvisor"):
            for case in _discover_os_runtime_cases(ROOT, system):
                if case.kind != f"{system}-qemu":
                    continue
                if system == "arceos":
                    group = case.case_dir.relative_to(ROOT / "tests/system/arceos/qemu").parts[0]
                    if group not in ("boot", "drivers"):
                        continue
                    flag, expected = "--test-group", group
                else:
                    if case.arch != "riscv64":
                        continue
                    flag, expected = "--test-case", "/".join(case.case.split("/")[:3])
                with self.subTest(system=system, arch=case.arch, case=case.case):
                    owners = [c for c in checks if any(
                        suite["kind"] == case.kind and suite.get("arch") == case.arch
                        and (suite.get("group") == expected if system == "arceos"
                             else expected in suite.get("cases", []))
                        for suite in c.get("suite", []))]
                    self.assertTrue(any(
                        cmd[:5] == ["cargo", "xtask", system, "test", "qemu"]
                        and "--arch" in cmd and cmd[cmd.index("--arch") + 1] == case.arch
                        and flag in cmd and expected in cmd[cmd.index(flag) + 1].split(",")
                        for owner in owners for cmd in cargo_commands(owner["command"])
                    ), f"Missing daily command or suite registration for {case.arch} {expected}")

    def test_command_only_and_mixed_changes(self):
        self.assertEqual(self.select(test_suite_paths=(ASUS,), exclusive=True),
                         {"asus": self.board["command"]})
        self.assertEqual(set(self.select(test_suite_paths=(ASUS,), affected_oses=("arceos",))),
                         {"asus", "cpu"})
        self.assertEqual(set(self.select(targets=("arceos:aarch64",))), {"cpu"})
        self.cpu["impact_targets"] = ["axvisor:x86_64"]
        self.assertEqual(set(self.select(targets=("axvisor:x86_64",))), {"cpu", "asus"})
        self.checks.extend([
            dict(id="wrapper", phase="static", command="check-board", impact_paths=["tests/system/axvisor"]),
            dict(id="unrelated", phase="static", command="check-all"),
        ])
        rows = self.select(changed_paths=(ASUS,), test_suite_paths=(ASUS,), exclusive=True)
        self.assertEqual(rows, {"asus": self.board["command"], "wrapper": "check-board"})

    def test_precise_input_keeps_independent_package_targets(self):
        self.checks = matrix.catalog("main")
        package = dict(changed_packages=("ktest-only",), affected_packages=("ktest-only",))
        arches = ("arceos:aarch64", "arceos:x86_64")
        baseline = self.select(targets=arches, **package)
        precise = dict(input_selections=("axvisor:qemu:aarch64",))
        input_only = self.select(targets=("axvisor:aarch64",), **precise)
        mixed = self.select(targets=arches + ("axvisor:aarch64",), **package, **precise)
        self.assertIn("arceos-qemu-x86-64", baseline)
        self.assertIn("axvisor-qemu-http-ivshmem-aarch64", input_only)
        self.assertNotIn("arceos-qemu-x86-64", input_only)
        self.assertLessEqual(baseline.keys() | input_only.keys(), mixed.keys())
        self.assertNotIn("arceos-qemu-riscv64", mixed)
        boot = "cargo xtask test-boot-artifacts"
        self.assertNotIn(boot, input_only.values())
        for name in ("someboot", "arceos-helloworld"):
            selected = self.select(affected_packages=(name,), **precise)
            self.assertEqual(list(selected.values()).count(boot), 1)

    def test_suite_only_narrows_a_matching_literal_qemu_command(self):
        standard = "tests/system/starry/qemu/standard"
        config = f"{standard}/build-aarch64-unknown-none-softfloat.toml"
        plain = "cargo xtask starry test qemu --arch aarch64"
        check = dict(id="guest", name="Guest", phase="starry", command=plain,
                     suite=[dict(kind="starry-qemu", arch="aarch64")])
        self.checks.append(check)
        rows = self.select(test_suite_paths=(f"{standard}/pid1/qemu-aarch64.toml",), exclusive=True)
        self.assertEqual(list(rows.values()), [plain + " --test-case qemu/pid1"])

        for command in (plain + "\ncargo xtask ktest qemu -p starry --arch aarch64 --config " + config,
                        plain + " --extra-option keep"):
            with self.subTest(command=command):
                check["command"] = command
                rows = self.select(test_suite_paths=(config,), exclusive=True)
                self.assertEqual(rows, {"guest": command})

        # Recognize the architecture without losing the toolchain or flags.
        del check["suite"]
        check["command"] = plain.replace("cargo ", "cargo +nightly --quiet ")
        self.checks.append(dict(id="other-arch", phase="starry", name="Other",
                                command=plain.replace("aarch64", "riscv64")))
        rows = self.select(test_suite_paths=(f"{standard}/pid1/qemu-aarch64.toml",), exclusive=True)
        self.assertEqual(rows, {"guest": check["command"]})

    def test_starry_suite_keeps_matching_kernel_check(self):
        self.checks = matrix.catalog("main")
        path = "tests/system/starry/qemu/standard/pid1/qemu-aarch64.toml"
        rows = self.select(changed_paths=(path,), test_suite_paths=(path,), exclusive=True)
        self.assertEqual(len(rows), 3)
        self.assertIn("ci-config", rows)
        self.assertIn("cargo xtask starry test qemu --arch aarch64 --test-case qemu/pid1", rows.values())
        self.assertIn("starry-ktest-aarch64", rows)

        build = "tests/system/starry/qemu/standard/build-aarch64-unknown-none-softfloat.toml"
        paths = (path, build, path.replace("aarch64", "riscv64"))
        rows = self.select(changed_paths=paths, test_suite_paths=paths, exclusive=True)
        self.assertEqual(set(rows), {"ci-config", "starry-qemu-aarch64", "starry-ktest-aarch64",
                                     "suite-starry-qemu-riscv64-qemu-pid1", "starry-ktest-riscv64"})
        self.assertNotIn("--test-case", rows["starry-qemu-aarch64"])
        self.assertIn("--test-case qemu/pid1", rows["suite-starry-qemu-riscv64-qemu-pid1"])

        common = "tests/system/starry/common/include/test_framework.h"
        paths = (common, build, path)
        rows = self.select(changed_paths=paths, test_suite_paths=paths, exclusive=True)
        self.assertEqual(set(rows), {c["id"] for c in self.checks if c["phase"] == "starry"} | {"ci-config"})
        network = "tests/system/starry/common/network/curl"
        rows = self.select(changed_paths=(network, path), test_suite_paths=(network, path), exclusive=True)
        self.assertIn("suite-starry-qemu-aarch64-qemu-pid1", rows)
        self.assertNotIn("starry-qemu-aarch64", rows)

    def test_registered_ktest_outside_suite_roots_keeps_its_owning_check(self):
        self.checks.append(dict(
            id="guest", name="Guest tests", phase="axvisor", command="run-guest",
            incremental_command="run-subset", impact_targets=["axvisor:loongarch64"],
            suite=[dict(kind="ktest-qemu", package="guest-tests", test="isolation", arch="loongarch64",
                        config="harness/build.toml", qemu_config="profiles/guest/qemu.toml")],
        ))
        for fields in (dict(changed_paths=("harness/tests/isolation.rs",)),
                       dict(changed_paths=("profiles/guest/qemu.toml",)),
                       dict(affected_packages=("guest-tests",))):
            with self.subTest(fields=fields):
                rows = self.select(targets=("arceos:aarch64",), **fields)
                self.assertEqual(rows, {"guest": "run-guest", "cpu": self.cpu["command"]})
        self.assertEqual(set(self.select(changed_paths=("harness-other/config.toml",),
                                         targets=("arceos:aarch64",))), {"cpu"})

    def test_delegated_selection_respects_native_hardware_owners(self):
        checks = matrix.delegated_checks(matrix.catalog("main"))
        preflight = {c["id"] for c in checks if c["phase"] == "static"}

        def selected(*paths):
            impact = analyze_changed_paths(ROOT, list(map(Path, paths)), {})
            rows = changes.select(ROOT, checks, impact, "base")
            return {row["id"] for row in rows}

        board = "tests/system/arceos/board/orangepi-5-plus/kernel/build-aarch64-unknown-none-softfloat.toml"
        shared = "tests/system/arceos/common/cpu/src/board/mod.rs"
        qemu = "tests/system/arceos/qemu/cpu/normal/configs/x86_64/x86-pge/qemu.toml"
        svm = "tests/system/axvisor/qemu/x86_64/svm/smoke/qemu-x86_64.toml"
        vmx = "tests/system/axvisor/qemu/x86_64/vmx/smoke/qemu-x86_64-vmx.toml"
        for path in (board, shared, ASUS, qemu, svm, vmx):
            self.assertTrue((ROOT / path).is_file(), path)
        self.assertEqual(selected(board, shared, ASUS), preflight)
        self.assertEqual(selected(board, qemu), {"suite-arceos-qemu-cpu-x86-64-x86-pge"})
        self.assertEqual(selected(svm, vmx), {"axvisor-qemu-vmx-x86-64"})
        self.assertEqual(selected(board, "tests/system/arceos/board/unknown/test.toml"),
                         {c["id"] for c in checks if c["phase"] == "arceos" or any(
                             t.startswith("arceos:") for t in c.get("impact_targets", ()))})

    def test_nightly_inputs_leave_daily_dependencies_intact(self):
        checks = matrix.catalog("main")

        def selected(*paths):
            impact = analyze_changed_paths(ROOT, list(map(Path, paths)), {})
            self.assertFalse(impact.full)
            roots = {f"arceos-{name}": Path("apps/arceos") / name.replace("ivshmem-", "ivshmem_")
                     for name in ("virtio-net-peer", "virtio-blk-test", "pci-memory-test",
                                  "ivshmem-publisher", "ivshmem-subscriber")}
            rows = changes.select(ROOT, checks, impact, "base", roots=roots)
            return {row["id"] for row in rows}

        bench = "tests/benchmarks/starry/aka00-tennis-yolo/board-aka-00-sg2002.toml"
        app = "apps/axvisor/normal/qemu-timer-stress-v2/build-aarch64-unknown-none-softfloat.toml"
        case = "tests/system/starry/qemu/standard/pid1/qemu-aarch64.toml"
        hosts = {"bench-axvisor-task-switch", "bench-starry-block-rw", "bench-arceos-loader", "bench-arceos-module"}
        impact = analyze_changed_paths(ROOT, [Path(bench)], {})
        delegated = [dict(c, delegated_host=True) if c["phase"] == "static" else c
                     for c in checks if c["id"] in hosts or c["id"] == "formatting"]
        rows = changes.select(ROOT, delegated, impact, "base")
        self.assertEqual({r["id"] for r in rows}, hosts | {"formatting"})

        manual = "tests/system/axvisor/qemu/profiles/qemu-aarch64-vcpus.toml"
        mesh = "tests/system/axvisor/qemu/aarch64/ivshmem-mesh/qemu-aarch64.toml"
        daily = "tests/system/axvisor/qemu/aarch64/ivshmem-mix/qemu-aarch64.toml"
        # A manual input or a nightly case must not fan out to the entire OS.
        for path in (manual, mesh):
            with self.subTest(path=path):
                self.assertEqual(selected(path), {"ci-config"})
                self.assertEqual(selected(path, daily), selected(daily))
                impact = analyze_changed_paths(ROOT, [Path(path)], {})
                rows = changes.select(ROOT, delegated, impact, "base")
                self.assertEqual({r["id"] for r in rows}, {"formatting"})
        # Neither input covers an otherwise unclassified dependency change.
        self.assertEqual(selected(manual, mesh, "Cargo.lock"), {row["id"] for row in checks})
        self.assertEqual(selected(bench, app), {"ci-config"} | hosts)
        for path in ("tests/benchmarks/axvisor/board-orangepi-5-plus/task-switch/guest/src/convert.rs", "tests/benchmarks/arceos/component-bench/module/src/rr.rs"):
            with self.subTest(path=path):
                self.assertEqual(selected(path), {"ci-config"} | hosts)
        # Changes to axbuild may already require a full plan. Verify explicit ownership too.
        impact = CiImpact(full=False, reason="path", changed_paths=("tools/axbuild/src/execution/board.rs",))
        self.assertTrue(hosts <= {c["id"] for c in checks if changes.match_reason(c, impact, set()) == "path"})
        self.assertEqual(selected("apps/starry/apache/qemu-x86_64.toml"), {"ci-config"})
        self.assertEqual(selected(bench, case), selected(case) | hosts)
        self.assertIn("axvisor-qemu-http-ivshmem-aarch64", selected(bench, "apps/starry/ivshmem/Makefile"))
        self.assertIn("qperf", selected("apps/qperf/README.md"))
        guest = "axvisor-qemu-axtest-aarch64"
        for path in ("apps/arceos/virtio-net-peer/src/main.rs",
                     "apps/arceos/virtio-blk-test/src/main.rs",
                     "apps/arceos/pci-memory-test/src/main.rs",
                     "apps/arceos/build-aarch64-virtio-net-peer.toml",
                     "apps/arceos/build-aarch64-virtio-blk-test.toml"):
            with self.subTest(path=path):
                self.assertEqual(selected(path), {"ci-config", guest})
                self.assertEqual(selected(case, path), selected(case) | {guest})

        net = "apps/arceos/virtio-net-peer"
        self.assertEqual(selected(net + "/README.md"), {"ci-config"})
        self.assertEqual(selected(net + "/README.md", case), selected(case))
        ivshmem = "apps/arceos/ivshmem_publisher/src/main.rs"
        self.assertEqual(selected(ivshmem, net + "/src/main.rs"),
                         {"ci-config", guest, "axvisor-qemu-http-ivshmem-aarch64"})
        other = "apps/starry/ivshmem/Makefile"
        self.assertEqual(selected(other, net + "/src/main.rs"), selected(other) | {guest})

    def test_guest_lockfile_scope(self):
        root = Path(self.enterContext(tempfile.TemporaryDirectory()))

        def git(*args):
            return subprocess.check_output(
                ["git", "-c", "user.name=CI", "-c", "user.email=ci@example.invalid",
                 "-c", "commit.gpgsign=false", *args], cwd=root, text=True).strip()

        git("init", "-q")
        case = "qemu/aarch64/example"
        directory = root / "tests/system/axvisor" / case
        directory.mkdir(parents=True)
        app = Path("apps/arceos/virtio-net-peer")
        (root / app).mkdir(parents=True)
        (directory / "guest-builds.toml").write_text(
            '[[arceos_builds]]\nconfig = "guest.toml"\npackage = "peer"\n')
        (directory / "guest.toml").touch()
        lock = root / "Cargo.lock"
        base_lock = ('version = 4\n[[package]]\nname = "peer"\nversion = "1.0.0"\n'
                     '[[package]]\nname = "shared"\nversion = "1.0.0"\n')
        lock.write_text(base_lock)
        git("add", ".")
        git("commit", "-qm", "base")
        base = git("rev-parse", "HEAD")
        checks = [dict(id="ci-config", phase="static", command="lint", impact_paths=["tests/benchmarks", "apps"]),
                  dict(id="guest", phase="axvisor", command="run", impact_targets=["axvisor:aarch64"],
                       suite=[dict(kind="axvisor-qemu", cases=[case], arch="aarch64")]),
                  dict(id="other", phase="workspace", command="other")]

        def plan():
            git("add", ".")
            git("commit", "-qm", "update")
            report = {}
            with patch.object(changes, "load_workspace_package_roots", return_value={"peer": app}):
                rows = changes.incremental(root, checks, base, report)
            return report["strategy"], {row["id"] for row in rows}

        full = ("full", {"ci-config", "guest", "other"})
        lock.write_text(base_lock.replace('name = "peer"', 'name = "peer"\ndependencies = ["shared"]'))
        self.assertEqual(plan(), full)
        for name in ("tests/benchmarks/starry/example/run.toml", "apps/axvisor/normal/example/build.toml"):
            with self.subTest(nightly=name):
                nightly = root / name
                nightly.parent.mkdir(parents=True)
                nightly.touch()
                self.assertEqual(plan(), full)
                nightly.unlink()
        (root / app / "main.rs").touch()
        self.assertEqual(plan(), ("incremental", {"ci-config", "guest"}))
        # The native planner delegates its whole catalog on a lockfile-only fallback.
        with patch.dict(checks[0], delegated_host=True), \
                patch.object(changes, "load_workspace_package_roots", return_value={"peer": app}):
            report = {}
            rows = changes.incremental(root, checks, base, report)
            self.assertEqual((report["strategy"], {r["id"] for r in rows}), full)
        lock.write_text(base_lock.replace('name = "shared"', 'name = "shared"\nsource = "registry+example"'))
        self.assertEqual(plan(), full)
        lock.write_text(base_lock.replace('name = "shared"', 'name = "shared"\ndependencies = ["peer"]'))
        self.assertEqual(plan(), full)

    def test_fallback_scope(self):
        self.board["command"] = 'cargo xtask axvisor test board --board "$BOARD"'
        self.assertEqual(set(self.select(test_suite_paths=(ASUS,), exclusive=True)), {"asus", "other"})
        self.assertEqual(self.report["expanded_systems"], ["axvisor"])
        self.assertEqual(set(self.select(test_suite_paths=("unknown/test",), exclusive=True)),
                         {"asus", "other", "cpu"})
        self.assertEqual(self.report["strategy"], "full")
        self.assertIn("unknown/test", self.report["fallback"])

    def test_clippy_and_std_use_the_same_merge_base(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        root = Path(tmp.name)
        env = dict(PATH=os.environ["PATH"], GIT_CONFIG_GLOBAL=os.devnull, GIT_CONFIG_NOSYSTEM="1")

        def git(*args):
            return subprocess.check_output(
                ["git", "-c", "user.name=CI", "-c", "user.email=ci@example.invalid", *args],
                cwd=root, env=env, text=True,
            ).strip()

        git("init", "-q", "-b", "topic")
        git("commit", "-qm", "base", "--allow-empty")
        base = git("rev-parse", "HEAD")
        (root / "driver.rs").write_text("old change")
        git("add", "driver.rs")
        git("commit", "-qm", "old tip")
        previous = git("rev-parse", "HEAD")
        git("reset", "--hard", base)
        (root / "notes.md").write_text("replacement")
        git("add", "notes.md")
        git("commit", "-qm", "rewritten tip")

        catalog = {c["id"]: c for c in matrix.catalog("main")}
        clippy, std = catalog["clippy"], catalog["std-tests"]
        checks = [
            clippy, std,
            matrix.check_defaults(dict(id="driver", command="run-driver", impact_paths=["driver.rs"]),
                                  "workspace/cargo", "workspace"),
        ]

        def plan(event, since, branch="topic"):
            report = {}
            ref = f"refs/heads/{branch}" if event == "push" else ""
            inputs = dict(env, CI_EVENT=event, CI_REF=ref, SINCE_REF=since)
            with (
                patch.dict(os.environ, inputs, clear=True),
                patch.object(matrix, "ROOT", root),
                patch.object(matrix, "catalog", return_value=checks),
                patch.object(changes, "load_workspace_package_roots", return_value={}),
            ):
                rows = matrix.plan("main", report)
            return {(row["command"], row["since"]) for row in rows}, report

        def full_matrix(since):
            return {(clippy["command"], since), ("cargo xtask test", since), ("run-driver", since)}

        # Topic pushes send an ancestor, never an unrelated pre-rewrite tip.
        for since in (previous, "f" * 40, ""):
            with self.subTest(push=since):
                result, report = plan("push", since)
                self.assertEqual(result, full_matrix(""))
                self.assertEqual(report["strategy"], "full")
                self.assertTrue(report["fallback"])
        for event, since in (("push", base), ("pull_request", previous)):
            with self.subTest(event=event):
                result, report = plan(event, since)
                self.assertEqual(result, {
                    ('cargo xtask test --since "$SINCE_REF" --fallback-full', base),
                    (clippy["command"], base),
                })
                self.assertEqual(report["strategy"], "incremental")
                self.assertEqual(report["changed_paths"], ("notes.md",))

        parent = git("rev-parse", "HEAD")
        (root / "scripts/jenkins").mkdir(parents=True)
        (root / "scripts/jenkins/README.md").touch()
        git("add", "scripts/jenkins/README.md")
        git("commit", "-qm", "change a file under jenkins")
        # A full check matrix can still use a narrower package range for Clippy.
        for event, branch, since, expected in (
            ("workflow_dispatch", "", "", parent),
            ("workflow_dispatch", "", base, base),
            ("workflow_dispatch", "", "f" * 40, ""),
            ("schedule", "", "", parent),
            ("push", "dev", previous, base),
            ("push", "dev", base, base),
            ("push", "main", base, base),
            ("push", "topic", "", ""),
            ("pull_request", "", previous, base),
        ):
            with self.subTest(event=event, branch=branch, since=since):
                result, report = plan(event, since, branch)
                self.assertEqual(result, full_matrix(expected))
                self.assertEqual(report["strategy"], "full")

        git("checkout", "-q", "--detach", base)
        self.assertEqual(plan("workflow_dispatch", "")[0], full_matrix(""))
