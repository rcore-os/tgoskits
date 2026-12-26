"""Negative tests for the Starry host environment, independent of installed QEMU."""

import hashlib
from pathlib import Path
import subprocess
import sys
import tempfile
import tomllib
import unittest

import verify_host


class HostPreflightTest(unittest.TestCase):
    def test_path_shadow_is_not_probed_even_with_matching_banner(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            shadow = root / "qemu-system-aarch64"
            shadow.write_text("#!/bin/sh\n: > \"$0.probed\"\necho 'QEMU emulator version 11.1.2'\n")
            shadow.chmod(0o755)
            probe = subprocess.run(
                [sys.executable, "-B", "-c",
                 "import verify_host; verify_host.container_package('qemu-system-aarch64')"],
                cwd=Path(__file__).resolve().parent, env={"PATH": directory},
                capture_output=True, text=True, check=False,
            )
            self.assertNotEqual(probe.returncode, 0)
            self.assertIn("expected the reviewed Nix output", probe.stderr)
            self.assertFalse(shadow.with_suffix(".probed").exists())
            with self.assertRaisesRegex(ValueError, "expected QEMU 11.1.1"):
                verify_host.verify_version(shadow, "11.1.1")

    def test_firmware_replacement_is_detected(self):
        with tempfile.TemporaryDirectory() as directory:
            firmware = Path(directory) / "sbi.bin"
            firmware.write_bytes(b"replacement")
            with self.assertRaisesRegex(ValueError, "SHA-256 mismatch"):
                verify_host.verify_digest(firmware, hashlib.sha256(b"original").hexdigest())

    def test_effective_boot_rejects_extra_channels_and_drive_overrides(self):
        path = Path(__file__).parent / "standard/kexec-abi/qemu-riscv64.toml"
        boot = tomllib.loads(path.read_text().replace("${workspace}", "/work"))
        verify_host.check_boot("riscv64", boot)
        override = list(boot["args"])
        override[override.index("-drive") + 1] += ",snapshot=off"
        for args in (override, boot["args"] + ["-s"], boot["args"] + ["-monitor", "stdio"]):
            with self.subTest(args=args), self.assertRaises(ValueError):
                verify_host.check_boot("riscv64", {**boot, "args": args})


if __name__ == "__main__":
    unittest.main()
