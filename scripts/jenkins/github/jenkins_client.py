"""Jenkins queue, build identity, transport and cancellation primitives."""

import base64
from contextlib import contextmanager
import http.client
import json
import os
import re
import signal
import time
from urllib.parse import urlencode, urlsplit

from reports.build_report import ACTIONS, report


class TemporaryFailure(RuntimeError):
    """An HTTP response that can be retried for a read, never for a submission."""


class Forbidden(RuntimeError):
    """The Jenkins identity cannot read an optional resource."""


class NotFound(RuntimeError):
    """The requested Jenkins resource is no longer available."""


TRANSIENT = (OSError, http.client.HTTPException, TemporaryFailure)


def jenkins_parameters(item):
    actions = item.get("actions") if isinstance(item, dict) else None
    if not isinstance(actions, list):
        return None
    actual = {}
    for action in actions:
        if not isinstance(action, dict) or "parameters" not in action:
            continue
        if not isinstance(action["parameters"], list):
            return None
        for param in action["parameters"]:
            if not isinstance(param, dict) or not isinstance(param.get("name"), str):
                return None
            name = param["name"]
            if name in actual and actual[name] != param.get("value"):
                return None
            actual[name] = param.get("value")
    return actual


class RetryBusy(RuntimeError):
    """Another attempt is still active in Jenkins."""


def dispatch_history(client):
    # Read the queue first so a request promoted to a build cannot slip between reads.
    fields = "actions[parameters[name,value]]"
    yield client.read(f"{client.root}/queue/api/json?tree=items[task[url],{fields}]")["items"], True

    # Range allBuilds rather than truncating history at the newest builds.
    size, start, oldest = 10, 0, None
    while True:
        tree = f"allBuilds[number,building,result,{fields}]%7B{start},{start + size}%7D"
        try:
            rows = client.read(f"{client.url.path}/api/json?tree={tree}", timeout=15)["allBuilds"]
        except TimeoutError as error:
            raise TimeoutError(f"Jenkins history read timed out at offset {start}") from error
        if not isinstance(rows, list) or len(rows) > size:
            raise RuntimeError("Invalid Jenkins history page")
        yield rows, False
        if len(rows) < size:
            return
        last = rows[-1].get("number")
        if type(last) is not int or (oldest is not None and last >= oldest):
            raise RuntimeError("Jenkins history pagination did not advance")
        oldest = last
        start += size


def retry_exists(client, sha, request, current, *, recover=False):
    run, first = request.rsplit("-", 1)
    pattern = re.compile(rf"ci:{re.escape(sha)}:{re.escape(run)}-([1-9][0-9]*):")
    for rows, queued in dispatch_history(client):
        for row in rows:
            if queued and not client.queued_here(row):
                continue
            params = jenkins_parameters(row)
            if params is None:
                raise RuntimeError("Cannot verify Jenkins retry parameters")
            match = pattern.match(params.get("CI_REF") or "")
            if not match or int(match[1]) < int(first):
                continue
            key = f"{run}-{match[1]}"
            if key == current:
                # A failed bootstrap produced a dispatch notice but no controller Check.
                if recover and not queued and row["building"] is False and row.get("result") == "FAILURE":
                    continue
                return True
            if queued or row["building"]:
                raise RetryBusy(f"Jenkins request {key} is queued or running. Wait for it before retrying.")
    return False


def matches(item, params):
    actual = jenkins_parameters(item)
    if actual is None:
        return False
    return params.items() <= actual.items()


class Cancellation:
    """Signal handlers must not acquire a lock held by the interrupted wait."""

    def __init__(self):
        self.requested = False

    @contextmanager
    def forward_signals(self):
        previous = {sig: signal.signal(sig, self.request) for sig in (signal.SIGINT, signal.SIGTERM)}
        try:
            yield
        finally:
            for sig, handler in previous.items():
                signal.signal(sig, handler)

    def checkpoint(self, params, queue_id, number, deadline=None):
        """Webhook dispatchers can suspend here. Direct clients keep polling."""

    def request(self, signum=None, frame=None):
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


class JenkinsClient:
    @classmethod
    def from_env(cls):
        internal = "" if ACTIONS else os.getenv("TGOSKITS_JENKINS_INTERNAL_URL", "").strip()
        return cls(os.environ["JENKINS_JOB_URL"], os.environ["JENKINS_USER"], os.environ["JENKINS_API_TOKEN"],
                   internal=internal)

    def __init__(self, job, user, token, *, internal=""):
        self.job = job.rstrip("/")
        self.url = urlsplit(self.job)
        url = self.url
        if (url.scheme not in ("http", "https") or not url.hostname or url.username is not None
                or url.query or url.fragment or "/job/" not in url.path):
            raise ValueError("Expected a Jenkins job URL without credentials or query parameters")
        if (ACTIONS and url.scheme != "https"
                and url.hostname not in ("127.0.0.1", "::1", "localhost")):
            raise ValueError("Remote CI requires an HTTPS JENKINS_JOB_URL")
        # Only change the transport. Keep public report links and queue paths stable.
        self.endpoint = url
        if internal:
            endpoint = urlsplit(internal)
            local = endpoint.scheme == "http" and endpoint.hostname in ("127.0.0.1", "::1", "localhost")
            if (not endpoint.hostname or endpoint.username is not None or endpoint.query or endpoint.fragment
                    or endpoint.path not in ("", "/") or (endpoint.scheme != "https" and not local)):
                raise ValueError("Expected an HTTPS or loopback Jenkins API origin")
            self.endpoint = endpoint
        self.root = url.path.split("/job/", 1)[0]
        auth = base64.b64encode(f"{user}:{token}".encode()).decode()
        self.headers = {"Authorization": "Basic " + auth}

    def request(self, path, params=None, *, cancel=False, timeout=30, reader=None):
        # Always use the configured controller, including for queue locations.
        connection = (http.client.HTTPSConnection if self.endpoint.scheme == "https"
                      else http.client.HTTPConnection)
        client = connection(self.endpoint.hostname, self.endpoint.port, timeout=2 if cancel else timeout)
        try:
            if params is None:
                client.request("GET", path, headers=self.headers)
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
            if params is None and response.status == 403:
                raise Forbidden("Jenkins returned HTTP 403")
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
        return self.read(path, cancelled=cancelled, timeout=3)

    def read(self, path, *, cancelled=None, timeout=10):
        # Retry only reads. A timeout during submission may mean a build is already running.
        cancelled = cancelled or Cancellation()
        for attempt in range(4):
            stopping = cancelled.is_set()
            try:
                return self.request(path, cancel=stopping, timeout=timeout)
            except TRANSIENT:
                if attempt == 3 or (stopping and attempt >= 1):
                    raise
                cancelled.wait(0.25 * 2**attempt)

    def queued_here(self, row):
        task = row.get("task")
        return (isinstance(task, dict) and isinstance(task.get("url"), str)
                and urlsplit(task["url"]).path.rstrip("/") == self.url.path)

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
            except Forbidden:
                # A known queue ID can still be verified against the job's builds.
                if key != "items" or expected_queue_id is None:
                    raise
            except (NotFound, *TRANSIENT):
                pass
            print(f"Jenkins {key} lookup unavailable during recovery", flush=True)
            return []

        for attempt in range(3):
            pending = [] if cancel_sent else lookup(queue, "items")
            recent = lookup(builds, "builds")
            started = [(row.get("queueId"), row.get("number")) for row in recent]
            queued = {row.get("id") for row in pending if self.queued_here(row)}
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

    def submit(self, params, cancelled):
        if cancelled.is_set():
            raise RuntimeError("Cancelled before Jenkins submission")
        try:
            location = self.request(self.url.path + "/buildWithParameters?delay=0sec", params, timeout=3)
        except TRANSIENT:
            location = ""
        match = re.fullmatch(re.escape(self.root) + r"/queue/item/([0-9]+)", location)
        if match:
            queue_id, number = int(match[1]), None
        else:
            report("Submission response unavailable. Looking up the original Jenkins request.")
            queue_id, number = self.recover_submission(params, cancelled)
        return self.wait_for_build(params, cancelled, queue_id, number)

    def wait_for_build(self, params, cancelled, queue_id, number):
        queue = f"{self.root}/queue/item/{queue_id}"
        print(f"Jenkins queue item {queue_id}", flush=True)
        queue_api = queue + "/api/json?tree=cancelled,executable[number]"
        cancel_deadline = None
        pending_retries = 2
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
                # The queue listing still confirms this exact request. Give the
                # item endpoint time to recover without repeating the submission.
                if not cancelled.is_set():
                    if not pending_retries:
                        raise RuntimeError(f"Build unconfirmed for Jenkins queue item {queue_id}. Check the request ID")
                    pending_retries -= 1
                    cancelled.wait(1)
                    continue
            else:
                pending_retries = 2
                if item.get("cancelled"):
                    raise RuntimeError("Jenkins queue item cancelled")
                if item.get("executable"):
                    number = int(item["executable"]["number"])
                    break
            if cancel_deadline is None:
                cancelled.checkpoint(params, queue_id, None)
            if cancel_deadline is not None:
                if time.monotonic() >= cancel_deadline:
                    raise RuntimeError(f"Cancellation unconfirmed for queue item {queue_id}")
                time.sleep(0.2)
            elif cancelled.wait(5):
                # A queue item may have acquired an executable during cancellation.
                cancel_deadline = time.monotonic() + 5
                self.request(f"{self.root}/queue/cancelItem?id={queue_id}", {}, cancel=True)
                print(f"Rechecking queue item {queue_id} after cancellation", flush=True)

        return queue_id, number
