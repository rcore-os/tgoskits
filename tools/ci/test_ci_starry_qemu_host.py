"""Negative tests for the Starry host environment, independent of installed QEMU."""

import hashlib
import importlib.util
import os
from pathlib import Path
import tempfile
import tomllib
import unittest
from unittest.mock import patch


QEMU = Path(__file__).resolve().parents[2] / "tests/system/starry/qemu"
SPEC = importlib.util.spec_from_file_location("verify_host", QEMU / "verify_host.py")
verify_host = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(verify_host)


class HostPreflightTest(unittest.TestCase):
    def test_path_shadow_is_not_probed_even_with_matching_banner(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            shadow = root / "qemu-system-aarch64"
            shadow.write_text("#!/bin/sh\n: > \"$0.probed\"\necho 'QEMU emulator version 11.1.2'\n")
            shadow.chmod(0o755)
            with patch.object(verify_host, "NIX_ROOT", root / "absent"), patch.dict(
                os.environ, {"PATH": directory}
            ), self.assertRaisesRegex(ValueError, "expected the reviewed Nix output"):
                verify_host.resolve("aarch64")
            self.assertFalse(shadow.with_suffix(".probed").exists())
            with self.assertRaisesRegex(ValueError, "expected QEMU 11.1.1"):
                verify_host.verify_version(shadow, "11.1.1")

    def test_firmware_replacement_is_detected(self):
        with tempfile.TemporaryDirectory() as directory:
            firmware = Path(directory) / verify_host.OPENSBI
            firmware.parent.mkdir(parents=True)
            firmware.write_bytes(b"original")
            digest = hashlib.sha256(firmware.read_bytes()).hexdigest()
            verify_host.verify_digest(firmware, digest)
            firmware.write_bytes(b"tampered")
            with self.assertRaisesRegex(ValueError, "SHA-256 mismatch"):
                verify_host.verify_digest(firmware, digest)

    def test_effective_boot_rejects_extra_channels_and_drive_overrides(self):
        path = QEMU / "standard/kexec-abi/qemu-riscv64.toml"
        boot = tomllib.loads(path.read_text().replace("${workspace}", "/work"))
        verify_host.check_boot("riscv64", boot)
        override = list(boot["args"])
        override[override.index("-drive") + 1] += ",snapshot=off"
        extra = {**boot, "args": boot["args"] + ["-device", "pci-testdev"]}
        verify_host.check_boot("riscv64", extra, unbound_pci=True)
        with self.assertRaisesRegex(ValueError, "expected the unbound"):
            verify_host.check_boot("riscv64", boot, unbound_pci=True)
        for args, reason in (
            (override, "isolated raw NVMe drive"),
            (extra["args"], "duplicate QEMU option"),
            (boot["args"] + ["-s"], "extra devices or control channels"),
            (boot["args"] + ["-monitor", "stdio"], "duplicate QEMU option"),
            (boot["args"] + ["-bios", "/tmp/other.bin"], "duplicate QEMU option"),
            ([arg for arg in boot["args"] if arg != "-no-reboot"], "controlled single-vCPU"),
        ):
            with self.subTest(args=args), self.assertRaisesRegex(ValueError, reason):
                verify_host.check_boot("riscv64", {**boot, "args": args})


if __name__ == "__main__":
    unittest.main()
