"""Resolve repository events against GitHub before submitting an immutable CI request."""
import base64
import http.client
import json
import os
from pathlib import Path
import re
import time

import repository
from github_bridge import HANDOFF_SECONDS, RETRY_POLLS, Jenkins, build_parameters, parameters, retry_failed
from check_state import (DISPATCH, WEBHOOK_URL, controller_name, dispatch_failure, dispatch_notice,
                         hook_plan, registered_controller, repository_attempt, retry_decision, selected_groups,
                         snapshot, state)
from github_api import (TRIGGER, ChecksPending, GitHubNotFound, check_runs, dispatch_step, github_get,
                        github_request, page_items, trigger_origin)
from jenkins_client import Cancellation, RetryBusy, retry_exists
from planning.layout import TEST_SCOPES

SYSTEM = ".github/workflows/jenkins-ci.yml"
HYBRID = ".github/workflows/ci.yml"


def validate(run, job):
    path = run["path"]
    repo = os.environ["GITHUB_REPOSITORY"]
    event = run["event"]
    if (path not in (SYSTEM, HYBRID) or event != "workflow_dispatch"
            or run["repository"]["full_name"] != repo or (run.get("head_repository") or {}).get("full_name") != repo
            or run["actor"]["login"] == "dependabot[bot]" or run["status"] != "in_progress"
            or job["status"] != "in_progress" or job["head_sha"] != run["head_sha"]
            or not re.fullmatch("[0-9a-f]{40}", run["head_sha"])
            or job["run_id"] != run["id"] or job["run_attempt"] != run["run_attempt"]
            or str(job["id"]) != os.environ["HOOK_JOB"] or str(run["id"]) != os.environ["HOOK_RUN"]
            or str(run["run_attempt"]) != os.environ["HOOK_ATTEMPT"]
            or (job["name"] != TRIGGER and (path != HYBRID or job["name"] != "Verify Preflight" or run["run_attempt"] < 2))):
        raise ValueError("Unexpected workflow job or inactive attempt")
    target = run["head_branch"]
    if target not in ("main", "dev", "jenkins-test" if path == SYSTEM else "feat/ci-jenkins-qemu"):
        raise ValueError("Unconfigured workflow branch")
    return run


def visible_job(*, with_run=False, deadline=None):
    # The in_progress delivery can precede visibility in the Actions API.
    waiting = {"queued", "waiting", "pending", "requested"}
    delays = (0, 1, 2, 4, 8)
    for delay in delays:
        if deadline is not None and time.monotonic() + delay >= deadline:
            raise TimeoutError("Workflow selection timed out")
        if delay:
            time.sleep(delay)
        try:
            run = github_get("actions/runs/" + os.environ["HOOK_RUN"]) if with_run else None
            job = github_get("actions/jobs/" + os.environ["HOOK_JOB"])
        except GitHubNotFound:
            if delay == delays[-1]:
                raise
            continue
        if job["status"] == "completed":
            return run, job
        if job["status"] not in waiting and (not with_run or (
                run["run_attempt"] >= int(os.environ["HOOK_ATTEMPT"]) and run["status"] not in waiting)):
            return run, job
    raise ValueError("Workflow job did not become active")


def inputs(run, deadline):
    # Read metadata only. A duplicate on another page also invalidates selection.
    prefix = f"jenkins-input-{run['run_attempt']}-"
    _, job = visible_job(deadline=deadline)
    if job["status"] != "in_progress":
        raise RuntimeError("Request no longer active")
    path = f"actions/runs/{run['id']}/artifacts"
    try:
        found = [item["name"][len(prefix):] for item in page_items(github_get, path, "artifacts", deadline=deadline)
                 if not item["expired"] and item["name"].startswith(prefix)]
    except ChecksPending:
        found = []
    if not found:
        if dispatch_step(job, "success"):
            defer_probe("PROBE_INPUTS", ValueError("Cannot confirm uploaded workflow selection"))
        raise Deferred("wait")
    if len(found) != 1:
        raise ValueError("Missing or ambiguous workflow selection")
    value, = found
    match = re.fullmatch(r"([a-z0-9-]+)_([0-9a-f]{40}|none)", value)
    if not match:
        raise ValueError("Malformed selection")
    scope, since = match.groups()
    allowed = ("full",) if run["path"] == HYBRID else TEST_SCOPES
    if scope not in allowed:
        raise ValueError("Unexpected manual selection")
    os.environ["TEST_BASE_SHA"] = "" if since == "none" else since
    return parameters(scope, run["head_sha"])


def retry(run, job, cancelled, origin):
    attempt = run["run_attempt"]
    sha, slug = run["head_sha"], os.environ["JENKINS_APP_SLUG"]
    request = f"gh-{run['id']}-{origin}"
    current = f"gh-{run['id']}-{attempt}"
    preflight = job["name"] == "Verify Preflight"
    try:
        # Resolve the original scope and the remaining work against the same pages.
        records = list(check_runs(sha))
        for scope in TEST_SCOPES:
            handoff = hook_plan(sha, request, slug, scope, records=records)
            if handoff:
                break
        else:
            raise ChecksPending("Missing original plan")
        build, plan = handoff
        parent = controller_name(scope)
        groups = selected_groups(plan)
        rows, confirmed = snapshot(sha, request, slug, parent, through=attempt, records=records)
        if parent not in rows:
            raise ChecksPending("Missing Jenkins controller Check")
        owner = rows[parent]
        if owner["external_id"] == current:
            return
        decision, pending = retry_decision(rows, parent, current, groups, confirmed, preflight=preflight)
        if not decision and state(owner) in ("pending", "running"):
            raise ChecksPending("Earlier Jenkins request still active")
    except ChecksPending as error:
        defer_probe("PROBE_CHECKS", error)
    if pending and not cancelled.is_set():
        os.environ["ORIGINAL_BUILD"] = build
        retry_failed(sha, request, scope, pending, cancelled=cancelled,
                     on_busy=lambda error: defer_probe("PROBE_DRAIN", error))


class Attempt(Cancellation):
    def __init__(self):
        super().__init__()
        self.deadline = time.monotonic() + HANDOFF_SECONDS + 60
        self.next_poll = 0
        self.success = False

    def accepted(self):
        return self.success

    def is_set(self):
        if not os.getenv("HOOK_JOB"):
            return self.requested
        expired = time.monotonic() >= self.deadline
        if not self.requested and not self.success and (expired or time.monotonic() >= self.next_poll):
            self.next_poll = time.monotonic() + 10
            try:
                job = github_get("actions/jobs/" + os.environ["HOOK_JOB"])
            except (OSError, http.client.HTTPException, ValueError):
                if expired:
                    raise RuntimeError("Handoff unconfirmed. No stop sent.") from None
                return False
            if job["status"] == "completed":
                self.success = job.get("conclusion") == "success"
                if not self.success:
                    self.request()
            elif expired:
                raise RuntimeError("Handoff unconfirmed. No stop sent.")
        return self.requested

    def wait(self, timeout):
        return super().wait(timeout) or self.is_set()


class Deferred(Exception):
    """The pipeline can release the node and resume this exact submission later."""


def defer_probe(counter, error):
    if int(os.getenv(counter, "0")) >= RETRY_POLLS:
        raise error
    raise Deferred(counter)


def delivery_id():
    # A repository delivery has no Actions job. Its continuation belongs to this Jenkins build.
    return os.getenv("HOOK_JOB") or "jenkins-" + os.environ["BUILD_NUMBER"]


class DispatchAttempt(Attempt):
    def checkpoint(self, params, queue_id, number, deadline=None):
        if self.is_set():
            return
        # Agents can change between probes. Never persist a process-local clock or credentials.
        remaining = min(self.deadline, deadline or self.deadline) - time.monotonic()
        if remaining <= 0:
            raise RuntimeError("Handoff unconfirmed. No stop sent.")
        state = [delivery_id(), params, queue_id, number, time.time() + remaining]
        raise Deferred(base64.b64encode(json.dumps(state).encode()).decode())


def decode_checkpoint(encoded, current):
    job, params, queue, number, expires = json.loads(base64.b64decode(encoded, validate=True))
    ref = params["CI_REF"]
    sha = ref.split(":")[1]
    if (job != delivery_id() or not re.fullmatch("[0-9a-f]{40}", sha)
            or not re.fullmatch(r"gh-[1-9][0-9]*-[1-9][0-9]*", ref.split(":")[2])
            or current and not ref.startswith(f"ci:{sha}:{current}:") or type(queue) is not int or queue <= 0
            or (number is not None and (type(number) is not int or number <= 0))):
        raise ValueError("Mismatched webhook continuation")
    return sha, params, queue, number, expires


def clear_notice(sha, request):
    # Only repair this App's failed submission. The CI Check has its own verdict.
    try:
        notice = dispatch_notice(sha, request, os.environ["JENKINS_APP_SLUG"])
        if notice and notice["conclusion"] == "failure" and type(notice.get("id")) is int:
            payload = dict(status="completed", conclusion="success",
                           output=dict(title="Jenkins accepted the request", summary="See Jenkins / CI for the test result."))
            github_request(f"check-runs/{notice['id']}", payload=payload, patch=True)
    except (OSError, http.client.HTTPException, ValueError):
        print("Could not update the previous dispatch notice", flush=True)


def follow_request(client, params, sha, current, queue=None, number=None, expires=None):
    active = DispatchAttempt()
    if expires is not None:
        active.deadline = time.monotonic() + (expires - time.time())
    if os.getenv("HANDOFF_CANCEL") == "true":
        active.request()
    with active.forward_signals():
        if queue is None:
            identity = client.submit(params, active)
        elif number is None:
            identity = client.wait_for_build(params, active, queue, None)
        else:
            identity = queue, number
        result = client.follow_build(
            params, active, *identity, retry_check=(sha, current, params.get("TEST_SCOPE", "ci")),
            receipt=active.accepted if os.getenv("HOOK_JOB") and ":retry=" not in params["CI_REF"] else None,
            resumed=number is not None,
        )
        if result != "SUBMITTED":
            raise RuntimeError("Jenkins did not register this attempt")
        if not os.getenv("HOOK_JOB"):
            clear_notice(sha, current)


def main():
    # Only explicit manual Actions runs have a workflow job or an uploaded selection.
    replay = os.getenv("HOOK_ACTION") in ("requested_action", "rerequested")
    if replay:
        import check_replay
        if os.getenv("HOOK_CHECK_NAME") != controller_name():
            return check_replay.main()
    manual = not (replay or os.getenv("HOOK_AFTER") or os.getenv("HOOK_PR"))
    current = None
    if manual:
        if not all(re.fullmatch("[1-9][0-9]*", os.getenv(key, "")) for key in ("HOOK_RUN", "HOOK_ATTEMPT", "HOOK_JOB")):
            raise ValueError("Invalid delivery")
        current = f"gh-{os.environ['HOOK_RUN']}-{os.environ['HOOK_ATTEMPT']}"
    state = os.getenv("HANDOFF_STATE")
    sha = None
    try:
        if state:
            sha, params, queue, number, expires = decode_checkpoint(state, current)
            current = params["CI_REF"].split(":")[2]
            return follow_request(Jenkins.from_env(), params, sha, current, queue, number, expires)
        if manual:
            run, job = visible_job(with_run=True)
            if job["status"] == "completed" and str(job["id"]) == os.environ["HOOK_JOB"]:
                print("Ignoring delivery for a completed job")
                return
            run = validate(run, job)
            sha = run["head_sha"]
            return dispatch(run, job, current)

        # Only defer before submission. After a POST the queue identity must survive every probe.
        started = time.monotonic()
        try:
            if replay:
                retry_request = check_replay.controller_request()
                if not retry_request:
                    return
                sha, first, current, params, history = retry_request
            else:
                selected = repository.resolve()
                if not selected:
                    print("Ignoring an inactive, unrelated or filtered repository event")
                    return
                sha, first = selected["EXPECTED_SHA"], selected["REQUEST_ID"]
                current = repository_attempt(sha, first)
                if not current:
                    clear_notice(sha, first)
                    print(f"Already registered {first}")
                    return
                params = build_parameters(dict(selected, REQUEST_ID=current))
                history = None
            client = Jenkins.from_env()
            recover = dispatch_notice(sha, current, os.environ["JENKINS_APP_SLUG"], history) is not None
            if retry_exists(client, sha, first, current, recover=recover):
                print(f"Already submitted {current}")
                return
        except RetryBusy as error:
            defer_probe("PROBE_DRAIN", error)
        except ChecksPending as error:
            defer_probe("PROBE_CHECKS", error)
        print(f"Repository delivery · {sha} · {current} · validation and deduplication {time.monotonic() - started:.1f}s",
              flush=True)
        return follow_request(client, params, sha, current)
    except Deferred as pending:
        Path("replay.txt").write_text(str(pending))
    except Exception as error:
        # The Jenkins lock serializes deliveries for the same run and attempt.
        try:
            if not sha and manual:
                # Never choose a commit from a broken checkpoint or an unverified delivery.
                run = github_get("actions/runs/" + os.environ["HOOK_RUN"])
                job = github_get("actions/jobs/" + os.environ["HOOK_JOB"])
                sha = validate(run, job)["head_sha"]
            # A lost queue response can race with publication of the actual CI verdict.
            # Keep the transport error in Jenkins, without posting a contradictory Check.
            if sha and current and not manual and registered_controller(sha, current):
                clear_notice(sha, current)
            elif sha and current and not dispatch_failure(sha, current, os.environ["JENKINS_APP_SLUG"]):
                # Exception text may contain private configuration or API responses.
                summary = "Check the Jenkins webhook job and queue before retrying."
                if isinstance(error, ValueError) and error.args == ("Malformed selection",):
                    summary = "Invalid selection format. Verify that the deployed Webhook matches this workflow."
                payload = dict(name=DISPATCH, head_sha=sha, external_id="dispatch:" + current,
                               status="completed", conclusion="neutral" if manual else "failure")
                number = os.getenv("BUILD_NUMBER", "")
                if re.fullmatch("[1-9][0-9]*", number):
                    payload["details_url"] = url = WEBHOOK_URL + number + "/console"
                    summary += f"\n\n[Webhook #{number} · Console Output]({url})"
                payload["output"] = dict(title="Jenkins dispatch failed", summary=summary)
                github_request("check-runs", payload=payload)
        except Exception:
            print("Could not publish dispatch failure notice", flush=True)
        raise


def dispatch(run, job, current):
    # The API may initially show only the runner setup step. Never infer the
    # transport from the job name or dispatch a direct submission twice.
    steps = {step["name"] for step in job.get("steps", [])}
    if "Direct dispatch" in steps or dispatch_step(job, "skipped"):
        return
    if "Webhook dispatch" not in steps:
        defer_probe("PROBE_MODE", ValueError("Cannot confirm workflow dispatch mode"))
    os.environ.update(GITHUB_RUN_ID=str(run["id"]), GITHUB_RUN_ATTEMPT=str(run["run_attempt"]),
                      GITHUB_EVENT_NAME=run["event"], GITHUB_REF="refs/heads/" + run["head_branch"])
    origin = trigger_origin(run, job["name"], github_get)
    if origin:
        return retry(run, job, DispatchAttempt(), origin)
    if job["name"] != "Verify Preflight":
        return submit_request(run, current)


def submit_request(run, current):
    sha = run["head_sha"]
    client = Jenkins.from_env()
    if retry_exists(client, sha, f"gh-{run['id']}-1", current):
        return
    selection = inputs(run, time.monotonic() + HANDOFF_SECONDS)
    params = build_parameters(dict(selection, REQUEST_ID=current))
    follow_request(client, params, sha, current)


if __name__ == "__main__":
    main()
