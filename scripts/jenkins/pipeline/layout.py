"""Jenkins project names shared by deployment, reporting and workspace recovery."""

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
AGENTS = [f"qcls{host}-{slot:02}" for host in (1, 2) for slot in range(1, 5)]
