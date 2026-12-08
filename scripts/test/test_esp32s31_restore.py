"""Exercise Korvo partition-table recovery without touching hardware."""

import hashlib
import runpy
import tempfile
import unittest
from pathlib import Path
from unittest.mock import Mock, patch


class PartitionTableRecovery(unittest.TestCase):
    def setUp(self):
        self.board = runpy.run_path(str(Path(__file__).resolve().parents[1] / "esp32s31-korvo-1.py"))
        self.offset = self.board["TABLE_OFFSET"]
        self.size = self.board["SECTOR"]
        self.original = self.table(0x10000, b"factory")
        self.chip = Mock(secure_download_mode=False)
        self.chip.get_secure_boot_enabled.return_value = False
        self.chip.get_flash_encryption_enabled.return_value = False
        self.chip.read_mac.return_value = bytes.fromhex("010203040506")
        state = self.enterContext(tempfile.TemporaryDirectory())
        self.enterContext(patch.dict("os.environ", XDG_STATE_HOME=state))
        backup = Path(state) / "tgoskits/esp32s31/010203040506/factory-partitions.bin"
        backup.parent.mkdir(parents=True)
        backup.write_bytes(self.original)
        self.state = backup.parent
        self.api = Mock()
        self.api.detect_flash_size.return_value = "16MB"
        self.program = self.board["program"]
        self.enterContext(patch.dict(self.program.__globals__, esptool=self.api))

    def table(self, start, label):
        entry = self.board["ENTRY"].pack(0x50AA, 0, 0, start, 0x800000, label, 0)
        checksum = b"\xeb\xeb" + b"\xff" * 14 + hashlib.md5(entry).digest()
        return (entry + checksum).ljust(self.size, b"\xff")

    def test_restore_after_interrupted_table_write(self):
        managed = self.board["kernel_table"](self.original)
        for length in (0, 1, 65, 80):
            with self.subTest(length=length):
                self.api.reset_mock()
                (self.state / "partition-table.pending").write_bytes(managed)
                self.api.read_flash.side_effect = [
                    managed[:length].ljust(self.size, b"\xff"), self.original]
                self.program(self.chip, "restore", None)
                stub = self.api.run_stub.return_value
                self.api.write_flash.assert_called_once_with(stub, [(self.offset, self.original)])
                self.assertFalse((self.state / "partition-table.pending").exists())

    def test_restore_preserves_foreign_or_ambiguous_table(self):
        managed = self.board["kernel_table"](self.original)
        foreign = self.table(0x20000, b"new-app")
        for live in (foreign, foreign[:32].ljust(self.size, b"\xff"),
                     managed[:32].ljust(self.size, b"\xff"), b"?" * self.size):
            with self.subTest(prefix=live[:32]):
                (self.state / "partition-table.pending").write_bytes(managed)
                self.api.read_flash.side_effect = [live, self.original]
                with self.assertRaisesRegex(ValueError, "partition table"):
                    self.program(self.chip, "restore", None)
                self.api.write_flash.assert_not_called()

    def test_restore_requires_evidence_of_a_table_write(self):
        self.api.read_flash.side_effect = [b"\xff" * self.size, self.original]
        with self.assertRaisesRegex(ValueError, "partition table"):
            self.program(self.chip, "restore", None)
        self.api.write_flash.assert_not_called()

    def test_restore_retries_a_recorded_table_write(self):
        managed = self.board["kernel_table"](self.original)
        live = managed

        def read(stub, offset, size):
            return live

        def interrupt(stub, segments):
            nonlocal live
            self.assertEqual((self.state / "partition-table.pending").read_bytes(), managed)
            live = self.original[:1].ljust(self.size, b"\xff")
            raise OSError("table write interrupted")

        def complete(stub, segments):
            nonlocal live
            live = segments[0][1]

        self.api.read_flash.side_effect = read
        self.api.write_flash.side_effect = interrupt
        with self.assertRaises(OSError):
            self.program(self.chip, "restore", None)
        self.api.write_flash.side_effect = complete
        self.program(self.chip, "restore", None)
        self.assertEqual(live, self.original)
        self.assertFalse((self.state / "partition-table.pending").exists())

    def test_slot_retry_preserves_unknown_data(self):
        flash = bytearray(b"\xff" * (self.board["FLASH_END"] - self.board["KERNEL_OFFSET"]))
        (self.state / "arceos-slot.bin").write_bytes(b"A" * self.size)
        image = self.state / "arceos-slot.pending"
        image.write_bytes(b"B" * self.size)
        for offset in (0, self.size):
            with self.subTest(offset=offset):
                flash[offset] = ord("?")
                self.api.read_flash.side_effect = [self.original, bytes(flash)]
                with self.assertRaisesRegex(ValueError, "Target region differs"):
                    self.program(self.chip, "install", image)
                self.api.write_flash.assert_not_called()
                flash[offset] = 0xff

    def test_install_retries_each_interrupted_slot_state(self):
        sector = self.size
        old = b"A" * (3 * sector)
        new = b"B" * (sector + 7)
        end = 2 * sector
        slot_size = self.board["FLASH_END"] - self.board["KERNEL_OFFSET"]
        record = self.state / "arceos-slot.bin"
        image = self.state / "new.bin"
        for phase in ("before", "partial", "written", "superseded"):
            with self.subTest(phase=phase):
                image.write_bytes(new)
                target = new.ljust(end, b"\xff") + old[end:]
                self.api.reset_mock()
                record.write_bytes(old)
                flash = bytearray(old.ljust(slot_size, b"\xff"))
                table = self.original

                def read(stub, offset, size):
                    return table if offset == self.offset else bytes(flash[:size])

                def write(stub, segments):
                    nonlocal table
                    offset, data = segments[0]
                    if offset == self.offset:
                        table = data
                    else:
                        flash[:len(data)] = data

                def interrupt(stub, segments):
                    if phase in ("partial", "superseded"):
                        flash[:sector] = b"B" * 150 + b"\xff" * (sector - 150)
                    elif phase == "written":
                        write(stub, segments)
                    raise OSError("power loss")

                self.api.read_flash.side_effect = read
                self.api.write_flash.side_effect = interrupt
                with self.assertRaises(OSError):
                    self.program(self.chip, "install", image)
                self.assertEqual(record.read_bytes(), old)
                if phase == "superseded":
                    image.write_bytes(b"C" * sector)
                    target = image.read_bytes() + target[sector:]
                self.api.write_flash.side_effect = write
                self.program(self.chip, "install", image)
                self.assertEqual(table, self.board["kernel_table"](self.original))
                self.assertEqual(record.read_bytes().rstrip(b"\xff"), target)
                self.assertEqual(flash[:len(target)], target)
                self.assertFalse((self.state / "arceos-slot.pending").exists())


if __name__ == "__main__":
    unittest.main()
