"""Replay individual checks or a repository plan under the same per-request lock."""
import http.client
import json
import os
from pathlib import Path
import re
import time

from github_bridge import Jenkins, resubmit_ref, verify_parent
from check_state import (PHASES, TERMINAL_ERRORS, WEBHOOK_URL, attempts_by_name, check_data,
                         check_payload, controller_name, expand_groups, interrupted_replay, published_plan,
                         record, repository_chain, retry_decision, selected_groups, snapshot, state)
from github_api import ChecksPending, check_runs, github_get, github_request
from jenkins_client import RetryBusy
from planning.layout import CONTROLLER, PRIVATE, PROJECTS, job_path, public_job_url


def check_history():
    number = os.environ["HOOK_CHECK"]
    request = os.environ["HOOK_REQUEST"]
    slug = os.environ["JENKINS_APP_SLUG"]
    if not re.fullmatch("[1-9][0-9]*", number) or not re.fullmatch("gh-[1-9][0-9]*-[1-9][0-9]*", request):
        raise ValueError("Invalid replay identity")
    case = github_get("check-runs/" + number)
    sha = case["head_sha"]
    if (not slug or case["app"]["slug"] != slug or case["external_id"] != request
            or str(case["id"]) != number or not re.fullmatch("[0-9a-f]{40}", sha)):
        raise ValueError("Unexpected Check origin")
    # A partial retry publishes a new controller and only the cases it ran.
    first = request.rsplit("-", 1)[0] + "-1"
    history = list(check_runs(sha))
    indexed = next((row for row in history if row["id"] == case["id"]), None)
    if not indexed or (completed_delivery(case) and not completed_delivery(indexed)):
        raise ChecksPending("Waiting for the delivered Check to be indexed")
    attempts = attempts_by_name(history, sha, slug, first)
    return case, attempts, history


def require_writer():
    sender = os.environ["HOOK_SENDER"]
    if not re.fullmatch("[a-zA-Z0-9-]{1,39}", sender):
        raise ValueError("Invalid sender")
    permission = github_get(f"collaborators/{sender}/permission")
    if permission.get("permission") not in ("write", "admin", "maintain"):
        raise ValueError("Repository write permission required")


def completed_delivery(check):
    return (str(check["id"]) == os.environ["HOOK_CHECK"] and check["status"] == "completed"
            and check.get("completed_at") and check["completed_at"] == os.environ["HOOK_FINISHED"])


def controller_request():
    """A repository Check Run is the authority for both full and selective retries."""
    check, attempts, history = check_history()
    name = controller_name()
    if not attempts or name not in attempts[max(attempts)]:
        raise ChecksPending("Waiting for the Jenkins controller Check")
    latest = max(attempts)
    owner = attempts[latest][name]
    if check["name"] != name or not completed_delivery(owner):
        return None
    data = record(owner)
    if data.get("repository") is not True:
        return None
    build = data["build"]
    action = os.environ["HOOK_ACTION"]
    partial = action == "requested_action" and os.environ["HOOK_IDENTIFIER"] == "failed-" + build
    if not partial and action != "rerequested" and os.environ["HOOK_IDENTIFIER"] != "all-" + build:
        return None
    require_writer()
    sha = check["head_sha"]
    original, _ = repository_chain(attempts)
    root = record(original)["build"]
    request = original["external_id"]
    current = request.rsplit("-", 1)[0] + f"-{latest + 1}"
    params = verify_parent(root, sha, request)
    if params.get("TEST_SCOPE", "ci") != "ci":
        raise ValueError("Unexpected repository plan")
    pending = None
    if partial:
        _, plan = published_plan(original)
        groups = selected_groups(plan)
        checks, confirmed = snapshot(sha, request, os.environ["JENKINS_APP_SLUG"], name,
                                     through=latest, records=history)
        reason, pending = retry_decision(checks, name, current, groups, confirmed)
        if reason or not pending:
            raise ValueError(reason or "No failed checks to retry. Re-run all instead.")
    ref = resubmit_ref(params["CI_REF"], sha, request, current, build=root, ids=pending)
    return sha, request, current, {"CI_REF": ref}, history


def context():
    case, attempts, history = check_history()
    request, sha = case["external_id"], case["head_sha"]
    slug = os.environ["JENKINS_APP_SLUG"]
    original = attempts.get(int(request.rsplit("-", 1)[1]), {})
    parents = [name for name in original if name.startswith("Jenkins / ")]
    if not parents or case["name"] not in original:
        raise ChecksPending("Waiting for the original Jenkins Checks")
    parent, = parents
    # A full rerun may start while the child is executing. Complete only
    # the controller claimed by this dispatcher, never the newer attempt.
    if os.getenv("REPLAY_MODE") in ("started", "finish"):
        claimed = [index for index, batch in attempts.items() if parent in batch
                   and record(batch[parent]).get("replay") == os.environ["BUILD_NUMBER"]]
        if claimed:
            attempts = {index: batch for index, batch in attempts.items() if index <= max(claimed)}
    if any(not (batch.get(parent, {}).get("output") or {}).get("text") for batch in attempts.values()):
        raise ChecksPending("Waiting for the Jenkins controller record")
    owner = attempts[max(attempts)][parent]
    latest = record(owner)
    root = latest.get("retry_of") or latest["build"]
    runs = {}
    plan = {}
    case_build = None
    preflight = False
    for attempt in sorted(attempts):
        batch = attempts[attempt]
        controller = batch[parent]
        metadata = record(controller)
        if (metadata.get("retry_of") or metadata["build"]) != root:
            continue
        # A retry may fail between validating the original build and publishing
        # its plan. Only an older, empty retry can be skipped safely.
        if (controller is not owner and metadata.get("retry_of") == root and metadata.get("plan") is None
                and len(batch) == 1 and state(controller) in TERMINAL_ERRORS):
            continue
        published = published_plan(controller)
        if not published:
            raise ChecksPending("Waiting for the Jenkins plan")
        build, selected = published
        if "static" in selected:
            preflight = metadata.get("preflight") is True
        if build == root:
            plan = selected
        if batch is original:
            case_build = build
        # A missing Check in a newer attempt cannot inherit an older pass.
        for phase, rows in selected.items():
            for row in rows:
                runs.pop(f"{PHASES[phase]} / {row['id']}", None)
        runs.update(batch)
    case = original[case["name"]]
    if not case_build or not plan or runs.get(case["name"], {}).get("id") != case["id"]:
        raise ValueError("Superseded Check")
    expected = {f"{PHASES[phase]} / {row['id']}": (phase, row["id"])
                for phase, rows in plan.items() for row in rows}
    if case["name"] not in expected:
        raise ValueError("Check outside the original plan")
    phase, key = expected[case["name"]]
    if runs.keys() - expected.keys() - {owner["name"]}:
        raise ValueError("Unexpected checks outside this plan")
    expand_groups(runs, parent)
    project = PROJECTS[phase]
    if interrupted_replay(case, check_payload(case)):
        # An interrupted registration linked the dispatcher instead of the child.
        # Recover only the previous console, never infer success from the message.
        dispatch = re.fullmatch(re.escape(WEBHOOK_URL) + r"([1-9][0-9]*)/console",
                                case.get("details_url") or "")
        if dispatch:
            prior, = [record(row)["previous"] for row in history
                      if row.get("name") == parent and row["head_sha"] == sha
                      and (row.get("app") or {}).get("slug") == slug
                      and row.get("external_id") == owner["external_id"]
                      and record(row).get("replay") == dispatch[1]]
            case = dict(case, details_url=console(project, prior))
    return case, owner, runs, expected, case_build, project, key, preflight


def publish(run, data, summary, result=None, *, create=False, status="in_progress", **fields):
    # GitHub can keep the old conclusion when PATCHing a completed Check.
    # Create a successor, then PATCH only that successor throughout the replay.
    previous = run["id"] if create else check_data(run)["replaces"]
    text = json.dumps(dict(replaces=previous, record=data), separators=(",", ":"))
    output = dict(title=run["name"], summary=summary, text="<!-- tgoskits:v1 " + text + " -->")
    payload = dict(status="completed" if result else status, output=output, **fields)
    if result:
        payload["conclusion"] = result
        payload["completed_at"] = time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime())
    if create:
        payload.update(name=run["name"], head_sha=run["head_sha"], external_id=run["external_id"])
        response = github_request("check-runs", payload=payload)
    else:
        response = github_request(f"check-runs/{run['id']}", payload=payload, patch=True)
    check_id = response["id"]
    expected_id = check_id != run["id"] if create else check_id == run["id"]
    if (type(check_id) is not int or check_id <= 0 or not expected_id
            or response["status"] != payload["status"] or response.get("conclusion") != result
            or (response.get("output") or {}).get("text") != output["text"]
            or any(response[key] != run[key] for key in ("name", "head_sha", "external_id"))):
        raise RuntimeError("Unconfirmed replay Check update")


def console(project, number):
    if not re.fullmatch("[1-9][0-9]*", number):
        raise ValueError("Invalid Jenkins build")
    return public_job_url(project) + number + "/console"


def controller_link(build):
    return f"[Console Output]({console(CONTROLLER, build)}) · Jenkins #{build}"


def finish_controller(owner, data, summary, result, pending):
    actions = []
    if data.get("repository"):
        if pending and result != "success":
            actions.append(dict(label="Re-run failed jobs", description="Retry failed, cancelled and blocked jobs",
                                identifier="failed-" + data["build"]))
        actions.append(dict(label="Re-run all jobs", description="Run the entire plan again",
                            identifier="all-" + data["build"]))
        summary += "\n\n**Check actions** · " + " · ".join(action["label"] for action in actions)
    publish(owner, data, summary, result, actions=actions)


def prepare():
    case, owner, runs, expected, build, project, key, preflight = context()
    if not completed_delivery(case):
        return None
    if owner["status"] != "completed":
        raise ValueError("Wait for the original CI to finish")
    url = public_job_url(project)
    match = re.fullmatch(re.escape(url) + r"([1-9][0-9]*)/console", case["details_url"])
    if not match or record(case)[0][:2] != [key, state(case)]:
        raise ValueError("Unexpected case metadata")
    if os.environ["HOOK_ACTION"] == "requested_action" and os.environ["HOOK_IDENTIFIER"] != "rerun-" + match[1]:
        return None
    require_writer()
    verify_parent(build, case["head_sha"], case["external_id"])
    data = record(owner)
    # Only a failed case in the same child can explain its failure. Preserve
    # unexplained failures across successive replays, even after all rows pass.
    if state(owner) != "success":
        failed = {phase for name, (phase, _) in expected.items()
                  if state(runs.get(name)) in ("failure", "timed_out", "cancelled")}
        unexplained = set(data.get("failed_phases", [])) - failed
        if not failed or "failed_phases" not in data or unexplained:
            data["repairable"] = False
        data["failed_phases"] = sorted(unexplained)
    data["preflight"] = preflight or data.get("preflight") is True
    data.update(replay=os.environ["BUILD_NUMBER"], previous=match[1], heartbeat=int(time.time()),
                prior_result=state(owner))
    summary = f"Re-running **{case['name']}** from Jenkins #{build}"
    dispatch_url = console("TGOSKits/System/tgoskits-webhook", data["replay"])
    publish(owner, data, controller_link(data["build"]) + "\n\n" + summary,
            create=True, details_url=console(CONTROLLER, data["build"]))
    # On a lost POST response the dispatcher reconciles by reading the history.
    publish(case, [[key, "pending", "Waiting for Jenkins build number"]],
            f"[Webhook #{data['replay']}]({dispatch_url}) · Waiting for a Jenkins build number for **{key}**",
            create=True, status="queued", details_url=dispatch_url)
    return project, build, key, case["head_sha"]


def started(number):
    case, owner, _, _, _, project, key, _ = context()
    data = record(owner)
    if (data.get("replay") != os.environ["BUILD_NUMBER"] or owner["status"] != "in_progress"
            or case["status"] not in ("queued", "in_progress")
            or check_data(case)["replaces"] != int(os.environ["HOOK_CHECK"])):
        raise ValueError("Replay no longer active")
    data["heartbeat"] = int(time.time())
    url = console(project, number)
    summary = f"[Console Output]({url}) · Re-running **{key}** in Jenkins #{number}"
    publish(case, [[key, "running", "Replaying"]], summary, details_url=url)
    publish(owner, data, controller_link(data["build"]) + "\n\n" + summary)


def replay_evidence(project, number, key):
    """Only consume the bounded public report. Never fall back to raw console logs."""
    if project not in PROJECTS.values() or not re.fullmatch("[1-9][0-9]*", number) or not re.fullmatch("[a-z0-9][a-z0-9-]*", key):
        raise ValueError("Invalid replay artifact")
    try:
        client = Jenkins.from_env()
        path = job_path(project) + f"{number}/artifact/target/jenkins/checks/{key}/replay.txt"
        raw = client.request(path, timeout=8, reader=lambda response: response.read(65536))
        return [line for line in raw.decode().splitlines()
                if re.fullmatch(r"@?[a-zA-Z0-9_./,:() ·-]{1,280}", line)
                and not PRIVATE.search(line)][:181]
    except (KeyError, OSError, RuntimeError, ValueError, http.client.HTTPException):
        return []


def finish(outcome, number, rendered=None):
    case, owner, runs, expected, _, project, key, _ = context()
    data = record(owner)
    if data.get("replay") != os.environ["BUILD_NUMBER"]:
        if not number:
            return  # Preparation stopped before claiming this Check.
        raise ValueError("Replay no longer owns this Check")
    if owner["status"] == "completed":
        return
    if str(case["id"]) == os.environ["HOOK_CHECK"] and not number:
        # Registration stopped before the case was claimed. Leave the old verdict intact.
        pending = any(state(runs.get(name)) != "success" for name in expected)
        finish_controller(owner, data, controller_link(data["build"]) + " · Replay did not start.",
                          data["prior_result"], pending)
        return
    if check_data(case)["replaces"] != int(os.environ["HOOK_CHECK"]):
        raise ValueError("Replay does not own this case")
    result = {"SUCCESS": "success", "ABORTED": "cancelled"}.get(outcome, "failure")
    scheduled = bool(number)
    if not scheduled:
        number = data["previous"]
    if not re.fullmatch("[1-9][0-9]*", number):
        raise ValueError("Invalid replay build")
    url = public_job_url(project) + number + "/"
    note = f"Replay {result}"
    summary = f"[Console Output]({url}console) · {note}" if scheduled else (
        f"[Console Output]({url}console) · Previous build. Replay did not start.")
    if scheduled and rendered:
        report_key, report_result, note = rendered["data"][0]
        if report_key != key or report_result != result:
            raise ValueError("Replay report mismatch")
        summary = rendered["summary"]
    if case["status"] == "completed":
        # A previous attempt may have published the case before losing the parent update.
        if state(case) != result or case.get("details_url") != url + "console":
            raise ValueError("Conflicting replay result")
    else:
        if result != "success" and data.get("repository"):
            summary += f"\n\nFor batch retries, open [Jenkins / CI](https://github.com/rcore-os/tgoskits/runs/{int(owner['id'])})."
        publish(case, [[key, result, note]], summary, result, details_url=url + "console",
                actions=[dict(label="Re-run", description="Run this check again", identifier="rerun-" + number)])
    pending = [name for name in expected if name != case["name"] and state(runs.get(name)) != "success"]
    if result != "success":
        pending.append(case["name"])
    if (data.get("repairable") and case["name"].startswith("Preflight / ")
            and not any(name.startswith("Preflight / ") for name in pending)):
        data["preflight"] = True
    passed = not pending and data.get("repairable") is True and (
        data.get("preflight") is True or not any(phase == "static" for phase, _ in expected.values()))
    data["heartbeat"] = int(time.time())
    verdict = "✅ Passed" if passed else "❌ Failed"
    summary = (f"**{verdict}** · {len(expected) - len(pending)}/{len(expected)} passed\n\n"
               + controller_link(data["build"]))
    if pending:
        summary += "\n\n### Outstanding checks\n"
        for name in pending:
            run = runs.get(name)
            if run:
                status = result if name == case["name"] else state(run)
                summary += f"\n- [{name}](https://github.com/rcore-os/tgoskits/runs/{int(run['id'])}) · {status}"
            else:
                summary += f"\n- {name} · not reported"
    elif not passed:
        summary += "\n\nController result unconfirmed. Re-run all jobs."
    replay_status = result if scheduled else "not started (previous console)"
    summary += (f"\n\n**Last replay** · [{case['name']}]({url}console) · {replay_status}"
                f" · [Check details](https://github.com/rcore-os/tgoskits/runs/{int(case['id'])})")
    finish_controller(owner, data, summary, "success" if passed else "failure", pending)


def main():
    if os.environ["REPLAY_MODE"] == "prepare":
        try:
            selection = prepare()
        except (RetryBusy, ChecksPending):
            # Wait off the agent until GitHub and the Jenkins parent agree.
            selection = ["wait"]
        if selection:
            Path("replay.txt").write_text("\n".join(selection) + "\n")
    elif os.environ["REPLAY_MODE"] == "started":
        started(os.environ["REPLAY_BUILD"])
    elif os.environ["REPLAY_MODE"] == "evidence":
        lines = replay_evidence(os.environ["REPLAY_PROJECT"], os.environ["REPLAY_BUILD"], os.environ["REPLAY_KEY"])
        if lines:
            Path("evidence.json").write_text(json.dumps(lines))
    elif os.environ["REPLAY_MODE"] == "finish":
        report = Path("rendered.json")
        try:
            rendered = json.loads(report.read_text()) if report.is_file() else None
        except (OSError, ValueError):
            rendered = None
        finish(os.environ["REPLAY_RESULT"], os.environ["REPLAY_BUILD"], rendered)
    else:
        raise ValueError("Unknown replay operation")
