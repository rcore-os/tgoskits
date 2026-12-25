"""Exercise host-local synchronization and cleanup with real Git processes."""

from concurrent.futures import ThreadPoolExecutor
import fcntl
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "runtime"))
import git_reference
from git_reference import cache_stats, cached_revision


class GitReferenceTest(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.origin = self.root / "origin"
        self.repo = self.root / "cache/git/tgoskits.git"
        self.env = dict(os.environ, TGOSKITS_CACHE_DIR=str(self.root / "cache"),
                        GIT_CONFIG_GLOBAL=os.devnull, GIT_CONFIG_NOSYSTEM="1",
                        GIT_CI_URL=self.origin.as_uri(), GIT_CI_RUN="tgoskits-ci-1")
        self.git(self.root, "init", "-q", "-b", "dev", self.origin)
        self.first = self.commit("first")
        self.second = self.commit("second")
        self.env["GIT_CI_SHA"] = self.second

    def git(self, cwd, *args):
        return subprocess.check_output(["git", "-c", "user.name=CI", "-c",
                                        "user.email=ci@example.invalid", *args],
                                       cwd=cwd, env=self.env, text=True).strip()

    def commit(self, value):
        (self.origin / "value").write_text(value)
        self.git(self.origin, "add", "value")
        self.git(self.origin, "commit", "-qm", value)
        return self.git(self.origin, "rev-parse", "HEAD")

    def run_git_cache(self, cwd, action, *options, stderr=None, **env):
        cwd.mkdir(exist_ok=True)
        return subprocess.check_output([sys.executable, git_reference.__file__, action, *options],
                                       cwd=cwd, env=self.env | env, text=True, timeout=20, stderr=stderr)

    def refs(self, namespace):
        return self.git(self.repo, "for-each-ref", "--format=%(refname)",
                        "refs/jenkins/" + namespace).splitlines()

    def test_shared_history(self):
        # A real upload-pack trace distinguishes a local hit from a second fetch.
        trace = self.root / "trace"
        self.env["GIT_TRACE2_EVENT"] = str(trace)

        def uploads():
            events = map(json.loads, trace.read_text().splitlines())
            return sum(e["event"] == "cmd_name" and e["name"] == "upload-pack" for e in events)

        self.git(self.origin, "branch", "obsolete", self.first)
        a, b = self.root / "a", self.root / "b"
        with ThreadPoolExecutor(2) as pool:
            list(pool.map(lambda work: self.run_git_cache(work, "checkout"), [a, b]))
        self.assertEqual(uploads(), 1)
        self.assertEqual(cache_stats(self.repo), {
            "state": "ready", "active": 2, "runs": 1, "last_gc_unix": None,
        })
        self.assertEqual(self.git(a, "merge-base", self.first, "HEAD"), self.first)
        self.assertEqual(self.git(b, "rev-parse", "origin/obsolete"), self.first)
        self.assertEqual((a / ".git/objects/info/alternates").read_text().strip(),
                         str(self.repo / "objects"))
        self.git(self.origin, "branch", "-D", "obsolete")
        self.git(self.origin, "reset", "--hard", self.first)
        third = self.commit("rewritten")
        with self.assertRaises(subprocess.CalledProcessError):
            cached_revision(self.repo, third)
        self.run_git_cache(self.root / "c", "checkout", GIT_CI_RUN="tgoskits-ci-2",
                           GIT_CI_SHA=third)
        self.assertEqual(cached_revision(self.repo, third), third)
        self.assertEqual(uploads(), 2)
        self.assertNotIn("origin/obsolete", self.git(self.repo, "for-each-ref"))
        # The second host joined after the rewrite. It never received the old tip.
        other = self.root / "other"
        other_repo = other / "git/tgoskits.git"
        self.run_git_cache(self.root / "new-tip", "checkout", TGOSKITS_CACHE_DIR=str(other),
                           GIT_CI_RUN="tgoskits-ci-2", GIT_CI_SHA=third)
        old = self.root / "old-tip"
        with self.assertRaises(subprocess.CalledProcessError) as failed:
            self.run_git_cache(old, "checkout", TGOSKITS_CACHE_DIR=str(other), stderr=subprocess.PIPE)
        self.assertIn(f"REVISION_UNAVAILABLE {self.second}", failed.exception.stderr)
        self.assertFalse((old / ".git").exists())
        self.assertEqual(cache_stats(other_repo), {
            "state": "ready", "active": 1, "runs": 1, "last_gc_unix": None,
        })
        self.origin.rename(self.root / "offline")
        with self.assertRaises(subprocess.CalledProcessError):
            self.run_git_cache(self.root / "offline-run", "checkout", GIT_CI_RUN="tgoskits-ci-3")
        self.assertEqual(cache_stats(self.repo)["state"], "ready")
        d = self.root / "d"
        self.run_git_cache(d, "checkout")
        self.assertEqual((d / "value").read_text(), "second")
        self.assertEqual(self.git(b, "show", "HEAD:value"), "second")
        self.assertEqual((self.root / "c/value").read_text(), "rewritten")
        self.assertFalse((self.repo / "objects/info/alternates").exists())
        self.git(self.repo, "fsck", "--full")

    def test_seed_and_maintenance(self):
        plan = self.root / "plan"
        self.git(self.root, "clone", "-q", self.env["GIT_CI_URL"], plan)
        self.run_git_cache(plan, "seed")
        audit = "tgoskits-maintenance-12"
        self.run_git_cache(self.root / "audit", "warm", AUDIT_SHA=self.second, GIT_CI_RUN=audit)
        expired = "tgoskits-maintenance-10"
        self.git(self.repo, "update-ref", f"refs/jenkins/runs/{expired}/1000000000", self.second)
        self.origin.rename(self.root / "offline")
        work = self.root / "work"
        for marker, sha in (("", self.second), (audit, self.first), (expired, self.second),
                            ("tgoskits-maintenance-1", self.second)):
            with self.assertRaises(subprocess.CalledProcessError):
                self.run_git_cache(work, "checkout", GIT_CI_RUN="tgoskits-ci-2",
                                   GIT_CI_AUDIT=marker, GIT_CI_SHA=sha, stderr=subprocess.PIPE)
        self.run_git_cache(work, "checkout", GIT_CI_RUN="tgoskits-ci-2", GIT_CI_AUDIT=audit)
        self.assertEqual(self.git(work, "rev-parse", "HEAD"), self.second)
        # An expired sync record is not evidence that a borrower has stopped.
        old = "refs/jenkins/runs/tgoskits-ci-99/1000000000"
        self.git(self.repo, "update-ref", old, self.first)
        with self.assertRaises(subprocess.CalledProcessError) as busy:
            self.run_git_cache(self.root / "audit", "maintain")
        self.assertEqual(busy.exception.returncode, 75)
        self.assertIn(old, self.refs("runs"))
        self.assertEqual(self.git(work, "show", "HEAD:value"), "second")
        shutil.rmtree(work)
        # Jenkins releases the workspace ref after guarded deletion.
        self.git(self.repo, "update-ref", "-d", self.refs("active")[0])
        self.assertFalse(self.refs("active"))
        with (self.repo.parent / "tgoskits.lock").open("a") as lock:
            fcntl.flock(lock, fcntl.LOCK_EX)
            with self.assertRaises(subprocess.CalledProcessError) as busy:
                self.run_git_cache(self.root / "audit", "maintain")
            self.assertEqual(busy.exception.returncode, 75)
            self.assertIn(old, self.refs("runs"))
        self.run_git_cache(self.root / "audit", "maintain")
        self.assertNotIn(old, self.refs("runs"))
        self.assertEqual(len(self.refs("runs")), 3)
        self.assertIsNotNone(cache_stats(self.repo)["last_gc_unix"])
        self.assertTrue(list((self.repo / "objects/pack").glob("*.pack")))
        self.assertNotIn("Git GC completed", self.run_git_cache(self.root / "audit", "maintain"))
        self.run_git_cache(self.root / "next", "checkout")
        self.assertEqual((self.root / "next/value").read_text(), "second")
        self.git(self.repo, "fsck", "--full")

    def test_damaged_history_cannot_publish_a_sync(self):
        # Losing a parent commit does not prevent checkout of the tip's tree.
        plan = self.root / "plan"
        self.git(self.root, "clone", "-q", self.env["GIT_CI_URL"], plan)
        self.run_git_cache(plan, "seed")
        objects = self.repo / "objects"
        missing = objects / self.first[:2] / self.first[2:]
        missing.unlink()
        self.assertEqual(self.git(self.repo, "show", "HEAD:value"), "second")
        with self.assertRaises(subprocess.CalledProcessError):
            self.run_git_cache(self.root / "work", "checkout", GIT_CI_RUN="tgoskits-ci-2")
        self.assertEqual(len(self.refs("runs")), 1)
        self.assertFalse(self.refs("active"))
        self.assertEqual(cache_stats(self.repo)["state"], "degraded")
        # A complete SCM retry can repair the host even after the remote goes away.
        self.origin.rename(self.root / "offline")
        self.run_git_cache(plan, "seed", GIT_CI_RUN="tgoskits-ci-2")
        self.assertEqual(cache_stats(self.repo)["state"], "ready")
        self.run_git_cache(self.root / "reused", "checkout", GIT_CI_RUN="tgoskits-ci-2")
        self.assertEqual(self.git(self.root / "reused", "rev-parse", "HEAD^"), self.first)
        self.git(self.repo, "fsck", "--full")

    def test_recovery_waits_for_readers_and_preserves_failed_rebuild(self):
        reader = self.root / "reader"
        self.run_git_cache(reader, "checkout")
        original = self.repo.stat().st_ino
        blob = self.git(self.origin, "rev-parse", "HEAD:value")
        (self.repo / "objects" / blob[:2] / blob[2:]).unlink()
        broken = self.root / "broken"
        with self.assertRaises(subprocess.CalledProcessError):
            self.run_git_cache(broken, "checkout")
        self.assertEqual(cache_stats(self.repo)["state"], "degraded")
        self.assertEqual(len(self.refs("active")), 2)
        with self.assertRaises(subprocess.CalledProcessError):
            self.run_git_cache(self.root / "blocked", "checkout")
        self.assertEqual(len(self.refs("active")), 2)
        self.run_git_cache(self.root / "audit", "repair")
        self.assertEqual(self.repo.stat().st_ino, original)
        self.assertEqual(self.git(reader, "show", "HEAD^:value"), "first")
        for work in (reader, broken):
            shutil.rmtree(work)
        for ref in self.refs("active"):
            self.git(self.repo, "update-ref", "-d", ref)
        with self.assertRaises(subprocess.CalledProcessError):
            self.run_git_cache(self.root / "audit", "repair", GIT_CI_URL=(self.root / "missing").as_uri())
        self.assertEqual(self.repo.stat().st_ino, original)
        self.assertEqual(cache_stats(self.repo)["state"], "degraded")
        with ThreadPoolExecutor(2) as pool:
            results = list(pool.map(lambda n: self.run_git_cache(self.root / n, "repair"), ["a", "b"]))
        self.assertEqual(sum("Git cache restored" in r for r in results), 1)
        self.assertNotEqual(self.repo.stat().st_ino, original)
        self.assertEqual(cache_stats(self.repo)["state"], "ready")
        self.assertEqual(list(self.repo.parent.rglob("objects")), [self.repo / "objects"])
        self.origin.rename(self.root / "offline")
        self.run_git_cache(self.root / "next", "checkout")
        self.assertEqual((self.root / "next/value").read_text(), "second")

    def test_audit_and_independent_fallback_revalidate_already_synced_objects(self):
        plan = self.root / "plan"
        self.git(self.root, "clone", "-q", self.env["GIT_CI_URL"], plan)
        self.run_git_cache(plan, "seed")
        blob = self.git(plan, "rev-parse", "HEAD:value")
        damaged = self.repo / "objects" / blob[:2] / blob[2:]
        for source in ("fallback", "audit"):
            with self.subTest(source=source):
                damaged.unlink()
                damaged.write_bytes(b"invalid zlib stream")
                # The corrupt blob is still present, so connectivity alone passes.
                self.assertEqual(cached_revision(self.repo, self.second), self.second)
                self.git(self.repo, "fsck", "--connectivity-only")
                if source == "fallback":
                    self.run_git_cache(plan, "seed", "--verify-cache", GIT_CI_URL="file:///nonexistent")
                else:
                    self.run_git_cache(self.root / "audit", "warm", AUDIT_SHA=self.second)
                self.assertEqual(self.git(self.repo, "show", "HEAD:value"), "second")
                self.git(self.repo, "fsck", "--full")

    def test_unusable_cache(self):
        self.repo.mkdir(parents=True)
        sentinel = self.repo / "unmanaged"
        sentinel.write_text("keep")
        work = self.root / "work"
        with self.assertRaises(subprocess.CalledProcessError):
            self.run_git_cache(work, "checkout")
        self.assertEqual(sentinel.read_text(), "keep")
        self.assertFalse((work / ".git").exists())
        # A failed seed must leave the independent SCM checkout usable.
        self.run_git_cache(self.origin, "seed")
        self.assertEqual(self.git(self.origin, "rev-parse", "HEAD"), self.second)
