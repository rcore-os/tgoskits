"""Submit one CI selection and track the matching Jenkins build."""

import http.client
import json
import os
from pathlib import Path
import re
import sys
import time
import uuid
from urllib.parse import urlsplit

# The CLI also runs via runpy outside this directory and as part of the Webhook zip.
sys.path.append(str(Path(__file__).resolve().parents[1]))
sys.path.append(str(Path(__file__).resolve().parent))
from check_state import public_plan, registered
from github_api import RETRY_INTERVAL, workflow_request
from jenkins_client import (TRANSIENT, Cancellation, JenkinsClient, NotFound, RetryBusy,
                            dispatch_history as dispatch_history, jenkins_parameters, matches, retry_exists)
from planning.layout import PROJECTS, TEST_SCOPES, job_path
from reports.build_report import (ACTIONS, junit_counts, link, report, report_build,
                                  report_controller_failure, selected_checks)

HANDOFF_SECONDS = 17 * 60
RETRY_POLLS = 12


def request_id():
    """Use a stable identity for each workflow attempt."""
    if os.getenv("GITHUB_ACTIONS") == "true" and os.getenv("GITHUB_RUN_ID"):
        key = f"{os.environ['GITHUB_REPOSITORY']}/{os.environ['GITHUB_RUN_ID']}/{os.environ['GITHUB_RUN_ATTEMPT']}"
        return uuid.uuid5(uuid.NAMESPACE_URL, "https://github.com/" + key).hex
    return uuid.uuid4().hex


def parameters(selection, sha):
    if not re.fullmatch("[0-9a-f]{40}", sha):
        raise ValueError("Invalid revision")
    event = os.getenv("GITHUB_EVENT_NAME", "workflow_dispatch")
    ref = os.getenv("GITHUB_REF", "")
    since = os.getenv("TEST_BASE_SHA", "")
    if since == "0" * 40:
        since = ""
    if (since and not re.fullmatch("[0-9a-f]{40}", since)) or (selection == "incremental" and not since):
        raise ValueError("Missing or invalid comparison revision")
    params = dict(EXPECTED_SHA=sha, REQUEST_ID=request_id(), CI_EVENT=event)
    if since:
        params["SINCE_REF"] = since
    hybrid = selection in ("full", "incremental")
    if hybrid:
        params["CI_EVENT"] = selection
    elif selection not in TEST_SCOPES:
        raise ValueError("Invalid test selection")
    elif selection != "ci":
        params["TEST_SCOPE"] = selection
    if event == "pull_request":
        # The hybrid planner may require a full matrix independently of the
        # trusted revision used to load the pipeline for this PR.
        base = os.getenv("PR_BASE_SHA", "") if hybrid else since
        if not re.fullmatch("[0-9a-f]{40}", base) or base == "0" * 40:
            raise ValueError("Missing or invalid PR base revision")
        if hybrid:
            params["PR_BASE_SHA"] = base
        match = re.fullmatch(r"refs/pull/([1-9][0-9]*)/(?:merge|head)", ref)
        if match:
            params["CI_REF"] = f"refs/pull/{match[1]}/head"
    elif event == "push":
        params["CI_REF"] = ref
    return params


def build_parameters(params):
    """Encode an immutable trigger in CI_REF. Git branch names cannot contain colons."""
    ref = ":".join(("ci", params["EXPECTED_SHA"], params["REQUEST_ID"],
                    params.get("CI_EVENT", "workflow_dispatch"), params.get("SINCE_REF", ""),
                    params.get("PR_BASE_SHA", ""), params.get("CI_REF", "")))
    if target := params.get("PR_TARGET"):
        if not re.fullmatch("[a-zA-Z0-9_./-]+", target) or not params["CI_REF"].startswith("refs/pull/"):
            raise ValueError("Invalid PR target")
        ref += ":target=" + target
    result = {"CI_REF": ref}
    if "TEST_SCOPE" in params:
        result["TEST_SCOPE"] = params["TEST_SCOPE"]
    return result


def read_plan(client, parent):
    rows = selected_checks(client, f"{client.url.path}/{parent}")
    return public_plan(rows, require_title=True)


def expected_plan():
    # Only the hybrid workflow delegates a preselected subset to Jenkins.
    if "EXPECTED_JENKINS_PLAN" not in os.environ and "/.github/workflows/ci.yml@" not in os.getenv("GITHUB_WORKFLOW_REF", ""):
        return None
    expected = json.loads(os.environ["EXPECTED_JENKINS_PLAN"])
    if not isinstance(expected, dict) or not expected:
        raise ValueError("Missing delegated Jenkins plan")
    return expected


def plan_mismatch(expected, selected):
    """An incremental check can also be covered by its complete template."""
    if expected is None:
        return ""
    actual = {phase: sorted(row["id"] for row in rows) for phase, rows in selected.items()}
    if "incremental" not in expected:
        return "" if actual == expected else "Jenkins CI plan mismatch"
    required = expected["required"]
    if not required or not actual.keys() <= PROJECTS.keys():
        return "Unexpected incremental Jenkins plan"
    missing = [f"{phase}/{check}" for phase, checks in required.items()
               for check, template in checks.items()
               if check not in actual.get(phase, []) and template not in actual.get(phase, [])]
    return "Missing delegated Jenkins checks: " + ", ".join(missing) if missing else ""


def write_plan(build, request, plan):
    with open(os.environ["GITHUB_OUTPUT"], "a", encoding="utf-8") as out:
        print(f"build={build}", f"request={request}", "checks=" + json.dumps(plan), sep="\n", file=out)


class Jenkins(JenkinsClient):
    """Follow a submitted build and report its progress or hand it off to Checks."""

    def child_progress(self, project, parent):
        """Read a bounded snapshot. Only the final reports determine the gate."""
        path = self.root + job_path(project)
        tree = "builds[number,building,result,actions[parameters[name,value],totalCount,failCount,skipCount]]%7B0,10%7D"
        data = self.request(f"{path}api/json?tree={tree}", timeout=2)
        for item in data["builds"]:
            if not matches(item, {"CHECK_ID": "", "PARENT_BUILD": str(parent)}):
                continue
            number = item.get("number")
            status = "RUNNING" if item.get("building") else item.get("result")
            if type(number) is not int or status not in ("RUNNING", "SUCCESS", "FAILURE", "UNSTABLE", "ABORTED"):
                continue
            title = f"{project.split('/')[-1]} #{number} {status}"
            for action in item["actions"]:
                try:
                    total, bad, skipped = junit_counts(action)
                except ValueError:
                    continue
                return f"{title} · {total - bad - skipped} passed, {bad} failed, {skipped} skipped"
            return title

    def print_progress(self, number, cancelled):
        print(f"Jenkins #{number} RUNNING", flush=True)
        for project in PROJECTS.values():
            if cancelled.is_set():
                break
            try:
                status = self.child_progress(project, number)
            except (KeyError, TypeError, ValueError, RuntimeError, *TRANSIENT):
                continue
            if status:
                print(f"  {status}", flush=True)

    def follow(self, params, cancelled, *, handoff=False):
        sha, request = params["EXPECTED_SHA"], params["REQUEST_ID"]
        scope = params.get("TEST_SCOPE", "ci")
        params = build_parameters(params)
        expected = expected_plan() if handoff else None
        queue_id, number = self.submit(params, cancelled)
        return self.follow_build(params, cancelled, queue_id, number,
                                 handoff=(sha, request, scope, expected) if handoff else None)

    def follow_build(self, params, cancelled, queue_id, number, *, handoff=None, retry_check=None, receipt=None, resumed=False):
        """Verify a promoted queue item before following or stopping its build."""
        mismatch = ""
        cancel_deadline = None
        deadline = time.monotonic() + 12 * 60 if retry_check and not receipt else None
        path = f"{self.url.path}/{number}"
        tree = "queueId,result,building,actions[parameters[name,value],totalCount,failCount,skipCount]"
        verified = None
        stop_requested = False
        registration_timeout = False
        status_retries = 2
        confirmation_retries = 2
        next_progress = 0

        def confirmed(finished=False, failed=False):
            # The first Request needs plan acceptance. A retry only needs its own Check.
            if receipt and not finished:
                return receipt()
            sha, request, scope = retry_check or handoff[:3]
            try:
                return registered(sha, request, scope=scope, failed_build=failed)
            except (ValueError, *TRANSIENT):
                return False

        while True:
            if receipt and verified and not cancelled.is_set() and receipt():
                return "SUBMITTED"
            try:
                build = self.poll(f"{path}/api/json?tree={tree}", cancelled)
            except (NotFound, *TRANSIENT) as error:
                # GitHub can confirm a verified build even while Jenkins is unreachable.
                if retry_check and (resumed or (verified and verified["building"])) and not cancelled.is_set():
                    if confirmed() and not cancelled.is_set():
                        return "SUBMITTED"
                    if deadline is None or time.monotonic() < deadline:
                        cancelled.checkpoint(params, queue_id, number, deadline)
                        cancelled.wait(5)
                        continue
                # Recover the same build across short controller outages. Never repeat the submission.
                if (status_retries and not cancelled.is_set()
                        and (deadline is None or time.monotonic() < deadline)):
                    status_retries -= 1
                    cancelled.wait(5)
                    continue
                expired = deadline is not None and time.monotonic() >= deadline
                if not verified or not verified["building"] or not (cancelled.is_set() or expired):
                    raise RuntimeError(f"Status unconfirmed for Jenkins build #{number}. No stop sent.") from error
                if not stop_requested:
                    cancelled.request()
                    cancel_deadline = time.monotonic() + 5
                    self.request(path + "/stop", {}, cancel=True)
                    stop_requested = True
                    report(f"Status unavailable. Requested stop of Jenkins build #{number}.")
                    continue
                raise RuntimeError(f"Stop requested but unconfirmed for Jenkins build #{number}") from error
            status_retries = 2
            if build.get("queueId") != queue_id or not matches(build, params):
                raise RuntimeError("Jenkins build does not match the submitted request")
            if verified is None:
                report(link(f"Jenkins #{number}", f"{self.job}/{number}/"))
            verified = build
            if (retry_check or handoff) and not cancelled.is_set():
                finished = not build["building"] and bool(build["result"])
                failed = finished and build["result"] != "SUCCESS"
                if confirmed(finished, failed) and not cancelled.is_set():
                    if retry_check:
                        return "SUBMITTED"
                    sha, request, scope, expected = handoff
                    try:
                        checks = read_plan(self, number)
                        mismatch = plan_mismatch(expected, checks)
                    except (NotFound, *TRANSIENT):
                        checks = None
                    except (ValueError, KeyError, TypeError, AttributeError):
                        checks = None
                        mismatch = "Invalid Jenkins CI plan"
                    if mismatch:
                        print(mismatch, flush=True)
                        cancelled.request()
                    elif checks and not cancelled.is_set():
                        write_plan(number, request, checks)
                        report(f"Jenkins accepted the request. [View commit Checks](https://github.com/rcore-os/tgoskits/commit/{sha}/checks)")
                        return "SUBMITTED"
                if finished and not cancelled.is_set():
                    # GitHub can index the final Check after Jenkins completes,
                    # regardless of the verdict. Only retry reads of this build.
                    if confirmation_retries:
                        confirmation_retries -= 1
                        cancelled.wait(2)
                        continue
                    if retry_check:
                        if failed:
                            report_controller_failure(self, path)
                        raise RetryBusy(f"Jenkins #{number} finished before its retry Check could be confirmed.")
                    if not failed:
                        raise RuntimeError("Missing matching Jenkins check or plan")
                if deadline is not None and build["building"] and not cancelled.is_set() and time.monotonic() >= deadline:
                    registration_timeout = True
                    cancelled.request()
            if not build["building"] and build["result"]:
                result = build["result"]
                if mismatch:
                    raise RuntimeError(f"{mismatch}. Jenkins build #{number} ended with {result}")
                if registration_timeout:
                    raise RetryBusy(f"Retry Check registration timed out. Jenkins #{number} finished with {result}.")
                if cancelled.is_set():
                    raise RuntimeError(f"Jenkins build #{number} finished with {result} during cancellation")
                report_build(self, path, result, build["actions"], number)
                return result
            if ACTIONS and not handoff and not retry_check and not cancelled.is_set() and time.monotonic() >= next_progress:
                self.print_progress(number, cancelled)
                next_progress = time.monotonic() + 60
            if not stop_requested and build["building"]:
                cancelled.checkpoint(params, queue_id, number, deadline)
            if stop_requested:
                if time.monotonic() >= cancel_deadline:
                    raise RuntimeError(f"Stop requested but unconfirmed for Jenkins build #{number}")
                time.sleep(0.2)
            elif cancelled.wait(5 if handoff or retry_check else 15):
                cancel_deadline = cancel_deadline or time.monotonic() + 5
                self.request(path + "/stop", {}, cancel=True)
                stop_requested = True
                print(f"Requested stop of Jenkins build #{number}", flush=True)


def verify_parent(build, sha, request, *, client=None, scope=None):
    if not re.fullmatch("[1-9][0-9]*", build):
        raise ValueError("Invalid build number")
    client = client or Jenkins.from_env()
    info = client.read(f"{client.url.path}/{build}/api/json?tree=building,actions[parameters[name,value]]")
    params = jenkins_parameters(info) or {}
    if (type(info.get("building")) is not bool or params.get("CI_SOURCE", "github") != "github"
            or not (params.get("CI_REF") or "").startswith(f"ci:{sha}:{request}:")):
        raise ValueError("No matching completed Jenkins build")
    if scope is not None and params.get("TEST_SCOPE", "ci") != scope:
        raise ValueError("Unexpected Jenkins scope or source")
    if info["building"]:
        raise RetryBusy(f"Original Jenkins build #{build} is still active")
    return params


def resubmit_ref(original, sha, request, current, *, build=None, ids=None):
    """Pin a new attempt to its original revision, source and selection baseline."""
    prefix = f"ci:{sha}:{request}:"
    if not original.startswith(prefix) or ":retry=" in original:
        raise ValueError("Expected the original CI reference")
    ref = f"ci:{sha}:{current}:" + original[len(prefix):]
    if ids:
        ref += f":retry={build}.{request.rsplit('-', 1)[1]}.{','.join(sorted(ids))}"
    return ref


def retry_failed(sha, request, scope, ids, *, cancelled=None, on_busy=None):
    """Re-submit only the missing public checks using the original immutable CI_REF."""
    if not os.getenv("JENKINS_USER") or not os.getenv("JENKINS_API_TOKEN"):
        raise RetryBusy("No Jenkins retry credentials. Check Preflight and existing builds before retrying.")
    build = os.environ["ORIGINAL_BUILD"]
    if not re.fullmatch("[1-9][0-9]*", build) or not ids:
        raise ValueError("Missing original Jenkins build or retry IDs")
    client = Jenkins.from_env()
    current = f"gh-{os.environ['GITHUB_RUN_ID']}-{os.environ['GITHUB_RUN_ATTEMPT']}"
    cancelled = cancelled or Cancellation()
    with cancelled.forward_signals():
        # A terminal Check can precede Jenkins releasing the build by several seconds.
        for remaining in range(RETRY_POLLS, -1, -1):
            try:
                params = verify_parent(build, sha, request, client=client, scope=scope)
                existing = retry_exists(client, sha, request, current)
                break
            except RetryBusy as error:
                if on_busy:
                    on_busy(error)
                if not remaining:
                    raise
                if cancelled.wait(RETRY_INTERVAL):
                    raise RetryBusy("Retry cancelled while waiting for Jenkins") from None
        ref = resubmit_ref(params["CI_REF"], sha, request, current, build=build, ids=ids)
        retry = {"CI_REF": ref, "TEST_SCOPE": scope}
        if existing:
            print(f"Following existing Jenkins request {current}", flush=True)
            identity = client.recover_submission(retry, cancelled)
            submitted = client.wait_for_build(retry, cancelled, *identity)
        else:
            submitted = client.submit(retry, cancelled)
        client.follow_build(retry, cancelled, *submitted, retry_check=(sha, current, scope))
    print("Retrying: " + ", ".join(sorted(ids)), flush=True)


def run(*, handoff=False):
    required = ("JENKINS_JOB_URL", "JENKINS_USER", "JENKINS_API_TOKEN", "TEST_SHA", "TEST_SELECTION")
    missing = [key for key in required if not os.getenv(key)]
    if missing:
        raise ValueError("Missing configuration: " + ", ".join(missing))
    selection = os.environ["TEST_SELECTION"]
    sha = os.environ["TEST_SHA"]
    params = parameters(selection, sha)
    client = Jenkins.from_env()
    cancelled = Cancellation()
    with cancelled.forward_signals():
        if handoff:
            params["REQUEST_ID"] = "gh-" + workflow_request(os.environ["GITHUB_RUN_ID"], os.environ["GITHUB_RUN_ATTEMPT"])
        report(f"### {selection} · `{sha}`")
        report(f"Jenkins request ID: `{params['REQUEST_ID']}`")
        if selection == "qemu-standard":
            report("Standard QEMU scope excludes LoongArch LVZ checks.")
        if handoff:
            if not os.getenv("JENKINS_APP_SLUG") or not os.getenv("GITHUB_TOKEN"):
                raise ValueError("Configure JENKINS_APP_SLUG and GitHub Checks read access")
            # A failed Trigger can leave a live build without any handoff outputs.
            # Check all attempts of this run, including retries of an earlier plan.
            run, attempt = params["REQUEST_ID"].rsplit("-", 1)
            if attempt != "1" and retry_exists(client, sha, run + "-1", params["REQUEST_ID"]):
                raise RetryBusy(f"Jenkins request {params['REQUEST_ID']} already exists. Check Jenkins before retrying.")
            result = client.follow(params, cancelled, handoff=True)
            return 0 if result == "SUBMITTED" and not cancelled.is_set() else 1
        result = client.follow(params, cancelled)
        report(f"Result: **{result}**")
        return 0 if result == "SUCCESS" and not cancelled.is_set() else 1


def cli(entry):
    try:
        sys.exit(entry())
    except (OSError, ValueError, RuntimeError, KeyError, http.client.HTTPException) as error:
        detail = str(error)
        if ACTIONS:
            # Transport errors can contain controller addresses or response text.
            if isinstance(error, (OSError, http.client.HTTPException)):
                detail = type(error).__name__
            url = os.getenv("JENKINS_JOB_URL", "")
            if url:
                try:
                    host = urlsplit(url).hostname
                except ValueError:
                    host = None
                detail = detail.replace(url, "[Jenkins]")
                if host:
                    detail = detail.replace(host, "[Jenkins]")
        report(f"Jenkins bridge failed: {detail}")
        sys.exit(1)


if __name__ == "__main__":
    cli(lambda: run(handoff=sys.argv[1:] == ["--handoff"]))
