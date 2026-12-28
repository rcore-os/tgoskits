"""Inspect one Jenkins agent without acquiring a board or pulling images."""

import argparse
import hashlib
import json
import os
from pathlib import Path
import sys
import tomllib
from urllib.parse import urlsplit
from urllib.request import build_opener, ProxyHandler

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "cache"))
from cache import HEAVY_STOP_PERCENT, asset_paths, cache_root, usage_kib
from cargo_cache import (SCCACHE, compiler_binary, compiler_limit_kib, download_limit_kib,
                         npm_limit_kib, shared_downloads_enabled)
from git_reference import cache_stats, cached_revision, reference
from resources import DISK_WARN_PERCENT, command, disk

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "planning"))
from matrix import BASE, IMAGES, board_selection, catalog


def docker_info():
    daemon, security = json.loads(command("docker", "info", "--format",
                                          "[{{json .ID}},{{json .SecurityOptions}}]"))
    if not daemon:
        raise ValueError("Missing Docker daemon ID")
    return {"docker_daemon": hashlib.sha256(daemon.encode()).hexdigest()[:12],
            "docker_security": security or []}


def kvm_api(image):
    """Check KVM_GET_API_VERSION in the same restricted container as CI."""
    script = """import fcntl
with open('/dev/kvm', 'rb+', buffering=0) as device:
    print(fcntl.ioctl(device, 0xAE00))
"""
    version = int(command("docker", "run", "--rm", "--network=none", "--pull=never",
                          "--device=/dev/kvm", "--user", "0:0", "--cap-drop=ALL",
                          "--security-opt=no-new-privileges", "--entrypoint", "python3", image, "-c", script))
    if version != 12:
        raise ValueError("Unexpected KVM API version")
    return version


def standard_qemu(image):
    """Use the same reviewed checker as Starry's direct-boot tests."""
    checker = Path(__file__).resolve().parents[3] / "tools/containers/check-qemu.sh"
    return command("docker", "run", "--rm", "--network=none", "--pull=never", "--read-only",
                   "--cap-drop=ALL", "--security-opt=no-new-privileges",
                   "--mount", f"type=bind,src={checker},dst=/tmp/check-qemu.sh,readonly",
                   "--entrypoint", "/bin/bash", image, "/tmp/check-qemu.sh", "--require-warm-handoff")


def starry_assets(image, arch):
    """Check the offline inputs without modifying the image or contacting the network."""
    catalog = Path(__file__).resolve().parents[3] / f"tools/containers/starry/{arch}.toml"
    disks = [item["name"] for item in tomllib.loads(catalog.read_text())["images"]]
    script = """
cd "${TGOS_PREBUILT_ASSETS_DIR:?}"
test "$(cat sysroot/etc/apk/arch)" = "$1"
test -s "apk/$1/APKINDEX.tar.gz"
shift
for file in images.toml SHA256SUMS "$@"; do test -s "$file"; done
echo ready
"""
    return command("docker", "run", "--rm", "--network=none", "--pull=never", "--read-only",
                   "--cap-drop=ALL", "--security-opt=no-new-privileges", "--entrypoint", "/bin/sh",
                   image, "-ec", script, "starry-assets", arch, *disks)


def lvz_qemu(image):
    return command("docker", "run", "--rm", "--network=none", "--device=/dev/kvm",
                   "--pull=never", "--cap-drop=ALL", "--security-opt=no-new-privileges",
                   "--entrypoint", "/opt/qemu-lvz/bin/qemu-system-loongarch64",
                   image, "--version").splitlines()[0]


def compiler_version():
    binary = compiler_binary()
    if not binary:
        if os.getenv("TGOSKITS_SCCACHE") == "true":
            raise FileNotFoundError("sccache")
        return None
    return command("docker", "run", "--rm", "--network=none", "--pull=never",
                   "--cap-drop=ALL", "--security-opt=no-new-privileges",
                   "--mount", f"type=bind,src={binary},dst={SCCACHE},readonly",
                   "--entrypoint", SCCACHE, BASE, "--version")


def inventory():
    url = os.environ["OSTOOL_SERVER"].rstrip("/")
    parsed = urlsplit(url)
    if (parsed.scheme not in ("http", "https") or not parsed.hostname
            or parsed.username is not None or parsed.query or parsed.fragment):
        raise ValueError("Invalid OSTool server")
    with build_opener(ProxyHandler({})).open(url + "/api/v1/board-types", timeout=10) as response:
        return sorted({row["board_type"] for row in json.load(response)})


def expected_boards():
    boards = {}
    for check in catalog("main"):
        if not check.get("board"):
            continue
        system = check["phase"]
        boards.setdefault(system, set()).update(board_selection(check)["boards"])
    required = set()
    for system, names in boards.items():
        known = set()
        for path in (Path("tests/system") / system).rglob("board-*.toml"):
            board = path.stem.removeprefix("board-")
            if board in names:
                known.add(board)
                required.add(tomllib.loads(path.read_text())["board_type"])
        if names - known:
            raise ValueError(f"Unknown board configuration for {system}: {sorted(names - known)}")
    return sorted(required)


def main():
    node = os.getenv("NODE_NAME", "local")
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--host", action="store_true", help="include host-wide checks")
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--defer-git", action="store_true", help="save host probes while Git is busy")
    mode.add_argument("--finish-git", action="store_true", help="complete the saved host probes")
    args = parser.parse_args()
    host_check = args.host or args.finish_git or node == "local"
    if args.defer_git and not host_check:
        parser.error("--defer-git requires --host")
    labels = os.getenv("NODE_LABELS", "").split()
    blockers, warnings = [], []
    sha = os.getenv("AUDIT_SHA", "")
    result = dict(node=node, labels=labels, audit_sha=sha, host_check=host_check,
                  blockers=blockers, warnings=warnings)

    def probe(key, fn, *, required=True, hint=""):
        try:
            result[key] = fn()
        except Exception as exc:
            # Exceptions from HTTP clients can contain private addresses.
            message = f"{key}: {type(exc).__name__}"
            (blockers if required else warnings).append(f"{message} ({hint})" if hint else message)
        return result.get(key)

    report_path = Path(f"health-{node}.json")

    def publish():
        data = json.dumps(result, indent=2)
        print(data)
        report_path.write_text(data + "\n")
        return int(bool(blockers))

    def check_git():
        status = probe("git_cache", lambda: cache_stats(reference()))
        if status and status.get("unresolved"):
            warnings.append(f"Git GC blocked: inspect refs/jenkins/active ({status['unresolved']} unresolved)")
        if status and status["state"] == "degraded":
            blockers.append("Git cache awaiting recovery")
        if probe("reference", lambda: cached_revision(reference(), sha)):
            probe("reference_kib", lambda: int(command("du", "-sk", str(reference())).split()[0]))

    if args.finish_git:
        result = json.loads(report_path.read_text())
        if (result.get("node") != node or result.get("audit_sha") != sha
                or not result.get("host_check") or not result.pop("git_pending", False)):
            raise ValueError("Expected pending host probes for this node and revision")
        blockers, warnings = result["blockers"], result["warnings"]
        check_git()
        return publish()

    if host_check and os.getenv("AUDIT_DOCKER_ISSUE"):
        blockers.append(os.environ["AUDIT_DOCKER_ISSUE"])
    probe("docker_info", docker_info)
    result.update(result.pop("docker_info", {}))
    if "name=rootless" not in result.get("docker_security", []):
        blockers.append("Rootless Docker not confirmed")
    images = {"standard": BASE, **IMAGES}
    for key, image in images.items():
        result[key + "_reference"] = image
        cached = probe(key, lambda: command("docker", "image", "inspect", "--format", "{{.Id}}", image),
                       required=key != "nix")
        if cached and key == "standard":
            probe("kvm_api", lambda: kvm_api(cached))
        if cached and host_check and key == "standard":
            probe("standard_qemu", lambda: standard_qemu(cached),
                  hint="verify the standard image with check-qemu.sh --require-warm-handoff")
        if cached and host_check and key == "lvz":
            probe("lvz_qemu", lambda: lvz_qemu(cached))

    if result.get("standard") and result["standard"] == result.get("lvz"):
        blockers.append("Standard and LVZ images resolve to the same ID")
    types = probe("board_types", inventory)
    if types is not None:
        expected = probe("required_types", expected_boards)
        if expected and set(expected) - set(types):
            warnings.append("Missing board types: " + ", ".join(sorted(set(expected) - set(types))))
    if host_check:
        probe("docker_usage", lambda: command("docker", "system", "df"), required=False)
        for key, path in (("workspace", Path.cwd), ("cache", lambda: cache_root("cargo-v1"))):
            usage = probe(key, lambda: disk(path()))
            for metric, value in (usage or {}).items():
                if metric.endswith("_percent") and value >= DISK_WARN_PERCENT:
                    issues = blockers if value >= HEAVY_STOP_PERCENT else warnings
                    issues.append(f"{key} {metric}={value:g}%")
        if args.defer_git:
            result["git_pending"] = True
        else:
            check_git()
        probe("asset_paths", asset_paths)
        result["cargo_shared"] = shared_downloads_enabled()
        result["sccache_enabled"] = bool(probe("sccache_version", compiler_version, required=False))

        def measure(root):
            path = cache_root(root)
            return usage_kib(path) if path.exists() else 0

        for key, root in (("cargo_kib", "cargo-v1"), ("npm_kib", "npm-v1"), ("sccache_kib", "sccache-v1"),
                          ("inputs_kib", "blobs"), ("zephyr_kib", "sources")):
            probe(key, lambda: measure(root))
        # Only the maintenance sweep knows which generations are managed and reclaimable.
        probe("cargo_limit_kib", download_limit_kib)
        probe("npm_limit_kib", npm_limit_kib)
        probe("sccache_limit_kib", compiler_limit_kib)

    Path("docker-daemon").write_text(result.get("docker_daemon", ""))
    # The nightly image must not affect the required image signature.
    Path("nix-image").write_text(result.get("nix", ""))
    inputs = {key: [ref, result.get(key)] for key, ref in images.items() if key != "nix"}
    Path("agent-inputs.json").write_text(json.dumps(inputs, sort_keys=True))
    return publish()


if __name__ == "__main__":
    sys.exit(main())
