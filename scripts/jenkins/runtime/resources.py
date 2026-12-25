"""Host disk admission and recovery under an exact Jenkins workspace lease."""

import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import time

import cargo_cache
import git_reference
import input_cache

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "pipeline"))
from layout import MAINTENANCE, TEST_JOBS

LABEL = "org.tgoskits.jenkins."
STALE_SECONDS = 24 * 3600


def pressure():
    values = []
    for path in (Path.cwd(), cargo_cache.cache_root()):
        while not path.exists():
            path = path.parent
        usage = os.statvfs(path)
        values.append(100 * (1 - usage.f_bavail / usage.f_blocks))
        if usage.f_files:
            values.append(100 * (1 - usage.f_favail / usage.f_files))
    return max(values)


def maintain_caches(*, delete, warm=True):
    """Run both checks even when one fails. Disk pressure never starts downloads."""
    def check(name, task):
        try:
            if task():
                return True
        except (OSError, ValueError, subprocess.SubprocessError) as exc:
            print(f"{name} maintenance error: {type(exc).__name__}", file=sys.stderr)
        else:
            print(f"{name} maintenance incomplete", file=sys.stderr)
        return False

    cargo = check("Cargo", lambda: cargo_cache.maintain(delete))
    inputs = check("Build inputs", lambda: input_cache.maintain(delete) if warm else input_cache.pressure_sweep())
    return cargo and inputs


def reclaim():
    # At most one sweep per host per five minutes. Only expired or over-budget
    # managed caches are candidates, with their normal lock and Docker checks.
    gate = cargo_cache.cache_root("pressure")
    try:
        with cargo_cache.locked(gate, create=True):
            stamp = gate / "last-sweep"
            if stamp.is_symlink():
                raise ValueError("Invalid disk pressure marker")
            if not stamp.exists() or time.time() - stamp.stat().st_mtime >= 300:
                maintain_caches(delete=True, warm=False)
                stamp.touch()
    except BlockingIOError:
        print("Another executor is reclaiming idle caches", file=sys.stderr)


def admit(*, heavy):
    used = pressure()
    if used >= 80:
        print(f"Workspace/cache disk or inode usage {used:.1f}%", file=sys.stderr)
    if used >= 85:
        reclaim()
        used = pressure()
    if used >= (90 if heavy else 95):
        raise OSError(f"Insufficient disk or free inodes ({used:.1f}% used). Check host maintenance.")


def docker(*args):
    return subprocess.check_output(["docker", *args], text=True, timeout=30).strip()


def containers(work):
    # Include nonstandard destination paths and other containers. Do not
    # inspect or log the container environment.
    ids = docker("ps", "-aq", "--no-trunc").splitlines()
    if not ids:
        return []
    rows = docker("inspect", "--type=container", "--format",
                  "{{json .Mounts}} {{json .Config.Labels}}", *ids).splitlines()
    if len(rows) != len(ids):
        raise ValueError("Incomplete container inventory")
    found = []
    for cid, row in zip(ids, rows):
        mounts, pos = json.JSONDecoder().raw_decode(row)
        labels = json.loads(row[pos:]) or {}
        for mount in mounts:
            if mount["Type"] != "bind":
                continue
            src = Path(mount["Source"])
            if src.is_relative_to(work) or work.is_relative_to(src):
                tagged = src == work and labels.get(LABEL + "workspace") == str(work)
                found.append((cid, labels.get(LABEL + "owner") if tagged else None))
                break
    return found


def marker(key):
    if not re.fullmatch("[0-9a-f]{64}", key):
        raise ValueError("Invalid workspace key")
    return cargo_cache.cache_root("workspaces") / key


def owner(key):
    record = marker(key)
    if record.is_symlink():
        raise ValueError("Unexpected workspace marker link")
    if not record.exists():
        return None
    if not record.is_file() or record.stat().st_size > 8192:
        raise ValueError("Invalid workspace marker")
    if time.time() - record.stat().st_mtime < STALE_SECONDS:
        return None
    node, build, raw = record.read_text().splitlines()
    if node != os.environ["NODE_NAME"]:
        return None
    work = Path(raw)
    # Each node's maintenance job shares this folder hierarchy with its jobs.
    audit = Path(os.environ.get("LEASE_AUDIT") or os.environ["WORKSPACE"]).resolve()
    root = audit.parent.parent
    job = str(Path(root.name, work.parent.name, work.name.split("@")[0]))
    cache = record.parent.parent
    if (not re.fullmatch(re.escape(MAINTENANCE) + r"(?:@[0-9]+)?", str(audit.relative_to(root.parent)))
            or work.parent.parent != root or work != work.resolve() or job not in TEST_JOBS
            or cache.is_relative_to(work) or work.is_relative_to(cache)
            or not re.fullmatch(r"tgoskits-[a-z-]+(?:@[0-9]+)?", work.name)
            or hashlib.sha256(os.fsencode(work)).hexdigest() != key
            or not re.fullmatch("jenkins-" + re.escape(job.replace("/", "-")) + "-[0-9]+", build)):
        raise ValueError("Unknown workspace owner")
    return work, build


def stale():
    root = cargo_cache.cache_root("workspaces")
    if root.is_dir():
        for record in sorted(root.iterdir()):
            if re.fullmatch("[0-9a-f]{64}", record.name):
                try:
                    entry = owner(record.name)
                except FileNotFoundError:
                    # Another executor may have released the marker mid-scan.
                    continue
                except (ValueError, OSError, RuntimeError) as exc:
                    print(f"Retaining invalid lease {record.name}: {type(exc).__name__}", file=sys.stderr)
                    yield record.name, None
                    continue
                if entry:
                    yield record.name, entry[0]


def mounted_paths():
    # st_dev cannot identify a bind mount on the same filesystem.
    for line in Path("/proc/self/mountinfo").read_text(errors="surrogateescape").splitlines():
        path = line.split(" ")[4]
        yield Path(re.sub(r"\\([0-7]{3})", lambda m: chr(int(m[1], 8)), path))


def release(key, leased):
    # Called by maintenance only inside ws(originalPath), on its original
    # Jenkins node. An @2 alternate workspace does not confer ownership.
    entry = owner(key)
    if not entry or entry[0] != leased:
        raise ValueError("Workspace ownership changed")
    work, build = entry
    if any(path.is_relative_to(work) for path in mounted_paths()):
        return False
    mounted = containers(work)
    if any(label != build for _, label in mounted):
        return False
    for cid, _ in mounted:
        docker("stop", "--time", "5", cid)
    if containers(work):
        return False
    # Do the potentially slow size scan before acquiring the host Git lock.
    size = cargo_cache.usage_kib(work) if work.exists() else 0
    repo = git_reference.reference()
    with git_reference.locked(repo, wait=False):
        if containers(work) or owner(key) != entry or any(path.is_relative_to(work) for path in mounted_paths()):
            return False
        if work.exists():
            if not shutil.rmtree.avoids_symlink_attacks:
                raise RuntimeError("Descriptor-based workspace cleanup required")
            shutil.rmtree(work)
            print(f"Removed inactive workspace for {build} ({size} KiB)")
        if repo.exists():
            git_reference.git(repo, "update-ref", "--no-deref", "-d", f"refs/jenkins/active/{key}")
        marker(key).unlink()
    print(f"Released inactive workspace reference for {build}")
    return True


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("action", choices=("plan", "check", "list", "release", "maintain"))
    parser.add_argument("--delete-expired", action="store_true")
    args = parser.parse_args()
    if args.action == "maintain":
        sys.exit(not maintain_caches(delete=args.delete_expired))
    if args.delete_expired:
        parser.error("--delete-expired requires maintain")
    if args.action == "list":
        for key, work in stale():
            print(key, work or "INVALID", sep="\t")
    elif args.action == "release":
        if not os.environ.get("LEASE_AUDIT") or os.environ["WORKSPACE"] != os.environ["LEASE_PATH"]:
            raise SystemExit("Jenkins did not allocate the requested workspace")
        sys.exit(not release(os.environ["LEASE_KEY"], Path(os.environ["LEASE_PATH"])))
    else:
        admit(heavy=args.action == "check")
