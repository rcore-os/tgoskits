#!/usr/bin/env python3
"""Exercise the local CI entry points with small, isolated CI catalogs."""

import contextlib
import io
import json
from pathlib import Path
import sys
import tempfile
import unittest
from unittest.mock import patch

import ci_local
import ci_plan


class LocalCiTests(unittest.TestCase):
    def test_system_ownership_checks_both_directions_without_promoting_manual(self):
        port = product("portable")
        variant = product("portable", variant="pin-cpu")
        manual = product("manual", tier="manual", resource="lab", requires=["unavailable"])
        nightly = product("stress", tier="nightly")
        with fixture() as (root, main, night):
            night.write_text(manifest("nightly", suite("stress", tier="nightly")), encoding="utf-8")
            main.write_text(manifest("test", suite("portable")), encoding="utf-8")
            self.assertEqual(check(root, port, variant, manual, nightly), 2)
            for records, error in (
                ((port, variant, manual), "empty CI system route.*nightly"),
                ((port, variant, manual, nightly, product("orphan", resource="new")),
                 "no CI owner.*orphan"),
            ):
                with self.subTest(error=error), self.assertRaisesRegex(ValueError, error):
                    check(root, *records)
            main.write_text(manifest("test", suite("portable") + suite("duplicate")), encoding="utf-8")
            with self.assertRaisesRegex(ValueError, "duplicate CI system route.*portable.*duplicate"):
                check(root, port, variant, manual, nightly)

    def test_system_ownership_checks_runner_evidence_and_workflow_eligibility(self):
        vmx = product("hardware", variant="pin-cpu", resource="vmx", requires=["vmx"])
        register_vmx = suite("hardware", resource="vmx", runner="fixture-intel")
        wifi = product("wifi", os="starry", env="board", target="aka-00-sg2002",
                       requires=["STARRY_WIFI_SSID"])
        register_wifi = '''\
[[check]]
id = "wifi"
name = "Wi-Fi"
impact_targets = ["starry:riscv64"]
runner = "fixture-board"

[[check.suite]]
kind = "starry-board"
board = "aka-00-sg2002"
'''
        nightly = product("stress", tier="nightly")
        with fixture() as (root, main, night):
            night.write_text(manifest("nightly", suite("stress", tier="nightly")), encoding="utf-8")
            main.write_text(manifest("test", register_vmx), encoding="utf-8")
            self.assertEqual(check(root, vmx, nightly), 2)
            for registration, extra, error in (
                (register_vmx.replace("fixture-intel", "ubuntu-base"), (),
                 "cannot provide vmx.*hardware@pin-cpu"),
                (register_vmx.replace("fixture-intel", "fixture-fallback"), (),
                 "fallback environment 'base' cannot provide vmx"),
                (register_vmx.replace('runner = "fixture-intel"', 'runner = "fixture-intel"\nevents = ["schedule"]'), (),
                 "not eligible.*push"),
                (register_vmx + '''\
[[check.suite]]
kind = "arceos-qemu"
arch = "x86_64"
resource = "svm"
''', (product("other-vendor", resource="svm", requires=["svm"]),), "mutually exclusive VMX and SVM"),
            ):
                with self.subTest(error=error):
                    main.write_text(manifest("test", registration), encoding="utf-8")
                    with self.assertRaisesRegex(ValueError, error):
                        check(root, vmx, nightly, *extra)
            main.write_text(manifest("test", register_wifi), encoding="utf-8")
            with self.assertRaisesRegex(ValueError, "cannot provide STARRY_WIFI_SSID"):
                check(root, wifi, nightly)
            main.write_text(manifest(
                "test", register_wifi.replace('runner = "fixture-board"',
                                              'runner = "fixture-board"\nwifi_secrets = true'),
            ), encoding="utf-8")
            self.assertEqual(check(root, wifi, nightly), 2)

            profiles = ci_plan.RUNNER_PROFILES_MANIFEST
            profiles.write_text(
                profiles.read_text().replace('"intel", "kvm"', '"amd", "kvm"'),
                encoding="utf-8",
            )
            with self.assertRaisesRegex(ValueError, "runner setup cannot provide capabilities: vmx"):
                check(root, vmx, nightly)

    def test_local_reproduction_keeps_opt_ins_and_emits_only_a_count(self):
        with fixture() as (root, main, night):
            main.write_text(manifest("test", '''\
[[check]]
id = "portable"
name = "Portable"
impact_targets = ["arceos:x86_64"]
command = "echo portable >> ran"
pull_request_command = "echo incremental >> ran"
env = { EXAMPLE = "should-not-appear-in-result" }

[[check]]
id = "board"
name = "Board"
impact_targets = ["arceos:aarch64"]
runner = "fixture-board"
command = "echo board >> ran"
'''), encoding="utf-8")
            night.write_text(manifest("nightly", '''\
[[check]]
id = "night"
name = "Night"
command = "echo night >> ran"
'''), encoding="utf-8")
            (main.parent / "benchmarks.toml").write_text('''\
schema_version = 3
phase = "benchmark"
group = "ArceOS"

[[check]]
id = "bench"
name = "Benchmark"
command = "cargo xtask benchmark --os arceos --test component-bench"
''', encoding="utf-8")
            with contextlib.redirect_stderr(io.StringIO()) as err:
                self.assertEqual(invoke(root, "test", "--group=Arce OS"), 0)
            self.assertIn("skipping 1 physical-board CI check(s)", err.getvalue())
            self.assertEqual((root / "ran").read_text(), "portable\n")
            self.assertEqual(json.loads((root / "result.json").read_text()), {
                "schema_version": 1, "count": 1,
            })
            with patch("ci_local.subprocess.run") as run:
                self.assertEqual(invoke(root, "test", "--group=benchmarks"), 0)
                self.assertEqual(run.call_count, 1)
                self.assertIn("cargo xtask benchmark --os arceos", run.call_args.args[0][-1])
            self.assertEqual(invoke(
                root, "test", "--manifest=night.toml", "--manifest=arceos", "--include-board",
            ), 0)
            self.assertEqual((root / "ran").read_text(), "portable\nportable\nboard\nnight\n")
            with contextlib.redirect_stderr(io.StringIO()) as err:
                self.assertEqual(invoke(root, "test", "--manifest=missing.toml"), 1)
            self.assertIn("unknown CI check manifest", err.getvalue())

    def test_local_pipeline_failure_stops_remaining_checks(self):
        with fixture() as (root, main, _):
            main.write_text(manifest("test", '''\
[[check]]
id = "first"
name = "Failing pipeline"
command = "echo started >> ran; false | true; echo continued >> ran"

[[check]]
id = "second"
name = "Must not run"
command = "echo second >> ran"
'''), encoding="utf-8")
            with contextlib.redirect_stderr(io.StringIO()) as err:
                self.assertEqual(invoke(root, "test", "--manifest=arceos.toml"), 1)
            self.assertIn("CI check 'first' failed (exit 1)", err.getvalue())
            self.assertEqual((root / "ran").read_text(), "started\n")
            self.assertFalse((root / "result.json").exists())


def check(root: Path, *records: dict) -> int:
    request = {"schema_version": 1, "records": list(records)}
    manifests = sorted((root / ".github/ci/checks").glob("*.toml"))
    return ci_local.check_catalog(manifests, request)


def product(case: str, **overrides) -> dict:
    return {
        "id": case, "variant": "default", "os": "arceos", "env": "qemu",
        "target": "x86_64", "tier": "main", "resource": "default", "requires": [],
        **overrides,
    }


@contextlib.contextmanager
def fixture():
    with tempfile.TemporaryDirectory() as scratch:
        root = Path(scratch)
        sources = root / ".github/ci/checks"
        sources.mkdir(parents=True)
        profiles = sources.parent / "runner-profiles.toml"
        profiles.write_text('''\
schema_version = 3

[profile.ubuntu-base]
runs_on = ["ubuntu-latest"]
environment = "base"

[profile.fixture-board]
runs_on = ["self-hosted", "linux", "board"]
environment = "host"
required_owner = "rcore-os"

[profile.fixture-intel]
runs_on = ["self-hosted", "linux", "intel", "kvm"]
environment = "host"
require_kvm = true
capabilities = ["vmx"]

[profile.fixture-fallback]
runs_on = ["self-hosted", "linux", "intel", "kvm"]
environment = "host"
require_kvm = true
capabilities = ["vmx"]
self_hosted_owner = "rcore-os"
fallback_environment = "base"
''', encoding="utf-8")
        static = sources / "static.toml"
        static.write_text(manifest("static", '''\
[[check]]
id = "preflight"
name = "Preflight"
upload_xtask_bin_artifact = true
command = "echo static >> ran"
'''), encoding="utf-8")
        main = sources / "arceos.toml"
        nightly = sources / "night.toml"
        with patch.multiple(
            ci_plan, WORKSPACE_ROOT=root, CHECKS_ROOT=sources, RUNNER_PROFILES_MANIFEST=profiles,
            MAIN_MANIFESTS=(static, main), MAIN_PLAN_MANIFESTS=(static, main, nightly),
            AXVISOR_NIGHTLY_MANIFEST=nightly,
        ):
            yield root, main, nightly


def manifest(phase: str, checks: str) -> str:
    group = "Preflight" if phase == "static" else "ArceOS"
    return f'schema_version = 3\nphase = "{phase}"\ngroup = "{group}"\n\n{checks}'


def suite(
    check_id: str, *, resource: str = "default", tier: str = "main",
    runner: str = "ubuntu-base",
) -> str:
    explicit_tier = f'tier = "{tier}"\n' if tier == "nightly" else ""
    return f'''\
[[check]]
id = "{check_id}"
name = "{check_id}"
runner = "{runner}"
impact_targets = ["arceos:x86_64"]

[[check.suite]]
kind = "arceos-qemu"
arch = "x86_64"
resource = "{resource}"
{explicit_tier}
'''


def invoke(root: Path, action: str, *arguments: str) -> int:
    args = ["ci_local.py", action, "--protocol=1", "--result", str(root / "result.json"), *arguments]
    with patch.object(sys, "argv", args):
        return ci_local.main()


if __name__ == "__main__":
    unittest.main()
