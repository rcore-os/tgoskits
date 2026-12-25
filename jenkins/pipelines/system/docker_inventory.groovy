// Standalone Jenkins Pipeline. Only read Docker metadata in each agent's context.
def inspectAgent(String name) {
    return {
        timeout(time: 3, unit: 'MINUTES') {
            node(name) {
                stage(name) {
                    sh '''#!/usr/bin/env python3
import hashlib
import json
import os
import subprocess
import sys

node = os.environ["NODE_NAME"]
target = os.getenv("BOARD_CONTAINER") or node
image = "ghcr.io/rcore-os/tgoskits-container:latest"


def docker(*args):
    return subprocess.run(["docker", *args], check=True, capture_output=True,
                          text=True, timeout=15).stdout.strip()


try:
    server = docker("info", "--format", "{{.ID}}")
    security = json.loads(docker("info", "--format", "{{json .SecurityOptions}}"))
    tags = docker("image", "ls", "--format", "{{.Repository}}:{{.Tag}}").splitlines()
    rows = docker("container", "ls", "--all", "--no-trunc",
                  "--format", "{{.Names}} {{.State}} {{.Image}} {{.ID}}").splitlines()
    containers = []
    for row in rows:
        name, state, ref, cid = row.split()
        if name != target and "tgoskits-container" not in ref:
            continue
        item = dict(name=name, state=state, image=ref, id=cid[:12])
        if state == "running":
            try:
                auto = docker("container", "inspect", "--format", "{{.HostConfig.AutoRemove}}", cid)
                item["auto_remove"] = json.loads(auto)
            except subprocess.CalledProcessError:
                item["auto_remove"] = None
        containers.append(item)
    match = next((c["state"] for c in containers if c["name"] == target), "absent")
    result = dict(node=node, target=target, match=match, cached=image in tags,
                  daemon=hashlib.sha256(server.encode()).hexdigest()[:12] if server else None,
                  rootless="name=rootless" in (security or []), containers=containers)
    print("DOCKER_INVENTORY " + json.dumps(result, separators=(",", ":")))
except (OSError, ValueError, subprocess.SubprocessError) as exc:
    sys.exit("DOCKER_CHECK_FAILED " + node + " " + type(exc).__name__)
'''
                }
            }
        }
    }
}

def checks = [:]
for (String name : ['qcls1-01', 'qcls1-02', 'qcls1-03', 'qcls1-04',
                    'qcls2-01', 'qcls2-02', 'qcls2-03', 'qcls2-04']) {
    checks[name] = inspectAgent(name)
}
parallel checks
