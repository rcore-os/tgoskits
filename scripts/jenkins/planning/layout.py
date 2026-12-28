"""Shared Jenkins job inventory, agent capacity and execution profiles."""

import os
import re

PRIVATE = re.compile(
    r"password|passwd|secret|token|credential|authorization|cookie|private|api.?key|bearer|"
    r"qcls|tgci|(?:\d+\.){3}\d+|[a-f0-9]{48,}|##\[", re.I)


def public_check_name(title, check):
    if (isinstance(title, str) and re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9 .·_()+,-]{0,119}", title)
            and not PRIVATE.search(title)):
        return title
    return check


IMAGE_REPOS = {
    "standard": "ghcr.io/rcore-os/tgoskits-container",
    "lvz": "ghcr.io/rcore-os/tgoskits-container-axvisor-lvz",
}
NIX = "docker.io/nixos/nix:2.33.1"
NIX_CHECK = "nixos-qemu-x86-64"
TEST_SCOPES = ("ci", "cargo", "qemu-standard", "qemu", "sg2002", "visionfive2")
PROJECTS = {
    "static": "TGOSKits/Common/tgoskits-preflight",
    "workspace": "TGOSKits/Common/tgoskits-workspace",
    "arceos": "TGOSKits/ArceOS/tgoskits-arceos",
    "starry": "TGOSKits/StarryOS/tgoskits-starryos",
    "axvisor": "TGOSKits/AxVisor/tgoskits-axvisor",
}
CONTROLLER = "TGOSKits/Common/tgoskits-ci"
BENCHMARKS = "TGOSKits/Performance/tgoskits-benchmarks"
WEBHOOK_PROJECT = "TGOSKits/System/tgoskits-webhook"
TEST_JOBS = (*PROJECTS.values(), "TGOSKits/StarryOS/tgoskits-starry-apps",
             "TGOSKits/AxVisor/tgoskits-axvisor-nightly", BENCHMARKS, CONTROLLER)
MAINTENANCE = "TGOSKits/System/tgoskits-maintenance"
HOSTS = {host: [f"{host}-{slot:02}" for slot in range(1, 5)] for host in ("qcls1", "qcls2")}
EXECUTORS_PER_AGENT = 4
AGENTS = [agent for pool in HOSTS.values() for agent in pool]
AGENT_POOL = "linux && (" + " || ".join(AGENTS) + ")"


def job_path(project):
    """Return a Jenkins job path relative to the controller, including its final slash."""
    return "/job/" + project.replace("/", "/job/") + "/"


def public_job_url(project):
    return "https://jenkins.rcoreos.com" + job_path(project)


def docker_image(role):
    repository = IMAGE_REPOS[role]
    variable = f"TGOSKITS_{role.upper()}_DIGEST"
    digest = os.getenv(variable, "")
    if not digest:
        return repository + ":latest"
    if not re.fullmatch(r"sha256:[0-9a-f]{64}", digest):
        raise ValueError(f"Invalid {variable}: expected sha256:<64 lowercase hex digits>")
    return f"{repository}@{digest}"


def valid_image_reference(repository, ref):
    return isinstance(ref, str) and re.fullmatch(
        re.escape(repository) + r"(:latest|@sha256:[0-9a-f]{64})", ref
    ) is not None


if __name__ == "__main__":
    for host, pool in HOSTS.items():
        print(host, *pool)
