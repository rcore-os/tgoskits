"""Maintenance may reclaim only an idle, positively identified workspace."""
from contextlib import chdir, redirect_stdout
import fcntl
import json
import hashlib
import io
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "runtime"))
import resources
import health


class ResourcesTest(unittest.TestCase):
    def test_board_inventory(self):
        checks = [
            dict(id="ax", phase="axvisor", board=True, command="cargo xtask axvisor test board --board a,b --board=c"),
            dict(id="os", phase="starry", board=True, command="""
                # cargo xtask starry test board --board disabled
                cargo xtask starry test board --board d
            """),
        ]
        with tempfile.TemporaryDirectory() as tmp, chdir(tmp), patch.object(health, "catalog", return_value=checks):
            root = Path("tests/system")
            for system, boards in (("axvisor", "abc"), ("starry", "d")):
                folder = root / system / "board"
                folder.mkdir(parents=True)
                for board in boards:
                    (folder / f"board-{board}.toml").write_text(f'board_type = "{board.upper()}"')
            (root / "axvisor/board/board-d.toml").write_text('board_type = "other-system"')
            (root / "axvisor/board/board-missing.toml").write_text('board_type = "not-starry"')
            self.assertEqual(health.expected_boards(), list("ABCD"))
            checks[1]["command"] = "cargo xtask starry test board --board missing"
            with self.assertRaisesRegex(ValueError, "Unknown board"):
                health.expected_boards()

    def test_health_separates_optional_inputs_from_deployment_blockers(self):
        missing = set()

        def command(*args):
            if "python3" in args and "--device=/dev/kvm" in args:
                if "kvm" in missing:
                    raise subprocess.CalledProcessError(1, args)
                return "12"
            if any(arg in missing for arg in args):
                raise subprocess.CalledProcessError(1, args)
            if args[:3] == ("docker", "image", "inspect"):
                code = "1" if args[-1] == health.BASE or "alias" in missing else "2"
                return "sha256:" + code * 64
            if args[-1] == "--require-warm-handoff":
                self.assertIn("sha256:" + "1" * 64, args)
                self.assertIn("--pull=never", args)
                self.assertIn("--network=none", args)
                self.assertTrue(any("tools/containers/check-qemu.sh" in value and "readonly" in value for value in args))
                return "QEMU 11.1.1 warm-handoff capability verified"
            if args[-1] == "--version":
                return "QEMU emulator version 9"
            return "1" if args[0] == "du" else "cached"

        with (tempfile.TemporaryDirectory() as tmp, chdir(tmp),
              patch.dict(os.environ, TGOSKITS_CACHE_DIR=tmp, NODE_NAME="local", clear=True),
              patch.object(sys, "argv", ["health.py"]), redirect_stdout(io.StringIO()),
              patch.object(health, "command", side_effect=command),
              patch.object(health, "docker_info", return_value={"docker_security": ["name=rootless"]}),
              patch.object(health, "inventory", return_value=[]),
              patch.object(health, "expected_boards", return_value=["required-board"]),
              patch.object(health, "compiler_version", side_effect=FileNotFoundError),
              patch.object(health, "disk", return_value={"used_percent": 80}) as disk,
              patch.object(health, "cache_stats", return_value={"state": "ready"}),
              patch.object(health, "cached_revision", return_value="valid")):
            for image in (None, "nix", "lvz", "standard"):
                missing.clear()
                if image:
                    missing.add(health.BASE if image == "standard" else health.IMAGES[image])
                with self.subTest(image=image):
                    self.assertEqual(health.main(), int(image in ("standard", "lvz")))
                    report = json.loads(Path("health-local.json").read_text())
                    self.assertEqual(bool(report["blockers"]), image in ("standard", "lvz"))
                    self.assertIn("sccache_version: FileNotFoundError", report["warnings"])
                    self.assertIn("Missing board types: required-board", report["warnings"])
                    self.assertIn("workspace used_percent=80%", report["warnings"])
                    if image == "nix":
                        self.assertIn("nix: CalledProcessError", report["warnings"])
                        self.assertNotIn("nix", json.loads(Path("agent-inputs.json").read_text()))
                        self.assertEqual(Path("nix-image").read_text(), "")
            missing.clear()
            issue = "standard image pull timed out after 3600s"
            with patch.dict(os.environ, AUDIT_DOCKER_ISSUE=issue):
                self.assertEqual(health.main(), 1)
                self.assertEqual(json.loads(Path("health-local.json").read_text())["blockers"], [issue])
                with patch.dict(os.environ, NODE_NAME="qcls1-02"):
                    self.assertEqual(health.main(), 0)
            for fault in ("alias", "--require-warm-handoff", "/opt/qemu-lvz/bin/qemu-system-loongarch64", "df"):
                with self.subTest(fault=fault):
                    missing.add(fault)
                    status = health.main()
                    missing.clear()
                    report = json.loads(Path("health-local.json").read_text())
                    self.assertEqual(status, int(fault != "df"))
                    if fault == "df":
                        self.assertIn("docker_usage: CalledProcessError", report["warnings"])
                    if fault == "--require-warm-handoff":
                        self.assertIn("check-qemu.sh --require-warm-handoff", " ".join(report["blockers"]))
            missing.add("kvm")
            self.assertEqual(health.main(), 1)
            self.assertIn("kvm_api: CalledProcessError",
                          json.loads(Path("health-local.json").read_text())["blockers"])
            missing.clear()
            # A dry run can reclaim an idle generation, but total disk usage
            # still includes it and any unmanaged directories.
            (Path(tmp) / "cargo-v1").mkdir()
            (Path(tmp) / "inputs-v1").mkdir()
            with patch.object(health, "usage_kib", return_value=health.download_limit_kib() + 1):
                self.assertEqual(health.main(), 0)
                report = json.loads(Path("health-local.json").read_text())
                self.assertGreater(report["cargo_kib"], report["cargo_limit_kib"])
                self.assertEqual(report["sccache_limit_kib"], 80 * 1024**2)
                self.assertEqual(report["asset_paths"], {
                    "metadata": "assets/metadata", "blobs": "assets/blobs", "sources": "assets/sources",
                })
            with patch.object(health, "cache_stats", return_value={"state": "blocked", "unresolved": 1}):
                self.assertEqual(health.main(), 0)
                report = json.loads(Path("health-local.json").read_text())
                self.assertIn("refs/jenkins/active", " ".join(report["warnings"]))
            with patch.object(sys, "argv", ["health.py", "--host", "--defer-git"]):
                self.assertEqual(health.main(), 0)
            pending = json.loads(Path("health-local.json").read_text())
            self.assertNotIn("reference", pending)
            with (patch.object(sys, "argv", ["health.py", "--finish-git"]),
                  patch.object(health, "docker_info", side_effect=AssertionError("duplicate probe"))):
                Path("health-other.json").write_text(json.dumps(pending))
                for mismatch in ({"NODE_NAME": "other"}, {"AUDIT_SHA": "b" * 40}):
                    with patch.dict(os.environ, mismatch), self.assertRaises(ValueError):
                        health.main()
                self.assertEqual(health.main(), 0)
                complete = json.loads(Path("health-local.json").read_text())
                self.assertEqual(complete["reference"], "valid")
                self.assertEqual(complete["warnings"], pending["warnings"])
                self.assertEqual(complete["kvm_api"], 12)
                with self.assertRaises(ValueError):
                    health.main()
            disk.return_value = {"inode_percent": 90}
            self.assertEqual(health.main(), 1)
            self.assertIn("cache inode_percent=90%", json.loads(Path("health-local.json").read_text())["blockers"])

    def test_bad_cache_path_still_publishes_health(self):
        with (tempfile.TemporaryDirectory() as tmp, chdir(tmp),
              patch.dict(os.environ, TGOSKITS_CACHE_DIR=tmp, NODE_NAME="local", clear=True),
              patch.object(sys, "argv", ["health.py"]), redirect_stdout(io.StringIO()),
              patch.object(health, "command", side_effect=OSError),
              patch.object(health, "inventory", return_value=[]),
              patch.object(health, "expected_boards", return_value=[]),
              patch.object(health, "cache_stats", return_value={"state": "ready"}),
              patch.object(health, "cached_revision", return_value=None)):
            Path("cargo-v1").symlink_to("missing")
            self.assertEqual(health.main(), 1)
            report = json.loads(Path("health-local.json").read_text())
            self.assertIn("cache: ValueError", report["blockers"])
            self.assertIn("nix: OSError", report["warnings"])
            self.assertIn("docker_info: OSError", report["blockers"])
            self.assertEqual(report["git_cache"]["state"], "ready")
            self.assertTrue(Path("agent-inputs.json").is_file() and Path("docker-daemon").is_file())

    def test_recheck_owner_and_mounts_before_release(self):
        with tempfile.TemporaryDirectory() as tmp:
            base = Path(tmp) / "TGOSKits"
            audit = base / "System/tgoskits-maintenance"
            work = base / "ArceOS/tgoskits-arceos@2"
            work.mkdir(parents=True)
            output = work / "target"
            output.mkdir()
            (output / "object").write_text("unfinished")
            outside = Path(tmp) / "keep"
            outside.write_text("unrelated")
            (work / "link").symlink_to(outside)
            key = hashlib.sha256(os.fsencode(work)).hexdigest()
            owner = "jenkins-TGOSKits-ArceOS-tgoskits-arceos-7"
            record = Path(tmp) / "cache/workspaces" / key
            record.parent.mkdir(parents=True)
            record.write_text(f"qcls1-01\n{owner}\n{work}\n")
            with patch.dict(os.environ, WORKSPACE=str(audit), NODE_NAME="qcls1-01",
                            TGOSKITS_CACHE_DIR=tmp + "/cache"):
                self.assertFalse(list(resources.stale()))
                os.utime(record, (1, 1))
                self.assertEqual(list(resources.stale()), [(key, work)])
                bad = record.parent / ("0" * 64)
                bad.write_text("qcls1-01\ntruncated")
                os.utime(bad, (1, 1))
                with self.subTest("malformed neighbor"):
                    self.assertEqual(dict(resources.stale()), {bad.name: None, key: work})
                    self.assertTrue(bad.exists())
                labels = {resources.LABEL + "workspace": str(work), resources.LABEL + "owner": owner}
                for paths, expected in (((work, output), owner), ((output, work), owner),
                                        ((output,), None), ((work, work.parent), None),
                                        ((work.parent, work), None)):
                    mounts = [dict(Type="bind", Source=str(path)) for path in paths]
                    row = json.dumps(mounts) + " " + json.dumps(labels)
                    with self.subTest(paths=paths), patch.object(resources, "docker", side_effect=["id", row]):
                        self.assertEqual(resources.containers(work), [("id", expected)])
                with patch.object(resources, "containers") as containers, patch.object(resources, "docker") as docker:
                    with self.assertRaises(ValueError):
                        resources.release(key, Path(str(work) + "@2"))
                    containers.return_value = [("id", "other")]
                    self.assertFalse(resources.release(key, work))
                    docker.assert_not_called()
                    self.assertTrue(record.exists())
                    self.assertTrue(output.exists())
                    containers.return_value = []
                    with patch.object(resources, "mounted_paths", return_value=[output]):
                        self.assertFalse(resources.release(key, work))
                    self.assertTrue(record.exists() and output.exists())
                    containers.return_value = [("id", owner)]
                    docker.side_effect = lambda *args: setattr(containers, "return_value", [])
                    with patch("shutil.rmtree", side_effect=OSError("busy")):
                        with self.assertRaisesRegex(OSError, "busy"):
                            resources.release(key, work)
                    self.assertTrue(record.exists() and output.exists())
                    git = resources.git_reference
                    # Only intercept lock backoff. The du subprocess can also sleep while waiting.
                    with git.locked(git.reference()), patch.object(git, "time") as clock:
                        with self.assertRaises(git.CacheBusy):
                            resources.release(key, work)
                        self.assertEqual([c.args for c in clock.sleep.call_args_list], [(1,), (2,), (4,)])
                        self.assertTrue(record.exists() and output.exists())
                    with (git.reference().parent / "tgoskits.lock").open("a") as lock:
                        fcntl.flock(lock, fcntl.LOCK_EX)
                        with patch.object(git, "time") as clock:
                            clock.sleep.side_effect = lambda _: lock.close()
                            self.assertTrue(resources.release(key, work))
                            clock.sleep.assert_called_once_with(1)
                    docker.assert_called_once_with("stop", "--time", "5", "id")
                    self.assertFalse(record.exists())
                    self.assertFalse(output.exists())
                    self.assertEqual(outside.read_text(), "unrelated")
                    self.assertTrue(bad.exists())

    def test_health_and_admission_share_unrounded_disk_pressure(self):
        for filesystem, free, expected in (("ext4", 1004, 89.96), ("ext4", 1000, 90),
                                           ("btrfs", 3000, 96)):
            def command(*args):
                return filesystem if args[0] == "stat" else "Metadata,single: Size:100, Used:96"
            stat = os.statvfs_result((4096, 4096, 10000, free, free, 100, 80, 80, 0, 255))
            with (self.subTest(fs=filesystem, free=free), patch.object(os, "statvfs", return_value=stat),
                  patch.object(resources, "command", side_effect=command),
                  patch.object(resources, "reclaim")):
                report = health.disk(Path.cwd())
                self.assertAlmostEqual(max(v for k, v in report.items() if k.endswith("_percent")), expected)
                self.assertAlmostEqual(resources.pressure(), expected)
                if expected >= resources.HEAVY_STOP_PERCENT:
                    with self.assertRaises(OSError):
                        resources.admit(heavy=True)
                else:
                    resources.admit(heavy=True)

    def test_disk_pressure_rechecks_and_blocks_without_deleting_live_data(self):
        with patch.object(resources, "pressure") as usage, patch.object(resources, "reclaim") as reclaim:
            usage.return_value = 81
            resources.admit(heavy=True)
            reclaim.assert_not_called()
            usage.side_effect = [92, 83]
            resources.admit(heavy=True)
            reclaim.assert_called_once()
            usage.side_effect = [92, 92]
            with self.assertRaisesRegex(OSError, "disk"):
                resources.admit(heavy=True)
            usage.side_effect = [92, 92]
            resources.admit(heavy=False)
            usage.side_effect = [96, 96]
            with self.assertRaisesRegex(OSError, "disk"):
                resources.admit(heavy=False)

    def test_invalid_download_budget_does_not_block_other_caches(self):
        with (tempfile.TemporaryDirectory() as tmp,
              patch.dict(os.environ, TGOSKITS_CACHE_DIR=tmp, TGOSKITS_CARGO_CACHE_GIB="0", clear=True),
              patch.object(resources.cache, "mounted", return_value=False)):
            compiler = Path(tmp) / "sccache-v1" / ("a" * 64)
            source = Path(tmp) / "assets/sources" / ("b" * 40)
            for path, name in ((compiler, "data"), (source, "source")):
                (path / name).mkdir(parents=True)
                os.utime(path, (1, 1))
            # Pressure checks must never warm inputs or override a preview.
            part = resources.cache.cache_root("blobs") / ("c" * 64) / "part"
            part.parent.mkdir(parents=True)
            part.write_bytes(b"incomplete")
            self.assertFalse(resources.maintain_caches(delete=False, warm=False))
            self.assertTrue(part.exists())
            self.assertTrue(source.exists() and compiler.exists())
            self.assertFalse(resources.maintain_caches(delete=True, warm=False))
            self.assertFalse(part.exists())
            self.assertFalse(source.exists())
            self.assertFalse(compiler.exists())

    def test_pressure_rechecks_disk_when_one_cache_cannot_be_measured(self):
        cache = resources.cache
        with tempfile.TemporaryDirectory() as tmp, patch.dict(os.environ, TGOSKITS_CACHE_DIR=tmp, clear=True):
            unreadable, expired = (cache.cache_root("cargo-v1") / (key * 64) for key in "ab")
            for path in (unreadable, expired):
                (path / "registry").mkdir(parents=True)
                os.utime(path, (1, 1))

            def measure(path):
                if path == unreadable:
                    raise subprocess.CalledProcessError(1, "du")
                return 1

            with (patch.object(cache, "usage_kib", side_effect=measure),
                  patch.object(cache, "mounted", return_value=False),
                  patch.object(resources, "pressure", side_effect=[86, 87, 86, 92]),
                  patch.object(sys, "stderr", new_callable=io.StringIO) as warnings):
                resources.admit(heavy=True)
                self.assertIn(unreadable.name, warnings.getvalue())
                self.assertTrue(unreadable.exists())
                self.assertFalse(expired.exists())
                with self.assertRaisesRegex(OSError, r"92\.00%"):
                    resources.admit(heavy=True)
                self.assertIs(resources.cargo_cache.maintain(delete=False), False)
