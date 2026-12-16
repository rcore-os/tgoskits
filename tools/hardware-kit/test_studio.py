"""Run with python3 -m unittest test_studio from this directory."""

import concurrent.futures
import json
import shutil
import tempfile
import unittest
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import patch

import store
import studio


class WorkspaceTests(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        root = Path(directory.name)
        paths = patch.multiple(
            store, HOME=root / "one", REG=root / "registry", ROOT=root
        )
        paths.start()
        self.addCleanup(paths.stop)
        self.wid = store.identity()
        self.plan = json.loads((store.KIT / "examples/qemu-input.json").read_text())
        self.plan["stages"] = [{"id": "start", "title": "准备"}]
        self.plan["steps"][0]["stage"] = "start"
        with store.database(True) as db:
            store.apply(db, self.plan, True)

    def test_progress_and_revision(self):
        def update(node):
            with store.database(True) as db:
                store.change(
                    db,
                    SimpleNamespace(
                        verb="update",
                        plan="qemu-input",
                        node=node,
                        status="running",
                        message=node,
                    ),
                    self.wid,
                )

        with concurrent.futures.ThreadPoolExecutor(2) as pool:
            list(pool.map(update, ["inspect", "prepare"]))
        ref = f"tgos://workspace/{self.wid}/plan/qemu-input/"
        with store.database() as db:
            data = store.context(db, self.wid, ref + "stage/start")
            self.assertEqual(
                [n["message"] for n in data["plan"]["steps"][:2]],
                ["inspect", "prepare"],
            )
        self.plan["revision"] += 1
        self.plan["steps"][0].update(id="audit", replaces=["inspect"])
        self.plan["steps"][1]["needs"] = ["audit"]
        with store.database(True) as db:
            store.apply(db, self.plan, False)
        with self.assertRaisesRegex(ValueError, "版本冲突"), store.database(True) as db:
            store.apply(db, self.plan, False)
        with store.database() as db:
            result = store.context(db, self.wid, ref + "node/inspect?rev=2")
            self.assertTrue(result["revision_changed"])
            self.assertEqual(result["selected"], [])
            self.assertEqual(result["replaced_by"], ["audit"])
            self.assertEqual(result["plan"]["steps"][1]["status"], "pending")

    def test_move_and_copy(self):
        moved = store.HOME.rename(store.ROOT / "moved")
        with patch.object(store, "HOME", moved):
            self.assertEqual(store.identity(), self.wid)
        shutil.copytree(moved, store.HOME)
        other = store.identity()
        self.assertNotEqual(other, self.wid)
        with store.database() as db:
            self.assertEqual(len(store.snapshot(db, other)["plans"]), 1)
            with self.assertRaisesRegex(ValueError, "工作区不匹配"):
                store.context(
                    db,
                    other,
                    f"tgos://workspace/{self.wid}/plan/qemu-input/node/inspect",
                )

    def test_port_collision(self):
        with studio.bind(0, None) as one:
            port = one.getsockname()[1]
            with self.assertRaises(OSError):
                studio.bind(port, None)
            with studio.bind(None, port) as two:
                self.assertNotEqual(two.getsockname()[1], port)
