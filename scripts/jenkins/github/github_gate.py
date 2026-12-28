"""Verify the complete Checks plan and retry unsuccessful rows through the Jenkins API."""

from pathlib import Path
import http.client
import json
import os
import re
import sys
import time

import repository
from github_bridge import (HANDOFF_SECONDS, RETRY_POLLS, cli, expected_plan, plan_mismatch,
                           retry_failed, run, write_plan)
from check_state import (TERMINAL_ERRORS, attempts_by_name, controller_name, controller_record,
                         dispatch_failure, expected_checks, hook_plan, published_plan, record,
                         repository_chain, retry_decision, selected_groups, snapshot, state)
from github_api import (RETRY_INTERVAL, TRIGGER, ChecksPending, check_runs, github_get,
                        trigger_origin, workflow_request)
from jenkins_client import RetryBusy

REPO = "https://github.com/rcore-os/tgoskits"


def selected_scope():
    selection = os.environ["TEST_SELECTION"]
    return "ci" if selection in ("full", "incremental") else selection


def trigger():
    sha = os.environ["TEST_SHA"]
    run_id, attempt = int(os.environ["GITHUB_RUN_ID"]), int(os.environ["GITHUB_RUN_ATTEMPT"])
    origin = trigger_origin(dict(id=run_id, run_attempt=attempt, head_sha=sha), TRIGGER, github_get)
    if not origin:
        if os.getenv("USE_WEBHOOK") == "true":
            return await_plan()
        return run(handoff=True)

    request = f"gh-{run_id}-{origin}"
    scope = selected_scope()
    handoff = hook_plan(sha, request, os.environ["JENKINS_APP_SLUG"], scope)
    if not handoff:
        raise RuntimeError("Original plan unavailable. Re-run all jobs.")
    build, plan = handoff
    mismatch = plan_mismatch(expected_plan(), plan)
    if mismatch:
        raise ValueError(mismatch)
    os.environ.update(REQUEST_ID=request, ORIGINAL_BUILD=build, SELECTED=json.dumps(plan), TEST_SELECTION=scope)
    result = main()
    if result == 0:
        write_plan(build, request, plan)
    return result


def await_plan():
    expected = expected_plan()
    request = "gh-" + workflow_request(os.environ["GITHUB_RUN_ID"], os.environ["GITHUB_RUN_ATTEMPT"])
    sha, slug = os.environ["TEST_SHA"], os.environ["JENKINS_APP_SLUG"]
    scope = selected_scope()
    if not slug or not re.fullmatch("[0-9a-f]{40}", sha):
        raise ValueError("Missing app or revision")
    deadline = time.monotonic() + HANDOFF_SECONDS
    while time.monotonic() < deadline:
        try:
            handoff = hook_plan(sha, request, slug, scope, watch_dispatch=True)
        except (ChecksPending, OSError, http.client.HTTPException):
            print("Retrying Checks API", flush=True)
        else:
            if handoff:
                build, plan = handoff
                mismatch = plan_mismatch(expected, plan)
                if mismatch:
                    raise ValueError(mismatch)
                write_plan(build, request, plan)
                link = f"{REPO}/commit/{sha}/checks"
                with open(os.environ["GITHUB_STEP_SUMMARY"], "a", encoding="utf-8") as out:
                    print(f"Jenkins #{build} accepted the plan. [View Checks]({link})", file=out)
                return 0
        time.sleep(10)
    raise RuntimeError("No matching Jenkins plan. Check webhook delivery and dispatcher.")


def repository_preflight():
    """Read-only guard for GitHub's remaining native jobs. Never submit or stop a build."""
    sha, slug = os.environ["TEST_SHA"], os.environ["JENKINS_APP_SLUG"]
    expected = expected_plan()
    if not slug or not repository.revision(sha) or not expected:
        raise ValueError("Missing delegated checks, app or revision")
    candidates = None
    parent = controller_name()
    start = time.monotonic()
    wait_static = os.environ["WAIT_FOR_PREFLIGHT"] == "true"
    deadline = start + HANDOFF_SECONDS
    mainline = (os.environ["GITHUB_EVENT_NAME"] == "push"
                and os.environ["GITHUB_REF"].removeprefix("refs/heads/") in repository.MAINLINE)
    preflight_deadline = None
    incomplete = 0
    while time.monotonic() < deadline:
        try:
            records = list(check_runs(sha))
            if candidates is None:
                registered = {row.get("external_id") for row in records if row["name"] == parent
                              and row["head_sha"] == sha and (row.get("app") or {}).get("slug") == slug}
                candidates = repository.verifier_requests(sha, registered=registered)
            failure = ""
            for request in candidates:
                attempts = attempts_by_name(records, sha, slug, request)
                if attempts:
                    break
                failure = failure or dispatch_failure(sha, request, slug, records)
            if not attempts and failure:
                raise RuntimeError(failure)
            if attempts:
                original, latest = repository_chain(attempts)
                published = published_plan(original)
                if not published:
                    # Only an active mainline build can be waiting for new images.
                    heartbeat = controller_record(original, record(original))["heartbeat"]
                    if time.time() - heartbeat > 600:
                        raise RuntimeError("Jenkins stopped updating the plan")
                    if mainline:
                        deadline = start + HANDOFF_SECONDS + 60 * 60
                else:
                    build, plan = published
                    if mismatch := plan_mismatch(expected, plan):
                        raise ValueError(mismatch)
                    groups = selected_groups(plan)
                    static = groups.get("Preflight")
                    if not wait_static or not static:
                        print(f"Verified Jenkins plan #{build}")
                        return 0
                    if preflight_deadline is None:
                        preflight_deadline = time.monotonic() + 85 * 60
                    deadline = preflight_deadline
                    checks, confirmed = snapshot(sha, original["external_id"], slug, parent,
                                                 through=max(attempts), records=records)
                    status = state(latest)
                    decision, _ = retry_decision(checks, parent, latest["external_id"], groups,
                                                 confirmed, preflight=True)
                    if decision == "Passed":
                        print(f"Verified Jenkins plan #{build} and Preflight")
                        return 0
                    if decision or status in TERMINAL_ERRORS or any(state(checks.get(key)) in TERMINAL_ERRORS for key in static):
                        raise RuntimeError(decision or "Jenkins Preflight failed. Retry in commit Checks.")
                    if status == "success":
                        raise ChecksPending("Waiting for indexed Preflight results")
                    limit = 175 * 60 if checks[parent].get("replaying") else 600
                    if time.time() - checks[parent]["heartbeat"] > limit:
                        raise RuntimeError("Jenkins stopped updating Preflight")
        except ChecksPending as exc:
            incomplete += 1
            if incomplete >= 5:
                raise RuntimeError("Incomplete Jenkins Preflight records") from exc
        except (OSError, http.client.HTTPException):
            print("Retrying Checks API", flush=True)
        else:
            incomplete = 0
        time.sleep(15)
    raise RuntimeError("No matching Jenkins plan or Preflight. Check the repository webhook and commit Checks.")


def verify_retry(bundle, records, slug, current, selected):
    """Prove every omitted row passed before Jenkins accepts a reduced plan."""
    origin = bundle["identity"]
    scope = origin["TEST_SCOPE"]
    parent = controller_name(scope)
    plan = {}
    for row in bundle["rows"]:
        plan.setdefault(row["phase"], []).append(row)
    groups = selected_groups(plan)
    checks, confirmed = snapshot(origin["PLAN_SHA"], origin["PLAN_REQUEST"], slug, parent,
                                 through=int(current.split("-")[-1]) - 1, records=records)
    if parent not in checks or state(checks[parent]) not in TERMINAL_ERRORS:
        raise ValueError("Missing failed Jenkins controller for retry")
    reason, pending = retry_decision(checks, parent, current, groups, confirmed)
    if reason or not pending or pending != selected:
        raise ValueError(reason or "Retry does not cover the outstanding plan")


def publish_link(parent, owner):
    link = f"{REPO}/runs/{int(owner['id'])}"
    note = f"Jenkins handoff confirmed · See [{parent}]({link}) for the final result."
    print(note, flush=True)
    with open(os.environ["GITHUB_STEP_SUMMARY"], "a", encoding="utf-8") as out:
        print(note, file=out)


def main(*, preflight=False):
    sha, request, slug = (os.environ[key] for key in ("TEST_SHA", "REQUEST_ID", "JENKINS_APP_SLUG"))
    if not slug or not re.fullmatch("[a-f0-9]{40}", sha) or not re.fullmatch("gh-[1-9][0-9]*-[1-9][0-9]*", request):
        raise ValueError("Missing or invalid Jenkins handoff")
    scope = os.getenv("TEST_SELECTION", "ci")
    if not re.fullmatch("[a-z0-9-]+", scope):
        raise ValueError("Invalid scope")
    parent = controller_name(scope)
    groups = selected_groups(json.loads(os.environ["SELECTED"]))
    expected = expected_checks(parent, groups)
    if preflight and "Preflight" not in groups:
        print("No delegated Preflight checks")
        return 0
    _, run, first = request.split("-")
    attempt = int(os.getenv("GITHUB_RUN_ATTEMPT", first))
    if os.getenv("GITHUB_RUN_ID", run) != run or attempt < int(first):
        raise ValueError("Handoff does not belong to this workflow")
    current = f"gh-{run}-{attempt}"
    # A hybrid Trigger can have observed a retry before Preflight starts.
    # Never select work from a Checks page older than that receipt.
    receipt = os.getenv("RETRY_HANDOFF")
    minimum = int(first)
    if receipt:
        match = re.fullmatch(rf"gh-{run}-([1-9][0-9]*)", receipt)
        if not match or not minimum < int(match[1]) <= attempt:
            raise ValueError("Invalid Jenkins retry handoff")
        minimum = int(match[1])
    submitted = time.monotonic() if receipt == current else None
    checks = {}
    errors = 0
    settling = False
    previous_waits = RETRY_POLLS
    started = time.monotonic()
    deadline = started + (85 if preflight else 18) * 60
    reason = "Timed out"
    while time.monotonic() < deadline:
        try:
            observed, preflight_ok = snapshot(sha, request, slug, parent, through=attempt)
            source = observed.get(parent, {}).get("external_id")
            # Never regress behind a receipt or a controller already seen.
            # Only a newly submitted Check has a separate indexing grace period.
            number = int(source.rsplit("-", 1)[1]) if source else 0
            if number < minimum and (checks or (source and submitted is None)):
                raise ValueError("Stale or incomplete Checks snapshot")
        except (OSError, ValueError, http.client.HTTPException):
            errors += 1
            if errors >= 4:
                reason = "GitHub Checks unavailable"
                break
            print("Retrying GitHub Checks", flush=True)
        except RuntimeError as exc:
            reason = str(exc)
            break
        else:
            errors = 0
            retrying = submitted is not None
            if not source or (retrying and source != current):
                now = time.monotonic()
                if now - (submitted if retrying else started) > 12 * 60:
                    reason = ("Retry parent did not register. Check Jenkins or re-run all jobs." if retrying else
                              "Missing Jenkins controller Check. Verify the build before re-running all jobs.")
                    break
                # Never submit twice while GitHub is still indexing the new parent.
                time.sleep(10 if retrying else 30)
                continue
            minimum = number
            checks = observed
            status = state(checks.get(parent))
            limit = 175 * 60 if checks[parent].get("replaying") else 600
            if status == "running" and time.time() - checks[parent]["heartbeat"] > limit:
                reason = "Jenkins stopped updating Checks. Verify the build before re-running all jobs."
                break
            static = groups.get("Preflight")
            decision, pending = retry_decision(checks, parent, current, groups, preflight_ok, preflight=preflight)
            if decision:
                reason = decision
                break
            if not preflight and status in ("pending", "running") and source != current:
                if previous_waits:
                    previous_waits -= 1
                    time.sleep(RETRY_INTERVAL)
                    continue
                reason = "Earlier Jenkins request still active. See Checks."
                break
            if not preflight and source == current:
                # Jenkins registers its controller before checkout and retry validation.
                # Only a published plan confirms that the handoff reached scheduling.
                try:
                    accepted = published_plan(checks[parent])
                    if not accepted:
                        time.sleep(10)
                        continue
                    _, selected = accepted
                    if not expected_checks(parent, selected_groups(selected)) <= expected:
                        raise ValueError("Unplanned retry checks")
                except (ValueError, RuntimeError, KeyError, TypeError):
                    reason = "Jenkins ended without a valid plan. Check the controller log."
                    publish_link(parent, checks[parent])
                    break
                if status != "pending" and os.getenv("GITHUB_OUTPUT"):
                    with open(os.environ["GITHUB_OUTPUT"], "a", encoding="utf-8") as out:
                        print(f"handoff={current}", file=out)
                if status not in ("success", "pending"):
                    publish_link(parent, checks[parent])
                    return 0
            if pending:
                if os.getenv("CAN_RETRY") == "false":
                    reason = "Trigger already handled this attempt"
                    break
                try:
                    if os.getenv("USE_WEBHOOK") == "true":
                        print("Waiting for Jenkins webhook retry", flush=True)
                    else:
                        retry_failed(sha, request, scope, pending)
                except RetryBusy as exc:
                    reason = str(exc)
                    break
                except (OSError, http.client.HTTPException, ValueError, RuntimeError, KeyError):
                    reason = "Jenkins retry could not be confirmed. Check Jenkins before retrying."
                    break
                submitted = time.monotonic()
                checks = {}
                settling = False
                time.sleep(10)
                continue
            states = {state(checks.get(name)) for name in (static if preflight else expected)}
            if preflight and states & TERMINAL_ERRORS:
                reason = "Preflight failed"
                break
            if status in TERMINAL_ERRORS:
                reason = "Jenkins " + status
                break
            if status == "success":
                if states == {"success"}:
                    reason = "Passed"
                    break
                if states & TERMINAL_ERRORS or settling:
                    reason = "Failed or incomplete checks"
                    break
                # Allow one API refresh after the controller finishes.
                settling = True
        time.sleep(30)
    if reason != "Passed":
        print(reason)
        return 1
    if not preflight:
        publish_link(parent, checks[parent])
    return 0


if __name__ == "__main__":
    if sys.argv[1:] == ["--verify-retry"]:
        verify_retry(json.loads(Path("target/jenkins/report/matrix.json").read_text()),
                     json.loads(Path("retry-checks.json").read_text()), os.environ["JENKINS_APP_SLUG"],
                     os.environ["PLAN_REQUEST"], set(os.environ["TG_RETRY_PLAN"].split(".")[2].split(",")))
    elif sys.argv[1:] == ["--trigger"]:
        cli(trigger)
    elif sys.argv[1:] == ["--repository-preflight"]:
        cli(repository_preflight)
    elif sys.argv[1:] == ["--preflight"]:
        cli(lambda: main(preflight=True))
    else:
        sys.exit("Expected an explicit Jenkins operation")
