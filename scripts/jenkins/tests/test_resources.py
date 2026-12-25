"""Maintenance may reclaim only an idle, positively identified workspace."""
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


class ResourcesTest(unittest.TestCase):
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
                    self.assertTrue(resources.release(key, work))
                    docker.assert_called_once_with("stop", "--time", "5", "id")
                    self.assertFalse(record.exists())
                    self.assertFalse(output.exists())
                    self.assertEqual(outside.read_text(), "unrelated")
                    self.assertTrue(bad.exists())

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

    def test_pressure_rechecks_disk_when_one_cache_cannot_be_measured(self):
        cache = resources.cargo_cache
        with tempfile.TemporaryDirectory() as tmp, patch.dict(os.environ, TGOSKITS_CACHE_DIR=tmp, clear=True):
            unreadable, expired = (cache.cache_root() / (key * 64) for key in "ab")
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
                with self.assertRaisesRegex(OSError, "92.0%"):
                    resources.admit(heavy=True)
                self.assertIs(cache.maintain(delete=False), False)
