"""Exercise the Jenkins input cache with real locks and local I/O."""

from concurrent.futures import ThreadPoolExecutor
from contextlib import ExitStack, chdir, contextmanager, redirect_stderr, redirect_stdout
from email.utils import formatdate
import errno
import hashlib
import io
import multiprocessing
import os
from pathlib import Path
import runpy
import signal
import socket
import subprocess
import sys
import tempfile
from threading import Event, current_thread
import time
import tomllib
import unittest
from unittest.mock import patch
from urllib.error import HTTPError
from urllib.request import HTTPRedirectHandler, ProxyHandler, build_opener

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "runtime"))
import blob_cache as blobs
import cache as shared_cache
import docker_run
import input_cache as inputs
import resources


BLOB = b"checked archive"
SHA = hashlib.sha256(BLOB).hexdigest()
URL = "https://github.com/rcore-os/tgosimages/releases/download/v1/file.tar.xz"
PAGE = f'''[[images]]
name = "file"
arch = "x86_64"
version = "1"
description = "test"
url = "{URL}"
sha256 = "{SHA}"
'''.encode()


class InputTest(unittest.TestCase):
    def request_firmware(self, flags, digest=SHA):
        mount = next(arg for arg in flags if "dst=/tmp/jenkins-firmware.sock,readonly" in arg)
        self.assertIn("AIC8800_FIRMWARE_SOCKET=/tmp/jenkins-firmware.sock", flags)
        path = mount.split("src=")[1].split(",")[0]
        with socket.socket(socket.AF_UNIX) as client:
            client.settimeout(3)
            client.connect(path)
            client.sendall((digest + "\n").encode())
            with client.makefile("rb") as response:
                return response.read()

    def setUp(self):
        self.root = Path(self.enterContext(tempfile.TemporaryDirectory()))
        self.enterContext(patch.dict(os.environ, TGOSKITS_CACHE_DIR=str(self.root / "cache"),
                                     CI_EVENT="push", CONTROL_DIR=""))
        # Keep real files, locks and allocations. Only the reported capacity is
        # synthetic so a busy agent cannot turn a cache hit test into an ENOSPC test.
        self.enterContext(patch.object(os, "statvfs", return_value=os.statvfs_result(
            (4096, 4096, 1000000, 500000, 500000, 10000, 5000, 5000, 0, 255))))
        self.fetches = []
        self.remote = {inputs.REGISTRY: b'[[includes]]\nurl = "' + inputs.PAGE_BASE.encode() + b'v1.toml"\n',
                       inputs.PAGE_BASE + "v1.toml": PAGE, URL: BLOB}

        def fetch(url, **kwargs):
            self.fetches.append(url)
            return io.BytesIO(self.remote[url])

        self.enterContext(patch.object(blobs, "urlopen", side_effect=fetch))

    def test_guest_inputs_reuse_repair_and_isolation(self):
        upstream = self.root / "upstream"
        subprocess.run(["git", "init", "-q", str(upstream)], check=True)
        (upstream / "CMakeLists.txt").write_text("fixture")
        subprocess.run(["git", "-C", str(upstream), "add", "."], check=True)
        subprocess.run(["git", "-C", str(upstream), "-c", "user.name=Test", "-c",
                        "user.email=test@example.org", "-c", "commit.gpgsign=false",
                        "commit", "-qm", "fixture"], check=True)
        rev = subprocess.check_output(["git", "-C", str(upstream), "rev-parse", "HEAD"], text=True).strip()
        url = "https://armkeil.blob.core.windows.net/developer/Files/downloads/gnu-a/fixture.tar.xz"
        self.remote[url] = BLOB
        self.enterContext(patch.dict(os.environ, MATRIX_VIRQ="true"))
        self.enterContext(patch.object(inputs, "ZEPHYR_URL", str(upstream), create=True))
        self.enterContext(patch.object(shared_cache, "mounted", return_value=False))
        work = [self.root / name for name in ("first", "second")]
        for root in work:
            pins = root / "virtualization/axvm/tests/guests/virq/inputs.toml"
            pins.parent.mkdir(parents=True)
            pins.write_text(f'zephyr = "{rev}"\nurl = "{url}"\nsha256 = "{SHA}"\n')
            (root / inputs.IMAGE_CONFIG).parent.mkdir(parents=True)
            (root / inputs.IMAGE_CONFIG).touch()

        def mount(args, dest):
            match = [s for s in args if f"dst={dest},readonly" in s]
            self.assertEqual(len(match), 1)
            return Path(match[0].split("src=")[1].split(",")[0])

        with inputs.build_inputs(work[0], "axvisor") as args:
            source = mount(args, "/tmp/jenkins-zephyr")
            archive = mount(args, "/tmp/jenkins-arm.tar.xz")
            self.assertEqual(archive.read_bytes(), BLOB)
            self.assertIn("ZEPHYR_BASE=/tmp/jenkins-zephyr", args)
            self.assertIn("VIRQ_TOOLCHAIN_ARCHIVE=/tmp/jenkins-arm.tar.xz", args)
            upstream.rename(self.root / "offline")
            with inputs.build_inputs(work[1], "axvisor") as second:
                self.assertEqual(mount(second, "/tmp/jenkins-zephyr"), source)
                self.assertEqual(mount(second, "/tmp/jenkins-arm.tar.xz"), archive)
                for folder in (source.parent, archive.parent):
                    os.utime(folder, (1, 1))
                inputs.asset_store.sweep_sources(delete=True)
                blobs.sweep(delete=True)
                self.assertTrue(source.exists() and archive.exists())
        archive.write_bytes(b"broken")
        with inputs.build_inputs(work[1], "axvisor") as args:
            self.assertEqual(mount(args, "/tmp/jenkins-arm.tar.xz").read_bytes(), BLOB)
            self.assertEqual(mount(args, "/tmp/jenkins-zephyr"), source)
        (self.root / "offline").rename(upstream)
        (source / "CMakeLists.txt").write_text("damaged")
        with inputs.build_inputs(work[0], "axvisor") as args:
            self.assertEqual((mount(args, "/tmp/jenkins-zephyr") / "CMakeLists.txt").read_text(), "fixture")
        self.assertEqual(self.fetches, [url, url])
        with patch.dict(os.environ, CI_EVENT="pull_request"), inputs.build_inputs(work[0], "axvisor") as args:
            self.assertFalse(args)
        with patch.dict(os.environ, MATRIX_VIRQ="false"), inputs.build_inputs(work[0], "axvisor") as args:
            self.assertNotIn("ZEPHYR_BASE=/tmp/jenkins-zephyr", args)
        os.utime(source.parent, (1, 1))
        inputs.asset_store.sweep_sources(delete=True)
        self.assertFalse(source.exists())
        # An unusable Git cache must not block other inputs or unrelated phases.
        root = source.parent.parent
        root.rename(self.root / "unavailable")
        root.symlink_to(self.root / "unavailable")
        with inputs.build_inputs(work[0], "workspace") as args:
            self.assertNotIn("ZEPHYR_BASE=/tmp/jenkins-zephyr", args)
        with inputs.build_inputs(work[0], "axvisor") as args:
            self.assertNotIn("ZEPHYR_BASE=/tmp/jenkins-zephyr", args)
            self.assertEqual(mount(args, "/tmp/jenkins-arm.tar.xz").read_bytes(), BLOB)

    def test_late_guest_check_keeps_newer_toolchain(self):
        url = "https://armkeil.blob.core.windows.net/developer/Files/downloads/gnu-a/"
        self.enterContext(patch.object(inputs, "zephyr_source", side_effect=OSError("offline")))

        @contextmanager
        def build(version):
            work = self.root / version
            pins = work / inputs.GUEST_PINS
            pins.parent.mkdir(parents=True, exist_ok=True)
            (work / "cache-generation-ms").write_text(version)
            tool = url + version + ".tar.xz"
            self.remote[tool] = version.encode()
            digest = hashlib.sha256(self.remote[tool]).hexdigest()
            pins.write_text(f'zephyr = "{"a"*40}"\nurl = "{tool}"\nsha256 = "{digest}"\n')
            args = []
            with patch.dict(os.environ, CONTROL_DIR=str(work)), ExitStack() as stack:
                inputs.guest_inputs(work, stack, args, frozenset())
                mount = next(arg for arg in args if "dst=/tmp/jenkins-arm.tar.xz" in arg)
                path = Path(mount.split("src=")[1].split(",")[0])
                self.assertEqual(path.read_bytes(), version.encode())
                yield path

        current = shared_cache.cache_root("assets") / "toolchains/arm-gcc"
        with build("1700000000001") as old:
            with build("1700000000002") as new:
                self.assertTrue(current.samefile(new))
            with build("1700000000001"):
                self.assertTrue(current.samefile(new))
                self.assertTrue(old.exists())
        self.assertTrue(current.samefile(new))
        self.assertFalse(old.exists())

        os.utime(new.parent, (1, 1))
        inputs.asset_store.sweep(delete=True)
        self.assertFalse(current.is_symlink())
        with build("1700000000001") as late:
            self.assertFalse(current.is_symlink())
        self.assertFalse(late.exists())
        with build("1700000000002") as restored:
            self.assertTrue(current.samefile(restored))

    def test_shared_download_repair_and_sweep(self):
        def read(_):
            with blobs.open_blob(URL, SHA) as data:
                return data.read()
        with ThreadPoolExecutor(4) as pool:
            self.assertEqual(list(pool.map(read, range(4))), [BLOB] * 4)
        self.assertEqual(self.fetches, [URL])
        # A second reader must finish before the first releases its lease.
        with ThreadPoolExecutor(1) as pool, blobs.open_blob(URL, SHA):
            self.assertEqual(pool.submit(read, 1).result(timeout=2), BLOB)
        folder = shared_cache.cache_root("inputs-v1") / SHA
        path = folder / "data"
        path.write_bytes(b"damage")
        self.remote[URL] = b"bad download"
        with self.assertRaises(ValueError):
            read(0)
        self.assertFalse(path.exists())
        with self.assertRaises(OSError):
            read(0)
        self.assertEqual(self.fetches.count(URL), 2)
        self.remote[URL] = BLOB
        with patch.object(time, "time", return_value=time.time() + 14):
            self.assertEqual(read(0), BLOB)
        with blobs.open_blob(URL, SHA) as active:
            os.utime(folder, (1, 1))
            blobs.sweep(True)
            self.assertTrue(path.exists())
            self.assertEqual(active.read(), BLOB)
        os.utime(folder, (1, 1))
        blobs.sweep(False)
        self.assertTrue(path.exists())
        blobs.sweep(True)
        self.assertFalse(folder.exists())

    def test_sweep_during_retirement(self):
        folder = shared_cache.cache_root("inputs-v1") / SHA
        folder.mkdir(parents=True)
        data = folder / "data"
        data.write_bytes(BLOB)
        entries = Path.iterdir

        def retire_after_listing(path):
            yield from entries(path)
            if path == folder:
                with patch.object(Path, "iterdir", entries):
                    inputs.asset_store.retire(shared_cache.cache_root("assets"), data)

        with patch.object(Path, "iterdir", retire_after_listing):
            self.assertTrue(blobs.sweep(delete=True))
        self.assertFalse(folder.exists())

    def test_corrupt_cache_waits_for_readers_before_repair(self):
        folder = shared_cache.cache_root("inputs-v1") / SHA
        folder.mkdir(parents=True)
        (folder / "data").write_bytes(b"corrupt")
        first, repeated = Event(), Event()
        verify = blobs.verified

        def observe(path, digest):
            ok = verify(path, digest)
            if not ok:
                (repeated if first.is_set() else first).set()
            return ok

        def read():
            with blobs.open_blob(URL, SHA) as stream:
                return stream.read()

        with ThreadPoolExecutor(4) as pool:
            with shared_cache.locked(folder, shared=True), patch.object(blobs, "verified", observe):
                reader = pool.submit(read)
                self.assertTrue(first.wait(3))
                self.assertFalse(repeated.wait(0.2), "rehashing while another reader holds the lease")
                others = [pool.submit(read) for _ in range(3)]
            self.assertEqual([task.result(timeout=3) for task in [reader, *others]], [BLOB] * 4)
        self.assertEqual(self.fetches, [URL])

    def test_first_reader_cannot_lose_a_just_published_download(self):
        folder = shared_cache.cache_root("inputs-v1") / SHA
        other = b"other"
        other_url = URL + ".other"
        self.remote[other_url] = other
        attempted = False

        def compete():
            nonlocal attempted
            attempted = True
            with self.assertRaises(OSError) as error:
                with blobs.open_blob(other_url, hashlib.sha256(other).hexdigest()):
                    self.fail("a second download evicted the first reader's file")
            self.assertEqual(error.exception.errno, errno.ENOSPC)

        @contextmanager
        def on_release(path, **kwargs):
            with shared_cache.locked(path, **kwargs) as fd:
                yield fd
            # Force a competing reservation at the earliest possible unlock.
            if path == folder and not attempted and (folder / "data").exists():
                compete()

        def read_again():
            with blobs.open_blob(URL, SHA) as second:
                return second.read()

        with (ThreadPoolExecutor(1) as pool,
              patch.object(blobs, "limit_bytes", return_value=len(BLOB)),
              patch.object(blobs, "locked", on_release),
              blobs.open_blob(URL, SHA) as first):
            if not attempted:
                compete()
            self.assertEqual(pool.submit(read_again).result(timeout=3), BLOB)
            self.assertEqual(first.read(), BLOB)
        self.assertEqual(self.fetches.count(URL), 1)

    def test_truncated_download_shares_the_retry_window(self):
        response = io.BytesIO(BLOB[:-1])
        response.headers = {"Content-Length": str(len(BLOB))}
        with patch.object(blobs, "urlopen", side_effect=[response, io.BytesIO(BLOB)]) as fetch:
            with self.assertRaises(ValueError), blobs.open_blob(URL, SHA):
                self.fail("truncated content was served")
            # A request during backoff must not postpone the next attempt.
            retry = shared_cache.cache_root("inputs-v1") / SHA / "retry"
            started = time.time() - 6
            os.utime(retry, (started, started))
            with self.assertRaises(OSError), blobs.open_blob(URL, SHA):
                self.fail("download bypassed backoff")
            self.assertEqual(fetch.call_count, 1)
        with (patch.object(time, "time", return_value=started + 14),
              blobs.open_blob(URL, SHA) as stream):
            self.assertEqual(stream.read(), BLOB)

    def test_maintenance_reports_missing_resources_and_recovery(self):
        def audit(*options):
            log = io.StringIO()
            with (redirect_stderr(log), patch.object(sys, "argv", ["resources.py", "maintain", *options]),
                  self.assertRaises(SystemExit) as stopped):
                runpy.run_path(resources.__file__, run_name="__main__")
            return int(stopped.exception.code), log.getvalue()

        work, url = self.firmware_fixture()
        folder = shared_cache.cache_root("inputs-v1") / SHA
        folder.mkdir(parents=True)
        part = folder / "part"
        part.write_bytes(b"previous download")
        index_part = shared_cache.cache_root("inputs") / "images.part"
        index_part.parent.mkdir(exist_ok=True)
        index_part.write_bytes(b"previous index")
        expired = shared_cache.cache_root("sccache-v1") / ("a" * 64)
        (expired / "data").mkdir(parents=True)
        os.utime(expired, (1, 1))
        self.enterContext(patch.object(shared_cache, "mounted", return_value=False))
        with chdir(work), patch.object(blobs, "urlopen", side_effect=OSError("offline")):
            with patch.dict(os.environ, TGOSKITS_CARGO_CACHE_GIB="0"):
                result, log = audit()
            self.assertNotEqual(result, 0)
            self.assertIn("Cargo", log)
            self.assertIn("Missing build inputs: test.bin, images.toml", log)
            self.assertEqual(part.read_bytes(), b"previous download")
            with chdir(self.root):
                result, log = audit()
                self.assertNotEqual(result, 0)
                self.assertIn("firmware.sha256", log)

        # Once the backoffs expire, recover the firmware and index independently.
        with chdir(work), patch.object(time, "time", return_value=time.time() + 301):
            def recover(location, **kwargs):
                if location == url:
                    return io.BytesIO(BLOB)
                raise OSError("index offline")

            with patch.object(blobs, "urlopen", side_effect=recover):
                result, log = audit()
                self.assertNotEqual(result, 0)
                self.assertIn("Missing build inputs: images.toml", log)
                self.assertTrue(blobs.verified(folder / "data", SHA))
                self.assertEqual(part.read_bytes(), b"previous download")
        with chdir(work), patch.object(time, "time", return_value=time.time() + 602):
            with patch.object(blobs, "urlopen", return_value=io.BytesIO(PAGE)):
                self.assertEqual(audit()[0], 0)
                self.assertEqual(index_part.read_bytes(), b"previous index")
                self.assertEqual(list(folder.glob("part*")), [part])
            with patch.object(blobs, "urlopen", side_effect=OSError("offline")):
                self.assertEqual(audit()[0], 0)
                self.assertTrue(expired.exists())
                (shared_cache.cache_root("inputs-v1") / SHA / "data").unlink()
                result, log = audit()
                self.assertNotEqual(result, 0)
                self.assertIn("Missing build inputs: test.bin", log)
                self.assertNotIn("images.toml", log)
                self.assertEqual(part.read_bytes(), b"previous download")
                self.assertNotEqual(audit("--delete-expired")[0], 0)
                self.assertFalse(expired.exists())
                self.assertFalse(part.exists())

    def test_no_space_rejects_known_and_streamed_downloads(self):
        for size in (str(len(BLOB)), None):
            with self.subTest(size=size):
                response = io.BytesIO(BLOB)
                response.headers = {"Content-Length": size} if size else {}
                with (patch.object(blobs, "urlopen", return_value=response) as fetch,
                      patch.object(os, "statvfs", return_value=os.statvfs_result(
                          (4096, 4096, 100, 10, 10, 100, 90, 90, 0, 255))),
                      self.assertRaises(OSError) as error):
                    with blobs.open_blob(URL, SHA):
                        self.fail("download exceeded the disk headroom")
                self.assertEqual(error.exception.errno, errno.ENOSPC)
                fetch.assert_not_called()
                folder = shared_cache.cache_root("inputs-v1") / SHA
                self.assertFalse((folder / "part").exists() or (folder / "data").exists())
        with blobs.open_blob(URL, SHA) as data:
            self.assertEqual(data.read(), BLOB)

    def test_space_retry_probes_capacity_before_reopening_upstream(self):
        work, firmware_url = self.firmware_fixture()
        other = self.remote[URL] = b"x" * len(BLOB)
        digest = hashlib.sha256(other).hexdigest()
        with patch.object(blobs, "limit_bytes", return_value=len(BLOB)):
            # Another checkout does not know about this revision's firmware pins.
            with inputs.build_inputs(work, "workspace") as flags:
                self.assertEqual(self.request_firmware(flags), BLOB)
                for _ in range(5):
                    with self.assertRaises(OSError) as error:
                        with blobs.open_blob(URL, digest):
                            self.fail("a concurrent download evicted the active build's firmware")
                    self.assertEqual(error.exception.errno, errno.ENOSPC)
                self.assertEqual(self.fetches, [firmware_url, URL])
            with blobs.open_blob(URL, digest) as recovered:
                self.assertEqual(recovered.read(), other)
            self.assertEqual(self.fetches, [firmware_url, URL, URL])

    def test_archive_reclaims_only_the_abandoned_transfer_beside_leased_firmware(self):
        work, _ = self.firmware_fixture()
        folder = shared_cache.cache_root("inputs-v1") / SHA
        folder.mkdir(parents=True)
        part = folder / "part"
        part.write_bytes(b"interrupted")
        archive = self.remote[URL] = b"new archive"
        digest = hashlib.sha256(archive).hexdigest()
        with chdir(work), patch.object(blobs, "limit_bytes", return_value=len(BLOB) + len(archive)):
            self.assertTrue(inputs.maintain())
            self.assertEqual(part.read_bytes(), b"interrupted")
            with inputs.build_inputs(work, "workspace"), blobs.open_blob(URL, digest) as image:
                self.assertEqual(image.read(), archive)
                self.assertFalse(part.exists())
                self.assertTrue(blobs.verified(folder / "data", SHA))

    def test_rejected_content_length_expires_without_bypassing_disk_checks(self):
        response = io.BytesIO(BLOB)
        response.headers = {"Content-Length": str(len(BLOB) + 1)}
        with (patch.object(blobs, "limit_bytes", return_value=len(BLOB)),
              patch.object(blobs, "urlopen", side_effect=[response, io.BytesIO(BLOB)]) as fetch):
            with self.assertRaises(OSError) as error, blobs.open_blob(URL, SHA):
                self.fail("oversized reservation succeeded")
            self.assertEqual(error.exception.errno, errno.ENOSPC)
            now = time.time()
            with (patch.object(time, "time", return_value=now + 30),
                  self.assertRaises(OSError), blobs.open_blob(URL, SHA)):
                self.fail("the immediate retry ignored the rejected size")
            with (patch.object(time, "time", return_value=now + 46),
                  patch.object(os, "statvfs", return_value=os.statvfs_result(
                      (4096, 4096, 100, 10, 10, 100, 90, 90, 0, 255))),
                  self.assertRaises(OSError), blobs.open_blob(URL, SHA)):
                self.fail("an expired size hint bypassed disk admission")
            self.assertEqual(fetch.call_count, 1)
            with (patch.object(time, "time", return_value=now + 46),
                  blobs.open_blob(URL, SHA) as recovered):
                self.assertEqual(recovered.read(), BLOB)
            self.assertEqual(fetch.call_count, 2)

    def test_index_write_failure_cannot_bypass_disk_protection(self):
        work = self.root / "workspace"
        work.mkdir()
        with (patch.object(os, "statvfs", return_value=os.statvfs_result(
                (4096, 4096, 100, 10, 10, 100, 90, 90, 0, 255))),
              self.assertRaises(OSError) as blocked):
            with inputs.build_inputs(work, "arceos"):
                self.fail("index write would consume reserved space")
        self.assertEqual(blocked.exception.errno, errno.ENOSPC)
        for code in (errno.ENOSPC, errno.EDQUOT):
            with self.subTest(code=code), patch.object(Path, "replace", side_effect=OSError(code, "full")):
                with self.assertRaises(OSError) as error:
                    with inputs.build_inputs(work, "arceos"):
                        self.fail("container would start with unrestricted image downloads")
                self.assertEqual(error.exception.errno, code)
        with inputs.build_inputs(work, "arceos") as flags:
            self.assertTrue(any("jenkins-archive.sock" in flag for flag in flags))

    def test_admission_evicts_only_idle_downloads(self):
        root = shared_cache.cache_root("inputs-v1")
        old, busy = (root / (key * 64) for key in "ab")
        for folder in (old, busy):
            folder.mkdir(parents=True)
            (folder / "data").write_bytes(b"x" * 8192)
        os.utime(busy, (1, 1))
        assets = shared_cache.cache_root("assets")
        key = ("images", "x86_64", "old")
        inputs.asset_store.replace_link(assets, key, old / "data", 123000000000)
        link = assets.joinpath(*key)
        with (shared_cache.locked(busy, shared=True),
              patch.object(blobs, "limit_bytes", return_value=16384)):
            with self.assertRaises(OSError) as error:
                with blobs.open_blob(URL, SHA, evict=False):
                    self.fail("manual audit exceeded its budget")
            self.assertEqual(error.exception.errno, errno.ENOSPC)
            self.assertTrue(old.exists())
            self.assertTrue(link.exists())
            with inputs.image_blob(inputs.registry(), SHA) as data:
                self.assertEqual(data.read(), BLOB)
                self.assertTrue(busy.exists())
                self.assertFalse(old.exists())
                self.assertFalse(link.is_symlink())
                self.assertEqual(link.with_name(".evicted-old").lstat().st_mtime_ns, 123000000000)

    def test_admission_stops_as_soon_as_disk_headroom_recovers(self):
        root = shared_cache.cache_root("inputs-v1")
        old, recent = (root / (key * 64) for key in "ab")
        for folder, size in ((old, 32), (recent, 1024)):
            folder.mkdir(parents=True)
            (folder / "data").write_bytes(b"x" * (size * 1024))
        # Reclaiming a partial during the rejected reservation must not make
        # the older payload look newer than the one we want to retain.
        (old / "part").write_bytes(b"interrupted")
        stamp = time.time() - 30
        os.utime(old, (stamp, stamp))
        os.utime(recent, (stamp + 10, stamp + 10))

        def disk(_):
            # The first eviction frees eight blocks in addition to one spare.
            free = 101 if old.exists() else 109
            return os.statvfs_result((4096, 4096, 1000, free, free, 100, 90, 90, 0, 255))

        # The newer entry cannot be counted towards a reservation while leased.
        large = self.remote[URL] = b"z" * (128 * 1024)
        with (patch.object(os, "statvfs", side_effect=disk), shared_cache.locked(recent, shared=True),
              self.assertRaises(OSError) as blocked):
            with blobs.open_blob(URL, hashlib.sha256(large).hexdigest()):
                self.fail("admitted an impossible reservation")
        self.assertEqual(blocked.exception.errno, errno.ENOSPC)
        self.assertTrue((old / "data").is_file())
        self.assertFalse((old / "part").exists())
        blob = self.remote[URL] = b"y" * (32 * 1024)
        with (patch.object(os, "statvfs", side_effect=disk),
              blobs.open_blob(URL, hashlib.sha256(blob).hexdigest()) as stream):
            self.assertEqual(stream.read(), blob)
        self.assertFalse(old.exists())
        self.assertTrue((recent / "data").is_file())

    def test_abandoned_reservations_are_reclaimed_without_touching_live_downloads(self):
        folder = shared_cache.cache_root("inputs-v1") / ("a" * 64)
        part = folder / "part"
        audit_part = folder / ("part." + "c" * 16)
        with shared_cache.locked(folder, create=True):
            part.write_bytes(b"x" * 8192)
            audit_part.write_bytes(b"partial audit")
            with patch.object(blobs, "limit_bytes", return_value=8192), redirect_stderr(io.StringIO()) as log:
                self.assertFalse(blobs.sweep(True))
                self.assertIn("13 bytes", log.getvalue())
            self.assertTrue(part.is_file() and audit_part.is_file())
        blobs.sweep(False)
        self.assertTrue(part.is_file() and audit_part.is_file())
        blobs.sweep(True)
        self.assertFalse(part.exists() or audit_part.exists())
        # The next download must also recover abandoned space between scheduled sweeps.
        folder.mkdir(exist_ok=True)
        part.write_bytes(b"x" * 8192)
        complete = folder.parent / ("b" * 64) / "data"
        complete.parent.mkdir()
        complete.write_bytes(b"keep")
        os.utime(complete.parent, (time.time() - 60,) * 2)
        with patch.object(blobs, "limit_bytes", return_value=len(BLOB) + 4):
            # Removing the abandoned download alone would restore the budget.
            preview = io.StringIO()
            with redirect_stdout(preview):
                self.assertTrue(blobs.sweep(False))
            self.assertIn(f"Abandoned input download: {folder.name}", preview.getvalue())
            self.assertNotIn(complete.parent.name, preview.getvalue())
            self.assertTrue(part.exists())
            self.assertEqual(complete.read_bytes(), b"keep")
            # Manual previews cannot delete anything. With no reliable pins a
            # regular download can reclaim the part, but never the complete file.
            with self.assertRaises(OSError) as refused, blobs.open_blob(URL, SHA, evict=False):
                self.fail("manual audit spent space reserved by an abandoned download")
            self.assertEqual(refused.exception.errno, errno.ENOSPC)
            self.assertTrue(part.exists())
            with shared_cache.locked(folder), self.assertRaises(OSError) as busy:
                with blobs.open_blob(URL, SHA, protected=None):
                    self.fail("reclaimed a live download")
            self.assertEqual(busy.exception.errno, errno.ENOSPC)
            self.assertTrue(part.exists())
            with blobs.open_blob(URL, SHA, protected=None) as data:
                self.assertEqual(data.read(), BLOB)
            self.assertFalse(part.exists())
            # A second reservation would have to delete a complete entry.
            other = self.remote[URL + ".other"] = b"more"
            with self.assertRaises(OSError) as full:
                with blobs.open_blob(URL + ".other", hashlib.sha256(other).hexdigest(), protected=None):
                    self.fail("evicted a complete entry without a reliable manifest")
            self.assertEqual(full.exception.errno, errno.ENOSPC)
            self.assertEqual(complete.read_bytes(), b"keep")

        # A denied preview must not prevent the next regular repair of the same digest.
        target = folder.parent / SHA
        (target / "data").unlink()
        stale = target / "part"
        stale.write_bytes(b"old")
        with patch.object(blobs, "limit_bytes", return_value=len(BLOB) + 4):
            with self.assertRaises(OSError) as error, blobs.open_blob(URL, SHA, evict=False):
                self.fail("manual audit ignored the previous download")
            self.assertEqual(error.exception.errno, errno.ENOSPC)
            self.assertEqual(stale.read_bytes(), b"old")
            with blobs.open_blob(URL, SHA, protected=None) as data:
                self.assertEqual(data.read(), BLOB)
            self.assertFalse(stale.exists())

    def test_maintenance_cannot_evict_its_own_firmware_during_warmup(self):
        extra = b"another file"
        work, _ = self.firmware_fixture(extra=extra)
        root = shared_cache.cache_root("inputs-v1")
        with chdir(work), patch.object(blobs, "limit_bytes", return_value=len(BLOB)):
            self.assertFalse(inputs.maintain(delete=True))
            self.assertTrue(blobs.verified(root / SHA / "data", SHA))
            # A repair at the start of the manifest must not evict a valid later entry.
            (root / SHA / "data").write_bytes(b"corrupt")
            digest = hashlib.sha256(extra).hexdigest()
            (root / digest).mkdir(exist_ok=True)
            (root / digest / "data").write_bytes(extra)
            os.utime(root / digest, (1, 1))
            self.assertFalse(inputs.maintain(delete=True))
            self.assertTrue(blobs.verified(root / digest / "data", digest))

    def test_offline_maintenance_preserves_pinned_firmware_and_expires_unused_files(self):
        work, _ = self.firmware_fixture()
        with chdir(work):
            root = shared_cache.cache_root("inputs-v1")
            part = root / SHA / "part"
            part.parent.mkdir(parents=True)
            part.write_bytes(b"interrupted")
            self.assertTrue(inputs.maintain())
            self.assertEqual(part.read_bytes(), b"interrupted")
            unused = root / ("b" * 64)
            unused.mkdir()
            (unused / "data").write_bytes(b"unused")
            (unused / "part").write_bytes(b"abandoned")
            for path in (root / SHA, unused):
                os.utime(path, (1, 1))
            with patch.object(blobs, "urlopen", side_effect=OSError("offline")) as fetch:
                # An incomplete maintenance checkout cannot identify obsolete pins.
                with chdir(self.root):
                    self.assertFalse(inputs.maintain(delete=True))
                    self.assertTrue(blobs.verified(root / SHA / "data", SHA))
                self.assertTrue(inputs.maintain(delete=True))
                fetch.assert_not_called()
            self.assertFalse(part.exists())
            self.assertTrue(blobs.verified(root / SHA / "data", SHA))
            self.assertFalse(unused.exists())

    def test_image_download_preserves_firmware_for_the_next_offline_build(self):
        control, _ = self.firmware_fixture()
        work = self.root / "older-checkout"
        work.mkdir()
        archive = b"image" * 1024
        digest = hashlib.sha256(archive).hexdigest()
        self.remote[URL] = archive
        self.remote[inputs.PAGE_BASE + "v1.toml"] = PAGE.replace(SHA.encode(), digest.encode())
        root = shared_cache.cache_root("inputs-v1")
        # The older checkout has no driver, so only the trusted snapshot knows
        # that the firmware must survive this archive's reservation.
        with chdir(control):
            self.assertTrue(inputs.maintain())
        with (chdir(work), patch.dict(os.environ, CONTROL_DIR=str(control)),
              patch.object(blobs, "limit_bytes", return_value=len(archive) + len(BLOB)),
              inputs.build_inputs(work, "arceos") as args):
            socket = next(x for x in args if "dst=/tmp/jenkins-archive.sock," in x)
            sock = Path(socket.split("src=")[1].split(",")[0])
            # Evicting the newer idle archive alone is sufficient.
            idle = root / ("b" * 64)
            idle.mkdir()
            (idle / "data").write_bytes(b"idle" * 512)
            os.utime(root / SHA, (1, 1))
            with docker_run.image_registry(sock):
                registry = tomllib.loads(Path("tmp/axbuild/.image.toml").read_text())["registry"]
                client = build_opener(ProxyHandler({}))
                with client.open(registry, timeout=3) as response:
                    image = tomllib.loads(response.read().decode())["images"][0]
                with client.open(image["url"], timeout=3) as response:
                    self.assertEqual(response.read(), archive)
            self.assertFalse(idle.exists())
        with (patch.object(blobs, "urlopen", side_effect=OSError("offline")) as fetch,
              inputs.build_inputs(control, "workspace") as args):
            self.assertIn("AIC8800_FIRMWARE_DIR=/tmp/aic8800", args)
            fetch.assert_not_called()

    def test_pressure_before_checkout_and_before_launch_preserves_firmware(self):
        work, _ = self.firmware_fixture()
        empty = self.root / "empty"
        empty.mkdir()
        pr = self.root / "pr"
        manifest = Path("drivers/net/aic8800/firmware.sha256")
        (pr / manifest).parent.mkdir(parents=True)
        (pr / manifest).write_text((work / manifest).read_text().replace(SHA, "b" * 64))
        root = shared_cache.cache_root("inputs-v1")
        for workspace, event in ((empty, "push"), (work, "push"), (pr, "pull_request")):
            with chdir(work):
                self.assertTrue(inputs.maintain())
            with (self.subTest(path=workspace, event=event), chdir(workspace),
                  patch.dict(os.environ, CONTROL_DIR=str(work), CI_EVENT=event),
                  patch.object(blobs, "urlopen", side_effect=OSError("offline")) as fetch,
                  patch.object(resources, "pressure", return_value=86)):
                (shared_cache.cache_root("pressure") / "last-sweep").unlink(missing_ok=True)
                unused = root / ("b" * 64)
                unused.mkdir(exist_ok=True)
                (unused / "data").write_bytes(b"unused")
                for path in (unused, root / SHA):
                    os.utime(path, (1, 1))
                resources.admit(heavy=workspace == work)
                self.assertFalse(unused.exists())
                self.assertTrue(blobs.verified(root / SHA / "data", SHA))
                with inputs.build_inputs(workspace, "workspace") as options:
                    self.assertEqual("AIC8800_FIRMWARE_DIR=/tmp/aic8800" in options, workspace != empty)
                fetch.assert_not_called()

    def test_refresh_validates_sources_and_preserves_last_good_index(self):
        old = inputs.registry()
        self.assertEqual(old[0]["url"], URL)
        self.assertEqual(inputs.registry(), old)
        self.assertEqual(len(self.fetches), 2)
        cache = shared_cache.cache_root("inputs") / "images.toml"
        cache.write_bytes(cache.read_bytes().replace(b"file.tar.xz", b"other.tar.xz"))
        self.assertEqual(inputs.registry(), old)
        self.assertEqual(len(self.fetches), 4)
        self.fetches.clear()
        self.remote[inputs.REGISTRY] = b'[[includes]]\nurl = "http://localhost:9999/internal"'
        started = time.time() + 86410
        with patch.object(time, "time", return_value=started) as clock:
            def slow_page(url, **kwargs):
                self.fetches.append(url)
                clock.return_value += 40
                return io.BytesIO(self.remote[url])

            with patch.object(blobs, "urlopen", side_effect=slow_page):
                self.assertEqual(inputs.registry(), old)
            clock.return_value = started + 40 + 299
            self.assertEqual(inputs.registry(), old)
        self.assertEqual(self.fetches, [inputs.REGISTRY])
        self.remote[inputs.REGISTRY] = PAGE.replace(b"file.tar.xz", b"new.tar.xz")
        with patch.object(time, "time", return_value=started + 40 + 300):
            self.assertTrue(inputs.registry()[0]["url"].endswith("new.tar.xz"))
        # A previously usable fallback may expire while a refresh is in flight.
        with (patch.object(time, "time", return_value=cache.stat().st_mtime + 7 * 86400 - 10) as clock,
              patch.object(blobs, "urlopen", side_effect=slow_page)):
            self.remote[inputs.REGISTRY] = b"invalid"
            self.assertEqual(inputs.registry(), [])

    def test_image_snapshot_only_serves_the_index_during_the_check(self):
        work = self.root / "work"
        work.mkdir()
        cache = shared_cache.cache_root("inputs") / "images.toml"
        cache.parent.mkdir(parents=True)
        with chdir(work):
            for invalid in ("[[images", "images = []", 'includes = ["remote"]\n[[images]]'):
                cache.write_text(invalid)
                with (patch.object(blobs, "urlopen", side_effect=OSError),
                      inputs.build_inputs(work, "arceos") as flags):
                    self.assertFalse(any("jenkins-archive.sock" in flag for flag in flags))
            cache.write_bytes(PAGE)
            with inputs.archive_server(inputs.registry()) as sock:
                with patch.dict(os.environ, CI_EVENT="pull_request"), docker_run.image_registry(sock):
                    self.assertFalse(inputs.IMAGE_CONFIG.exists())
                with docker_run.image_registry(sock):
                    url = tomllib.loads(inputs.IMAGE_CONFIG.read_text())["registry"]
                    self.assertTrue(url.startswith("http://127.0.0.1:"))
                    cache.write_bytes(PAGE.replace(b"file.tar.xz", b"updated.tar.xz"))
                    client = build_opener(ProxyHandler({}))
                    with client.open(url, timeout=2) as response:
                        item = tomllib.loads(response.read().decode())["images"][0]
                        self.assertTrue(item["url"].endswith(f"/{SHA}/file.tar.xz"))
                        self.assertEqual(item["sha256"], SHA)
                self.assertFalse(inputs.IMAGE_CONFIG.exists())
                with self.assertRaises(OSError):
                    client.open(url, timeout=2)
                inputs.IMAGE_CONFIG.write_text("existing")
                with docker_run.image_registry(sock):
                    self.assertEqual(inputs.IMAGE_CONFIG.read_text(), "existing")
                self.assertEqual(inputs.IMAGE_CONFIG.read_text(), "existing")

    def test_single_version_upgrade_during_read(self):
        old = inputs.registry()
        current = self.root / "cache/assets/images/x86_64/file"
        newer = b"new rootfs"
        digest = hashlib.sha256(newer).hexdigest()
        url = URL.replace("v1", "v2")
        self.remote[url] = newer
        item = dict(old[0], sha256=digest, url=url, version="2", released_at="2026-01-01T00:00:00Z")
        with inputs.image_blob(old, SHA) as reader:
            self.assertEqual(current.read_bytes(), BLOB)
            original = Path(reader.name)
            self.assertEqual(original, self.root / "cache/assets/blobs" / SHA / "data")
            index = shared_cache.cache_root("inputs") / "images.toml"
            os.utime(index, (1, 1))
            self.remote[inputs.PAGE_BASE + "v1.toml"] = inputs.encode([item, old[0]])
            updated = inputs.registry()
            with patch.object(blobs, "urlopen", return_value=io.BytesIO(b"truncated")):
                with self.assertRaises(ValueError), inputs.image_blob(updated, digest):
                    self.fail("invalid update")
            self.assertEqual(current.read_bytes(), BLOB)
            (original.parent.parent / digest / "retry").unlink()
            with inputs.image_blob(updated, digest):
                self.assertEqual(current.read_bytes(), newer)
                self.assertEqual(reader.read(), BLOB)
                self.assertTrue(original.exists())
        self.assertFalse(original.exists())
        for snapshot in (updated, old):
            with inputs.image_blob(snapshot, SHA) as previous:
                self.assertEqual(previous.read(), BLOB)
                self.assertEqual(current.read_bytes(), newer)
            self.assertFalse(original.exists())

    def test_cancel_last_reader_after_image_upgrade(self):
        payload = b"a" * (4 * 1024 * 1024)
        digest = hashlib.sha256(payload).hexdigest()
        url = URL.replace("v1", "old")
        self.remote[url] = payload
        current = list(inputs.registry())
        old = [dict(current[0], sha256=digest, url=url)]
        previous = shared_cache.cache_root("inputs-v1") / digest / "data"
        with socket.socket(socket.AF_UNIX) as client, ExitStack() as service:
            client.settimeout(2)
            client.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, 4096)
            sock = service.enter_context(inputs.archive_server(old))
            client.connect(str(sock))
            client.sendall((digest + "\n").encode())
            # Leave the body unread while another build switches the image.
            self.assertEqual(client.recv(1), str(len(payload))[0].encode())
            with inputs.image_blob(current, SHA):
                self.assertTrue(previous.exists())
        self.assertFalse(previous.exists())
        self.assertEqual((shared_cache.cache_root("assets") / "images/x86_64/file").read_bytes(), BLOB)

    def test_shared_digest_and_same_version_replacement(self):
        old = inputs.registry()
        root = self.root / "cache/assets"
        image = root / "images/x86_64/file"
        tool = root / "toolchains/arm-gcc"
        with inputs.image_blob(old, SHA), inputs.asset_store.blob([("toolchains", "arm-gcc")], URL, SHA):
            self.assertTrue(image.samefile(tool))
        new = b"rebuilt rootfs"
        digest = hashlib.sha256(new).hexdigest()
        self.remote[URL] = new
        replacement = [dict(old[0], sha256=digest)]
        with inputs.image_blob(replacement, digest):
            self.assertEqual(image.read_bytes(), new)
            self.assertEqual(tool.read_bytes(), BLOB)
        with inputs.asset_store.blob([("toolchains", "arm-gcc")], URL, digest):
            self.assertFalse((root / "blobs" / SHA).exists())
            self.assertTrue(image.samefile(tool))
        # A pinned older release may not evict the current one even under pressure.
        self.remote[URL] = BLOB
        historical = [old[0], dict(replacement[0], version="2")]
        with patch.object(blobs, "limit_bytes", return_value=max(len(new), len(BLOB))):
            with self.assertRaises(OSError), inputs.image_blob(historical, SHA):
                self.fail("upgrade requires room for both versions")
        self.assertEqual(image.read_bytes(), new)
        os.utime(image.resolve().parent, (1, 1))
        inputs.asset_store.sweep(delete=False)
        self.assertTrue(image.is_symlink() and tool.is_symlink())
        inputs.asset_store.sweep(delete=True)
        self.assertFalse(image.is_symlink() or tool.is_symlink())

    def test_registry_download_is_lazy_and_verified(self):
        class NoRedirect(HTTPRedirectHandler):
            def redirect_request(self, *args):
                raise AssertionError("managed downloads must not redirect to the upstream")

        client = build_opener(ProxyHandler({}), NoRedirect())
        with chdir(self.root), inputs.archive_server(inputs.registry()) as sock:
            with docker_run.image_registry(sock):
                config = tomllib.loads(Path("tmp/axbuild/.image.toml").read_text())
                with client.open(config["registry"], timeout=3) as response:
                    entry = tomllib.loads(response.read().decode())["images"][0]
                self.assertTrue(entry["url"].startswith("http://127.0.0.1:"))
                self.assertTrue(entry["url"].endswith("/file.tar.xz"))
                self.assertNotIn(URL, self.fetches)
                for _ in range(2):
                    with client.open(entry["url"], timeout=3) as response:
                        self.assertEqual(response.read(), BLOB)
                self.assertEqual(self.fetches.count(URL), 1)
                (shared_cache.cache_root("inputs-v1") / SHA / "data").unlink()
                with patch.object(blobs, "limit_bytes", return_value=1):
                    for _ in range(5):
                        with self.assertRaises(HTTPError) as raised:
                            client.open(entry["url"], timeout=3)
                        with raised.exception as error:
                            self.assertEqual(error.code, 507)
                    self.assertEqual(self.fetches.count(URL), 2)
                with patch.object(blobs, "urlopen", side_effect=TimeoutError) as upstream:
                    for _ in range(4):
                        with self.assertRaises(HTTPError) as failed:
                            client.open(entry["url"], timeout=3)
                        with failed.exception as error:
                            self.assertEqual(error.code, 503)
                    self.assertEqual(upstream.call_count, 1)
                # axbuild's retries at 2, 6, 14 and 30 seconds must be able to recover.
                with (patch.object(time, "time", return_value=time.time() + 14),
                      client.open(entry["url"], timeout=3) as response):
                    self.assertEqual(response.read(), BLOB)
        self.assertFalse(sock.exists())

    def firmware_fixture(self, **files):
        work = self.root / "workspace"
        source = work / "drivers/net/aic8800"
        source.mkdir(parents=True)
        revision = "a" * 40
        base = f"https://raw.githubusercontent.com/org/repo/{revision}/board/"
        rows = [f"# https://raw.githubusercontent.com/org/repo/{revision}"]
        for name, blob in {"test": BLOB, **files}.items():
            self.remote[base + name + ".bin"] = blob
            rows.append(f"{hashlib.sha256(blob).hexdigest()}  board/{name}.bin")
        (source / "firmware.sha256").write_text("\n".join(rows))
        return work, base + "test.bin"

    def test_preview_warms_firmware_without_retiring_current_version(self):
        work, url = self.firmware_fixture()
        current = shared_cache.cache_root("assets") / "firmware/test.bin"
        with chdir(work):
            self.assertTrue(inputs.maintain(delete=True))
            original = current.resolve(strict=True)
            self.remote[url] = b"replacement"
            digest = hashlib.sha256(self.remote[url]).hexdigest()
            manifest = work / inputs.FIRMWARE_MANIFEST
            manifest.write_text(manifest.read_text().replace(SHA, digest))
            for _ in range(2):
                self.assertTrue(inputs.maintain(delete=False))
                self.assertTrue(original.exists())
                self.assertTrue(current.samefile(original))
            self.assertTrue(inputs.maintain(delete=True))
            self.assertFalse(original.exists())
            self.assertEqual(current.read_bytes(), self.remote[url])
            self.assertEqual(self.fetches.count(url), 2)

    def test_staging_failure_allows_driver_download(self):
        work, _ = self.firmware_fixture()
        unmanaged = shared_cache.cache_root("assets") / "firmware/test.bin"
        unmanaged.parent.mkdir(parents=True)
        unmanaged.touch()
        with inputs.build_inputs(work, "workspace") as flags:
            self.assertFalse(any("AIC8800_FIRMWARE_" in flag for flag in flags))
        self.assertTrue(unmanaged.is_file())
        self.assertFalse(self.fetches)

    def test_failed_publication_preserves_verified_download(self):
        data = shared_cache.cache_root("inputs-v1") / SHA / "data"
        data.parent.mkdir(parents=True)
        data.write_bytes(BLOB)
        with patch.object(Path, "replace", side_effect=OSError(errno.EIO, "publish")):
            with self.assertRaises(OSError), inputs.asset_store.blob([("firmware", "test.bin")], None, SHA):
                self.fail("publication should fail")
        self.assertEqual(data.read_bytes(), BLOB)
        with inputs.asset_store.blob([("firmware", "test.bin")], None, SHA) as cached:
            self.assertEqual(cached.read(), BLOB)
        self.assertFalse(self.fetches)

    def test_firmware_audits_reject_broken_publication_metadata(self):
        work, _ = self.firmware_fixture()
        folder = shared_cache.cache_root("assets") / "firmware"
        folder.mkdir(parents=True)
        with chdir(work):
            self.assertTrue(inputs.maintain())
            self.fetches.clear()
            for name in ("test.bin", ".evicted-test.bin"):
                invalid = folder / name
                invalid.write_bytes(b"unmanaged")
                for delete in (False, True):
                    with self.subTest(name=name, delete=delete):
                        self.assertFalse(inputs.maintain(delete=delete))
                        self.assertEqual(invalid.read_bytes(), b"unmanaged")
                        self.assertTrue(blobs.verified(shared_cache.cache_root("inputs-v1") / SHA / "data", SHA))
                invalid.unlink()
            self.assertTrue(inputs.maintain(delete=True))
            self.assertFalse(self.fetches)

    def test_firmware_follows_pinned_manifest(self):
        work, url = self.firmware_fixture()
        seed = shared_cache.cache_root("inputs") / "aic8800"
        seed.mkdir(parents=True)
        (seed / "test.bin").write_bytes(b"damaged seed")
        with inputs.build_inputs(work, "static") as flags:
            self.assertFalse(self.fetches, "an unrelated check tried to download firmware")
            self.assertEqual(self.request_firmware(flags, "0" * 64), b"")
            self.assertFalse(self.fetches)
            self.assertEqual(self.request_firmware(flags), BLOB)
        for _ in range(2):
            with inputs.build_inputs(work, "workspace") as args:
                mount = next(x for x in args if "dst=/tmp/aic8800,readonly" in x)
                path = Path(mount.split("src=")[1].split(",")[0])
                self.assertEqual((path / "test.bin").read_bytes(), BLOB)
                self.assertIn("AIC8800_FIRMWARE_DIR=/tmp/aic8800", args)
        self.assertEqual(self.fetches, [url])
        self.assertFalse(path.exists())
        # A verified legacy seed can bootstrap an empty agent without network access.
        (seed / "test.bin").write_bytes(BLOB)
        (shared_cache.cache_root("inputs-v1") / SHA / "data").unlink()
        with (patch.object(blobs, "limit_bytes", return_value=1),
              inputs.build_inputs(work, "workspace") as args):
            mount = next(x for x in args if "dst=/tmp/aic8800,readonly" in x)
            path = Path(mount.split("src=")[1].split(",")[0])
            self.assertEqual((path / "test.bin").read_bytes(), BLOB)
            self.assertIn("AIC8800_FIRMWARE_DIR=/tmp/aic8800", args)
        with chdir(work):
            self.assertTrue(inputs.maintain())
        self.assertTrue(blobs.verified(shared_cache.cache_root("inputs-v1") / SHA / "data", SHA))
        self.assertEqual(self.fetches.count(url), 1)

    def test_legacy_build_can_reuse_control_pins_without_forcing_offline(self):
        control, _ = self.firmware_fixture(missing=b"absent")
        work = self.root / "legacy"
        driver = work / "drivers/net/aic8800"
        driver.mkdir(parents=True)
        (driver / "build.rs").write_text("// Before firmware.sha256")
        cached = shared_cache.cache_root("inputs-v1") / SHA
        cached.mkdir(parents=True)
        (cached / "data").write_bytes(BLOB)
        with (patch.dict(os.environ, CONTROL_DIR=str(control)),
              inputs.build_inputs(work, "workspace") as flags):
            mount = next(arg for arg in flags if "dst=/tmp/aic8800,readonly" in arg)
            snapshot = Path(mount.split("src=")[1].split(",")[0])
            self.assertEqual((snapshot / "test.bin").read_bytes(), BLOB)
            self.assertFalse(any("FIRMWARE_SOCKET" in arg or "FIRMWARE_OFFLINE" in arg for arg in flags))
            self.assertFalse(self.fetches)

    def test_invalid_firmware_pins_cannot_publish_a_partial_snapshot(self):
        work, _ = self.firmware_fixture()
        manifest = work / "drivers/net/aic8800/firmware.sha256"
        valid = manifest.read_text()
        with chdir(work):
            self.assertTrue(inputs.maintain())
            self.fetches.clear()
            control = self.root / "control"
            broken = control / inputs.FIRMWARE_MANIFEST
            broken.parent.mkdir(parents=True)
            broken.write_text("invalid")
            with patch.dict(os.environ, CONTROL_DIR=str(control)), inputs.build_inputs(work, "workspace") as flags:
                self.assertIn("AIC8800_FIRMWARE_OFFLINE=1", flags)
                self.assertFalse(any("src=" in flag for flag in flags))
            for row in (f"{SHA}  ../other.bin", f"{SHA}  second/test.bin",
                        "invalid  board/other.bin", f"{SHA} board/other.bin"):
                with self.subTest(row=row):
                    manifest.write_text(valid + "\n" + row)
                    self.assertFalse(inputs.maintain(delete=True))
                    with inputs.build_inputs(work, "workspace") as flags:
                        self.assertIn("AIC8800_FIRMWARE_OFFLINE=1", flags)
                        self.assertFalse(any("src=" in flag for flag in flags))
                    self.assertTrue(blobs.verified(shared_cache.cache_root("inputs-v1") / SHA / "data", SHA))
            self.assertFalse(self.fetches)

    def test_rate_limit_is_shared_across_pins_checks_and_maintenance(self):
        work, first = self.firmware_fixture(second=b"other firmware")
        second = first.replace("test.bin", "second.bin")
        now = int(time.time())
        for header, delay in (("300", 300), (formatdate(now + 15, usegmt=True), 15),
                              ("invalid", 60), (formatdate(now - 1, usegmt=True), 60)):
            with (self.subTest(header=header), patch.object(time, "time", return_value=now) as clock,
                  tempfile.TemporaryDirectory(dir=self.root) as cache,
                  patch.dict(os.environ, TGOSKITS_CACHE_DIR=cache)):
                error = HTTPError(first, 429, "Too Many Requests", {"Retry-After": header}, None)
                with patch.object(blobs, "urlopen", side_effect=error) as fetch:
                    with inputs.build_inputs(work, "static") as flags:
                        self.assertEqual(self.request_firmware(flags), b"")
                        self.assertEqual(fetch.call_count, 1)
                        self.assertIn("AIC8800_FIRMWARE_OFFLINE=1", flags)
                        self.assertNotIn("AIC8800_FIRMWARE_DIR=/tmp/aic8800", flags)
                    clock.return_value = now + delay - 1
                    seed = shared_cache.cache_root("inputs") / "aic8800"
                    seed.mkdir(parents=True, exist_ok=True)
                    (seed / "second.bin").write_bytes(self.remote[second])
                    with inputs.build_inputs(work, "static") as flags:
                        mount = next(x for x in flags if "dst=/tmp/aic8800,readonly" in x)
                        path = Path(mount.split("src=")[1].split(",")[0])
                        self.assertEqual((path / "second.bin").read_bytes(), self.remote[second])
                        self.assertFalse((path / "test.bin").exists())
                    with chdir(work):
                        self.assertFalse(inputs.maintain())
                    self.assertEqual(fetch.call_count, 1)
                clock.return_value = now + delay
                self.fetches.clear()
                with inputs.build_inputs(work, "workspace") as flags:
                    self.assertIn("AIC8800_FIRMWARE_DIR=/tmp/aic8800", flags)
                    self.assertEqual(self.request_firmware(flags), BLOB)
                    self.assertEqual(self.fetches, [first])

    def test_rate_limit_survives_marker_failure_and_guards_the_container_index(self):
        work, first = self.firmware_fixture(second=b"other firmware")
        real_utime = os.utime

        def quota(path, *args, **kwargs):
            if isinstance(path, Path) and path.name == "retry-until":
                raise OSError(errno.EDQUOT, "full")
            return real_utime(path, *args, **kwargs)

        error = HTTPError(first, 429, "Too Many Requests", {"Retry-After": "300"}, None)
        log = io.StringIO()
        # The marker's creation time is not the requested retry deadline.
        now = int(time.time()) + 10
        with (chdir(work), patch.object(blobs, "urlopen", side_effect=error) as fetch,
              patch.object(os, "utime", side_effect=quota), redirect_stderr(log),
              patch.object(time, "time", return_value=now) as clock):
            self.assertFalse(inputs.maintain())
            self.assertEqual(fetch.call_count, 1)
            self.assertIn("HTTP 429", log.getvalue())
            with inputs.build_inputs(work, "arceos") as flags:
                mount = next(x for x in flags if "dst=/tmp/jenkins-archive.sock,readonly" in x)
                sock = Path(mount.split("src=")[1].split(",")[0])
                with docker_run.image_registry(sock):
                    config = tomllib.loads(inputs.IMAGE_CONFIG.read_text())
                    self.assertTrue(config["registry"].startswith("http://127.0.0.1:"))
                    client = build_opener(ProxyHandler({}))
                    with self.assertRaises(HTTPError) as denied:
                        client.open(config["registry"], timeout=2)
                    with denied.exception as response:
                        self.assertEqual(response.code, 429)
                        self.assertEqual(response.headers["Retry-After"], "300")
                    self.assertEqual(fetch.call_count, 1)
                    # Compilation outlives the cooldown. Reuse this container.
                    clock.return_value = now + 300
                    fetch.side_effect = lambda url, **kw: io.BytesIO(self.remote[url])
                    with client.open(config["registry"], timeout=2) as response:
                        entry = tomllib.loads(response.read().decode())["images"][0]
                    self.assertTrue(entry["url"].startswith("http://127.0.0.1:"))
                    with client.open(entry["url"], timeout=2) as response:
                        self.assertEqual(response.read(), BLOB)
                self.assertFalse(inputs.IMAGE_CONFIG.exists())
        with chdir(work), patch.object(time, "time", return_value=now + 300):
            self.assertTrue(inputs.maintain())

    def test_optional_firmware_cannot_block_admitted_checks_under_disk_pressure(self):
        work, _ = self.firmware_fixture(available=b"cached")
        digest = hashlib.sha256(b"cached").hexdigest()
        cached = shared_cache.cache_root("inputs-v1") / digest
        cached.mkdir(parents=True)
        (cached / "data").write_bytes(b"cached")
        gate = shared_cache.cache_root("pressure")
        gate.mkdir()
        (gate / "last-sweep").touch()
        with (chdir(work), patch.object(os, "statvfs", return_value=os.statvfs_result(
                (4096, 4096, 100, 8, 8, 100, 90, 90, 0, 255)))):
            resources.admit(heavy=False)
            with inputs.build_inputs(work, "static") as flags:
                self.assertIn("AIC8800_FIRMWARE_OFFLINE=1", flags)
                mount = next(x for x in flags if "dst=/tmp/aic8800,readonly" in x)
                path = Path(mount.split("src=")[1].split(",")[0])
                self.assertEqual((path / "available.bin").read_bytes(), b"cached")
                self.assertFalse((path / "test.bin").exists())
            self.assertFalse(self.fetches)
            with self.assertRaises(OSError):
                resources.admit(heavy=True)
        with (patch.object(tempfile, "TemporaryDirectory", side_effect=OSError(errno.EDQUOT, "full")),
              inputs.build_inputs(work, "static") as flags):
            self.assertIn("AIC8800_FIRMWARE_OFFLINE=1", flags)
            self.assertNotIn("AIC8800_FIRMWARE_DIR=/tmp/aic8800", flags)

    def test_trusted_checks_share_firmware_without_starting_an_image_service(self):
        work, url = self.firmware_fixture()
        copies = []

        def inspect(args, cancelled):
            self.assertIn("AIC8800_FIRMWARE_OFFLINE=1", args)
            self.assertIn("AIC8800_FIRMWARE_DIR=/tmp/aic8800", args)
            mount = next(arg for arg in args if arg.endswith("dst=/tmp/aic8800,readonly"))
            copy = Path(mount.split("src=")[1].split(",")[0]) / "test.bin"
            self.assertEqual(copy.read_bytes(), BLOB)
            copies.append(copy)
            return 0

        with (chdir(work), patch.dict(os.environ, CI_EVENT="workflow_dispatch",
              CHECK_ID="new-check", MATRIX_IMAGE="test", MATRIX_PHASE="static",
              TGOSKITS_CARGO_SHARED="false", TGOSKITS_SCCACHE="false"),
              patch.object(docker_run, "image_id", return_value="sha256:" + "a" * 64),
              patch.object(docker_run.subprocess, "check_output", return_value="[]"),
              patch.object(docker_run, "run_container", side_effect=inspect)):
            with inputs.build_inputs(work, None) as args:
                self.assertEqual(args, [])
            with patch.dict(os.environ, CI_EVENT="pull_request"), inputs.build_inputs(work, "static") as args:
                self.assertEqual(args, [])
            self.assertFalse(self.fetches)
            with inputs.firmware(inputs.firmware_manifest(work)) as missing:
                self.assertFalse(missing)
            with self.subTest(launcher="standard"):
                self.assertEqual(docker_run.launch(["check.py"]), 0)
            with (patch.dict(os.environ, MATRIX_PHASE="starry_apps", MATRIX_HOST_ONLY="true"),
                  patch.object(inputs, "registry", side_effect=AssertionError("unexpected image index"))):
                self.assertEqual(docker_run.launch(["check.py"]), 0)
            with self.subTest(launcher="nix"):
                self.assertEqual(docker_run.launch_nix("nix", "check"), 0)
        self.assertEqual(len(copies), 3)
        self.assertFalse(any(path.exists() for path in copies))
        self.assertEqual(self.fetches, [url])

    def test_pr_reuses_only_verified_public_firmware_from_control(self):
        control, _ = self.firmware_fixture(missing=b"absent", broken=b"original")
        checkout = self.root / "pr"
        manifest = Path("drivers/net/aic8800/firmware.sha256")
        (checkout / manifest).parent.mkdir(parents=True)
        (checkout / manifest).write_text((control / manifest).read_text().replace("test.bin", "other.bin"))
        root = shared_cache.cache_root("inputs-v1")
        for digest, data in ((SHA, BLOB), (hashlib.sha256(b"original").hexdigest(), b"damaged")):
            (root / digest).mkdir(parents=True)
            (root / digest / "data").write_bytes(data)
        copies = []

        def inspect(args, cancelled):
            self.assertFalse(any(str(root) in arg or "jenkins-archive" in arg or "jenkins-images" in arg
                                 or "FIRMWARE_SOCKET" in arg or "FIRMWARE_OFFLINE" in arg for arg in args))
            self.assertIn("AIC8800_FIRMWARE_DIR=/tmp/aic8800", args)
            mount = next(arg for arg in args if arg.endswith("dst=/tmp/aic8800,readonly"))
            snapshot = Path(mount.split("src=")[1].split(",")[0])
            self.assertEqual({p.name: p.read_bytes() for p in snapshot.iterdir()}, {"test.bin": BLOB})
            self.assertFalse((snapshot / "test.bin").samefile(root / SHA / "data"))
            with shared_cache.locked(root / SHA):
                self.assertFalse((snapshot.parent / "firmware.sock").exists())
            copies.append(snapshot)
            return 0

        with (chdir(checkout), patch.dict(os.environ, CI_EVENT="pull_request", CONTROL_DIR=str(control),
              MATRIX_IMAGE="test", MATRIX_PHASE="arceos"),
              patch.object(docker_run, "image_id", return_value="sha256:" + "a" * 64),
              patch.object(docker_run.subprocess, "check_output", return_value="[]"),
              patch.object(docker_run, "run_container", side_effect=inspect)):
            self.assertEqual(docker_run.launch(["check.py"]), 0)
        self.assertFalse(copies[0].exists())
        self.assertFalse(self.fetches)

    def test_archive_shutdown_cancels_pending_download(self):
        images = inputs.registry()
        started = Event()
        workers = []
        original = inputs.image_blob

        def request(*args, **kwargs):
            workers.append(current_thread())
            started.set()
            return original(*args, **kwargs)

        with patch.object(inputs, "image_blob", side_effect=request), ThreadPoolExecutor(1) as pool:
            with shared_cache.locked(shared_cache.cache_root("assets"), create=True):
                with ExitStack() as stack, socket.socket(socket.AF_UNIX) as client:
                    sock = stack.enter_context(inputs.archive_server(images))
                    client.connect(str(sock))
                    client.sendall((SHA + "\n").encode())
                    self.assertTrue(started.wait(2))
                    pool.submit(stack.close).result(timeout=2)
                    stopped = not workers[0].is_alive()
            workers[0].join(2)
            self.assertTrue(stopped)
            self.assertNotIn(URL, self.fetches)
            self.assertFalse((shared_cache.cache_root("inputs-v1") / SHA / "retry").exists())

    def test_archive_cancel_during_read_does_not_back_off_next_job(self):
        images = inputs.registry()
        started, release = Event(), Event()

        class SlowResponse(io.BytesIO):
            def read(self, size):
                started.set()
                release.wait(4)
                raise TimeoutError("Read finished after cancellation")

        with patch.object(blobs, "urlopen", return_value=SlowResponse()), ThreadPoolExecutor(1) as pool, \
                ExitStack() as stack, socket.socket(socket.AF_UNIX) as client:
            sock = stack.enter_context(inputs.archive_server(images))
            client.settimeout(2)
            client.connect(str(sock))
            client.sendall((SHA + "\n").encode())
            self.assertTrue(started.wait(2))
            closing = pool.submit(stack.close)
            try:
                self.assertEqual(client.recv(1), b"")
            finally:
                release.set()
            closing.result(timeout=2)
        folder = shared_cache.cache_root("inputs-v1") / SHA
        self.assertFalse((folder / "part").exists())
        with inputs.image_blob(images, SHA) as data:
            self.assertEqual(data.read(), BLOB)

    def test_firmware_shutdown_interrupts_partial_request(self):
        ready = Event()
        handler = inputs.socketserver.StreamRequestHandler
        setup = handler.setup

        def signal_ready(request):
            setup(request)
            ready.set()

        sock = self.root / "firmware.sock"
        with ThreadPoolExecutor(1) as pool, socket.socket(socket.AF_UNIX) as client, \
                patch.object(handler, "setup", signal_ready), ExitStack() as stack:
            stack.enter_context(inputs.firmware_server(sock, {SHA}, self.fail))
            client.connect(str(sock))
            client.sendall(SHA[:8].encode())
            self.assertTrue(ready.wait(2))
            pool.submit(stack.close).result(timeout=2)

    def test_firmware_shutdown_cancels_lock_wait(self):
        work, _ = self.firmware_fixture()
        folder = shared_cache.cache_root("inputs-v1") / SHA
        started = Event()
        original = blobs.open_blob

        def acquire(url, *args, **kwargs):
            if url:
                started.set()
            return original(url, *args, **kwargs)

        with ThreadPoolExecutor(1) as pool, shared_cache.locked(folder, create=True), \
                patch.object(blobs, "open_blob", side_effect=acquire):
            stack = ExitStack()
            stack.enter_context(inputs.firmware(inputs.firmware_manifest(work), self.root / "stage"))
            try:
                with socket.socket(socket.AF_UNIX) as client:
                    client.connect(str(self.root / "firmware.sock"))
                    client.sendall((SHA + "\n").encode())
                    self.assertTrue(started.wait(2))
            finally:
                pool.submit(stack.close).result(timeout=2)
            self.assertFalse(self.fetches)
            self.assertFalse((folder / "retry").exists())

    def test_cancellation_during_registry_setup_removes_staged_firmware(self):
        work, _ = self.firmware_fixture()
        with chdir(work):
            self.assertTrue(inputs.maintain())
        staging = self.root / "host-tmp"
        staging.mkdir()

        def interrupt():
            self.assertEqual(next(staging.rglob("test.bin")).read_bytes(), BLOB)
            try:
                signal.raise_signal(signal.SIGTERM)
            except PermissionError:
                # Some CI containers deny even self-signalling. Exercise the
                # installed handler there, just like the GitHub bridge tests.
                handler = signal.getsignal(signal.SIGTERM)
                self.assertTrue(callable(handler))
                handler(signal.SIGTERM, None)
            self.fail("continued setup after cancellation")

        def launch():
            signal.signal(signal.SIGTERM, signal.SIG_DFL)
            with (chdir(work), patch.object(tempfile, "tempdir", str(staging)),
                  patch.dict(os.environ, MATRIX_IMAGE="test", MATRIX_PHASE="arceos"),
                  patch.object(docker_run, "image_id", return_value="sha256:" + "a" * 64),
                  patch.object(docker_run.subprocess, "check_output", return_value="[]"),
                  patch.object(inputs, "registry", side_effect=interrupt),
                  patch.object(docker_run, "run_container", side_effect=AssertionError("Docker started"))):
                sys.exit(docker_run.launch(["check.py"]))

        # Isolate the real signal and its exit status from the test runner.
        job = multiprocessing.get_context("fork").Process(target=launch)
        job.start()
        try:
            job.join(timeout=5)
            self.assertEqual(job.exitcode, 143)
            self.assertEqual(list(staging.iterdir()), [])
            pin = shared_cache.cache_root("inputs-v1") / SHA
            with shared_cache.locked(pin):
                self.assertTrue(blobs.verified(pin / "data", SHA))
        finally:
            if job.is_alive():
                job.kill()
                job.join()
            job.close()

    def test_docker_mounts_only_verified_snapshots_for_image_jobs(self):
        work = self.root / "checkout"
        work.mkdir()
        folder = shared_cache.cache_root("inputs")
        folder.mkdir(parents=True)
        index = folder / "images.toml"
        index.write_bytes(PAGE)
        with (chdir(work), patch.dict(os.environ, MATRIX_IMAGE="test", MATRIX_PHASE="arceos",
              TGOSKITS_CARGO_SHARED="false", TGOSKITS_SCCACHE="false"),
              patch.object(docker_run, "image_id", return_value="sha256:" + "a" * 64),
              patch.object(docker_run.subprocess, "check_output", return_value="[]"),
              patch.object(docker_run, "run_container") as run):
            docker_run.launch(["check.py"])
            args = run.call_args.args[0]
            self.assertTrue(any(x.endswith("dst=/tmp/jenkins-archive.sock,readonly") for x in args))
            self.assertFalse(any("jenkins-images.toml" in x for x in args))
            self.assertFalse(self.fetches)
            os.utime(index, (1, 1))
            with patch.object(blobs, "urlopen", side_effect=OSError):
                docker_run.launch(["check.py"])
            self.assertFalse(any("jenkins-images.toml" in arg or "jenkins-archive.sock" in arg
                                 for arg in run.call_args.args[0]))

    def test_custom_registry_skips_default_index_but_keeps_firmware(self):
        work, firmware_url = self.firmware_fixture()
        config = work / "tmp/axbuild/.image.toml"
        config.parent.mkdir(parents=True)
        custom = 'registry = "https://example.org/registry.toml"\ndownload_dir = "/tmp/custom"\n'
        config.write_text(custom)
        with inputs.build_inputs(work, "arceos") as args:
            self.assertFalse(self.fetches)
            self.assertEqual(self.request_firmware(args), BLOB)
            self.assertFalse(any("jenkins-images.toml" in x or "jenkins-archive.sock" in x for x in args))
        self.assertEqual(self.fetches, [firmware_url])
        self.assertEqual(config.read_text(), custom)
