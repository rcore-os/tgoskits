"""Isolate PR planning and supply Cargo for incremental analysis when needed."""

import json
import os
from pathlib import Path
import shutil
import sys

from layout import docker_image
from matrix import topic_push


def needs_container():
    event = os.getenv("CI_EVENT")
    # PRs always stay isolated. Full push plans only need Git for the comparison base.
    if event == "pull_request":
        return True
    return (topic_push(event) and os.getenv("TG_HYBRID_PLAN") != "full"
            and bool(os.getenv("SINCE_REF")) and not shutil.which("cargo"))


mode = os.environ["PLAN_MODE"]
tools = Path(__file__).resolve().parents[1]
args = [str(tools / "planning/matrix.py"), mode, "--output", "target/jenkins/plan"]
if os.getenv("CONTROL_DIR"):
    args.append("--require-digests")
if os.getenv("TG_RETRY_PLAN") or os.getenv("PARENT_BUILD"):
    # Children and retries read the same immutable archive, outside the workspace.
    archive = str(Path(os.environ["CONTROL_DIR"]) / "target/jenkins/report/matrix.json")
    if os.getenv("TG_RETRY_PLAN"):
        args.extend(["--retry", archive, "--report", "target/jenkins/report"])
    else:
        args.extend(["--reuse", archive])
else:
    if os.getenv("CONTROL_DIR"):
        sys.path.insert(0, str(tools / "runtime"))
        from docker_images import prewarmed_starry, resolve
        refs = resolve()
        if mode == "main":
            os.environ["TG_STARRY_IMAGES"] = json.dumps(prewarmed_starry(refs))
        for role, image in refs.items():
            os.environ[f"TGOSKITS_{role.upper()}_DIGEST"] = image.split("@")[1]
    if mode == "main" and os.getenv("TG_HYBRID_PLAN"):
        args.extend(["--hybrid", os.environ["TG_HYBRID_PLAN"]])
    args.extend(["--report", "target/jenkins/report"])
    if mode == "main" and needs_container():
        os.environ.pop("OSTOOL_SERVER", None)
        os.environ.pop("OUT", None)
        if os.getenv("CONTROL_DIR") and not os.getenv("TGOSKITS_STANDARD_DIGEST"):
            raise SystemExit("Cannot resolve standard Docker image for incremental planning")
        if os.getenv("TGOSKITS_STANDARD_DIGEST") or not os.getenv("MATRIX_IMAGE"):
            os.environ["MATRIX_IMAGE"] = docker_image("standard")
        args.insert(0, str(tools / "runtime/docker_run.py"))
os.execv(sys.executable, [sys.executable, *args])
