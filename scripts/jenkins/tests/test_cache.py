"""Exercise the Docker cache boundary with isolated Jenkins workspaces."""

from contextlib import chdir, redirect_stderr
import io
import os
import signal
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import Mock, patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "runtime"))
sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "cache"))
import cache as shared_cache
import cargo_cache
import docker_run


class CacheTest(unittest.TestCase):
    def test_cancellation_confirms_removal_after_docker_errors(self):
        cid = "a" * 64
        other = "b" * 64
        for outage in ("temporary", "persistent", "late-id"):
            live = {cid, other}
            child = Mock(returncode=None)
            child.poll.return_value = None
            stopped, queried = [], []
            log = io.StringIO()

            def start(cmd, **kwargs):
                path = Path(cmd[cmd.index("--cidfile") + 1])
                if outage == "late-id":
                    path.write_text(cid[:12])
                    child.terminate.side_effect = lambda: path.write_text(cid)
                else:
                    path.write_text(cid)
                return child

            def docker(cmd, **kwargs):
                if cmd[1] == "stop":
                    stopped.append(cmd[-1])
                    if len(stopped) == 1:
                        raise subprocess.TimeoutExpired(cmd, 1)
                    if outage != "persistent":
                        live.discard(cmd[-1])
                        child.poll.return_value = child.returncode = 143
                        return subprocess.CompletedProcess(cmd, 0)
                else:
                    queried.append(cmd)
                    if outage == "late-id" or (len(queried) > 1 and outage == "temporary"):
                        return subprocess.CompletedProcess(cmd, 0, stdout=cid if cid in live else "")
                return subprocess.CompletedProcess(cmd, 1, stdout="")

            with (self.subTest(outage=outage), redirect_stderr(log),
                  patch.object(subprocess, "Popen", side_effect=start) as run,
                  patch.object(subprocess, "run", side_effect=docker),
                  patch.object(docker_run.time, "sleep")):
                docker_run.run_container(["image"], lambda: run.called)
                self.assertEqual(set(stopped), {cid})
                self.assertTrue(1 < len(queried) <= 3)
                self.assertTrue(all(cmd[1] == "ps" and "id=" + cid in cmd for cmd in queried))
                if outage != "persistent":
                    self.assertEqual(live, {other})
                    self.assertNotIn("Could not confirm", log.getvalue())
                else:
                    self.assertIn("Could not confirm", log.getvalue())
                    self.assertIn(cid, log.getvalue())

    def test_cache_timestamp_errors_preserve_container_outcome(self):
        with (tempfile.TemporaryDirectory() as tmp,
              patch.dict(os.environ, TGOSKITS_CACHE_DIR=tmp, NODE_NAME="qcls1-01",
                         EXECUTOR_NUMBER="0", CHECK_ID="test", clear=True),
              patch.object(shared_cache, "mounted", return_value=False)):
            root = Path(tmp)
            workspace = root / "workspace"
            workspace.mkdir()
            (workspace / "rust-toolchain.toml").write_text("test")
            (root / "bin").mkdir()
            (root / "bin/sccache").touch(mode=0o755)

            for expected in (0, 7, 143):
                def run(args, cancelled):
                    self.assertIn("TGOSKITS_SCCACHE=true", args)
                    if expected == 143:
                        try:
                            signal.raise_signal(signal.SIGTERM)
                        except PermissionError:
                            # Some CI containers deny self-signalling. Use the installed handler.
                            handler = signal.getsignal(signal.SIGTERM)
                            self.assertTrue(callable(handler))
                            handler(signal.SIGTERM, None)
                        self.assertEqual(cancelled(), 143)
                        return 0
                    return expected

                mounts = (cargo_cache.downloads(workspace, workspace / ".cargo"), cargo_cache.compiler_cache())
                previous = signal.getsignal(signal.SIGTERM)
                with (self.subTest(status=expected), redirect_stderr(io.StringIO()) as log,
                      patch.object(docker_run, "run_container", side_effect=run),
                      patch.object(os, "utime", side_effect=[None, None, OSError("compiler"), OSError("cargo")])):
                    self.assertEqual(docker_run.managed_run([], [], mounts), expected)
                    self.assertIs(signal.getsignal(signal.SIGTERM), previous)
                    self.assertIn("cargo-v1", log.getvalue())
                    self.assertIn("sccache-v1", log.getvalue())
                for folder in ("cargo-v1", "sccache-v1"):
                    with shared_cache.locked(next((root / folder).iterdir())):
                        pass

    def test_download_limit_reclaims_only_idle_managed_generations(self):
        with tempfile.TemporaryDirectory() as tmp, \
                patch.dict(os.environ, TGOSKITS_CACHE_DIR=tmp, TGOSKITS_CARGO_CACHE_GIB="1", clear=True), \
                patch.object(shared_cache, "mounted", return_value=False):
            root = Path(tmp) / "cargo-v1"
            old, recent, unknown = [root / ("shared-" + char * 64) for char in "abc"]
            for path in (old, recent, unknown):
                path.mkdir(parents=True)
                (path / "registry").mkdir()
            (unknown / "unmanaged").touch()
            os.utime(old, (recent.stat().st_mtime - 60,) * 2)
            # Count disk blocks without allocating gigabytes in the test workspace.
            with patch.object(shared_cache, "usage_kib", return_value=600 * 1024):
                self.assertTrue(cargo_cache.maintain(delete=False))
                self.assertTrue(old.exists() and recent.exists())
                with shared_cache.locked(old, shared=True), patch.object(shared_cache, "mounted", return_value=True):
                    self.assertFalse(cargo_cache.maintain(delete=True))
                    self.assertTrue(old.exists() and recent.exists())
                # Bind mounts may be invisible to Docker's container labels.
                nested = old / "registry" / "mounted"
                nested.mkdir()
                with shared_cache.locked(recent, shared=True), \
                        patch.object(shared_cache, "mounted_paths", return_value=[nested]):
                    for delete in (False, True):
                        self.assertFalse(cargo_cache.maintain(delete=delete))
                        self.assertTrue(nested.exists())
                self.assertTrue(cargo_cache.maintain(delete=True))
                self.assertFalse(old.exists())
                self.assertTrue(recent.exists() and unknown.exists())
                with patch.dict(os.environ, TGOSKITS_CARGO_CACHE_GIB="0"):
                    with self.assertRaises(ValueError):
                        cargo_cache.maintain(delete=True)
                    self.assertTrue(recent.exists())
            # A Docker lookup failure must keep that entry but not prevent
            # independent compiler caches from being reclaimed.
            compiler = Path(tmp) / "sccache-v1" / ("a" * 64)
            (compiler / "data").mkdir(parents=True)
            for item in (recent, compiler):
                os.utime(item, (1, 1))
            with patch.object(shared_cache, "mounted", side_effect=FileNotFoundError("docker")):
                self.assertFalse(cargo_cache.maintain(delete=True))
                self.assertTrue(recent.exists() and compiler.exists())
            with patch.object(shared_cache, "mounted", side_effect=[subprocess.CalledProcessError(1, "docker"), False]):
                self.assertFalse(cargo_cache.maintain(delete=True))
            self.assertTrue(recent.exists())
            self.assertFalse(compiler.exists())

    def test_pull_request_uses_read_only_tools_and_private_cache(self):
        with tempfile.TemporaryDirectory() as tmp:
            source, tools = Path(tmp) / "source", Path(tmp) / "control"
            source.mkdir()
            tools.mkdir()
            (source / "rust-toolchain.toml").write_text("pin")
            cache = Path(tmp) / "cache"
            with (chdir(source), patch.dict(os.environ, clear=True, CI_EVENT="pull_request",
                  CONTROL_DIR=str(tools), TGOSKITS_CACHE_DIR=str(cache), MATRIX_IMAGE="test", MATRIX_PHASE="axvisor",
                  MATRIX_WIFI="true", STARRY_WIFI_PASSWORD="private",
                  TG_EXECUTION_DIR="/host/run", OSTOOL_SERVICE_DIR="/host/service"),
                  patch.object(docker_run, "image_id", return_value="sha256:" + "a" * 64),
                  patch.object(docker_run.subprocess, "check_output", return_value="[]"),
                  patch.object(docker_run, "run_container") as run):
                lock = source / "kernels/axvisor/web-ui/package-lock.json"
                lock.parent.mkdir(parents=True)
                lock.write_text("pin")
                docker_run.launch(["check.py"])
                args = run.call_args.args[0]
                self.assertIn("sha256:" + "a" * 64, args)
                self.assertEqual((tools / "image-id").read_text().strip(), "sha256:" + "a" * 64)
                self.assertIn(f"type=bind,src={tools},dst={tools},readonly", args)
                self.assertNotIn("STARRY_WIFI_PASSWORD", args)
                self.assertNotIn("TG_EXECUTION_DIR", args)
                self.assertNotIn("OSTOOL_SERVICE_DIR", args)
                self.assertNotIn("CARGO_BUILD_JOBS", args)
                self.assertFalse(cache.exists())
                (cache / "inputs/aic8800").mkdir(parents=True)
                (cache / "inputs/images.toml").write_text("images = []")
                os.environ["CARGO_BUILD_JOBS"] = "4"
                docker_run.launch(["check.py"])
                self.assertIn("CARGO_BUILD_JOBS", run.call_args.args[0])
                self.assertFalse(any("/inputs/" in arg or "/tmp/jenkins-" in arg or "/tmp/aic8800" in arg
                                     for arg in run.call_args.args[0]))
                os.environ["CARGO_BUILD_JOBS"] = "0"
                with self.assertRaisesRegex(ValueError, "CARGO_BUILD_JOBS"):
                    docker_run.launch(["check.py"])
                del os.environ["CARGO_BUILD_JOBS"]
                self.assertTrue((source / "target/jenkins/board-home/.cargo").is_dir())
                self.assertIn(str(tools / "scripts/jenkins/runtime/docker_run.py"), args)
                os.environ["CONTROL_DIR"] = str(source)
                with self.assertRaises(ValueError):
                    docker_run.launch(["check.py"])

    def test_axvisor_shares_only_npm_downloads_until_lockfile_changes(self):
        with (tempfile.TemporaryDirectory() as tmp,
              patch.dict(os.environ, clear=True, TGOSKITS_CACHE_DIR=tmp + "/cache", MATRIX_IMAGE="test",
                         MATRIX_PHASE="axvisor", MATRIX_SKIP_IMAGES="true"),
              patch.object(docker_run, "image_id", return_value="sha256:" + "a" * 64),
              patch.object(docker_run.subprocess, "check_output", return_value="[]"),
              patch.object(docker_run, "run_container") as run):
            def launch(name, pin):
                workspace = Path(tmp) / name
                lock = workspace / "kernels/axvisor/web-ui/package-lock.json"
                lock.parent.mkdir(parents=True, exist_ok=True)
                lock.write_text(pin)
                (workspace / "rust-toolchain.toml").write_text("toolchain")
                with chdir(workspace):
                    docker_run.launch(["check.py"])
                args = run.call_args.args[0]
                [dest] = [arg.split("=", 1)[1] for arg in args if arg.startswith("npm_config_cache=")]
                [mount] = [arg for arg in args if arg.endswith(f",dst={dest}/_cacache")]
                return Path(mount.split(",")[1][4:])

            data = launch("a", "same")
            (data / "package").write_bytes(b"cached")
            self.assertEqual((launch("b", "same") / "package").read_bytes(), b"cached")
            other = launch("b", "new")
            self.assertFalse((other / "package").exists())
            os.utime(data.parent, (1, 1))
            with patch.object(shared_cache, "mounted", return_value=False), patch.object(shared_cache, "usage_kib", return_value=1):
                with shared_cache.locked(data.parent, shared=True):
                    cargo_cache.maintain(delete=True)
                    self.assertTrue(data.exists())
                cargo_cache.maintain(delete=True)
                self.assertFalse(data.exists())
                self.assertTrue(other.exists())

    def test_reuse_and_eviction(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            cache = root / "cache"
            with patch.dict(os.environ, clear=True, TGOSKITS_CACHE_DIR=str(cache), MATRIX_IMAGE="test",
                            TGOSKITS_CARGO_SHARED="false", TGOSKITS_SCCACHE="false"), \
                    patch.object(docker_run, "image_id", return_value="sha256:" + "a" * 64), \
                    patch.object(docker_run, "run_container") as run:
                def sources(name):
                    workspace = root / name
                    workspace.mkdir(exist_ok=True)
                    with chdir(workspace), patch.object(docker_run.subprocess, "check_output", return_value="[]"):
                        docker_run.launch(["check.py"])
                    self.assertEqual(run.call_args.args[0].count("--device=/dev/kvm"), 1)
                    return [Path(arg.split(",")[1][4:]) for arg in run.call_args.args[0]
                            if arg.startswith("type=bind,") and "/.cargo/" in arg]

                first = sources("job")
                self.assertEqual({p.name for p in first}, {"git", "registry"})
                self.assertTrue(all(p.is_relative_to(cache) for p in first))
                self.assertEqual(first, sources("job"))
                second = sources("job@2")
                self.assertNotEqual(first, second)
                old = first[0].parent
                other = old.parent / "unrelated"
                other.mkdir()
                for folder in (old, other):
                    os.utime(folder, (1, 1))
                with patch.object(shared_cache, "mounted", return_value=True):
                    cargo_cache.maintain(delete=True)
                    self.assertTrue(old.exists())
                with patch.object(shared_cache, "mounted", return_value=False):
                    cargo_cache.maintain(delete=False)
                    self.assertTrue(old.exists())
                    with shared_cache.locked(old):
                        cargo_cache.maintain(delete=True)
                        self.assertTrue(old.exists())
                    cargo_cache.maintain(delete=True)
                self.assertFalse(old.exists())
                self.assertTrue(other.exists() and second[0].exists())

    def test_shared_downloads_have_common_cargo_locks_and_private_homes(self):
        with tempfile.TemporaryDirectory() as tmp, \
                patch.dict(os.environ, TGOSKITS_CACHE_DIR=tmp + "/cache", clear=True), \
                patch.object(shared_cache, "mounted", return_value=False):
            a, b = Path(tmp) / "a", Path(tmp) / "b"
            for workspace in (a, b):
                workspace.mkdir()
                (workspace / "rust-toolchain.toml").write_text("same")

            def mounts(options):
                return {Path(s.split(",")[1][4:]) for s in options if s.startswith("type=bind,")}

            with cargo_cache.downloads(a, a / ".cargo") as first, \
                    cargo_cache.downloads(b, b / ".cargo") as second:
                shared = mounts(first)
                self.assertEqual(shared, mounts(second))
                self.assertEqual({p.name for p in shared},
                                 {"registry", "git", ".package-cache", ".package-cache-mutate"})
                self.assertIn("CARGO_CACHE_AUTO_CLEAN_FREQUENCY=never", first)
                for p in shared:
                    self.assertEqual(p.is_file(), p.name.startswith("."))
                path = next(iter(shared)).parent
                os.utime(path, (1, 1))
                cargo_cache.maintain(delete=True)
                self.assertTrue(path.exists())
            (b / "rust-toolchain.toml").write_text("new")
            with cargo_cache.downloads(b, b / ".cargo") as changed:
                self.assertTrue(mounts(changed).isdisjoint(shared))
            os.utime(path, (1, 1))
            cargo_cache.maintain(delete=True)
            self.assertFalse(path.exists())

    def test_compiler_host_budget_reclaims_only_the_oldest_idle_cache(self):
        with (tempfile.TemporaryDirectory() as tmp,
              patch.dict(os.environ, TGOSKITS_CACHE_DIR=tmp, clear=True),
              patch.object(shared_cache, "mounted", return_value=False),
              patch.object(shared_cache, "usage_kib", return_value=5 * 1024**2)):
            root = Path(tmp) / "sccache-v1"
            entries = [root / f"{i:064x}" for i in range(17)]
            for path in entries:
                (path / "data").mkdir(parents=True)
            stamp = entries[-1].stat().st_mtime - len(entries)
            for i, path in enumerate(entries):
                os.utime(path, (stamp + i,) * 2)
            with shared_cache.locked(entries[0]):
                self.assertTrue(cargo_cache.sweep_compiler(delete=False))
                self.assertTrue(all(p.exists() for p in entries))
                self.assertTrue(cargo_cache.sweep_compiler(delete=True))
                self.assertFalse(entries[1].exists())
                self.assertTrue(entries[0].exists())
            with patch.dict(os.environ, TGOSKITS_SCCACHE_GIB="75"):
                with shared_cache.locked(root):
                    self.assertFalse(cargo_cache.sweep_compiler(delete=True))
                    self.assertTrue(entries[0].exists())
                self.assertTrue(cargo_cache.sweep_compiler(delete=True))
                self.assertFalse(entries[0].exists())
                self.assertTrue(all(p.exists() for p in entries[2:]))

    def test_compiler_cache_is_exclusive_and_reusable_between_jobs(self):
        with tempfile.TemporaryDirectory() as tmp, \
                patch.dict(os.environ, TGOSKITS_CACHE_DIR=tmp, NODE_NAME="qcls1-01",
                           EXECUTOR_NUMBER="0", CHECK_ID="test", clear=True), \
                patch.object(shared_cache, "mounted", return_value=False):
            root = Path(tmp)
            with cargo_cache.compiler_cache() as missing:
                self.assertFalse(missing)
            binary = root / "bin/sccache"
            binary.parent.mkdir()
            binary.touch(mode=0o755)
            with patch.dict(os.environ, TGOSKITS_SCCACHE="false"), cargo_cache.compiler_cache() as disabled:
                self.assertFalse(disabled)
            with cargo_cache.compiler_cache() as first:
                self.assertTrue(any(f"src={binary}," in arg and arg.endswith(",readonly") for arg in first))
                self.assertIn("TGOSKITS_SCCACHE=true", first)
                data = next(Path(s.split(",")[1][4:]) for s in first if "src=" in s and "readonly" not in s)
                with cargo_cache.compiler_cache() as busy:
                    self.assertFalse(busy)
                with patch.dict(os.environ, EXECUTOR_NUMBER="1"), cargo_cache.compiler_cache() as other:
                    self.assertTrue(other)
                    self.assertFalse(any(str(data) in arg for arg in other))
            with patch.dict(os.environ, CHECK_ID="another"), cargo_cache.compiler_cache() as again:
                self.assertEqual(again, first)
                self.assertIn(f"SCCACHE_BASEDIRS={Path.cwd()}", again)
            with patch.dict(os.environ, CHECK_ID="std-tests", MATRIX_PHASE="workspace", CONTROL_DIR=tmp):
                with cargo_cache.compiler_cache() as dedicated:
                    key = (root / "sccache-key").read_text()
                    self.assertIn(f"{cargo_cache.COMPILER_LABEL}={key}", dedicated)
                    self.assertNotEqual(key, data.parent.name)
                    # A concurrent build may use its own slot, never the leased store.
                    with cargo_cache.compiler_cache() as fallback:
                        self.assertEqual(fallback, first)
                        self.assertEqual((root / "sccache-key").read_text(), data.parent.name)
                        with cargo_cache.compiler_cache() as busy:
                            self.assertFalse(busy)
                with (chdir(root), patch.dict(os.environ, NODE_NAME="qcls1-03", EXECUTOR_NUMBER="2"),
                      cargo_cache.compiler_cache() as moved):
                    self.assertIn(f"SCCACHE_BASEDIRS={root}", moved)
                    self.assertIn(f"type=bind,src={root}/sccache-v1/{key}/data,dst={cargo_cache.SCCACHE_DIR}", moved)
                with (patch.dict(os.environ, MATRIX_TEMPLATE="axloader-qemu-x86-64", MATRIX_PHASE="axvisor", CHECK_ID="suite-one"),
                      cargo_cache.compiler_cache() as left,
                      patch.dict(os.environ, CHECK_ID="suite-two"),
                      cargo_cache.compiler_cache() as right):
                    self.assertTrue(left and right)
                    self.assertNotEqual(left, right)
                with (patch.dict(os.environ, MATRIX_PHASE="axvisor", CHECK_ID="axvisor-qemu-axtest-aarch64"),
                      cargo_cache.compiler_cache() as different):
                    self.assertNotIn(f"{cargo_cache.COMPILER_LABEL}={key}", different)
                    self.assertNotEqual(different, first)
            with patch.dict(os.environ, CHECK_ID="test-starry-riscv64-qemu", MATRIX_PHASE="starry"):
                with cargo_cache.compiler_cache() as starry:
                    self.assertNotEqual(starry, first)
                    with patch.dict(os.environ, NODE_NAME="qcls1-03", EXECUTOR_NUMBER="2"):
                        with cargo_cache.compiler_cache() as concurrent:
                            self.assertTrue(concurrent)
                            self.assertNotEqual(concurrent, starry)
                        with patch.dict(os.environ, MATRIX_PHASE="workspace", CHECK_ID="clippy"), \
                                cargo_cache.compiler_cache() as slot:
                            self.assertEqual(concurrent, slot)
                with (chdir(root), patch.dict(os.environ, NODE_NAME="qcls1-03", EXECUTOR_NUMBER="2",
                                              CHECK_ID="starry-qemu-riscv64"),
                      cargo_cache.compiler_cache() as reused):
                    self.assertIn(f"SCCACHE_BASEDIRS={root}", reused)
                    self.assertEqual([arg for arg in starry if arg.startswith("type=bind,")],
                                     [arg for arg in reused if arg.startswith("type=bind,")])
                with (chdir(root), patch.dict(os.environ, CHECK_ID="suite-starry-qemu-riscv64-qemu-pid1",
                                              MATRIX_TEMPLATE="starry-qemu-riscv64"),
                      cargo_cache.compiler_cache() as leaf):
                    self.assertEqual(leaf, reused)
                with patch.dict(os.environ, CHECK_ID="starry-qemu-aarch64"):
                    with cargo_cache.compiler_cache() as other_arch:
                        self.assertNotEqual(other_arch, starry)
            os.utime(data.parent, (1, 1))
            with patch.object(shared_cache, "mounted", return_value=True):
                with cargo_cache.compiler_cache() as orphan:
                    self.assertFalse(orphan)
                cargo_cache.maintain(delete=True)
                self.assertTrue(data.is_dir())
            with patch.object(shared_cache, "mounted", side_effect=subprocess.TimeoutExpired("docker ps", 30)):
                with cargo_cache.compiler_cache() as unavailable:
                    self.assertFalse(unavailable)
                self.assertFalse(cargo_cache.maintain(delete=True))
                self.assertTrue(data.is_dir())
            cargo_cache.maintain(delete=True)
            self.assertFalse(data.exists())

    def test_compiler_cache_bypasses_build_std_core(self):
        with patch.dict(os.environ, TGOSKITS_SCCACHE="true", clear=True), \
                patch.object(cargo_cache, "SCCACHE", "/bin/echo"), cargo_cache.compiler_server():
            command = [os.environ["RUSTC_WRAPPER"], sys.executable, "-c", "raise SystemExit(7)"]
            for manifest, direct in (("/toolchain/lib/rustlib/src/rust/library/core", True),
                                     ("/project/core", False)):
                with self.subTest(manifest=manifest):
                    env = dict(os.environ, CARGO_PKG_NAME="core", CARGO_MANIFEST_DIR=manifest)
                    result = subprocess.run(command, env=env, capture_output=True, text=True)
                    self.assertEqual(result.returncode, 7 if direct else 0)
                    if not direct:
                        self.assertEqual(result.stdout.strip(), " ".join(command[1:]))

    def test_failed_server_cannot_replace_check_status(self):
        with patch.dict(os.environ, TGOSKITS_SCCACHE="true", clear=True), \
                patch.object(cargo_cache, "SCCACHE", "/bin/echo"), \
                patch.object(cargo_cache, "__file__", "/nonexistent/cargo_cache.py"):
            with cargo_cache.compiler_server():
                self.assertNotIn("RUSTC_WRAPPER", os.environ)
                self.assertNotIn("CARGO_INCREMENTAL", os.environ)
        with patch.dict(os.environ, TGOSKITS_SCCACHE="true", clear=True), \
                patch.object(cargo_cache, "SCCACHE", "/nonexistent/sccache"):
            with cargo_cache.compiler_server():
                self.assertNotIn("RUSTC_WRAPPER", os.environ)
                self.assertNotIn("CARGO_INCREMENTAL", os.environ)
        with patch.dict(os.environ, TGOSKITS_SCCACHE="true", clear=True), \
                patch.object(subprocess, "run", side_effect=[None, subprocess.TimeoutExpired("stop", 10)]):
            with self.assertRaises(SystemExit) as result:
                with cargo_cache.compiler_server():
                    self.assertTrue(os.access(os.environ["RUSTC_WRAPPER"], os.X_OK))
                    self.assertEqual(os.environ["CARGO_INCREMENTAL"], "0")
                    raise SystemExit(7)
            self.assertEqual(result.exception.code, 7)
            self.assertNotIn("RUSTC_WRAPPER", os.environ)
