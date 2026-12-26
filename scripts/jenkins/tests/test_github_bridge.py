"""Exercise the bridge against a local Jenkins API without a controller."""

import json
import os
from pathlib import Path
import runpy
import signal
import subprocess
import sys
import tempfile
import threading
import unittest
from http.server import BaseHTTPRequestHandler, HTTPServer
from unittest.mock import patch
from urllib.parse import parse_qsl, urlsplit

SCRIPT = Path(__file__).resolve().parents[1] / "github_bridge.py"
JOB = "/ci/job/tests"
SHA = "a" * 40
QUEUE_RACES = ("race", "stale-race", "missing-item-race", "missing-item-wrong",
               "queue-outage", "queue-outage-after-cancel")


def cancellable_bridge():
    """Allow the parent to invoke the registered handler when Docker denies kill(2)."""
    def forward():
        data = os.read(0, 1)
        if data:
            signal.getsignal(data[0])(data[0], None)

    threading.Thread(target=forward, daemon=True).start()
    sys.path.insert(0, str(SCRIPT.parent))
    runpy.run_path(str(SCRIPT), run_name="__main__")


class Handler(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def do_POST(self):
        if self.path == JOB + "/buildWithParameters":
            self.server.submissions += 1
            data = self.rfile.read(int(self.headers["Content-Length"]))
            self.server.params = dict(parse_qsl(data.decode()))
            if self.server.case.startswith("lost-submit"):
                if self.server.case.startswith("lost-submit-cancel"):
                    self.server.ready.set()
                    self.server.cancel_sent.wait(3)
                self.close_connection = True
                return
            self.send_response(201)
            self.send_header("Location", "/ci/queue/item/7/")
        else:
            self.server.stops.append(self.path)
            if self.server.case == "lost-ack":
                self.close_connection = True
                return
            self.send_response(409 if self.server.case == "race" and "cancelItem" in self.path else 302)
        self.end_headers()

    def do_GET(self):
        case = self.server.case
        if case == "checkout-error" and self.path == JOB + "/11/consoleText":
            self.send_response(200)
            self.end_headers()
            self.wfile.write(b"ERROR: Error cloning remote repo 'origin'\n"
                             b"private.example GnuTLS recv error (-110)\n"
                             b"curl 28 Failed to connect to private.example port 443\nFinished: FAILURE\n")
            return
        if case == "checkout-error" and ("/artifact/" in self.path or "/testReport/" in self.path):
            self.send_error(404)
            return
        if self.path.startswith("/repos/example/project/pulls?"):
            self.server.queries.append((dict(parse_qsl(urlsplit(self.path).query)),
                                        self.headers.get("Authorization")))
            if self.server.pulls is None:
                self.send_error(503)
                return
            response = self.server.pulls
            if isinstance(response, tuple):
                response = response[len(self.server.queries) - 1]
        elif self.path.startswith("/repos/example/project/actions/workflows/jenkins.yml/runs?"):
            response = {"workflow_runs": [dict(head_branch="topic", head_sha="c" * 40,
                                               event="push", conclusion="success")]}
        elif self.path.startswith("/ci/queue/api/json?") or self.path.startswith(JOB + "/api/json?"):
            def actions(params):
                return [{"parameters": [{"name": k, "value": v} for k, v in params.items()]}]

            other = dict(self.server.params, REQUEST_ID="other")
            if self.path.startswith("/ci/queue/"):
                if case == "lost-submit-cancel-queue-outage":
                    if self.server.queue_reply is None:
                        self.send_error(503)
                    else:
                        self.send_response(200)
                        self.end_headers()
                        self.wfile.write(self.server.queue_reply)
                    return
                task = {"url": "http://localhost" + JOB + "/"}
                items = [dict(id=5, task={}), dict(id=6, task=task, actions=actions(other))]
                if case in ("lost-submit-queue", "missing-item-pending", "recover-cancel", "recover-cancel-build-outage"):
                    items.append(dict(id=7, task=task, actions=actions(self.server.params)))
                if case == "recover-cancel-wrong":
                    items.append(dict(id=8, task=task, actions=actions(self.server.params)))
                response = {"items": items}
            else:
                builds = [dict(number=10, queueId=6, actions=actions(other))]
                self.server.lookups += 1
                visible = case not in ("lost-submit-queue", "lost-submit-cancel-missing", "missing-item-pending")
                if case.startswith("recover-cancel"):
                    self.server.ready.set()
                    self.server.cancel_sent.wait(3)
                    if case == "recover-cancel-build-outage":
                        self.send_error(503)
                        return
                    visible = False
                delayed = case in ("lost-submit-cancel", "missing-item-race")
                if visible and (not delayed or self.server.lookups > 1):
                    builds.append(dict(number=11, queueId=8 if case == "missing-item-wrong" else 7,
                                       actions=actions(self.server.params)))
                if case == "lost-submit-ambiguous":
                    builds.append(dict(number=12, queueId=8, actions=actions(self.server.params)))
                response = {"builds": builds}
        elif self.path == JOB + "/11/artifact/jenkins-children.json":
            if case == "no-children":
                self.send_error(404)
                return
            response = {"TGOSKits/ArceOS/tgoskits-arceos": 7}
            if case != "partial":
                response["TGOSKits/Common/tgoskits-workspace"] = 12
            if case.startswith("preflight-"):
                response = {"TGOSKits/Common/tgoskits-preflight": 6}
        elif self.path == JOB + "/11/artifact/target/jenkins/report/selected-checks.json":
            response = [{"id": "driver-smoke", "phase": "arceos"}]
            response.extend({"id": name, "phase": "workspace"} for name in ("lint", "std", "api"))
            if case.startswith("preflight-"):
                response.append({"id": "check-public-api-docs", "phase": "static"})
            if case == "preflight-partial":
                response.append({"id": "formatting", "phase": "static"})
        elif self.path.startswith("/ci/job/TGOSKits/job/Common/job/tgoskits-preflight/6/testReport/api/json?"):
            if case == "preflight-no-junit":
                self.send_error(404)
                return
            failure = {"className": "checks.check-public-api-docs", "status": "FAILED"}
            if "errorDetails" in self.path:
                failure["errorDetails"] = "check failed (exit 1) [node=qcls1-04]"
                if case == "preflight-partial":
                    failure["errorDetails"] = "Infrastructure failure during checkout [node=qcls1-04]"
            response = {"passCount": 0, "failCount": 1, "skipCount": 0, "suites": [{"cases": [failure]}]}
        elif self.path.startswith("/ci/job/TGOSKits/job/ArceOS/job/tgoskits-arceos/7/testReport/api/json?"):
            failed = case in ("FAILURE", "child-failed", "UNSTABLE")
            cases = [{"className": "checks.driver-smoke", "status": "SKIPPED"},
                     {"className": "checks.driver-smoke", "status": "PASSED"}]
            if failed:
                cases.append({"className": "checks.driver-smoke", "status": "REGRESSION",
                              "errorDetails": "check interrupted or timed out. Invalid check results: "
                                              "private debug text [node=qcls2-01]"})
                if case == "UNSTABLE":
                    cases[-1]["errorDetails"] = "Board group failed (SIGILL) [node=qcls2-01]"
            response = {"passCount": 1, "failCount": int(failed), "skipCount": 1,
                        "suites": [{"cases": cases}]}
        elif self.path.startswith("/ci/job/TGOSKits/job/Common/job/tgoskits-workspace/12/testReport/api/json?"):
            if case in ("FAILURE", "child-404"):
                self.send_error(404)
                return
            keys = ["lint", "std", "api"]
            if case == "wrong-check":
                keys[-1] = "unplanned"
            cases = [{"className": "checks." + key, "status": "PASSED"} for key in keys]
            response = {"passCount": 3, "failCount": 0, "skipCount": 0, "suites": [{"cases": cases}]}
        elif self.path.startswith("/ci/queue/item/7/api/json?"):
            if case.startswith("recover-cancel") and not self.server.stops:
                self.send_error(503)
                return
            if case == "queue-outage" or (case == "queue-outage-after-cancel" and self.server.stops):
                self.server.ready.set()
                self.server.cancel_sent.wait(3)
                self.send_error(503)
                return
            if case in ("waiting", *QUEUE_RACES) and not self.server.stops:
                response = {}
                self.server.ready.set()
            elif case.startswith("missing-item"):
                self.send_error(404)
                return
            elif case in ("waiting", "recover-cancel", "recover-cancel-build-outage"):
                response = {"cancelled": True}
            else:
                response = {"executable": {"number": 11}}
        elif self.path.startswith(JOB + "/11/api/json?"):
            if case == "cancel-read" and not self.server.ready.is_set():
                self.server.ready.set()
                self.server.cancel_sent.wait(3)
                self.close_connection = True
                return
            if case == "read-503" and not self.server.ready.is_set():
                self.server.ready.set()
                self.send_error(503)
                return
            if case == "cancel-outage" and self.server.ready.is_set():
                self.close_connection = True
                return
            params = self.server.params.copy()
            if case == "stale-race":
                params["REQUEST_ID"] = "other"
            if case in params:
                params[case] = "stale"
            response = {
                "queueId": 8 if case in ("wrong-queue", "missing-item-wrong") else 7,
                "actions": [{"totalCount": 2, "skipCount": 0, "failCount": int(case == "failed-tests")}, {"parameters": [
                    {"name": key, "value": value} for key, value in params.items()
                ]}],
                "building": case in ("running", *QUEUE_RACES, "lost-ack", "cancel-read",
                                     "cancel-outage", "lost-submit-cancel", "lost-submit-cancel-queue-outage"),
                "result": case if case in ("FAILURE", "UNSTABLE", "ABORTED") else "SUCCESS",
            }
            if case == "checkout-error":
                response.update(result="FAILURE")
                response["actions"].pop(0)
            if case in ("null-total", "no-report"):
                response["actions"][0] = {"totalCount": None, "failCount": 0, "skipCount": 0}
            if case == "skipped-pipeline":
                response["actions"][0].update(totalCount=None, skipCount=1)
            if case.startswith("preflight-"):
                response.update(result="FAILURE")
                response["actions"][0].update(totalCount=None if case == "preflight-null-total" else 1,
                                               failCount=int(case != "preflight-conflict"))
            if JOB + "/11/stop" in self.server.stops:
                response.update(building=False, result="ABORTED")
            if case in ("running", "lost-ack", "cancel-outage"):
                self.server.ready.set()
        elif self.path.startswith(JOB + "/11/testReport/api/json?"):
            response = {} if case == "no-report" else {"passCount": 2, "skipCount": 0, "failCount": 0}
            if case == "preflight-null-total":
                response.update(passCount=0, failCount=1)
        else:
            self.send_error(404)
            return
        self.send_response(200)
        self.end_headers()
        self.wfile.write(json.dumps(response).encode())


class BridgeTest(unittest.TestCase):
    def execute(self, case, selection="cargo", *, pulls=None, queue_reply=None, **inputs):
        with HTTPServer(("127.0.0.1", 0), Handler) as server:
            server.case = case
            server.submissions = 0
            server.lookups = 0
            server.queue_reply = queue_reply
            server.pulls = pulls
            server.queries = []
            server.ready = threading.Event()
            server.cancel_sent = threading.Event()
            server.stops = []
            worker = threading.Thread(target=server.serve_forever, args=(0.01,))
            worker.start()
            env = dict(
                PATH=os.environ["PATH"], TEST_SELECTION=selection, TEST_SHA=SHA,
                GITHUB_REPOSITORY="example/project", GITHUB_TOKEN="github-local",
                GITHUB_API_URL=f"http://127.0.0.1:{server.server_port}",
                JENKINS_JOB_URL=f"http://127.0.0.1:{server.server_port}{JOB}/",
                JENKINS_USER="test", JENKINS_API_TOKEN="local", **inputs,
            )
            cancellation = case.startswith(("lost-submit-cancel", "recover-cancel")) or case in (
                "waiting", "running", *QUEUE_RACES, "lost-ack", "cancel-read", "cancel-outage")
            args = ["-c", "from test_github_bridge import cancellable_bridge; cancellable_bridge()"] if cancellation else [SCRIPT]
            proc = subprocess.Popen([sys.executable, *args], cwd=Path(__file__).parent, env=env,
                                    stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)
            try:
                forward = None
                if cancellation:
                    self.assertTrue(server.ready.wait(5))
                    sig = signal.SIGTERM if case == "race" else signal.SIGINT
                    try:
                        proc.send_signal(sig)
                    except PermissionError:
                        forward = chr(sig)
                    server.cancel_sent.set()
                output, _ = proc.communicate(input=forward, timeout=5)
            finally:
                server.shutdown()
                worker.join()
                if proc.poll() is None:
                    proc.kill()
                    proc.communicate()
            success = ("SUCCESS", "null-total", "read-503", "lost-submit-build", "lost-submit-queue", "missing-item")
            self.assertEqual(proc.returncode, 0 if case in success else 1, output)
            self.assertEqual(server.submissions, 1)
            if inputs.get("GITHUB_EVENT_NAME") == "push":
                self.assertEqual(len(server.queries), len(pulls) if isinstance(pulls, tuple) else 1)
                query, auth = server.queries[0]
                self.assertEqual(auth, "Bearer github-local")
                self.assertEqual(query["head"], "example:topic")
                self.assertEqual(query["state"], "open")
            else:
                self.assertFalse(server.queries)
            self.assertEqual(server.params["EXPECTED_SHA"], SHA)
            self.assertRegex(server.params["REQUEST_ID"], "^[a-f0-9]{32}$")
            return server.params, server.stops, output

    def test_routes_and_result(self):
        for selection in ("cargo", "qemu", "qemu-standard", "sg2002", "visionfive2"):
            with self.subTest(selection=selection):
                params, stops, output = self.execute("SUCCESS", selection)
                self.assertEqual(params["TEST_SCOPE"], selection)
                self.assertNotIn("BOARD", params)
                self.assertFalse(stops)
                self.assertIn("Jenkins #11", output)
                self.assertIn("2 total, 0 failed, 0 skipped", output)
        for result in ("FAILURE", "UNSTABLE", "ABORTED"):
            self.assertIn(result, self.execute(result)[2])

    def test_early_checkout_failure(self):
        _, _, output = self.execute("checkout-error", "ci", GITHUB_ACTIONS="true")
        self.assertIn("Git checkout failed", output)
        self.assertIn("TLS connection interrupted", output)
        self.assertIn("connection timed out", output)
        self.assertNotIn("private.example", output)

    def test_actions_reports_without_internal_links(self):
        with tempfile.TemporaryDirectory() as directory:
            summary = Path(directory) / "summary"
            _, _, output = self.execute("preflight-failed", "ci", GITHUB_ACTIONS="true",
                                        GITHUB_STEP_SUMMARY=str(summary))
            for text in (output, summary.read_text()):
                self.assertIn("Jenkins #11", text)
                self.assertIn("tgoskits-preflight #6", text)
                self.assertIn("check-public-api-docs", text)
                self.assertNotIn("127.0.0.1", text)
                self.assertNotIn("qcls1-04", text)

        _, _, output = self.execute("preflight-partial", "ci", GITHUB_ACTIONS="true")
        self.assertIn("Git checkout failed", output)
        self.assertNotIn("qcls1-04", output)

    def test_progress_matches_request_and_parent(self):
        sys.path.insert(0, str(SCRIPT.parent))
        try:
            client = runpy.run_path(str(SCRIPT))["Jenkins"]("https://example.org/job/ci", "u", "t")
        finally:
            sys.path.pop(0)
        def child(number, request, parent):
            return {"number": number, "building": True, "actions": [
                {"parameters": [{"name": "REQUEST_ID", "value": request},
                                {"name": "PARENT_BUILD", "value": parent}]},
                {"totalCount": 3, "failCount": 1, "skipCount": 0}]}
        client.request = lambda path, timeout: {"builds": [
            child(9, "other", "11"), child(8, "current", "12"), child(7, "current", "11")]}
        self.assertEqual(client.child_progress("TGOSKits/Common/tgoskits-workspace", 11, "current"),
                         "tgoskits-workspace #7 RUNNING · 2 passed, 1 failed, 0 skipped")

    def test_failure_reports_only_failed_checks_with_a_console_fallback(self):
        _, _, success = self.execute("SUCCESS", "ci")
        self.assertIn("4 passed, 0 failed, 1 skipped", success)
        _, _, gated = self.execute("preflight-failed", "ci")
        self.assertIn("Preflight failed", gated)
        self.assertIn("2 downstream pipelines did not run", gated)
        self.assertIn("/checks/check-public-api-docs/test.log", gated)
        self.assertIn("qcls1-04", gated)
        self.assertIn("exit 1", gated)
        self.assertIn("tgoskits-workspace", gated)
        self.assertIn("tgoskits-arceos", gated)
        self.assertNotIn("Incomplete child reports", gated)
        self.assertIn("**FAILURE**", gated)
        _, _, partial = self.execute("preflight-partial", "ci")
        self.assertIn("Git checkout failed · qcls1-04", partial)
        self.assertIn("Missing check reports", partial)
        self.assertIn("formatting", partial)
        self.assertIn("2 downstream pipelines did not run", partial)
        self.assertNotIn("**Checks and board groups**", partial)
        for case in ("preflight-no-junit", "preflight-null-total"):
            with self.subTest(case=case):
                _, _, blocked = self.execute(case, "ci")
                self.assertIn("2 downstream pipelines did not run", blocked)
                self.assertIn("/tgoskits-preflight/6/console", blocked)
                self.assertNotIn("**Checks and board groups**", blocked)
                if case == "preflight-no-junit":
                    self.assertIn("JUnit unavailable", blocked)
        _, _, conflict = self.execute("preflight-conflict", "ci")
        self.assertIn("Incomplete child reports", conflict)
        self.assertNotIn("Blocked by Preflight", conflict)
        _, _, output = self.execute("FAILURE")
        self.assertIn("1 passed, 1 failed, 1 skipped", output)
        self.assertIn("interrupted or timed out", output)
        self.assertIn("invalid board report", output)
        self.assertIn("qcls2-01", output)
        self.assertNotIn("private debug text", output)
        self.assertIn("board group failed · SIGILL · qcls2-01", self.execute("UNSTABLE")[2])
        self.assertIn("Incomplete child reports", output)
        child = "/ci/job/TGOSKits/job/ArceOS/job/tgoskits-arceos/7"
        self.assertIn(child + "/artifact/target/jenkins/checks/driver-smoke/test.log", output)
        self.assertNotIn("/checks/pass/", output)
        self.assertNotIn("invalid/../other", output)
        self.assertIn("/ci/job/TGOSKits/job/Common/job/tgoskits-workspace/12/console", output)
        self.assertIn("**FAILURE**", output)

    def test_controller_receives_pr_base_without_legacy_scope(self):
        params, _, _ = self.execute("SUCCESS", "ci", GITHUB_EVENT_NAME="pull_request",
                                    TEST_BASE_SHA="b" * 40, GITHUB_BASE_REF="jenkins-test")
        self.assertEqual(params["SINCE_REF"], "b" * 40)
        self.assertEqual(params["CI_EVENT"], "pull_request")
        self.assertEqual(params["BASE_REF"], "jenkins-test")
        self.assertNotIn("TEST_SCOPE", params)

    def test_forced_push_requires_verified_branch_and_commit(self):
        sys.path.insert(0, str(SCRIPT.parent))
        try:
            import github_bridge as bridge
        finally:
            sys.path.pop(0)
        ref, before = "refs/heads/topic", "c" * 40
        ok = dict(head_sha=before, head_branch="topic", event="push", conclusion="success")
        with (patch.dict(os.environ, TEST_BASE_SHA=before, TEST_FORCED="true", GITHUB_REF=ref),
              patch.object(bridge, "branch_pulls", return_value=[]),
              patch.object(bridge, "github_get") as get):
            get.return_value = dict(workflow_runs=[ok])
            self.assertEqual(bridge.push_parameters(SHA), dict(CI_REF=ref, SINCE_REF=before, CLIPPY_TREE_BASE=before))
            for wrong in (dict(head_sha=SHA), dict(head_branch="dev"), dict(event="pull_request"),
                          dict(conclusion="cancelled")):
                get.return_value = dict(workflow_runs=[dict(ok, **wrong)])
                self.assertEqual(bridge.push_parameters(SHA), dict(CI_REF=ref))
            older, fork = "d" * 40, "e" * 40
            recent = dict(workflow_runs=[
                dict(ok, head_sha=SHA, id=99),
                dict(ok, head_sha=older, id=101),
                dict(ok, head_sha=older, id=97),
            ])
            empty = dict(workflow_runs=[])
            with patch.dict(os.environ, GITHUB_RUN_ID="100"):
                get.side_effect = [empty, recent]
                self.assertEqual(bridge.push_parameters(SHA), dict(CI_REF=ref, CLIPPY_TREE_BASE=older))
                for conclusion in ("success", "cancelled"):
                    get.side_effect = [
                        empty, empty, dict(merge_base_commit=dict(sha=fork)),
                        dict(workflow_runs=[dict(ok, head_branch="dev", head_sha=fork,
                                                 conclusion=conclusion)]),
                    ]
                    expected = dict(CI_REF=ref)
                    if conclusion == "success":
                        expected["CLIPPY_TREE_BASE"] = fork
                    self.assertEqual(bridge.push_parameters(SHA), expected)
                for status in ("ahead", "diverged"):
                    get.side_effect = [
                        empty, empty, dict(merge_base_commit=dict(sha=fork)),
                        dict(workflow_runs=[dict(ok, head_branch="dev", head_sha=older)]),
                        dict(status=status, merge_base_commit=dict(sha=older)),
                    ]
                    expected = dict(CI_REF=ref)
                    if status == "ahead":
                        expected["CLIPPY_TREE_BASE"] = older
                    self.assertEqual(bridge.push_parameters(SHA), expected)
            with patch.dict(os.environ, TEST_FORCED="false", GITHUB_RUN_ID="100"):
                get.side_effect = [dict(workflow_runs=[dict(ok, conclusion="cancelled")]), recent]
                self.assertEqual(bridge.push_parameters(SHA), dict(CI_REF=ref, CLIPPY_TREE_BASE=older))
                get.side_effect = OSError()
                self.assertEqual(bridge.push_parameters(SHA), dict(CI_REF=ref))
            get.side_effect = OSError()
            self.assertEqual(bridge.push_parameters(SHA), dict(CI_REF=ref))

    def test_push_prefers_the_matching_open_pr(self):
        def submit(pulls):
            params, _, _ = self.execute("SUCCESS", "ci", pulls=pulls, GITHUB_EVENT_NAME="push",
                                        GITHUB_REF="refs/heads/topic", TEST_BASE_SHA="c" * 40)
            return params

        repo = {"full_name": "example/project"}
        head = dict(repo=repo, ref="topic", sha=SHA)
        pr = dict(number=17, state="open", head=head, base=dict(repo=repo, ref="dev", sha="b" * 40))
        stale = dict(pr, head=dict(head, sha="f" * 40))
        unrelated = [
            dict(pr, state="closed"),
            dict(pr, head=dict(head, ref="other")),
            dict(pr, head=dict(head, repo={"full_name": "fork/project"})),
        ]
        params = submit([*unrelated, pr])
        self.assertEqual(params["CI_EVENT"], "pull_request")
        self.assertEqual(params["BASE_REF"], "dev")
        self.assertEqual(params["SINCE_REF"], "b" * 40)
        self.assertNotIn("CI_REF", params)
        refreshed = submit(([stale], [pr]))
        self.assertEqual(refreshed["CI_EVENT"], "pull_request")
        self.assertEqual(refreshed["SINCE_REF"], "b" * 40)
        params = submit(unrelated)
        self.assertEqual(params["CI_EVENT"], "push")
        self.assertEqual(params["SINCE_REF"], "c" * 40)
        self.assertEqual(params["CI_REF"], "refs/heads/topic")
        other = dict(pr, number=18, base=dict(repo=repo, ref="main", sha="d" * 40))
        for pulls in (None, [pr, other], ([stale], [stale])):
            with self.subTest(pulls=pulls):
                params = submit(pulls)
                self.assertEqual(params["CI_EVENT"], "push")
                self.assertNotIn("SINCE_REF", params)

    def test_rejects_inconsistent_success(self):
        self.assertIn("SUCCESS with failed tests", self.execute("failed-tests")[2])
        self.assertIn("skipped a selected pipeline", self.execute("skipped-pipeline")[2])
        self.assertIn("conflicts with child test results", self.execute("child-failed")[2])
        for case in ("partial", "no-children", "child-404", "wrong-check"):
            with self.subTest(case=case):
                output = self.execute(case)[2]
                self.assertIn("Incomplete child reports", output)
                self.assertNotIn("**Checks and board groups**", output)

    def test_missing_junit_total(self):
        self.assertIn("2 total, 0 failed, 0 skipped", self.execute("null-total", "sg2002")[2])
        self.assertIn("Incomplete JUnit", self.execute("no-report", "sg2002")[2])

    def test_rejects_unrelated_success(self):
        for field in ("wrong-queue", "EXPECTED_SHA", "REQUEST_ID", "TEST_SCOPE"):
            with self.subTest(field=field):
                _, stops, output = self.execute(field)
                self.assertFalse(stops)
                self.assertIn("does not match", output)

    def test_cancels_only_the_current_operation(self):
        self.assertEqual(self.execute("waiting")[1], ["/ci/queue/cancelItem?id=7"])
        for case in ("running", "lost-ack", "cancel-read"):
            with self.subTest(case=case):
                _, stops, output = self.execute(case)
                self.assertEqual(stops, [JOB + "/11/stop"])
                self.assertIn("ABORTED", output)
        _, stops, output = self.execute("cancel-outage")
        self.assertEqual(stops, [JOB + "/11/stop"])
        self.assertIn("unconfirmed", output)

    def test_recovers_only_one_matching_submission_without_resubmitting(self):
        for case in ("read-503", "lost-submit-queue", "lost-submit-build", "missing-item"):
            with self.subTest(case=case):
                _, stops, output = self.execute(case)
                self.assertFalse(stops)
                self.assertIn("Jenkins #11", output)
        _, stops, output = self.execute("lost-submit-ambiguous")
        self.assertFalse(stops)
        self.assertIn("Ambiguous", output)
        for case, reply in (("lost-submit-cancel", None), ("lost-submit-cancel-queue-outage", None),
                            ("lost-submit-cancel-queue-outage", b'{"items":'),
                            ("lost-submit-cancel-queue-outage", b'{"items":[null]}')):
            with self.subTest(case=case, reply=reply):
                _, stops, output = self.execute(case, queue_reply=reply)
                self.assertEqual(stops, [JOB + "/11/stop"])
                self.assertIn("ABORTED", output)
        _, stops, output = self.execute("lost-submit-cancel-missing")
        self.assertFalse(stops)
        self.assertIn("submission unconfirmed", output)
        _, stops, output = self.execute("missing-item-pending")
        self.assertFalse(stops)
        self.assertIn("unconfirmed for Jenkins queue item 7", output)

    def test_cancel_while_leaving_queue(self):
        for case in ("recover-cancel", "recover-cancel-build-outage", "recover-cancel-wrong"):
            with self.subTest(case=case):
                _, stops, output = self.execute(case)
                if case != "recover-cancel-wrong":
                    self.assertEqual(stops, ["/ci/queue/cancelItem?id=7"])
                    self.assertIn("queue item cancelled", output)
                else:
                    self.assertFalse(stops)
                    self.assertIn("does not match", output)
        for case in ("race", "missing-item-race", "queue-outage", "queue-outage-after-cancel"):
            with self.subTest(case=case):
                _, stops, output = self.execute(case)
                self.assertEqual(stops, ["/ci/queue/cancelItem?id=7", JOB + "/11/stop"])
                self.assertIn("ABORTED", output)
        for case in ("stale-race", "missing-item-wrong"):
            with self.subTest(case=case):
                _, stops, output = self.execute(case)
                self.assertEqual(stops, ["/ci/queue/cancelItem?id=7"])
                self.assertIn("does not match", output)


if __name__ == "__main__":
    unittest.main()
