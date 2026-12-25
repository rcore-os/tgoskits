"""Synchronize a host-local Git object store and protect borrowed objects."""

import argparse
from contextlib import contextmanager
import ctypes
import fcntl
import hashlib
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile
import time

REPAIR = "tgoskits-repair"
DAY = 86400
RUN = r"tgoskits-[a-z-]+-[0-9]+"
SHA = r"[0-9a-f]{40}"


class RevisionUnavailable(ValueError):
    """The requested commit did not resolve after a successful fetch."""


def reference():
    base = Path(os.getenv("TGOSKITS_CACHE_DIR") or Path.home() / ".cache/tgoskits-jenkins")
    if not base.is_absolute():
        raise ValueError("TGOSKITS_CACHE_DIR must be absolute")
    return base.resolve() / "git/tgoskits.git"


def git(cwd, *args, stdin=None, lock=None, stderr=None):
    # If Jenkins terminates Python, a running fetch or GC must keep its lock.
    return subprocess.check_output(
        ["git", *args], cwd=cwd, input=stdin, text=True, stderr=stderr, timeout=480,
        pass_fds=(lock.fileno(),) if lock else (),
        env=dict(os.environ, LC_ALL="C", GIT_TERMINAL_PROMPT="0", GIT_NO_REPLACE_OBJECTS="1"),
    ).strip()


def cached_revision(repo, expected):
    if expected and not re.fullmatch(SHA, expected):
        raise ValueError("Expected a full commit SHA")
    actual = git(repo, "--git-dir=.", "rev-parse", "--verify", "--quiet", (expected or "HEAD") + "^{commit}")
    if expected and actual != expected:
        raise ValueError("Git reference does not match the requested revision")
    return actual


def cache_stats(repo):
    refs = git(repo, "--git-dir=.", "for-each-ref", "--format=%(refname)", "refs/jenkins")
    stamp = repo.parent / "last-gc"
    return {
        "state": "degraded" if (repo / REPAIR).exists() else "ready",
        "active": sum(r.startswith("refs/jenkins/active/") for r in refs.splitlines()),
        "runs": sum(r.startswith("refs/jenkins/runs/") for r in refs.splitlines()),
        "last_gc_unix": int(stamp.stat().st_mtime) if stamp.is_file() else None,
    }


def object_mount(workspace):
    # Never turn an arbitrary path from the checkout into a host bind mount.
    alternate = workspace / ".git/objects/info/alternates"
    if not alternate.exists():
        return None
    objects = reference() / "objects"
    if alternate.read_text().splitlines() != [str(objects)] or not objects.is_dir():
        raise ValueError("Expected the Jenkins Git reference. Check TGOSKITS_CACHE_DIR.")
    return f"type=bind,src={objects},dst={objects},readonly"


@contextmanager
def locked(repo, *, wait=True):
    root = repo.parent
    if root.resolve().is_relative_to(Path.cwd()) or root.is_symlink() or repo.is_symlink():
        raise ValueError("Unsafe Git cache path")
    root.mkdir(mode=0o700, parents=True, exist_ok=True)
    if (root / "tgoskits.lock").is_symlink():
        raise ValueError("Unsafe Git cache lock")
    with (root / "tgoskits.lock").open("a") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX | (0 if wait else fcntl.LOCK_NB))
        if repo.exists() and (
            not (repo / "objects").is_dir() or (repo / "objects").is_symlink()
            or (repo / "objects/info/alternates").exists()
            or (repo / REPAIR).is_symlink() or (repo / "config").is_symlink()
            or ((repo / REPAIR).exists() and not (repo / REPAIR).is_file())
            or (repo / "refs").is_symlink() or (repo / "refs/jenkins").is_symlink()
            or git(repo, "--git-dir=.", "rev-parse", "--is-bare-repository") != "true"
            or git(repo, "--git-dir=.", "config", "--local", "--no-includes",
                   "--get", "tgoskits.cacheVersion") != "2"
        ):
            raise ValueError("Invalid or unmanaged Git reference")
        yield lock


def active(repo):
    # A malformed loose ref can be skipped by for-each-ref. Fail closed.
    readers = repo / "refs/jenkins/active"
    return ((readers.exists() and any(readers.iterdir()))
            or bool(git(repo, "for-each-ref", "--count=1", "refs/jenkins/active")))


def quarantine_if_damaged(repo, run, sha):
    """Only a local integrity failure can quarantine a managed repository."""
    marker = repo / REPAIR
    if marker.exists():
        return True
    try:
        git(repo, "fsck", "--full", "--no-dangling", stderr=subprocess.PIPE)
    except subprocess.CalledProcessError as error:
        # A corrupt tip can make fsck abort instead of returning its error mask.
        # Generic fatal errors (permissions, I/O, etc.) do not justify replacement.
        corrupt_tip = error.returncode == 128 and "object corrupt or missing" in error.stderr
        if not (0 < error.returncode < 128 or corrupt_tip):
            raise
        with marker.open("x") as fp:
            fp.write(f"{run} {sha}\n")
        print("Git cache damaged. New borrowers disabled.", file=sys.stderr)
        return True
    return False


def exchange(candidate, repo):
    # Linux renameat2(RENAME_EXCHANGE) keeps the canonical path present even
    # if Jenkins terminates the process during publication.
    rename = getattr(ctypes.CDLL(None, use_errno=True), "renameat2", None)
    if rename is None:
        raise OSError("Atomic directory exchange unavailable")
    at_fdcwd, rename_exchange = -100, 2
    if rename(at_fdcwd, os.fsencode(candidate), at_fdcwd, os.fsencode(repo), rename_exchange):
        code = ctypes.get_errno()
        raise OSError(code, os.strerror(code))


def recent_audit(repo, run, sha):
    """Only reuse the maintenance build that warmed this host and revision."""
    audit = os.getenv("GIT_CI_AUDIT", "")
    if not (re.fullmatch(r"tgoskits-ci-[0-9]+", run)
            and re.fullmatch(r"tgoskits-maintenance-[0-9]+", audit)):
        return None
    namespace = f"refs/jenkins/runs/{audit}"
    record = git(repo, "for-each-ref", "--format=%(refname) %(objectname)", namespace)
    hit = re.fullmatch(rf"{namespace}/([0-9]+) {sha}", record)
    if hit and 0 <= time.time() - int(hit[1]) < DAY:
        return audit
    return None


def synchronize(repo, run, sha, source, lock):
    namespace = f"refs/jenkins/runs/{run}"
    existing = git(repo, "for-each-ref", "--format=%(objectname)", namespace)
    if existing:
        if existing != sha:
            raise ValueError("Build already pinned to another commit")
        cached_revision(repo, sha)
        print(f"Git cache hit: {run} {sha}")
        return

    # The planning checkout has already contacted SCM on this host.
    local = isinstance(source, Path)
    audit = None if local else recent_audit(repo, run, sha)
    if not audit:
        heads = "remotes/origin" if local else "heads"
        specs = [f"+refs/{heads}/*:refs/remotes/origin/*", "+refs/tags/*:refs/tags/*"]
        if local:
            specs.append("+HEAD:refs/heads/seed")
        git(repo, "fetch", "--quiet", "--atomic", "--prune", "--no-auto-maintenance",
            "--no-tags", "--", str(source), *specs, lock=lock)
    try:
        cached_revision(repo, sha)
    except subprocess.CalledProcessError as error:
        if not audit and error.returncode == 1:
            raise RevisionUnavailable(f"REVISION_UNAVAILABLE {sha} after fetch for {run}") from error
        raise
    if not audit:
        git(repo, "update-ref", "refs/heads/seed", sha)
    # A tip may check out successfully with missing parents, breaking --since.
    git(repo, "fsck", "--connectivity-only", "--no-dangling")
    git(repo, "update-ref", f"{namespace}/{int(time.time())}", sha)
    action = "seeded from workspace" if local else "fetched from SCM"
    if audit:
        action = f"reused {audit}"
    print(f"Git cache {action}: {run} {sha}")


def publish(repo, run, sha, source, lock):
    """Build from an independent source while holding the host lock."""
    replacing = repo.exists()
    if replacing and (not (repo / REPAIR).is_file() or active(repo)):
        raise ValueError("Git repair deferred until all workspaces release the cache")
    if isinstance(source, Path) and object_mount(source):
        raise ValueError("Cannot rebuild from a borrowed checkout")
    with tempfile.TemporaryDirectory(dir=repo.parent) as tmp:
        dest = Path(tmp) / "seed.git"
        git(tmp, "init", "--quiet", "--bare", "--initial-branch=seed", dest)
        git(dest, "config", "tgoskits.cacheVersion", "2")
        git(dest, "config", "gc.auto", "0")
        git(dest, "config", "gc.pruneExpire", "never")
        synchronize(dest, run, sha, source, lock)
        if replacing:
            git(dest, "fsck", "--full", "--no-dangling")
            exchange(dest, repo)
            print(f"Git cache restored: {run} {sha}")
        else:
            dest.rename(repo)


def repair(repo, lock):
    marker = repo / REPAIR
    if not marker.exists() or active(repo):
        return
    run, sha = marker.read_text().split()
    if not re.fullmatch(RUN, run) or not re.fullmatch(SHA, sha):
        raise ValueError("Invalid Git repair request")
    publish(repo, run, sha, os.environ["GIT_CI_URL"], lock)


def prepare(repo, source, sha, *, borrow, verify_cache=False):
    run = os.environ["GIT_CI_RUN"]
    if not re.fullmatch(RUN, run) or not re.fullmatch(SHA, sha):
        raise ValueError("Invalid build identity or revision")
    with locked(repo) as lock:
        if (not repo.exists() or (repo / REPAIR).exists()
                or (verify_cache and quarantine_if_damaged(repo, run, sha))):
            publish(repo, run, sha, source, lock)
        else:
            try:
                synchronize(repo, run, sha, source, lock)
            except (subprocess.CalledProcessError, RevisionUnavailable):
                # A failing borrower must first get an independent SCM checkout.
                if not quarantine_if_damaged(repo, run, sha) or borrow:
                    raise
                publish(repo, run, sha, source, lock)

        if not borrow:
            return
        # The Jenkins workspace lease owns this ref until guarded deletion.
        key = hashlib.sha256(os.fsencode(Path.cwd())).hexdigest()
        git(repo, "update-ref", "--no-deref", f"refs/jenkins/active/{key}", sha)
        return git(repo, "for-each-ref", "--format=create %(refname) %(objectname)",
                   "refs/remotes/origin", "refs/tags")


def checkout(repo):
    work = Path.cwd()
    url, sha = os.environ["GIT_CI_URL"], os.environ["GIT_CI_SHA"]
    refs = prepare(repo, url, sha, borrow=True)
    # No hard links or shared index. Only objects are borrowed, read-only in Docker.
    git(work, "init", "-q")
    git(work, "remote", "add", "origin", url)
    (work / ".git/objects/info/alternates").write_text(str(repo / "objects") + "\n")
    try:
        if refs:
            git(work, "update-ref", "--stdin", stdin=refs + "\n")
        git(work, "checkout", "--quiet", "--detach", sha)
        # Git can exit successfully even if a missing blob prevented writing a file.
        git(work, "diff", "--quiet", "HEAD", "--")
        if git(work, "rev-parse", "HEAD") != sha:
            raise ValueError("Unexpected checkout revision")
    except subprocess.CalledProcessError:
        with locked(repo):
            quarantine_if_damaged(repo, os.environ["GIT_CI_RUN"], sha)
        raise


def maintain(repo):
    if not repo.exists():
        return
    try:
        with locked(repo, wait=False) as lock:
            if active(repo):
                print("Git maintenance skipped: active workspaces")
                return os.EX_TEMPFAIL
            now = int(time.time())
            stamp = repo.parent / "last-gc"
            if stamp.is_symlink():
                raise ValueError("Unsafe Git GC timestamp")
            due = not stamp.exists() or stamp.stat().st_mtime < now - 7 * DAY
            if (repo / REPAIR).exists():
                repair(repo, lock)
                return
            try:
                git(repo, "fsck", "--full" if due else "--connectivity-only", "--no-dangling")
            except subprocess.CalledProcessError:
                if not quarantine_if_damaged(repo, os.environ["GIT_CI_RUN"], os.environ["AUDIT_SHA"]):
                    raise
                repair(repo, lock)
                return
            refs = git(repo, "for-each-ref", "--format=%(refname)", "refs/jenkins/runs")
            expired = [ref for ref in refs.splitlines()
                       if re.fullmatch(rf"refs/jenkins/runs/{RUN}/[0-9]+", ref)
                       and int(ref.rsplit("/", 1)[1]) < now - DAY]
            if expired:
                git(repo, "update-ref", "--no-deref", "--stdin",
                    stdin="".join(f"delete {r}\n" for r in expired), lock=lock)
            print(f"Git maintenance released {len(expired)} expired build refs")
            if due:
                git(repo, "-c", "gc.autoDetach=false", "gc", "--prune=2.weeks.ago", lock=lock)
                stamp.touch()
                print("Git GC completed")
    except BlockingIOError:
        print("Git maintenance skipped: cache busy")
        return os.EX_TEMPFAIL


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("action", choices=("seed", "checkout", "warm", "maintain", "repair"))
    parser.add_argument("--verify-cache", action="store_true",
                        help="Check object contents before seeding from a fallback checkout")
    args = parser.parse_args()
    action = args.action
    if args.verify_cache and action != "seed":
        parser.error("--verify-cache requires seed")
    try:
        repo = reference()
        if action == "checkout":
            checkout(repo)
        elif action == "warm":
            prepare(repo, os.environ["GIT_CI_URL"], os.environ["AUDIT_SHA"], borrow=False, verify_cache=True)
        elif action == "repair":
            with locked(repo) as lock:
                repair(repo, lock)
        elif action == "maintain":
            return maintain(repo)
        else:
            work = Path.cwd()
            if git(work, "rev-parse", "--is-shallow-repository") != "false":
                raise ValueError("A full checkout is required to seed the reference")
            borrowed = bool(object_mount(work))
            if args.verify_cache and borrowed:
                raise ValueError("Cache recovery requires an independent checkout")
            prepare(repo, work, git(work, "rev-parse", "--verify", "HEAD"),
                    borrow=borrowed, verify_cache=args.verify_cache)
    except (OSError, ValueError, subprocess.SubprocessError) as error:
        reason = str(error) if isinstance(error, ValueError) else type(error).__name__
        if isinstance(error, subprocess.CalledProcessError):
            reason = f"git {error.cmd[1]} exited with {error.returncode}"
        print(f"Git cache {action} failed: {reason}", file=sys.stderr)
        # Only an independent SCM checkout remains usable after a failed seed.
        borrowed = Path(".git/objects/info/alternates").exists()
        return int(action != "seed" or borrowed)
    return 0


if __name__ == "__main__":
    sys.exit(main())
