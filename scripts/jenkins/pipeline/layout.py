"""Jenkins project names shared by deployment, reporting and workspace recovery."""

import re

IMAGE_REPOS = {
    "standard": "ghcr.io/rcore-os/tgoskits-container",
    "lvz": "ghcr.io/rcore-os/tgoskits-container-axvisor-lvz",
}
PROJECTS = {
    "static": "TGOSKits/Common/tgoskits-preflight",
    "workspace": "TGOSKits/Common/tgoskits-workspace",
    "arceos": "TGOSKits/ArceOS/tgoskits-arceos",
    "starry": "TGOSKits/StarryOS/tgoskits-starryos",
    "axvisor": "TGOSKits/AxVisor/tgoskits-axvisor",
}
TEST_JOBS = (*PROJECTS.values(), "TGOSKits/StarryOS/tgoskits-starry-apps",
             "TGOSKits/AxVisor/tgoskits-axvisor-nightly", "TGOSKits/Performance/tgoskits-benchmarks",
             "TGOSKits/Common/tgoskits-ci")
MAINTENANCE = "TGOSKits/System/tgoskits-maintenance"
HOSTS = {host: [f"{host}-{slot:02}" for slot in range(1, 5)] for host in ("qcls1", "qcls2")}
AGENTS = [agent for pool in HOSTS.values() for agent in pool]
AGENT_POOL = "linux && (" + " || ".join(AGENTS) + ")"


def valid_image_reference(repository, ref):
    return isinstance(ref, str) and re.fullmatch(
        re.escape(repository) + r"(:latest|@sha256:[0-9a-f]{64})", ref
    ) is not None


if __name__ == "__main__":
    for host, pool in HOSTS.items():
        print(host, *pool)
