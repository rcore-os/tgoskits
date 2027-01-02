"""Resolve Jenkins Check records, replacement chains and outstanding cases."""

import json
import os
import re

from github_api import ChecksPending, check_runs
from planning.layout import WEBHOOK_PROJECT, public_check_name, public_job_url

PHASES = {"static": "Preflight", "workspace": "Workspace", "arceos": "ArceOS",
          "starry": "StarryOS", "axvisor": "AxVisor"}
GROUPS = {"Jenkins / " + label: phase for phase, label in PHASES.items()}
TERMINAL_ERRORS = {"failure", "cancelled", "timed_out"}
RESULTS = TERMINAL_ERRORS | {"pending", "running", "success"}


def check_data(run):
    """Read the versioned machine record, never the visible Markdown."""
    text = (run.get("output") or {}).get("text") or ""
    prefix = "<!-- tgoskits:v1 "
    if not text.startswith(prefix) or not text.endswith(" -->"):
        raise RuntimeError("Missing Jenkins result record")
    try:
        return json.loads(text[len(prefix):-4])
    except ValueError as exc:
        raise RuntimeError("Invalid Jenkins result record") from exc


def current_check(history):
    """Resolve one same-name Check. Only explicit, unbranched replacements count."""
    by_id = {row.get("id"): row for row in history}
    previous = {}
    for row in history:
        # The initial registration may appear before the first progress report.
        if not (row.get("output") or {}).get("text"):
            continue
        value = check_data(row)
        if isinstance(value, dict) and "replaces" in value:
            old = value["replaces"]
            if (type(old) is not int or old not in by_id or by_id[old]["status"] != "completed"
                    or "record" not in value):
                raise RuntimeError("Invalid replay predecessor")
            previous[row["id"]] = old
    heads = by_id.keys() - set(previous.values())
    if len(heads) != 1 or len(previous) != len(history) - 1:
        raise RuntimeError("Duplicate Jenkins check for this request")
    head, = heads
    cursor = head
    while cursor in previous:
        cursor = previous.pop(cursor)
    if previous or len(by_id) != len(history):
        raise RuntimeError("Conflicting replay history")
    return by_id[head]


def controller_name(scope="ci"):
    return "Jenkins / " + ("CI" if scope == "ci" else scope)


def controller_runs(sha, request, slug, scope, records=None):
    name = controller_name(scope)
    if records is None:
        records = check_runs(sha, name=name)
    return [row for row in records
            if slug and row["name"] == name and row["head_sha"] == sha
            and row.get("external_id") == request and (row.get("app") or {}).get("slug") == slug]


def registered_controller(sha, request, scope="ci"):
    """Return the unique controller for this App, commit and attempt, regardless of verdict."""
    matching = controller_runs(sha, request, os.environ["JENKINS_APP_SLUG"], scope)
    if not matching:
        return None
    try:
        return current_check(matching)
    except RuntimeError:
        return None


def registered(sha, request, *, failed_build=False, scope="ci"):
    """Require the Check to agree with the Jenkins build result."""
    check = registered_controller(sha, request, scope)
    if not check:
        return False
    if failed_build:
        return (check["status"] == "completed" and
                check["conclusion"] in TERMINAL_ERRORS)
    return (check["status"] == "in_progress" or
            (check["status"] == "completed" and check["conclusion"] == "success"))


def check_payload(run):
    data = check_data(run)
    if isinstance(data, dict) and "replaces" in data:
        return data["record"]
    return data


def interrupted_replay(run, data):
    # Only the two intermediate messages written by the dispatcher are
    # recoverable. A success or an unrelated mismatch must still be rejected.
    key = run["name"].split(" / ")[-1]
    return data in (
        [[key, "pending", "Waiting for Jenkins build number"]],
        [[key, "running", "Replaying"]],
    ) and state(run) in TERMINAL_ERRORS


def record(run):
    data = check_payload(run)
    if interrupted_replay(run, data):
        return [[data[0][0], state(run), "Replay result unconfirmed"]]
    return data


def attempts_by_name(records, sha, slug, request, through=None):
    """Scope histories to this App, commit, workflow, attempt and Check name."""
    prefix, first = request.rsplit("-", 1)
    attempt_id = re.compile(re.escape(prefix) + "-([1-9][0-9]*)")
    histories = {}
    for check in records:
        if check["head_sha"] != sha or (check.get("app") or {}).get("slug") != slug:
            continue
        match = attempt_id.fullmatch(check.get("external_id") or "")
        if match and int(first) <= int(match[1]) and (through is None or int(match[1]) <= through):
            histories.setdefault(int(match[1]), {}).setdefault(check["name"], []).append(check)
    return {attempt: {name: current_check(history) for name, history in batch.items()}
            for attempt, batch in histories.items()}


def expand_groups(runs, parent, *, historical=False):
    """Retain only results that can participate in retry selection."""
    rows = {}
    invalidated = set()
    owner = runs.get(parent)
    if not owner:
        raise ChecksPending("Waiting for the Jenkins controller Check")
    rows[parent] = owner
    for name, run in runs.items():
        if name == parent:
            continue
        label, _, case = name.partition(" / ")
        phase = GROUPS.get(name) or GROUPS.get("Jenkins / " + label)
        if not phase:
            raise RuntimeError("Unexpected Jenkins group")
        entries = record(run)
        if not isinstance(entries, list) or not entries:
            raise RuntimeError("Missing Jenkins group results")
        single = name not in GROUPS
        if single and (len(entries) != 1 or not case):
            raise RuntimeError("Invalid Jenkins case record")
        prefix = f"Jenkins / {phase} / "
        group_keys = []
        for entry in entries:
            if (not isinstance(entry, list) or len(entry) != 3 or not all(isinstance(v, str) for v in entry)
                    or not re.fullmatch("[a-z0-9][a-z0-9-]*", entry[0]) or entry[1] not in RESULTS
                    or not re.fullmatch(r"[a-zA-Z0-9_./,:() ·-]{1,400}", entry[2])):
                raise RuntimeError("Invalid Jenkins group result")
            check_id, result, note = entry
            if single and (check_id != case or (run["status"] == "completed" and state(run) != result)):
                raise RuntimeError("Inconsistent Jenkins case result")
            key = prefix + check_id
            group_keys.append(key)
            if key in rows:
                raise RuntimeError("Duplicate Jenkins group result")
            if state(run) == "success" and result != "success":
                raise RuntimeError("Inconsistent Jenkins group result")
            # An unfinished group cannot contribute passes to another attempt.
            if (result == "success" and run["status"] != "completed"
                    and (historical or state(owner) in TERMINAL_ERRORS)):
                result = "cancelled"
            rows[key] = {"result": result}
        # A group-level failure with no failing row cannot be repaired by
        # retrying a sibling. Invalidate older passes from this phase too.
        if state(run) in TERMINAL_ERRORS and all(rows[key]["result"] == "success" for key in group_keys):
            invalidated.add(prefix)
            for key in group_keys:
                rows[key]["result"] = "cancelled"
        if state(owner) == "success" and state(run) != "success":
            # The final parent PATCH can become visible before the group PATCH.
            if run["status"] != "completed":
                raise ChecksPending("Waiting for the final Jenkins group update")
            if historical:
                raise RuntimeError("Unsuccessful Jenkins group")
            rows[parent] = dict(owner, group_conflict=True)
    if owner.get("status") == "completed" and state(owner) in TERMINAL_ERRORS:
        for phase in record(owner).get("failed_phases", []):
            if phase not in PHASES:
                raise ValueError("Invalid failed phase")
            prefix = f"Jenkins / {phase} / "
            affected = [row for name, row in rows.items() if name.startswith(prefix)]
            if not any(state(row) in TERMINAL_ERRORS for row in affected):
                invalidated.add(prefix)
                for row in affected:
                    row["result"] = "cancelled"
    return rows, tuple(invalidated)


DISPATCH = "Jenkins / Dispatch"
WEBHOOK_URL = public_job_url(WEBHOOK_PROJECT)


def dispatch_notice(sha, request, slug, records=None):
    if records is None:
        records = check_runs(sha, name=DISPATCH)
    return next((row for row in records if row["head_sha"] == sha and (row.get("app") or {}).get("slug") == slug
                 and row["name"] == DISPATCH and row.get("external_id") == "dispatch:" + request
                 and row.get("conclusion") in ("neutral", "failure")), None)


def dispatch_failure(sha, request, slug, records=None):
    """Return only a verified dispatcher's public console link or a generic diagnosis."""
    if not (notice := dispatch_notice(sha, request, slug, records)):
        return ""
    url = notice.get("details_url") or ""
    if re.fullmatch(re.escape(WEBHOOK_URL) + r"[1-9][0-9]*/console", url):
        return "Jenkins dispatch failed. Console Output: " + url
    return "Jenkins dispatch failed. Check the webhook job and queue before retrying."


def snapshot(sha, request, slug, parent, *, through, records=None):
    # Re-run all jobs starts a new chain. Ignore all attempts before its Trigger.
    records = list(check_runs(sha) if records is None else records)
    attempts = attempts_by_name(records, sha, slug, request, through)
    current = f"{request.rsplit('-', 1)[0]}-{through}"
    if parent not in attempts.get(through, {}) and (failure := dispatch_failure(sha, current, slug, records)):
        raise RuntimeError(failure)
    merged = {}
    preflight_ok = False
    latest = max(attempts, default=None)
    for number in sorted(attempts):
        rows, invalidated = expand_groups(attempts[number], parent, historical=number != latest)
        owner = rows[parent]
        data = record(owner)
        rows[parent] = owner = dict(owner, **controller_record(owner, data))
        # Publishing a plan supersedes its previous passes even if the child
        # never registered a Check. Unselected siblings retain their results.
        replaced = {f"Jenkins / {phase} / {key}" for phase, key, _ in data.get("plan") or []}
        # Only the controller that ran the latest static checks can confirm
        # Preflight. Downstream-only retries retain that decision.
        preflight = [check for name, check in attempts[number].items()
                     if name == "Jenkins / Preflight" or name.startswith("Preflight / ")]
        if preflight or any(key.startswith("Jenkins / static / ") for key in replaced):
            preflight_ok = bool(preflight) and all(state(check) == "success" for check in preflight) and (
                state(owner) == "success" or owner["preflight"])
        # A new parent invalidates earlier failures and unfinished rows. Only
        # proven successes survive until a more recent result replaces them.
        merged = {name: row for name, row in merged.items()
                  if state(row) == "success" and name not in replaced and not name.startswith(invalidated)}
        merged.update(rows)
    return merged, preflight_ok


def pending_ids(expected, checks):
    return {name.split(" / ")[-1] for name in expected if state(checks.get(name)) != "success"}


def controller_record(parent, data):
    if (not isinstance(data, dict) or type(data.get("preflight")) is not bool
            or type(data.get("heartbeat")) is not int or data["heartbeat"] <= 0):
        raise RuntimeError("Invalid Jenkins controller record")
    result = {"preflight": data["preflight"], "heartbeat": data["heartbeat"]}
    if data.get("replay") and parent.get("status") == "in_progress":
        # The dispatcher waits without an executor for at most 165 minutes.
        result["replaying"] = True
    return result


def state(check):
    if check and "result" in check:
        return check["result"]
    if not check or check["status"] == "queued":
        return "pending"
    if check["status"] != "completed":
        return "running"
    if check["conclusion"] in ("success", "cancelled", "timed_out"):
        return check["conclusion"]
    return "failure"


def public_plan(rows, *, require_title=False):
    """Normalize Jenkins artifacts and Check records into the same public selection."""
    plan = {}
    for phase, check, title in rows:
        if require_title and (not isinstance(title, str) or not title.strip()):
            raise ValueError("missing check name")
        plan.setdefault(phase, []).append({"id": check, "name": public_check_name(title, check)})
    return plan


def selected_groups(plan):
    if not plan or not isinstance(plan, dict) or not plan.keys() <= PHASES.keys():
        raise ValueError("Invalid Jenkins plan")
    groups = {}
    for phase, label in PHASES.items():
        if phase in plan:
            ids = [entry["id"] for entry in plan[phase]]
            if not ids or len(set(ids)) != len(ids) or any(not re.fullmatch("[a-z0-9][a-z0-9-]*", i) for i in ids):
                raise ValueError("Invalid Jenkins checks")
            groups[label] = {f"Jenkins / {phase} / {key}" for key in ids}
    return groups


def preflight_decision(status, checks, static, confirmed, preflight):
    # A downstream failure does not revoke an already confirmed Preflight.
    if not static or any(state(checks.get(name)) != "success" for name in static):
        return None
    if not confirmed and status not in ("running", "pending"):
        return "Preflight job not confirmed. Re-run all jobs."
    if preflight and status not in ("pending", "cancelled", "timed_out") and confirmed:
        return "Passed"
    # The caller retries an older interruption but stops on the current one.
    return None


def retry_decision(checks, parent, current, groups, confirmed, *, preflight=False):
    """Derive the retry scope and Preflight gate from a single validated plan."""
    expected = expected_checks(parent, groups)
    static = groups.get("Preflight")
    if checks.keys() - expected:
        return "Unexpected check", set()
    owner = checks[parent]
    if owner.get("group_conflict"):
        return "Unsuccessful Jenkins group", set()
    if preflight and not static:
        return "Passed", set()
    status = state(owner)
    decision = preflight_decision(status, checks, static, confirmed, preflight)
    if decision or status not in TERMINAL_ERRORS or owner["external_id"] == current:
        return decision, set()
    return None, pending_ids(expected - {parent}, checks)


def expected_checks(parent, groups):
    return {parent, *(name for names in groups.values() for name in names)}


def hook_plan(sha, request, slug, scope, *, watch_dispatch=False, records=None):
    hits = controller_runs(sha, request, slug, scope, records)
    if not hits:
        if watch_dispatch and (failure := dispatch_failure(sha, request, slug, records)):
            raise RuntimeError(failure)
        return None
    return published_plan(current_check(hits))


def published_plan(owner):
    data = record(owner)
    if not data.get("plan"):
        if owner["status"] == "completed":
            raise RuntimeError("Jenkins ended before publishing the plan")
        return None
    if not isinstance(data.get("build"), str) or not re.fullmatch("[1-9][0-9]*", data["build"]):
        raise ValueError("Invalid controller build")
    plan = public_plan(data["plan"])
    selected_groups(plan)
    return data["build"], plan


def repository_attempt(sha, request):
    """Checks survive Jenkins build rotation. Only a new PR event can revive a cancelled head."""
    name = controller_name()
    attempts = attempts_by_name(check_runs(sha, name=name), sha, os.environ["JENKINS_APP_SLUG"], request)
    if not attempts:
        return request
    latest = max(attempts)
    owner = attempts[latest][name]
    # GitHub sends both instants as UTC strings at second precision.
    updated = os.getenv("HOOK_UPDATED", "")
    completed = owner.get("completed_at")
    if (os.getenv("HOOK_ACTION") in ("reopened", "edited") and state(owner) == "cancelled"
            and completed and updated > completed):
        return request.rsplit("-", 1)[0] + f"-{latest + 1}"
    return None


def repository_chain(attempts):
    """A full rerun starts a new plan. Partial retries point back to its Jenkins build."""
    parent = controller_name()
    owners = [batch.get(parent) for batch in attempts.values()]
    if not owners or any(not run or not (run.get("output") or {}).get("text") for run in owners):
        raise ChecksPending("Waiting for the Jenkins controller record")
    latest = attempts[max(attempts)][parent]
    data = record(latest)
    root = data.get("retry_of") or data.get("build")
    originals = [owner for owner in owners if record(owner).get("build") == root]
    if not originals:
        raise ChecksPending("Waiting for the original Jenkins controller")
    original, = originals
    if not root or data.get("repository") is not True or record(original).get("repository") is not True:
        raise ValueError("Expected a repository controller")
    return original, latest
