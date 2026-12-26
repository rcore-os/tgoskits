"""Submit one CI selection and track the matching Jenkins build."""

import base64
import http.client
import json
import os
import re
import signal
import sys
import time
import uuid
from urllib.parse import urlencode, urlsplit

from board_result import junit_counts
from pipeline.layout import PROJECTS


class TemporaryFailure(RuntimeError):
    """An HTTP response that can be retried for a read, never for a submission."""


class NotFound(RuntimeError):
    """The requested Jenkins resource is no longer available."""


TRANSIENT = (OSError, http.client.HTTPException, TemporaryFailure)


def matches(item, params):
    actions = item.get("actions") if isinstance(item, dict) else None
    if not isinstance(actions, list):
        return False
    actual = {}
    for action in actions:
        if not isinstance(action, dict) or "parameters" not in action:
            continue
        if not isinstance(action["parameters"], list):
            return False
        for param in action["parameters"]:
            if not isinstance(param, dict) or not isinstance(param.get("name"), str):
                return False
            name = param["name"]
            if name in actual and actual[name] != param.get("value"):
                return False
            actual[name] = param.get("value")
    return params.items() <= actual.items()


def github_get(path, *, first_page=False):
    """Require complete results unless searching for a positive match."""
    repo = os.environ["GITHUB_REPOSITORY"]
    url = urlsplit(os.environ["GITHUB_API_URL"])
    if url.scheme == "https":
        connection = http.client.HTTPSConnection
    elif url.scheme == "http" and url.hostname in ("127.0.0.1", "::1"):
        connection = http.client.HTTPConnection
    else:
        raise ValueError("Expected an HTTPS GitHub API endpoint")
    client = connection(url.hostname, url.port, timeout=5)
    try:
        client.request("GET", f"{url.path.rstrip('/')}/repos/{repo}/{path}", headers={
            "Authorization": "Bearer " + os.environ["GITHUB_TOKEN"],
            "User-Agent": "tgoskits-jenkins",
            "Accept": "application/vnd.github+json",
        })
        response = client.getresponse()
        if response.status != 200 or (not first_page and 'rel="next"' in response.getheader("Link", "")):
            raise ValueError("Incomplete GitHub API response")
        return json.load(response)
    finally:
        client.close()


def branch_pulls(branch):
    """Look up open PRs for this same-repository branch."""
    repo = os.environ["GITHUB_REPOSITORY"]
    query = urlencode(dict(state="open", head=f"{repo.split('/')[0]}:{branch}", per_page=100))
    pulls = github_get(f"pulls?{query}")
    if not isinstance(pulls, list):
        raise ValueError("Invalid GitHub PR listing")
    return [pr for pr in pulls if pr["state"] == "open"
            and pr["head"]["ref"] == branch
            and pr["head"]["repo"]["full_name"] == repo and pr["base"]["repo"]["full_name"] == repo]


def successful_pushes(workflow, branch, commit=None):
    filters = dict(branch=branch, event="push", status="success", per_page=100)
    if commit:
        filters["head_sha"] = commit
    page = github_get(f"actions/workflows/{workflow}/runs?{urlencode(filters)}", first_page=True)
    for run in page["workflow_runs"]:
        if not isinstance(run, dict):
            continue
        sha = run.get("head_sha")
        if (run.get("head_branch") == branch and run.get("event") == "push"
                and run.get("conclusion") == "success" and isinstance(sha, str)
                and re.fullmatch("[0-9a-f]{40}", sha) and sha != "0" * 40
                and (not commit or sha == commit)):
            yield run


def earlier_clippy_base(branch, sha, before):
    # Only Clippy can use these snapshots; the other jobs still need full coverage.
    current = int(os.getenv("GITHUB_RUN_ID") or 0)
    if current:
        for run in successful_pushes("jenkins.yml", branch):
            run_id = run.get("id")
            if (isinstance(run_id, int) and 0 < run_id < current
                    and run["head_sha"] not in (sha, before)):
                return run["head_sha"]
    comparison = github_get(f"compare/dev...{sha}", first_page=True)
    fork = comparison["merge_base_commit"]["sha"]
    if not re.fullmatch("[0-9a-f]{40}", fork) or fork == sha:
        return None
    # A pending dev build must not hide changes since the last green ancestor.
    dev = list(successful_pushes("ci.yml", "dev"))
    if any(run["head_sha"] == fork for run in dev):
        return fork
    if dev:
        candidate = dev[0]["head_sha"]
        history = github_get(f"compare/{candidate}...{fork}", first_page=True)
        if history["status"] == "ahead" and history["merge_base_commit"]["sha"] == candidate:
            return candidate
    return None


def push_parameters(sha):
    ref = os.environ["GITHUB_REF"]
    full = {"CI_REF": ref}
    if not ref.startswith("refs/heads/"):
        return full
    try:
        branch = ref.removeprefix("refs/heads/")
        pulls = branch_pulls(branch)
        if any(pr["head"]["sha"] != sha for pr in pulls):
            # The PR index may still show the previous tip just after a push.
            time.sleep(1)
            pulls = branch_pulls(branch)
            if not pulls or any(pr["head"]["sha"] != sha for pr in pulls):
                report("PR head could not be confirmed after retry. Running full CI once.")
                return full
        if len(pulls) > 1:
            report("Multiple PR targets for this push. Running full CI once.")
            return full
        if pulls:
            pr = pulls[0]
            base = pr["base"]
            if not base["ref"] or not re.fullmatch("[0-9a-f]{40}", base["sha"]):
                raise ValueError("Invalid PR base")
            report(f"Push matches PR #{pr['number']}. Using the cumulative PR diff.")
            return dict(CI_EVENT="pull_request", SINCE_REF=base["sha"], BASE_REF=base["ref"])
    except (OSError, KeyError, TypeError, ValueError, http.client.HTTPException):
        report("Could not verify open PRs for this push. Running full CI once.")
        return full
    before = os.getenv("TEST_BASE_SHA", "")
    if re.fullmatch("[0-9a-f]{40}", before) and before != "0" * 40:
        try:
            if any(successful_pushes("jenkins.yml", branch, before)):
                params = dict(CI_REF=ref, SINCE_REF=before)
                if os.getenv("TEST_FORCED") == "true":
                    params["CLIPPY_TREE_BASE"] = before
                return params
            candidate = earlier_clippy_base(branch, sha, before)
            if candidate:
                report(f"Full Jenkins plan. Clippy comparison candidate: `{candidate}`.")
                return dict(CI_REF=ref, CLIPPY_TREE_BASE=candidate)
        except (OSError, KeyError, TypeError, ValueError, http.client.HTTPException):
            pass
        report("Previous push success not verified. Running full CI.")
    return full


def request_id(attempt=None):
    """Share one identity across the controller and observers of this attempt."""
    if os.getenv("GITHUB_ACTIONS") == "true" and os.getenv("GITHUB_RUN_ID"):
        key = "/".join((os.environ["GITHUB_REPOSITORY"], os.environ["GITHUB_RUN_ID"],
                        str(attempt) if attempt is not None else os.environ["GITHUB_RUN_ATTEMPT"]))
        return uuid.uuid5(uuid.NAMESPACE_URL, "https://github.com/" + key).hex
    return uuid.uuid4().hex


def parameters(selection, sha):
    if not re.fullmatch("[0-9a-f]{40}", sha):
        raise ValueError("Invalid revision")
    params = {"EXPECTED_SHA": sha, "REQUEST_ID": request_id()}
    if selection == "ci":
        event = os.getenv("GITHUB_EVENT_NAME", "workflow_dispatch")
        params["CI_EVENT"] = event
        if event == "pull_request":
            base = os.getenv("TEST_BASE_SHA", "")
            if not re.fullmatch("[0-9a-f]{40}", base):
                raise ValueError("Missing or invalid PR base revision")
            params.update(SINCE_REF=base, BASE_REF=os.environ["GITHUB_BASE_REF"])
        elif event == "push":
            params.update(push_parameters(sha))
    elif selection in ("cargo", "qemu", "qemu-standard", "sg2002", "visionfive2"):
        params["TEST_SCOPE"] = selection
    else:
        raise ValueError("Invalid test selection")
    return params


ACTIONS = os.getenv("GITHUB_ACTIONS") == "true" or bool(os.getenv("GITHUB_STEP_SUMMARY"))


def link(label, url):
    return label if ACTIONS else f"[{label}]({url})"


def report(message):
    print(message, flush=True)
    if os.getenv("GITHUB_STEP_SUMMARY"):
        with open(os.environ["GITHUB_STEP_SUMMARY"], "a", encoding="utf-8") as summary:
            print(message, file=summary)


def failure_label(detail):
    """Render only known JUnit fields. Never copy arbitrary console text into Markdown."""
    if not isinstance(detail, str):
        return ""
    labels = []
    infrastructure = {
        "checkout": "Git checkout failed",
        "plan restore": "plan restore failed",
        "xtask restore": "xtask restore failed",
        "check setup": "check setup failed",
        "xtask stash": "xtask stash failed",
    }
    stage = detail.partition(" [node=")[0].removeprefix("Infrastructure failure during ")
    if detail.startswith("Infrastructure failure during ") and stage in infrastructure:
        labels.append(infrastructure[stage])
    elif detail.startswith("check interrupted or timed out"):
        labels.append("interrupted or timed out")
    elif match := re.match(r"check failed \(exit ([0-9]{1,3})\)", detail):
        labels.append(f"exit {match[1]}")
    elif stage == "No board group executed":
        labels.append("no board group executed")
    elif detail.startswith("Board group failed"):
        labels.append("board group failed")
        if match := re.match(r"Board group failed \((SIGILL|SIGSEGV|SIGBUS|SIGFPE)\)", detail):
            labels.append(match[1])
    if "Invalid check results:" in detail:
        labels.append("invalid board report")
    if match := re.search(r" \[node=([A-Za-z0-9][A-Za-z0-9_.-]{0,62})\]$", detail):
        if not ACTIONS:
            labels.append(match[1])
    return " · ".join(labels)


def child_results(data):
    """Count JUnit cases separately from checks. A board can emit several groups."""
    total, bad, omitted = junit_counts(data)
    actual, executed, failures = set(), set(), {}
    count = failed = skipped = 0
    for suite in data["suites"]:
        for case in suite["cases"]:
            name, status = case["className"], case["status"]
            if not isinstance(name, str) or status not in ("PASSED", "FIXED", "FAILED", "REGRESSION", "SKIPPED"):
                raise ValueError("Invalid JUnit case")
            count += 1
            actual.add(name)
            if status == "SKIPPED":
                skipped += 1
            else:
                executed.add(name)
            if status in ("FAILED", "REGRESSION"):
                failed += 1
                failures.setdefault(name, set()).add(failure_label(case.get("errorDetails")))
    if (count, failed, skipped) != (total, bad, omitted):
        raise ValueError("Inconsistent JUnit cases")
    return total, bad, omitted, actual, executed, failures


class Jenkins:
    def __init__(self, job, user, token):
        self.job = job.rstrip("/")
        self.url = urlsplit(self.job)
        url = self.url
        if (url.scheme not in ("http", "https") or not url.hostname or url.username is not None
                or url.query or url.fragment or "/job/" not in url.path):
            raise ValueError("Expected a Jenkins job URL without credentials or query parameters")
        self.root = url.path.split("/job/", 1)[0]
        auth = base64.b64encode(f"{user}:{token}".encode()).decode()
        self.headers = {"Authorization": "Basic " + auth}

    def request(self, path, params=None, *, cancel=False, timeout=30, reader=None, compressed=False):
        # Always use the configured controller, including for queue locations.
        connection = (http.client.HTTPSConnection if self.url.scheme == "https"
                      else http.client.HTTPConnection)
        client = connection(self.url.hostname, self.url.port, timeout=2 if cancel else timeout)
        try:
            if params is None:
                headers = {**self.headers, "Accept-Encoding": "gzip"} if compressed else self.headers
                client.request("GET", path, headers=headers)
            else:
                client.request("POST", path, urlencode(params), {
                    **self.headers, "Content-Type": "application/x-www-form-urlencoded"
                })
            response = client.getresponse()
            if cancel and params is not None and response.status in (200, 204, 302, 303, 404, 409):
                return
            if params is not None and response.status == 201:
                return urlsplit(response.getheader("Location", "")).path.rstrip("/")
            if params is None and response.status == 200:
                if reader:
                    return reader(response)
                try:
                    return json.load(response)
                except (json.JSONDecodeError, UnicodeDecodeError) as error:
                    raise TemporaryFailure("Invalid JSON from Jenkins") from error
            if params is None and response.status == 404:
                raise NotFound(f"Jenkins returned HTTP 404 for {path}")
            error = TemporaryFailure if response.status in (408, 429, 500, 502, 503, 504) else RuntimeError
            raise error(f"Jenkins returned HTTP {response.status} for {path}")
        except TRANSIENT:
            if not cancel or params is None:
                raise
            # The stop may have reached Jenkins. Confirm via the original queue
            # item or verified build, never resubmit the mutation.
            print("Cancellation response lost. Checking Jenkins state.", flush=True)
        finally:
            client.close()

    def poll(self, path, cancelled):
        # Bound a pending GET so cancellation can run before the runner kills the step.
        # Only retry reads, never submit a second build on a timeout.
        for attempt in range(4):
            stopping = cancelled.is_set()
            try:
                return self.request(path, cancel=stopping, timeout=3)
            except TRANSIENT:
                if attempt == 3 or (stopping and attempt >= 1):
                    raise
                cancelled.wait(0.25 * 2**attempt)

    def recover_submission(self, params, cancelled, *, expected_queue_id=None, cancel_sent=False):
        # Search both sides of the transition after a lost POST response.
        fields = "actions[parameters[name,value]]"
        queue = f"{self.root}/queue/api/json?tree=items[id,task[url],{fields}]"
        builds = f"{self.url.path}/api/json?tree=builds[number,queueId,{fields}]%7B0,30%7D"

        def lookup(path, key):
            # Retry in the outer loop so a failed endpoint cannot exhaust
            # the cancellation window before we check the other endpoint.
            try:
                page = self.request(path, cancel=cancelled.is_set(), timeout=3)
                if isinstance(page, dict) and isinstance(page.get(key), list):
                    return [row for row in page[key] if matches(row, params)]
            except (NotFound, *TRANSIENT):
                pass
            print(f"Jenkins {key} lookup unavailable during recovery", flush=True)
            return []

        for attempt in range(3):
            pending = lookup(queue, "items") if expected_queue_id is None else []
            recent = lookup(builds, "builds")
            started = [(row.get("queueId"), row.get("number")) for row in recent]
            # Cancellation may arrive during the build lookup. Revalidate a known
            # pending item only when we can still act on it, never to restart polling.
            if expected_queue_id is not None and not started and not cancel_sent and cancelled.is_set():
                pending = lookup(queue, "items")
            queued = {row.get("id") for row in pending if isinstance(row.get("task"), dict)
                      and isinstance(row["task"].get("url"), str)
                      and urlsplit(row["task"]["url"]).path.rstrip("/") == self.url.path}
            if len(started) > 1 or len(queued | {qid for qid, _ in started}) > 1:
                raise RuntimeError("Ambiguous Jenkins submission. Check the request ID before retrying")
            if started or queued:
                qid, number = started[0] if started else (queued.pop(), None)
                if (type(qid) is not int or qid <= 0 or
                        (started and (type(number) is not int or number <= 0))):
                    raise RuntimeError("Invalid Jenkins submission identity")
                if expected_queue_id is not None and qid != expected_queue_id:
                    raise RuntimeError("Jenkins build does not match the original queue item")
                return qid, number
            if attempt < 2:
                # A cancellation during POST still needs the original request
                # to become visible before we can identify and stop it.
                time.sleep(0.5)
        if expected_queue_id is not None:
            raise RuntimeError(f"Build unconfirmed for Jenkins queue item {expected_queue_id}. Check the request ID")
        raise RuntimeError("Jenkins submission unconfirmed. Check the request ID before retrying")

    def child_progress(self, project, parent, request_id):
        """Read a bounded snapshot. Only the final reports determine the gate."""
        path = self.root + "/job/" + "/job/".join(project.split("/"))
        tree = "builds[number,building,result,actions[parameters[name,value],totalCount,failCount,skipCount]]%7B0,10%7D"
        data = self.request(f"{path}/api/json?tree={tree}", timeout=2)
        for item in data["builds"]:
            if not matches(item, {"REQUEST_ID": request_id, "PARENT_BUILD": str(parent)}):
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

    def print_progress(self, number, request_id, cancelled):
        print(f"Jenkins #{number} RUNNING", flush=True)
        for project in PROJECTS.values():
            if cancelled.is_set():
                break
            try:
                status = self.child_progress(project, number, request_id)
            except (KeyError, TypeError, ValueError, RuntimeError, *TRANSIENT):
                continue
            if status:
                print(f"  {status}", flush=True)

    def report_controller_failure(self, path):
        """Publish only known failure categories, never the controller text."""
        try:
            log = self.request(path + "/consoleText", timeout=3, reader=lambda response: response.read(1048576))
        except (RuntimeError, ValueError, *TRANSIENT):
            return
        log = log.rsplit(b"Checking out Revision ", 1)[-1]
        if b"Error cloning remote repo" not in log and b"Error fetching remote repo" not in log:
            return
        causes = []
        if b"GnuTLS recv error (-110)" in log:
            causes.append("TLS connection interrupted")
        if b"curl 28 Failed to connect" in log:
            causes.append("connection timed out")
        report("Git checkout failed" + (" · " + ", ".join(causes) if causes else ""))

    def report_children(self, path, result, parent_total, parent_failed):
        """Reconcile the plan, completed jobs and actual JUnit classes."""
        controller = self.job.removesuffix(self.url.path)
        if result != "SUCCESS" and not ACTIONS:
            report(f"[Jenkins console]({controller}{path}/console)")
        errors = (OSError, KeyError, TypeError, ValueError, RuntimeError, http.client.HTTPException)
        expected = {}
        try:
            plan = self.request(path + "/artifact/target/jenkins/report/selected-checks.json", timeout=3)
            for row in plan:
                project = PROJECTS[row["phase"]]
                if not re.fullmatch("[a-z0-9][a-z0-9-]*", row["id"]):
                    raise ValueError("Invalid check ID")
                expected.setdefault(project, set()).add("checks." + row["id"])
            if sum(map(len, expected.values())) != len(plan):
                raise ValueError("Duplicate check ID")
        except errors:
            expected = {}
        try:
            children = self.request(path + "/artifact/jenkins-children.json", timeout=3)
        except errors:
            children = {}
        if not isinstance(children, dict):
            children = {}
        if not expected and not children and result == "FAILURE":
            self.report_controller_failure(path)
        complete = 0
        passed = failed = skipped = 0
        only_preflight = False
        for project, number in children.items():
            if project not in PROJECTS.values() or type(number) is not int or number < 1:
                continue
            only_preflight = len(children) == 1 and project == PROJECTS["static"]
            child = self.root + "/job/" + "/job/".join(project.split("/")) + f"/{number}"
            title = link(f"{project.rsplit('/', 1)[1]} #{number}", f"{controller}{child}/console")
            try:
                tree = "totalCount,passCount,failCount,skipCount,suites[cases[className,status,errorDetails]]"
                data = self.request(f"{child}/testReport/api/json?tree={tree}", timeout=3)
                total, bad, omitted, actual, executed, failures = child_results(data)
            except errors:
                report(f"- {title} · JUnit unavailable or inconsistent")
                continue
            report(f"- {title} · {total - bad - omitted} passed, {bad} failed, {omitted} skipped")
            if result == "SUCCESS" and (bad or executed != actual):
                raise RuntimeError("Jenkins SUCCESS conflicts with child test results")
            if actual == expected.get(project):
                complete += 1
            else:
                report("  - Check IDs differ from the selected plan.")
                missing = expected.get(project, set()) - actual
                if missing:
                    report("  - Missing check reports for " + ", ".join(sorted(missing)))
            passed += total - bad - omitted
            failed += bad
            skipped += omitted
            for name in sorted(failures.keys() & expected.get(project, set())):
                check = name.removeprefix("checks.")
                labels = sorted(failures[name] - {""})
                suffix = " · " + ", ".join(labels) if labels else ""
                log = link(f"`{check}`", f"{controller}{child}/artifact/target/jenkins/checks/{check}/test.log")
                report(f"  - {log}{suffix}")
        if complete and complete == len(children) == len(expected) == parent_total:
            report(f"**Checks and board groups** · {passed} passed, {failed} failed, {skipped} skipped")
        elif (result == "FAILURE" and parent_total == parent_failed == 1 and only_preflight
              and len(expected) > 1 and PROJECTS["static"] in expected):
            # The parent records the gate even if Preflight failed before publishing JUnit.
            count = len(expected) - 1
            noun = "pipeline" if count == 1 else "pipelines"
            report(f"Preflight failed. {count} downstream {noun} did not run.")
            report("Blocked by Preflight · " + ", ".join(sorted(
                project.rsplit("/", 1)[1] for project in expected if project not in children)))
        else:
            message = (f"Incomplete child reports (planned {len(expected)}, parent {parent_total}, "
                       f"listed {len(children)}, verified {complete}).")
            if result == "SUCCESS":
                raise RuntimeError(message)
            report(message)

    def follow(self, params, cancelled):
        if cancelled.is_set():
            raise RuntimeError("Cancelled before Jenkins submission")
        try:
            location = self.request(self.url.path + "/buildWithParameters", params, timeout=3)
        except TRANSIENT:
            location = ""
        match = re.fullmatch(re.escape(self.root) + r"/queue/item/([0-9]+)", location)
        if match:
            queue_id, number = int(match[1]), None
        else:
            report("Submission response unavailable. Looking up the original Jenkins request.")
            queue_id, number = self.recover_submission(params, cancelled)
        queue = f"{self.root}/queue/item/{queue_id}"
        print(f"Jenkins queue item {queue_id}", flush=True)
        queue_api = queue + "/api/json?tree=cancelled,executable[number]"
        cancel_deadline = None
        while number is None:
            try:
                item = self.poll(queue_api, cancelled)
            except (NotFound, *TRANSIENT):
                # A queue cancellation can race with Jenkins starting the build.
                # Send it at most once, then look for the original executable.
                if cancelled.is_set() and cancel_deadline is None:
                    cancel_deadline = time.monotonic() + 5
                    self.request(f"{self.root}/queue/cancelItem?id={queue_id}", {}, cancel=True)
                report(f"Queue item {queue_id} unavailable. Looking up the original Jenkins build.")
                _, number = self.recover_submission(
                    params, cancelled, expected_queue_id=queue_id, cancel_sent=cancel_deadline is not None
                )
                if number is not None:
                    break
            else:
                if item.get("cancelled"):
                    raise RuntimeError("Jenkins queue item cancelled")
                if item.get("executable"):
                    number = int(item["executable"]["number"])
                    break
            if cancel_deadline is not None:
                if time.monotonic() >= cancel_deadline:
                    raise RuntimeError(f"Cancellation unconfirmed for queue item {queue_id}")
                time.sleep(0.2)
            elif cancelled.wait(5):
                # A queue item may have acquired an executable during cancellation.
                cancel_deadline = time.monotonic() + 5
                self.request(f"{self.root}/queue/cancelItem?id={queue_id}", {}, cancel=True)
                print(f"Rechecking queue item {queue_id} after cancellation", flush=True)

        path = f"{self.url.path}/{number}"
        tree = "queueId,result,building,actions[parameters[name,value],totalCount,failCount,skipCount]"
        verified = False
        stop_requested = False
        next_progress = 0
        while True:
            try:
                build = self.poll(f"{path}/api/json?tree={tree}", cancelled)
            except TRANSIENT:
                if verified and cancelled.is_set():
                    if not stop_requested:
                        self.request(path + "/stop", {}, cancel=True)
                    raise RuntimeError(f"Stop requested but unconfirmed for Jenkins build #{number}")
                raise
            if build.get("queueId") != queue_id or not matches(build, params):
                raise RuntimeError("Jenkins build does not match the submitted request")
            if not verified:
                report(link(f"Jenkins #{number}", f"{self.job}/{number}/"))
                verified = True
            if not build["building"] and build["result"]:
                result = build["result"]
                if cancelled.is_set():
                    raise RuntimeError(f"Jenkins build #{number} finished with {result} during cancellation")
                reports = [a for a in build["actions"] if a and "failCount" in a]
                counts = reports[0] if len(reports) == 1 else {}
                try:
                    if any(counts.get(k) is None for k in ("totalCount", "failCount", "skipCount")):
                        counts = self.request(
                            f"{path}/testReport/api/json?tree=totalCount,passCount,failCount,skipCount", timeout=3
                        )
                    total, failed, skipped = junit_counts(counts)
                except (RuntimeError, ValueError, *TRANSIENT):
                    if result == "SUCCESS":
                        raise
                    self.report_children(path, result, None, None)
                    return result
                junit = link("Pipeline JUnit", f"{self.job}/{number}/testReport/")
                report(f"{junit} · "
                       f"{total} total, {failed} failed, {skipped} skipped")
                if result == "SUCCESS":
                    # A fallback testReport must not hide errors already seen in the build actions.
                    if failed or any(a.get("failCount") for a in reports):
                        raise RuntimeError("Jenkins returned SUCCESS with failed tests")
                    # Parent cases represent selected pipelines. Only board groups
                    # within a child are allowed to be partially skipped.
                    if skipped or any(a.get("skipCount") for a in reports):
                        raise RuntimeError("Jenkins skipped a selected pipeline")
                if result in ("SUCCESS", "FAILURE", "UNSTABLE"):
                    self.report_children(path, result, total, failed)
                return result
            if ACTIONS and not cancelled.is_set() and time.monotonic() >= next_progress:
                self.print_progress(number, params["REQUEST_ID"], cancelled)
                next_progress = time.monotonic() + 60
            if stop_requested:
                if time.monotonic() >= cancel_deadline:
                    raise RuntimeError(f"Stop requested but unconfirmed for Jenkins build #{number}")
                time.sleep(0.2)
            elif cancelled.wait(15):
                cancel_deadline = cancel_deadline or time.monotonic() + 5
                self.request(path + "/stop", {}, cancel=True)
                stop_requested = True
                print(f"Requested stop of Jenkins build #{number}", flush=True)


class Cancellation:
    """Signal handlers must not acquire a lock held by the interrupted wait."""

    def __init__(self):
        self.requested = False

    def request(self, signum, frame):
        self.requested = True

    def is_set(self):
        return self.requested

    def wait(self, timeout):
        deadline = time.monotonic() + timeout
        while not self.requested:
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                break
            time.sleep(min(remaining, 0.1))
        return self.requested


def run():
    required = ("JENKINS_JOB_URL", "JENKINS_USER", "JENKINS_API_TOKEN", "TEST_SHA", "TEST_SELECTION")
    missing = [key for key in required if not os.getenv(key)]
    if missing:
        raise ValueError("Missing configuration: " + ", ".join(missing))
    selection = os.environ["TEST_SELECTION"]
    sha = os.environ["TEST_SHA"]
    params = parameters(selection, sha)
    client = Jenkins(os.environ["JENKINS_JOB_URL"], os.environ["JENKINS_USER"],
                     os.environ["JENKINS_API_TOKEN"])
    cancelled = Cancellation()
    for sig in (signal.SIGINT, signal.SIGTERM):
        signal.signal(sig, cancelled.request)
    report(f"### {selection} · `{sha}`")
    report(f"Jenkins request ID: `{params['REQUEST_ID']}`")
    if selection == "qemu-standard":
        report("Standard QEMU scope excludes LoongArch LVZ checks.")
    result = client.follow(params, cancelled)
    report(f"Result: **{result}**")
    return 0 if result == "SUCCESS" and not cancelled.is_set() else 1


if __name__ == "__main__":
    try:
        sys.exit(run())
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
