"""Resolve images in the trusted plan and prepare them once per rootless Docker host."""

import argparse
from http.client import HTTPException
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile
import time

ROOT = Path(__file__).resolve().parents[3]
sys.path[:0] = [str(ROOT / "tools/ci"), str(ROOT / "scripts/jenkins/planning")]
import ci_images
import health
import resources
from cache import cache_root, disk_headroom, locked, HEAVY_STOP_PERCENT
from layout import HOSTS, IMAGE_REPOS, docker_image, valid_image_reference
from resources import command

LOOKUP_SECONDS = 300
CHECK_PULL_SECONDS = 8 * 60
REFRESH_SECONDS = 60 * 60
RETRY_SECONDS = 60
NAMES = {"standard": "base", "lvz": "axvisor-lvz"}


class PullBudgetExhausted(TimeoutError):
    """The host deadline expired before Docker could start another pull."""


def read_marker(path):
    if path.is_symlink():
        raise ValueError("Unsafe Docker cache marker")
    try:
        return path.read_text(encoding="ascii")
    except (FileNotFoundError, UnicodeError):
        return ""


def write_marker(path, value):
    # Publish complete records even if another build is cancelled during a refresh.
    with tempfile.TemporaryDirectory(dir=path.parent) as staging:
        candidate = Path(staging) / path.name
        candidate.write_text(value, encoding="ascii")
        candidate.replace(path)


def repository(role):
    # Starry assets are derived from the standard image and share its registry path.
    return IMAGE_REPOS["standard" if role in ci_images.STARRY else role]


def manifest_entry(role, refs):
    parent = "" if role == "standard" else refs["standard"]
    tag = ci_images.image_tag(NAMES.get(role, role), parent)
    return cache_root("docker-images") / (role + ".ref"), tag


def published(role, refs, *, force):
    """Cache one digest per input set. A new Dockerfile or base bypasses the time limit."""
    repo = repository(role)
    path, tag = manifest_entry(role, refs)

    def query(timeout):
        ref = ci_images.registry_reference(repo, tag, timeout=timeout)
        if not ref:
            raise ValueError("No published manifest")
        return ref

    # Maintenance publishes on each host after its probes, not during lookup.
    if force:
        return query(20)
    with locked(path.parent, create=True, wait=True):
        key, _, previous = read_marker(path).partition(" ")
        cached = key == tag and "@" in previous and valid_image_reference(repo, previous)
        if cached and 0 <= time.time() - path.stat().st_mtime < LOOKUP_SECONDS:
            return previous
        try:
            ref = query(5)
        except (OSError, HTTPException, ValueError, KeyError) as exc:
            if not cached:
                raise
            print(f"WARNING: {role} manifest unavailable ({type(exc).__name__}), using cached digest", file=sys.stderr)
            return previous
        write_marker(path, f"{tag} {ref}")
        return ref


def local_starry(refs):
    """Return verified local pins for this exact base and guest catalog."""
    ready = {}
    if "standard" in refs:
        for role in ci_images.STARRY:
            try:
                path, tag = manifest_entry(role, refs)
                key, _, ref = read_marker(path).partition(" ")
                if key != tag or "@" not in ref or not valid_image_reference(repository(role), ref):
                    continue
                identifier = inspect(ref)
                if identifier and read_marker(path.parent / role / "verified") == f"{role} {identifier}":
                    ready[role] = ref
            except (OSError, ValueError, subprocess.SubprocessError) as exc:
                print(f"WARNING: {role} cache unavailable ({type(exc).__name__})", file=sys.stderr)
    return ready


def prewarmed_starry(refs):
    """Use only digests confirmed on every host in the same maintenance build."""
    control = Path(os.environ["CONTROL_DIR"])
    try:
        reports = [json.loads((control / f"starry-ready-{host}.json").read_text()) for host in HOSTS]
    except FileNotFoundError:
        return {}
    except (OSError, ValueError) as exc:
        print(f"WARNING: Starry warmup reports unavailable ({type(exc).__name__})", file=sys.stderr)
        return {}
    if not all(isinstance(report, dict) and report for report in reports):
        return {}
    return {role: ref for role, ref in local_starry(refs).items()
            if all(report.get(role) == ref for report in reports)}


def resolve(*, force=False, prewarm=False):
    refs = {}
    for role in NAMES:
        image = docker_image(role)
        if "@" not in image:
            if role == "lvz" and "standard" not in refs:
                print("WARNING: cannot resolve LVZ without its standard base digest", file=sys.stderr)
                continue
            try:
                image = published(role, refs, force=force)
            except (OSError, HTTPException, ValueError, KeyError) as exc:
                # A local tag cannot prove which inputs built the image.
                # Only the selected checks determine which roles are mandatory.
                print(f"WARNING: no matching {role} image for these inputs ({type(exc).__name__}). "
                      f"Check publication or pin TGOSKITS_{role.upper()}_DIGEST.", file=sys.stderr)
                continue
        refs[role] = image
        print(f"Docker plan: {role} {image}", file=sys.stderr)
    if prewarm and "standard" in refs:
        # Reuse the project's parallel registry lookup with the already pinned base.
        def lookup(name, parent):
            if name == "base":
                return refs["standard"]
            try:
                return published(name, refs, force=True)
            except (OSError, HTTPException, ValueError, KeyError) as exc:
                print(f"WARNING: {name} not published ({type(exc).__name__})", file=sys.stderr)
                return ""

        result = ci_images.resolve("auto", lookup, requested=ci_images.STARRY)
        refs.update({role: result["refs"][role] for role in ci_images.STARRY if result["refs"][role]})
    return refs


def inspect(image):
    result = subprocess.run(["docker", "image", "inspect", "--format", "{{.Id}}", image],
                            capture_output=True, text=True, timeout=30)
    if result.returncode:
        if "No such image" in result.stderr or "No such object" in result.stderr:
            return None
        raise ValueError(f"Docker inspect failed for {image} (exit {result.returncode})")
    identifier = result.stdout.strip()
    if not re.fullmatch(r"sha256:[0-9a-f]{64}", identifier):
        raise ValueError("Invalid Docker image ID")
    return identifier


def pull(image, *, deadline=None, optional=False):
    root = Path(command("docker", "info", "--format", "{{.DockerRootDir}}"))
    limit = resources.DISK_WARN_PERCENT if optional else HEAVY_STOP_PERCENT
    if not root.is_absolute() or any(
            value >= limit for key, value in resources.disk(root).items() if key.endswith("_percent")):
        raise OSError("Insufficient Docker storage or invalid data root")
    # Leave room for the compressed layer, guest disks and sysroot above the CI reserve.
    if optional and disk_headroom(root) < 8 * 1024**3:
        raise OSError("Insufficient headroom for optional Starry image")
    timeout = CHECK_PULL_SECONDS if deadline is None else int(deadline - time.monotonic())
    if timeout <= 0:
        raise PullBudgetExhausted("Docker image pull budget exhausted")
    print(f"Docker pull: {image} (timeout {timeout}s)", file=sys.stderr, flush=True)
    subprocess.run(["docker", "image", "pull", "--quiet", image], check=True,
                   stdout=subprocess.DEVNULL, timeout=timeout)


def verify(name, probe, identifier):
    try:
        if not probe(identifier):
            raise ValueError("Empty probe result")
    except (OSError, ValueError, IndexError, subprocess.SubprocessError) as exc:
        # The Docker command line includes the agent's absolute control path.
        raise ValueError(f"{name} probe failed for {identifier} ({type(exc).__name__})") from exc


def rootless_daemon():
    info = health.docker_info()
    if "name=rootless" not in info["docker_security"]:
        raise ValueError("Rootless Docker required")
    return info["docker_daemon"]


def retire(role, target):
    """Collect only idle digest references pulled by this host's CI."""
    directory = cache_root("docker-images") / role
    with locked(directory, create=True, wait=True):
        daemon = rootless_daemon()
        cached = read_marker(directory.parent / (role + ".ref")).partition(" ")[2]
        cutoff = time.time() - resources.STALE_SECONDS
        for marker in directory.glob("owned-*"):
            if (not re.fullmatch("owned-[0-9a-f]{64}", marker.name)
                    or marker.is_symlink() or not marker.is_file()):
                continue
            image = repository(role) + "@sha256:" + marker.name.removeprefix("owned-")
            if image in (target, cached) or marker.stat().st_mtime >= cutoff:
                continue
            owner, _, recorded = read_marker(marker).partition(" ")
            if owner != daemon:
                continue
            identifier = inspect(image)
            if not identifier:
                marker.unlink()
                continue
            if identifier != recorded:
                continue
            # Keep other names and all containers, including stopped ones.
            metadata = "[{{json .Id}},{{json .RepoTags}},{{json .RepoDigests}}]"
            current, tags, digests = json.loads(command("docker", "image", "inspect", "--format", metadata, image))
            # The containerd image store also lists the digest itself in RepoTags.
            if current != identifier or tags not in ([], None, [image]) or digests != [image]:
                continue
            if command("docker", "ps", "-aq", "--filter", "ancestor=" + identifier):
                continue
            command("docker", "image", "rm", "--no-prune", image)
            marker.unlink()
            print(f"Docker retired: {role} {image}", file=sys.stderr)


def ensure(role, image, *, promote=False, pull_deadline=None):
    """Serialize pull, validation and optional promotion. Always execute by local ID."""
    repo = repository(role)
    starry = role in ci_images.STARRY
    if not valid_image_reference(repo, image) or (starry and (promote or "@" not in image)):
        raise ValueError("Invalid CI image")
    directory = cache_root("docker-images") / role
    with locked(directory, create=True, wait=True):
        identifier = inspect(image)
        if not identifier and "@" not in image:
            raise ValueError("No local fallback image")
        digest = image.rsplit(":", 1)[1]
        owned = directory / ("owned-" + digest)
        if identifier and "@" in image and owned.is_file() and not owned.is_symlink():
            os.utime(owned, follow_symlinks=False)
        marker = directory / "verified"
        key = ci_images.image_tag("base", "") if role == "standard" else role
        verified = read_marker(marker)
        if promote or not identifier or verified != f"{key} {identifier}":
            daemon = rootless_daemon()
            if not identifier:
                # Replays and new plans can request different digests concurrently.
                failed = directory / ("pull-failure-" + digest)
                now = time.time()
                for attempt in directory.glob("pull-failure-*"):
                    if (re.fullmatch("pull-failure-[0-9a-f]{64}", attempt.name)
                            and not attempt.is_symlink() and attempt.is_file()
                            and not 0 <= now - attempt.stat().st_mtime < RETRY_SECONDS):
                        attempt.unlink()
                if pull_deadline is None and read_marker(failed) == image:
                    raise ValueError(f"Docker pull recently failed. Retry after {RETRY_SECONDS}s")
                try:
                    pull(image, deadline=pull_deadline, optional=starry and pull_deadline is not None)
                except subprocess.SubprocessError:
                    write_marker(failed, image)
                    raise
                failed.unlink(missing_ok=True)
                identifier = inspect(image)
                if not identifier:
                    raise ValueError("Pulled digest unavailable")
                write_marker(owned, f"{daemon} {identifier}")
            if starry:
                verify(role, lambda image_id: health.starry_assets(image_id, role.removeprefix("starry-")), identifier)
            elif role == "standard":
                verify("QEMU warm handoff", health.standard_qemu, identifier)
            else:
                verify("LVZ QEMU", health.lvz_qemu, identifier)
            write_marker(marker, f"{key} {identifier}")
        if promote:
            # The device ACL belongs to the host. Never cache it as an image property.
            if role == "standard":
                verify("KVM", health.kvm_api, identifier)
            latest = repo + ":latest"
            before = inspect(latest)
            if before != identifier:
                command("docker", "image", "tag", identifier, latest)
                if inspect(latest) != identifier:
                    raise ValueError(f"Could not confirm {latest} after tagging")
                print(f"Docker updated: {role} {before} -> {identifier}", file=sys.stderr)
        return identifier


def refresh(refs, *, delete_expired=False):
    """Prioritize required images within one host deadline. Only audit issues go to stdout."""
    deadline = time.monotonic() + REFRESH_SECONDS
    issues = []
    optional = [role for role in ci_images.STARRY if delete_expired and role in refs]
    for role in (*NAMES, *optional):
        starry = role in optional
        if starry and (issues or time.monotonic() >= deadline):
            break
        try:
            target = refs.get(role, "")
            active = "" if starry else docker_image(role)
            if (not valid_image_reference(repository(role), target) or "@" not in target
                    or ("@" in active and target != active)):
                raise ValueError("Missing or unexpected digest")
            promote = not starry and "@" not in active
            if promote or starry:
                path, tag = manifest_entry(role, refs)
            if delete_expired:
                # Make room before pulling. Never let a failed sweep suppress verification.
                try:
                    retire(role, target)
                except (OSError, ValueError, subprocess.SubprocessError) as exc:
                    if starry:
                        print(f"WARNING: {role} image cleanup failed ({type(exc).__name__})", file=sys.stderr)
                    else:
                        issues.append(f"{role} image cleanup failed ({type(exc).__name__})")
            identifier = ensure(role, target, promote=promote, pull_deadline=deadline)
            if promote or starry:
                # A plan may start on either host immediately after maintenance.
                with locked(path.parent, create=True, wait=True):
                    write_marker(path, f"{tag} {target}")
            print(f"Docker ready: {role} {target} {identifier}", file=sys.stderr)
        except (OSError, ValueError, subprocess.SubprocessError, IndexError, KeyError) as exc:
            if starry:
                print(f"WARNING: optional {role} warmup failed ({type(exc).__name__})", file=sys.stderr)
                continue
            if isinstance(exc, subprocess.TimeoutExpired) and "pull" in exc.cmd:
                issues.append(f"{role} image pull timed out after {exc.timeout:.0f}s")
            elif isinstance(exc, PullBudgetExhausted):
                issues.append(f"{role} image pull budget exhausted")
            else:
                issues.append(f"{role} image refresh failed ({type(exc).__name__})")
            print(f"Docker refresh failed: {role} {exc}", file=sys.stderr)
    if issues:
        print(", ".join(issues))
    return int(bool(issues))


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("action", choices=["resolve", "probe", "refresh"])
    parser.add_argument("--delete-expired", action="store_true")
    parser.add_argument("--prewarm", action="store_true")
    parser.add_argument("--host", choices=HOSTS)
    args = parser.parse_args()
    plan = Path("docker-refs.json")
    if args.action in ("resolve", "probe"):
        plan.write_text(json.dumps(resolve(force=args.action == "resolve", prewarm=args.prewarm)))
    else:
        refs = json.loads(plan.read_text())
        status = refresh(refs, delete_expired=args.delete_expired)
        if not status and args.host:
            Path(f"starry-ready-{args.host}.json").write_text(json.dumps(local_starry(refs)))
        sys.exit(status)
