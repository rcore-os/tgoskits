#!/usr/bin/env python3
"""Host unit tests for apps/starry/qwen-code/prebuild.sh and harness fault-injection."""

import os
import shutil
import subprocess
import tempfile
import unittest
from pathlib import Path

APP_DIR = Path(__file__).resolve().parents[1]
PREBUILD = APP_DIR / "prebuild.sh"
HARNESS = APP_DIR / "harness" / "qwen-code-harness.mjs"


class QwenCodePrebuildTests(unittest.TestCase):
    def test_prebuilt_container_missing_deps_fails_without_apt_or_download(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            binaries = root / "bin"
            binaries.mkdir()
            for tool in ("uname", "mktemp", "rm", "dirname", "awk"):
                resolved = shutil.which(tool)
                if resolved:
                    (binaries / tool).symlink_to(resolved)

            calls = root / "calls.log"
            for fake in ("apt-get", "curl"):
                script = binaries / fake
                script.write_text(
                    f'#!/bin/bash\necho "{fake} $*" >> "$CALLS_LOG"\nexit 91\n',
                    encoding="utf-8",
                )
                script.chmod(0o755)

            result = subprocess.run(
                ["/bin/bash", str(PREBUILD)],
                env={
                    **os.environ,
                    "PATH": str(binaries),
                    "STARRY_APP_DIR": str(APP_DIR),
                    "STARRY_ARCH": "x86_64",
                    "STARRY_ROOTFS": str(root / "rootfs.img"),
                    "STARRY_OVERLAY_DIR": str(root / "overlay"),
                    "TGOSKITS_PREBUILT_CONTAINER": "1",
                    "CALLS_LOG": str(calls),
                },
                capture_output=True,
                text=True,
            )
            self.assertNotEqual(result.returncode, 0)
            self.assertFalse(calls.exists(), "prepared container must never invoke apt-get or curl")
            self.assertIn("container", result.stderr.lower())

    def test_corrupted_tarball_rejected_and_not_installed(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            asset_dir = root / "assets"
            asset_dir.mkdir()
            overlay = root / "overlay"
            overlay.mkdir()
            bad_tgz = asset_dir / "qwen-code-0.29.7.tgz"
            bad_tgz.write_bytes(b"corrupted-not-a-valid-tarball")

            # Fake curl writes corrupted bytes so SHA-256 verification must reject it.
            fake_bin = root / "bin"
            fake_bin.mkdir()
            fake_curl = fake_bin / "curl"
            fake_curl.write_text(
                '#!/bin/bash\nwhile [[ $# -gt 0 ]]; do\n'
                '  if [[ "$1" = "-o" ]]; then printf "still-corrupt" > "$2"; exit 0; fi\n'
                '  shift\ndone\nexit 1\n',
                encoding="utf-8",
            )
            fake_curl.chmod(0o755)

            result = subprocess.run(
                ["/bin/bash", str(PREBUILD)],
                env={
                    **os.environ,
                    "PATH": f"{fake_bin}:{os.environ.get('PATH', '')}",
                    "STARRY_APP_DIR": str(APP_DIR),
                    "STARRY_ARCH": "x86_64",
                    "STARRY_ROOTFS": str(root / "rootfs.img"),
                    "STARRY_OVERLAY_DIR": str(overlay),
                    "QWEN_ASSET_DIR": str(asset_dir),
                    "QWEN_PREBUILD_ONLY_BUNDLE": "1",
                },
                capture_output=True,
                text=True,
            )
            self.assertNotEqual(result.returncode, 0)
            self.assertIn("sha-256 mismatch", result.stderr.lower())
            self.assertFalse((overlay / "opt" / "qwen-code").exists())

    def test_rootfs_capacity_grow_is_idempotent(self) -> None:
        if not shutil.which("mkfs.ext4") or not shutil.which("dumpe2fs") or not shutil.which("resize2fs"):
            self.skipTest("e2fsprogs tools not available")

        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            img = root / "tiny-rootfs.img"
            overlay = root / "overlay"
            overlay.mkdir()
            # Create a small 16 MiB ext4 image; overlay reserve is 256 MiB so first run must grow it.
            subprocess.run(["truncate", "-s", "16M", str(img)], check=True)
            subprocess.run(["mkfs.ext4", "-q", "-F", str(img)], check=True)
            (overlay / "dummy.bin").write_bytes(b"x" * 4096)

            env = {
                **os.environ,
                "STARRY_APP_DIR": str(APP_DIR),
                "STARRY_ARCH": "x86_64",
                "STARRY_ROOTFS": str(img),
                "STARRY_OVERLAY_DIR": str(overlay),
                "QWEN_PREBUILD_ONLY_CAPACITY_CHECK": "1",
            }
            first = subprocess.run(["/bin/bash", str(PREBUILD)], env=env, capture_output=True, text=True)
            self.assertEqual(first.returncode, 0, msg=first.stderr)
            self.assertIn("growing per-run rootfs", first.stdout)
            size_after_first = img.stat().st_size
            self.assertGreater(size_after_first, 256 * 1024 * 1024)

            second = subprocess.run(["/bin/bash", str(PREBUILD)], env=env, capture_output=True, text=True)
            self.assertEqual(second.returncode, 0, msg=second.stderr)
            self.assertIn("skipping resize", second.stdout)
            self.assertEqual(img.stat().st_size, size_after_first)

    def test_rootfs_inode_exhaustion_grows_sufficiently(self) -> None:
        if not shutil.which("mkfs.ext4") or not shutil.which("dumpe2fs") or not shutil.which("resize2fs"):
            self.skipTest("e2fsprogs tools not available")

        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            img = root / "low-inode-rootfs.img"
            overlay = root / "overlay"
            overlay.mkdir()
            # Plenty of free bytes (>300 MiB) but very few inodes (-i 131072 => ~2560 inodes < 4096 reserve).
            subprocess.run(["truncate", "-s", "320M", str(img)], check=True)
            subprocess.run(["mkfs.ext4", "-q", "-F", "-i", "131072", str(img)], check=True)
            (overlay / "dummy.bin").write_bytes(b"ok")

            env = {
                **os.environ,
                "STARRY_APP_DIR": str(APP_DIR),
                "STARRY_ARCH": "x86_64",
                "STARRY_ROOTFS": str(img),
                "STARRY_OVERLAY_DIR": str(overlay),
                "QWEN_PREBUILD_ONLY_CAPACITY_CHECK": "1",
            }
            first = subprocess.run(["/bin/bash", str(PREBUILD)], env=env, capture_output=True, text=True)
            self.assertEqual(first.returncode, 0, msg=first.stderr)
            self.assertIn("growing per-run rootfs", first.stdout)
            second = subprocess.run(["/bin/bash", str(PREBUILD)], env=env, capture_output=True, text=True)
            self.assertEqual(second.returncode, 0, msg=second.stderr)
            self.assertIn("skipping resize", second.stdout)

    def test_external_staging_root_contents_preserved(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            ext_staging = root / "shared-staging"
            ext_staging.mkdir()
            sentinel = ext_staging / "keep-me.txt"
            sentinel.write_text("do-not-delete", encoding="utf-8")
            overlay = root / "overlay"
            overlay.mkdir()
            img = root / "rootfs.img"
            subprocess.run(["truncate", "-s", "300M", str(img)], check=True)
            subprocess.run(["mkfs.ext4", "-q", "-F", str(img)], check=True)

            result = subprocess.run(
                ["/bin/bash", str(PREBUILD)],
                env={
                    **os.environ,
                    "STARRY_APP_DIR": str(APP_DIR),
                    "STARRY_ARCH": "x86_64",
                    "STARRY_ROOTFS": str(img),
                    "STARRY_STAGING_ROOT": str(ext_staging),
                    "STARRY_OVERLAY_DIR": str(overlay),
                    "QWEN_PREBUILD_ONLY_CAPACITY_CHECK": "1",
                },
                capture_output=True,
                text=True,
            )
            self.assertEqual(result.returncode, 0, msg=result.stderr)
            self.assertTrue(sentinel.exists(), "prebuild must never delete caller-owned STARRY_STAGING_ROOT files")

    def test_harness_fault_injection_self_test(self) -> None:
        if not shutil.which("node"):
            self.skipTest("node not available")
        result = subprocess.run(
            ["node", str(HARNESS), "--self-test-fault-injection"],
            capture_output=True,
            text=True,
        )
        self.assertEqual(result.returncode, 0, msg=result.stderr)
        self.assertIn("FAULT_INJECTION_SELF_TEST_PASSED", result.stdout)


if __name__ == "__main__":
    unittest.main()
