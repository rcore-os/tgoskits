"""Synchronize a host-local Git object store and protect borrowed objects."""

import argparse
from contextlib import contextmanager
import ctypes
import fcntl
import hashlib
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile
import time

from cache import cache_base, can_remove_tree

GITHUB_URL = "https://github.com/rcore-os/tgoskits.git"
ATOM_URL = "https://gitcode.com/rcore-os/tgoskits.git"
BRANCH = os.getenv("GIT_CI_BRANCH", "")
if os.getenv("GIT_CI_URL") == ATOM_URL and (
        not BRANCH or subprocess.run(["git", "check-ref-format", f"refs/heads/{BRANCH}"]).returncode):
    raise ValueError("Invalid CI branch")
ATOM_REF = f"refs/remotes/atomgit/{BRANCH}"
SEED_PREFIX = "tgoskits-seed-"
REPAIR = "tgoskits-repair"
DAY = 86400
RUN = r"tgoskits-[a-z-]+-[0-9]+"
SHA = r"[0-9a-f]{40}"


class CacheBusy(BlockingIOError):
    """Another owner is temporarily preventing a maintenance operation."""


class RevisionUnavailable(ValueError):
    """The requested commit did not resolve after a successful fetch."""


def reference():
    return cache_base() / "git/tgoskits.git"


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


def reader_counts(repo, refs):
    # Git omits lock files and malformed loose refs from for-each-ref.
    prefix = "refs/jenkins/active/"
    readers = repo / prefix
    names = {ref[len(prefix):] for ref in refs if ref.startswith(prefix)}
    loose = {p.name for p in readers.iterdir()} if readers.exists() else set()
    return len(names), len(loose - names)


def cache_stats(repo):
    refs = git(repo, "--git-dir=.", "for-each-ref", "--format=%(refname)", "refs/jenkins").splitlines()
    count, unresolved = reader_counts(repo, refs)
    stamp = repo.parent / "last-gc"
    return {
        "state": "degraded" if (repo / REPAIR).exists() else "blocked" if unresolved else "ready",
        "active": count,
        "unresolved": unresolved,
        "runs": sum(r.startswith("refs/jenkins/runs/") for r in refs),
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
def locked(repo, *, wait=True, retry_delays=()):
    root = repo.parent
    if root.resolve().is_relative_to(Path.cwd()) or root.is_symlink() or repo.is_symlink():
        raise ValueError("Unsafe Git cache path")
    root.mkdir(mode=0o700, parents=True, exist_ok=True)
    if (root / "tgoskits.lock").is_symlink():
        raise ValueError("Unsafe Git cache lock")
    with (root / "tgoskits.lock").open("a") as lock:
        for delay in (*retry_delays, None):
            try:
                fcntl.flock(lock, fcntl.LOCK_EX | (0 if wait else fcntl.LOCK_NB))
                break
            except BlockingIOError as exc:
                if delay is None:
                    raise CacheBusy("Git cache lock in use") from exc
                time.sleep(delay)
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
    # Under the repository lock, unresolved entries require inspection, not a GC retry.
    refs = git(repo, "for-each-ref", "--format=%(refname)", "refs/jenkins/active")
    count, unresolved = reader_counts(repo, refs.splitlines())
    if unresolved:
        raise ValueError(f"Inspect refs/jenkins/active: {unresolved} unresolved lock or ref entries")
    return count > 0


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


def synchronize(repo, run, sha, source, lock, *, verification=None, allow_cached=False):
    namespace = f"refs/jenkins/runs/{run}"
    existing = git(repo, "for-each-ref", "--format=%(objectname)", namespace)
    if existing:
        if existing != sha:
            raise ValueError("Build already pinned to another commit")
        cached_revision(repo, sha)
        if verification:
            git(repo, "fsck", verification, "--no-dangling")
        print(f"Git cache hit: {run} {sha}")
        return

    # The planning checkout has already contacted SCM on this host.
    local = isinstance(source, Path)
    audit = None if local else recent_audit(repo, run, sha)
    offline = source is None
    if not audit and not offline:
        heads = "remotes/origin" if local else "heads"
        specs = [f"+refs/{heads}/*:refs/remotes/origin/*", "+refs/tags/*:refs/tags/*"]
        if os.getenv("GIT_CI_URL") == ATOM_URL:
            specs = [f"+refs/{heads}/{BRANCH}:{ATOM_REF}"]
        if local:
            specs.append("+HEAD:refs/heads/seed")
        try:
            git(repo, "fetch", "--quiet", "--atomic", "--prune", "--no-auto-maintenance",
                "--no-tags", "--", str(source), *specs, lock=lock)
        except (subprocess.CalledProcessError, subprocess.TimeoutExpired):
            if not allow_cached or source != GITHUB_URL:
                raise
            # A failed fetch cannot refresh refs or establish the current branch tip.
            offline = True
    try:
        cached_revision(repo, sha)
    except subprocess.CalledProcessError as error:
        if not offline and not audit and error.returncode == 1:
            raise RevisionUnavailable(f"REVISION_UNAVAILABLE {sha} after fetch for {run}") from error
        raise
    if os.getenv("GIT_CI_URL") == ATOM_URL:
        git(repo, "merge-base", "--is-ancestor", sha, ATOM_REF)
    if not audit and not offline:
        git(repo, "update-ref", "refs/heads/seed", sha)
    # A tip may check out successfully with missing parents, breaking --since.
    if offline:
        git(repo, "fsck", "--full", "--no-dangling", sha)
    else:
        git(repo, "fsck", verification or "--connectivity-only", "--no-dangling")
    git(repo, "update-ref", f"{namespace}/{int(time.time())}", sha)
    action = "seeded from workspace" if local else "fetched from SCM"
    if offline:
        action = "verified pinned revision after GitHub fetch failed"
    elif audit:
        action = f"reused {audit}"
    print(f"Git cache {action}: {run} {sha}")


def discard_staging(repo, current=None):
    """Only the host lock owner may reclaim interrupted Git publications."""
    for folder in ([current] if current else repo.parent.glob(SEED_PREFIX + "*")):
        marker = folder / ".owner"
        if (folder.is_symlink() or not folder.is_dir() or marker.is_symlink()
                or not marker.is_file() or marker.stat().st_size != len(repo.name)
                or marker.read_bytes() != repo.name.encode()
                or any(p.name not in {".owner", "seed.git"} or p.is_symlink() for p in folder.iterdir())):
            continue
        if not can_remove_tree(folder):
            raise ValueError("Cannot safely reclaim Git staging directory")
        # Leave the marker until the potentially large tree is gone.
        staged = folder / "seed.git"
        if staged.exists():
            shutil.rmtree(staged)
        marker.unlink()
        folder.rmdir()
        if not current:
            print(f"Removed interrupted Git staging directory {folder.name}")


def publish(repo, run, sha, source, lock):
    """Build from an independent source while holding the host lock."""
    replacing = repo.exists()
    if replacing:
        if not (repo / REPAIR).is_file():
            raise ValueError("Cannot replace an unmarked Git cache")
        if active(repo):
            raise CacheBusy("Git repair deferred until all workspaces release the cache")
    if isinstance(source, Path) and object_mount(source):
        raise ValueError("Cannot rebuild from a borrowed checkout")
    discard_staging(repo)
    tmp = Path(tempfile.mkdtemp(dir=repo.parent, prefix=SEED_PREFIX))
    (tmp / ".owner").write_bytes(repo.name.encode())
    try:
        dest = tmp / "seed.git"
        git(tmp, "init", "--quiet", "--bare", "--initial-branch=seed", dest)
        git(dest, "config", "tgoskits.cacheVersion", "2")
        git(dest, "config", "gc.auto", "0")
        git(dest, "config", "gc.pruneExpire", "never")
        synchronize(dest, run, sha, source, lock, verification="--full")
        if replacing:
            exchange(dest, repo)
            print(f"Git cache restored: {run} {sha}")
        else:
            dest.rename(repo)
    finally:
        discard_staging(repo, tmp)


def repair(repo, lock):
    marker = repo / REPAIR
    if not marker.exists() or active(repo):
        return
    run, sha = marker.read_text().split()
    if not re.fullmatch(RUN, run) or not re.fullmatch(SHA, sha):
        raise ValueError("Invalid Git repair request")
    publish(repo, run, sha, os.environ["GIT_CI_URL"], lock)


def prepare(repo, source, sha, *, borrow, verify_cache=False, maintain_after=False):
    run = os.environ["GIT_CI_RUN"]
    if not re.fullmatch(RUN, run) or not re.fullmatch(SHA, sha):
        raise ValueError("Invalid build identity or revision")
    with locked(repo, wait=not maintain_after) as lock:
        # Do not hold up checkouts with a fetch or fsck when GC cannot run.
        if maintain_after and repo.exists() and active(repo):
            raise CacheBusy("active workspaces")
        if maintain_after and repo.exists() and not (repo / REPAIR).exists():
            discard_staging(repo)
        due = maintain_after and gc_due(repo)
        verification = "--connectivity-only" if maintain_after else None
        if verify_cache or due:
            verification = "--full"
        if not repo.exists() or (repo / REPAIR).exists():
            if source is None:
                raise ValueError("Offline checkout needs a healthy cache")
            publish(repo, run, sha, source, lock)
        else:
            try:
                synchronize(repo, run, sha, source, lock, verification=verification, allow_cached=borrow)
            except (subprocess.CalledProcessError, RevisionUnavailable):
                # A failing borrower must first get an independent SCM checkout.
                if not quarantine_if_damaged(repo, run, sha) or borrow:
                    raise
                publish(repo, run, sha, source, lock)

        if maintain_after:
            if active(repo):
                print("Git maintenance skipped: active workspaces")
                return os.EX_TEMPFAIL
            collect_verified(repo, lock, due)
        if not borrow:
            return
        # The Jenkins workspace lease owns this ref until guarded deletion.
        key = hashlib.sha256(os.fsencode(Path.cwd())).hexdigest()
        git(repo, "update-ref", "--no-deref", f"refs/jenkins/active/{key}", sha)
        if os.getenv("GIT_CI_URL") == ATOM_URL:
            return f"create refs/remotes/origin/{BRANCH} {sha}"
        return git(repo, "for-each-ref", "--format=create %(refname) %(objectname)",
                   "refs/remotes/origin", "refs/tags")


def checkout(repo, *, offline=False):
    work = Path.cwd()
    url, sha = os.environ["GIT_CI_URL"], os.environ["GIT_CI_SHA"]
    if offline and url != GITHUB_URL:
        raise ValueError("Only pinned GitHub checkouts can run offline")
    refs = prepare(repo, None if offline else url, sha, borrow=True, verify_cache=offline)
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


def gc_due(repo):
    stamp = repo.parent / "last-gc"
    if stamp.is_symlink():
        raise ValueError("Unsafe Git GC timestamp")
    return not stamp.exists() or stamp.stat().st_mtime < time.time() - 7 * DAY


def collect_verified(repo, lock, due):
    """Only collect while still holding the lock used to verify the idle cache."""
    cutoff = int(time.time()) - DAY
    refs = git(repo, "for-each-ref", "--format=%(refname)", "refs/jenkins/runs")
    expired = [ref for ref in refs.splitlines()
               if re.fullmatch(rf"refs/jenkins/runs/{RUN}/[0-9]+", ref)
               and int(ref.rsplit("/", 1)[1]) < cutoff]
    if expired:
        git(repo, "update-ref", "--no-deref", "--stdin",
            stdin="".join(f"delete {r}\n" for r in expired), lock=lock)
    print(f"Git maintenance released {len(expired)} expired build refs")
    if due:
        git(repo, "-c", "gc.autoDetach=false", "gc", "--prune=2.weeks.ago", lock=lock)
        (repo.parent / "last-gc").touch()
        print("Git GC completed")


def maintain(repo):
    try:
        with locked(repo, wait=False) as lock:
            discard_staging(repo)
            if not repo.exists():
                return
            if active(repo):
                print("Git maintenance skipped: active workspaces")
                return os.EX_TEMPFAIL
            due = gc_due(repo)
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
            collect_verified(repo, lock, due)
    except CacheBusy:
        print("Git maintenance skipped: cache busy")
        return os.EX_TEMPFAIL


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("action", choices=("seed", "checkout", "warm", "maintain", "repair"))
    parser.add_argument("--offline", action="store_true", help="Use the pinned GitHub commit after SCM failed")
    parser.add_argument("--verify-cache", action="store_true",
                        help="Check object contents before seeding from a fallback checkout")
    parser.add_argument("--maintain", action="store_true", help="Collect after scheduled warmup under the same lock")
    args = parser.parse_args()
    if args.maintain and args.action != "warm":
        parser.error("--maintain requires warm")
    action = args.action
    if args.offline and action != "checkout":
        parser.error("--offline requires checkout")
    if args.verify_cache and action != "seed":
        parser.error("--verify-cache requires seed")
    try:
        repo = reference()
        if action == "checkout":
            checkout(repo, offline=args.offline)
        elif action == "warm":
            return prepare(repo, os.environ["GIT_CI_URL"], os.environ["AUDIT_SHA"], borrow=False,
                           verify_cache=not args.maintain, maintain_after=args.maintain)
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
        if isinstance(error, CacheBusy) and args.maintain:
            print(f"Git maintenance deferred: {error}", file=sys.stderr)
            return os.EX_TEMPFAIL
        reason = str(error) if isinstance(error, (ValueError, CacheBusy)) else type(error).__name__
        if isinstance(error, subprocess.CalledProcessError):
            reason = f"git {error.cmd[1]} exited with {error.returncode}"
        print(f"Git cache {action} failed: {reason}", file=sys.stderr)
        # Only an independent SCM checkout remains usable after a failed seed.
        borrowed = Path(".git/objects/info/alternates").exists()
        return int(action != "seed" or borrowed)
    return 0


if __name__ == "__main__":
    sys.exit(main())
