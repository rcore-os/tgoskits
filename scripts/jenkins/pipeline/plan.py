"""Run incremental planning in the cached CI image when the agent lacks Cargo."""

import os
from pathlib import Path
import shutil
import sys

from matrix import BASE

mode = os.environ["PLAN_MODE"]
tools = Path(__file__).resolve().parents[1]
args = [str(tools / "pipeline/matrix.py"), mode, "--output", "target/jenkins/plan"]
if os.getenv("PARENT_BUILD"):
    args.extend(["--reuse", "target/jenkins/report/matrix.json"])
else:
    args.extend(["--report", "target/jenkins/report"])
if (not os.getenv("PARENT_BUILD") and mode == "main" and
        (os.getenv("CI_EVENT") == "pull_request" or os.getenv("SINCE_REF") and not shutil.which("cargo"))):
    os.environ.pop("OSTOOL_SERVER", None)
    os.environ.pop("OUT", None)
    if os.getenv("TGOSKITS_STANDARD_DIGEST") or not os.getenv("MATRIX_IMAGE"):
        os.environ["MATRIX_IMAGE"] = BASE
    args.insert(0, str(tools / "runtime/docker_run.py"))
os.execv(sys.executable, [sys.executable, *args])
