"""Read the trusted controller archive before a child checks out any source."""

import json
import os
from pathlib import Path
import re


def identity():
    return {key: os.getenv(key, "") for key in
            ("PLAN_BUILD", "PLAN_SHA", "PLAN_REQUEST", "TEST_SCOPE", "CI_EVENT", "SINCE_REF")}


def selected_rows(rows, phase, exact):
    return [row for row in rows if (not phase or row["phase"] == phase)
            and (not exact or row["id"] == exact)]


def replay_context(bundle):
    archived = bundle["identity"]
    sha = archived["PLAN_SHA"]
    if archived["PLAN_BUILD"] != os.environ["PARENT_BUILD"] or not re.fullmatch("[0-9a-f]{40}", sha):
        raise ValueError("Invalid archived build or revision")
    phase, exact = os.environ["PLAN_PHASE"], os.getenv("CHECK_ID", "")
    rows = selected_rows(bundle["rows"], phase, exact)
    if not phase or not rows or (exact and len(rows) != 1):
        raise ValueError("No matching archived phase or ambiguous check")
    if archived["CI_EVENT"] not in ("pull_request", "push", "workflow_dispatch", "schedule"):
        raise ValueError("Unknown archived CI event")
    if not archived["PLAN_REQUEST"]:
        raise ValueError("Missing archived request ID")
    context = [sha]
    for key in ("CI_EVENT", "TEST_SCOPE", "SINCE_REF", "PLAN_REQUEST"):
        value = archived[key]
        if not isinstance(value, str) or len(value.splitlines()) > 1 or value != value.strip():
            raise ValueError(f"Invalid archived {key}")
        context.append(f"{key}={value}")
    return context


if __name__ == "__main__":
    try:
        plan = json.loads(Path("target/jenkins/report/matrix.json").read_text())
        print(*replay_context(plan), sep="\n")
    except (KeyError, TypeError, ValueError) as exc:
        raise SystemExit(f"Invalid parent plan: {exc}") from exc
