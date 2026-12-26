"""Inspect one Jenkins agent without acquiring a board or pulling images."""

import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import shlex
import subprocess
import sys
import tomllib
from urllib.parse import urlsplit
from urllib.request import build_opener, ProxyHandler

from cargo_cache import SCCACHE, cache_root, compiler_binary, download_limit_kib, shared_downloads_enabled, usage_kib
from git_reference import cache_stats, cached_revision, reference

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "pipeline"))
from matrix import BASE, LVZ, catalog


def command(*args):
    return subprocess.check_output(args, text=True, stderr=subprocess.DEVNULL, timeout=30).strip()


def docker_info():
    daemon, security = json.loads(command("docker", "info", "--format",
                                          "[{{json .ID}},{{json .SecurityOptions}}]"))
    if not daemon:
        raise ValueError("Missing Docker daemon ID")
    return {"docker_daemon": hashlib.sha256(daemon.encode()).hexdigest()[:12],
            "docker_security": security or []}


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
    required = set()
    for check in catalog("main"):
        if not check.get("board"):
            continue
        args = shlex.split(check["command"])
        for board in args[args.index("--board") + 1].split(","):
            paths = [p for p in Path("test-suit").rglob("board-*.toml")
                     if p.name == f"board-{board}.toml"]
            if not paths:
                raise ValueError(f"Unknown board {board}")
            for path in paths:
                required.add(tomllib.loads(path.read_text())["board_type"])
    return sorted(required)


def disk(path):
    while not path.exists():
        path = path.parent
    stat = os.statvfs(path)
    result = {"free_bytes": stat.f_bavail * stat.f_frsize,
              "used_percent": round(100 * (1 - stat.f_bavail / stat.f_blocks), 1)}
    if stat.f_files:
        result["inode_percent"] = round(100 * (1 - stat.f_favail / stat.f_files), 1)
    if command("stat", "-f", "-c", "%T", str(path)) == "btrfs":
        usage = command("btrfs", "filesystem", "usage", "-b", str(path))
        metadata = re.findall(r"Metadata,.*?Size:\s*(\d+), Used:\s*(\d+)", usage)
        result["metadata_percent"] = max(round(100 * int(u) / int(n), 1) for n, u in metadata)
    return result


def main():
    node = os.getenv("NODE_NAME", "local")
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--host", action="store_true", help="include host-wide checks")
    host_check = parser.parse_args().host or node == "local"
    labels = os.getenv("NODE_LABELS", "").split()
    warnings = []
    sha = os.getenv("AUDIT_SHA", "")
    result = dict(node=node, labels=labels, audit_sha=sha, host_check=host_check, warnings=warnings)

    def probe(key, fn):
        try:
            result[key] = fn()
        except Exception as exc:
            # Exceptions from HTTP clients can contain private addresses.
            warnings.append(f"{key}: {type(exc).__name__}")
        return result.get(key)

    probe("docker_info", docker_info)
    result.update(result.pop("docker_info", {}))
    if "name=rootless" not in result.get("docker_security", []):
        warnings.append("Rootless Docker not confirmed")
    for key, image in (("standard", BASE), ("lvz", LVZ)):
        result[key + "_reference"] = image
        if probe(key, lambda: command("docker", "image", "inspect", "--format", "{{.Id}}", image)):
            if host_check:
                probe(key + "_qemu", lambda: command("docker", "run", "--rm", "--network=none", "--device=/dev/kvm",
                      "--pull=never", "--entrypoint", "qemu-system-loongarch64", image, "--version").splitlines()[0])

    types = probe("board_types", inventory)
    if types is not None:
        expected = probe("required_types", expected_boards)
        if expected and set(expected) - set(types):
            warnings.append("Missing board types: " + ", ".join(sorted(set(expected) - set(types))))
    if host_check:
        for key, path in (("workspace", Path.cwd()), ("cache", cache_root())):
            usage = probe(key, lambda: disk(path))
            for metric, value in (usage or {}).items():
                if metric.endswith("_percent") and value >= 80:
                    warnings.append(f"{key} {metric}={value}%")
        status = probe("git_cache", lambda: cache_stats(reference()))
        if status and status["state"] == "degraded":
            warnings.append("Git cache awaiting recovery")
        if probe("reference", lambda: cached_revision(reference(), sha)):
            probe("reference_kib", lambda: int(command("du", "-sk", str(reference())).split()[0]))
        result["cargo_shared"] = shared_downloads_enabled()
        result["sccache_enabled"] = bool(probe("sccache_version", compiler_version))
        for key, root in (("cargo_kib", "cargo-v1"), ("sccache_kib", "sccache-v1"),
                          ("inputs_kib", "inputs-v1"), ("zephyr_kib", "zephyr-v1")):
            probe(key, lambda: usage_kib(cache_root(root)) if cache_root(root).exists() else 0)
        limit = probe("cargo_limit_kib", download_limit_kib)
        if limit and result.get("cargo_kib", 0) > limit:
            warnings.append("Cargo cache above budget. Check active leases and unmanaged entries.")

    data = json.dumps(result, indent=2)
    print(data)
    Path(f"health-{node}.json").write_text(data + "\n")
    Path("docker-daemon").write_text(result.get("docker_daemon", ""))
    inputs = {key: result.get(key) for key in ("standard", "lvz")}
    Path("agent-inputs.json").write_text(json.dumps(inputs, sort_keys=True))
    return int(bool(warnings))


if __name__ == "__main__":
    sys.exit(main())
