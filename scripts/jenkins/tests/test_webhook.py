"""Exercise repository, Check Run and manual dispatch without contacting either service."""
import json
import os
import base64
import re
from xml.etree import ElementTree as ET
import subprocess
import tempfile
from pathlib import Path
import sys
import unittest
from unittest.mock import Mock, patch

ROOT = Path(__file__).resolve().parents[1]
with patch.object(sys, "path", [str(ROOT / "github"), str(ROOT), *sys.path]):
    import dispatch as hook
    import check_replay as replay
    import deploy
    import job_config as config
    import github_bridge as bridge
    import github_gate as gate
    import github_api as api
    import check_state
    import jenkins_client


class DispatchTests(unittest.TestCase):
    def setUp(self):
        self.sha = "a" * 40
        self.run = dict(id=42, run_attempt=1, event="workflow_dispatch", status="in_progress",
                        head_branch="jenkins-test", head_sha=self.sha, path=".github/workflows/jenkins-ci.yml",
                        repository={"full_name": "rcore-os/tgoskits"}, head_repository={"full_name": "rcore-os/tgoskits"},
                        actor={"login": "tester"})
        self.job = dict(id=8, run_id=42, run_attempt=1, status="in_progress", name="Jenkins / On demand", steps=[{"name": "Webhook dispatch"}],
                        head_sha=self.sha)
        self.env = patch.dict(os.environ, HOOK_JOB="8", HOOK_RUN="42", HOOK_ATTEMPT="1",
                              GITHUB_REPOSITORY="rcore-os/tgoskits", JENKINS_APP_SLUG="ci",
                              JENKINS_JOB_URL="https://example.org/job/ci", JENKINS_USER="test",
                              JENKINS_API_TOKEN="test")
        self.env.start()
        self.addCleanup(self.env.stop)

    def test_signed_repository_deliveries_submit_without_actions_and_share_the_push(self):
        repo = self.run["repository"]
        base = "b" * 40
        pr = dict(number=3, state="open", head=dict(ref="jenkins-test", sha=self.sha, repo=repo),
                  base=dict(ref="dev", sha=base, repo=repo))
        push = dict(HOOK_REF="refs/heads/jenkins-test", HOOK_AFTER=self.sha, HOOK_ACTION="")
        pull = dict(HOOK_ACTION="synchronize", HOOK_PR="3", HOOK_TARGET="dev",
                    HOOK_FORK=repo["full_name"], HOOK_HEAD=self.sha, HOOK_BASE=base)
        active = set()
        records = []
        def read(path, **kwargs):
            if "/check-runs?" in path:
                return dict(check_runs=records, total_count=len(records))
            if path.startswith("compare/"):
                return dict(merge_base_commit=dict(sha="d"*40))
            if path == "pulls/3":
                return pr
            if path.startswith("pulls?"):
                return [pr]
            if path.startswith("contents/"):
                return dict(type="file", encoding="base64", content=base64.b64encode(b'mode = "system"').decode())
            if path == "git/ref/heads/jenkins-test":
                return dict(ref=push["HOOK_REF"], object=dict(type="commit", sha=self.sha))
            raise AssertionError(path)
        def exists(client, sha, request, current, **kwargs):
            if current in active:
                return True
            active.add(current)
            return False
        with patch.dict(os.environ, HOOK_REPO=repo["full_name"], HOOK_RUN="", HOOK_JOB="", HOOK_ATTEMPT=""), \
                patch.object(api, "github_get", read), patch.object(hook, "github_get", read), \
                patch.object(hook, "retry_exists", side_effect=exists), \
                patch.object(hook, "follow_request") as submit, patch.object(hook.Jenkins, "from_env"):
            with patch.dict(os.environ, pull):
                first = hook.repository.resolve()
                self.assertEqual(first["CI_REF"], push["HOOK_REF"])
                self.assertEqual(first["REQUEST_ID"], hook.repository.request_id(self.sha, push["HOOK_REF"], base="d"*40))
            with patch.dict(os.environ, push), patch.object(hook.repository, "topic_base", return_value="e"*40):
                self.assertNotEqual(hook.repository.resolve()["REQUEST_ID"], first["REQUEST_ID"])
            for event in (push, pull, push):
                with patch.dict(os.environ, event):
                    hook.main()
            submit.assert_called_once()
            _, params, sha, request = submit.call_args.args
            self.assertRegex(request, r"^gh-[1-9][0-9]+-1$")
            self.assertEqual(sha, self.sha)
            self.assertEqual(params, {"CI_REF": f"ci:{sha}:{request}:push:{'d'*40}::refs/heads/jenkins-test"})
            # A push can be redelivered after Jenkins rotates its short build history.
            active.clear()
            records.append(dict(head_sha=sha, external_id=request, name="Jenkins / CI",
                                app={"slug": "ci"}, status="completed", conclusion="failure"))
            with patch.dict(os.environ, push):
                hook.main()
            submit.assert_called_once()
            # Closing the PR, retargeting it, or receiving a stale head never submits.
            for change in (dict(state="closed"), dict(base=dict(pr["base"], ref="main")),
                           dict(head=dict(pr["head"], sha="c"*40)), dict(head=dict(pr["head"], repo={"full_name":"fork/repo"}))):
                with patch.dict(pr, change), patch.dict(os.environ, pull):
                    hook.main()
            for change in (dict(HOOK_ACTION="edited"), dict(HOOK_FORK="fork/other"),
                           dict(HOOK_SENDER="dependabot[bot]"), dict(HOOK_TARGET="elsewhere")):
                with patch.dict(os.environ, {**pull, **change}):
                    hook.main()
            submit.assert_called_once()
            # Reopening a closed PR may have to replace a cancelled controller. A
            # redelivery of the old event cannot replace a more recent cancellation.
            records[0].update(id=1, conclusion="cancelled", completed_at="2026-12-30T01:00:00Z")
            active.clear()
            with patch.dict(os.environ, {**pull, "HOOK_ACTION":"reopened", "HOOK_UPDATED":"2026-12-30T01:01:00Z"}):
                hook.main()
                retry = request[:-1] + "2"
                self.assertEqual(submit.call_args.args[3], retry)
                records.append(dict(records[0], id=2, external_id=retry, completed_at="2026-12-30T01:02:00Z"))
                hook.main()
                self.assertEqual(submit.call_count, 2)

    def test_dispatch_stops_at_first_proven_duplicate_and_pages_older_requests(self):
        client = bridge.Jenkins.from_env()
        key = "gh-42-1"
        match = dict(task=dict(url=client.job), actions=[dict(parameters=[
            dict(name="CI_REF", value=f"ci:{self.sha}:{key}:push:::")])])
        def exists():
            return bridge.retry_exists(client, self.sha, key, key)

        with patch.object(client, "read", side_effect=[{"items": [match]}]):
            self.assertTrue(exists())

        page = [dict(number=i, actions=[]) for i in range(20, 10, -1)]
        with patch.object(client, "read", side_effect=[
                {"items": []}, {"allBuilds": page}, {"allBuilds": [match]}]) as read:
            self.assertTrue(exists())
            self.assertIn("%7B0,10%7D", read.call_args_list[1].args[0])
            self.assertIn("%7B10,20%7D", read.call_args_list[2].args[0])
        with patch.object(client, "read", side_effect=[
                {"items": []}, {"allBuilds": page}, TimeoutError()]):
            with self.assertRaisesRegex(TimeoutError, "history"):
                exists()

    @patch.object(jenkins_client, "ACTIONS", False)
    def test_dispatch_internal_api_keeps_public_job_urls(self):
        with patch.dict(os.environ, TGOSKITS_JENKINS_INTERNAL_URL="http://127.0.0.1:8080/"), \
                patch.object(bridge.http.client, "HTTPSConnection", side_effect=AssertionError("Wrong API host")), \
                patch.object(bridge.http.client, "HTTPConnection") as connect:
            client = bridge.Jenkins.from_env()
            connect.return_value.getresponse.return_value.status = 200
            client.request("/job/ci/api/json", reader=lambda response: None)
            connect.assert_called_once_with("127.0.0.1", 8080, timeout=30)
            self.assertEqual(client.job, "https://example.org/job/ci")
        for invalid in ("http://remote.example", "https://user@host", "https://host/other"):
            with patch.dict(os.environ, TGOSKITS_JENKINS_INTERNAL_URL=invalid), self.assertRaises(ValueError):
                bridge.Jenkins.from_env()

    def test_repository_redelivery_retries_only_a_confirmed_bootstrap_failure(self):
        request = "gh-1234-1"
        selected = dict(EXPECTED_SHA=self.sha, REQUEST_ID=request, CI_EVENT="push", CI_REF="refs/heads/jenkins-test")
        ci = bridge.build_parameters(selected)
        client = bridge.Jenkins("http://localhost/job/ci", "user", "test")
        failed = dict(building=False, result="FAILURE", actions=[{"parameters": [
            {"name":"CI_REF", "value":ci["CI_REF"]}]}])
        notice = dict(id=34, name=check_state.DISPATCH, head_sha=self.sha, app={"slug":"ci"},
                      external_id="dispatch:"+request, conclusion="failure")
        records = []
        with (patch.dict(os.environ, HOOK_JOB="", HOOK_AFTER=self.sha, BUILD_NUMBER="90"),
              patch.object(hook.repository, "resolve", return_value=selected),
              patch.object(hook.Jenkins, "from_env", return_value=client),
              patch.object(client, "read", side_effect=lambda path, **kwargs: {"items":[]} if "/queue/" in path else {"allBuilds":[failed]}),
              patch.object(check_state, "check_runs", return_value=records),
              patch.object(client, "submit", return_value=(10, 20)) as submit,
              patch.object(client, "follow_build", return_value="SUBMITTED"), patch.object(hook, "github_request") as publish):
            hook.main()
            records.append(notice)
            with patch.dict(failed, building=True, result=None):
                hook.main()
            with patch.dict(notice, app={"slug":"other"}):
                hook.main()
            submit.assert_not_called()
            publish.assert_not_called()
            hook.main()
            submit.assert_called_once()
            self.assertEqual(publish.call_args.args, ("check-runs/34",))
            self.assertTrue(publish.call_args.kwargs["patch"])
            self.assertEqual(publish.call_args.kwargs["payload"]["conclusion"], "success")

    def test_lost_submission_response_does_not_conflict_with_controller_check(self):
        request = "gh-1234-1"
        selected = dict(EXPECTED_SHA=self.sha, REQUEST_ID=request, CI_EVENT="push", CI_REF="refs/heads/jenkins-test")
        controller = dict(id=7, name=check_state.controller_name(), head_sha=self.sha, app={"slug": "ci"},
                          external_id=request, status="completed", conclusion="success")
        records = []

        def submit(params, cancelled):
            records.append(controller)
            raise RuntimeError("Submission unconfirmed")

        client = bridge.Jenkins("http://localhost/job/ci", "user", "test")
        with (patch.dict(os.environ, HOOK_JOB="", HOOK_AFTER=self.sha),
              patch.object(hook.repository, "resolve", return_value=selected),
              patch.object(hook.Jenkins, "from_env", return_value=client),
              patch.object(hook, "retry_exists", return_value=False),
              patch.object(check_state, "check_runs", return_value=records),
              patch.object(client, "submit", side_effect=submit) as send,
              patch.object(hook, "github_request") as publish):
            with self.assertRaisesRegex(RuntimeError, "unconfirmed"):
                hook.main()
            send.assert_called_once()
            publish.assert_not_called()
            records.clear()
            with patch.dict(controller, external_id="gh-1234-2"), self.assertRaisesRegex(RuntimeError, "unconfirmed"):
                hook.main()
            publish.assert_called_once()
            self.assertEqual(publish.call_args.kwargs["payload"]["external_id"], "dispatch:" + request)

    def test_hybrid_push_keeps_its_own_filter_and_cumulative_base(self):
        repo = self.run["repository"]
        base = "b"*40
        pr = dict(number=8, state="open", head=dict(ref="feat/ci-jenkins-qemu", sha=self.sha, repo=repo),
                  base=dict(ref="dev", sha=base, repo=repo))
        files = [{"filename":"docs/guide.md"}]
        def read(path, **kwargs):
            if path == "pulls/8":
                return dict(pr, changed_files=len(files))
            if path == "pulls/8/files?per_page=100":
                return files
            if path.startswith("compare/"):
                return dict(status="ahead", files=[{"filename":"drivers/net/test.rs"}], merge_base_commit=dict(sha=base))
            raise AssertionError(path)
        with (patch.dict(os.environ, HOOK_REPO=repo["full_name"], HOOK_AFTER=self.sha, HOOK_BEFORE=base,
                         HOOK_REF="refs/heads/feat/ci-jenkins-qemu", HOOK_ACTION=""),
              patch.object(api, "github_get", read), patch.object(api, "branch_pulls", return_value=[pr]),
              patch.object(hook.repository, "current_head", return_value=self.sha),
              patch.object(hook.repository, "policy", return_value=dict(mode="hybrid", files=[], directories=["drivers/"]))):
            # The last push reverted code. Only docs remain in the PR.
            selected = hook.repository.resolve()
            self.assertEqual(selected["CI_REF"], os.environ["HOOK_REF"])
            self.assertEqual(selected["CI_EVENT"], "incremental")
            self.assertEqual(selected["SINCE_REF"], base)
            self.assertNotIn("PR_BASE_SHA", selected)
            # Optional PR discovery must never remove a verified branch push.
            with patch.object(api, "branch_pulls", side_effect=TimeoutError()):
                fallback = hook.repository.resolve()
                self.assertEqual((fallback["CI_EVENT"], fallback["SINCE_REF"]), ("full", ""))
                self.assertNotEqual(fallback["REQUEST_ID"], selected["REQUEST_ID"])
            with patch.dict(os.environ, HOOK_ACTION="synchronize", HOOK_PR="8", HOOK_TARGET="dev",
                            HOOK_FORK=repo["full_name"], HOOK_HEAD=self.sha, HOOK_BASE=base):
                self.assertIsNone(hook.repository.resolve())
                files[0]["filename"] = "drivers/net/test.rs"
                self.assertEqual(hook.repository.resolve(), selected)
                for lookup in (dict(return_value=[pr, dict(pr, number=9)]), dict(side_effect=TimeoutError())):
                    with patch.object(api, "branch_pulls", **lookup):
                        self.assertEqual(hook.repository.resolve()["CI_REF"], "refs/pull/8/head")
                with patch.object(hook.repository, "current_head", side_effect=api.GitHubNotFound()):
                    self.assertEqual(hook.repository.resolve()["CI_REF"], "refs/pull/8/head")
                with patch.object(hook.repository, "policy", side_effect=lambda rev:
                                  dict(mode="system") if rev == self.sha else dict(mode="hybrid", directories=["drivers/"], files=[])):
                    self.assertEqual(hook.repository.resolve()["CI_REF"], "refs/pull/8/head")
                with patch.dict(os.environ, HOOK_ACTION="edited", HOOK_PREVIOUS="main"):
                    changed = hook.repository.resolve()
                    self.assertEqual(changed["CI_REF"], "refs/pull/8/head")
                    self.assertEqual(changed["PR_BASE_SHA"], base)
                    self.assertNotEqual(changed["REQUEST_ID"], selected["REQUEST_ID"])
                with patch.object(hook.repository, "policy", side_effect=lambda rev:
                                  dict(mode="hybrid") if rev == self.sha else None):
                    self.assertIsNone(hook.repository.resolve())

    def test_rejects_wrong_origin_and_stale_jobs(self):
        hook.validate(self.run, self.job)
        for override in (dict(head_repository={"full_name": "fork/repo"}), dict(run_attempt=2),
                         dict(event="push"), dict(event="pull_request"),
                         dict(status="completed"), dict(path=".github/workflows/other.yml"),
                         dict(head_branch="untrusted"), dict(actor={"login": "dependabot[bot]"})):
            with self.subTest(override=override), self.assertRaises(ValueError):
                hook.validate(self.run | override, self.job)
        with self.assertRaises(ValueError):
            hook.validate(self.run, self.job | {"name": "Jenkins / Request"})

    def test_direct_dispatch_never_submits_through_webhook(self):
        job = dict(self.job, steps=[{"name": "Direct dispatch"}])
        with patch.object(hook, "visible_job", return_value=(self.run, job)), patch.object(hook.Jenkins, "from_env") as client:
            hook.main()
            client.assert_not_called()

        with patch.object(hook, "visible_job", return_value=(self.run, dict(self.job, steps=[]))), \
                patch.object(hook.time, "sleep", side_effect=AssertionError("executor held")), \
                patch.object(hook.Jenkins, "from_env") as client, patch.object(hook, "Path") as path, \
                patch.object(hook, "dispatch_failure", return_value=False), patch.object(hook, "github_request") as send:
            hook.main()
            path.return_value.write_text.assert_called_once_with("PROBE_MODE")
            send.assert_not_called()
            os.environ["PROBE_MODE"] = "12"
            with self.assertRaisesRegex(ValueError, "dispatch mode"):
                hook.main()
            client.assert_not_called()
            send.assert_called_once()
            self.assertEqual(send.call_args.kwargs["payload"]["external_id"], "dispatch:gh-42-1")

    def test_request_and_redelivery(self):
        self.job.update(steps=[dict(name="Webhook dispatch", conclusion="success")])
        client = Mock()
        client.submit.return_value = (2, 7)
        client.follow_build.return_value = "SUBMITTED"
        base = "c" * 40
        artifact = {"name": f"jenkins-input-1-ci_{base}", "expired": False}
        def read(path, **kwargs):
            if "artifacts" in path:
                clock.return_value = 120
                return {"artifacts": [artifact], "total_count": 1}
            return self.job if "jobs" in path else self.run
        with patch.object(hook.time, "monotonic", return_value=0) as clock, \
                patch.object(hook, "github_get", read), patch.object(hook.Jenkins, "from_env", return_value=client), \
                patch.object(hook, "retry_exists", side_effect=[False, True]):
            hook.main()
            hook.main()
        client.submit.assert_called_once()
        self.assertGreater(client.submit.call_args.args[1].deadline, 120 + hook.HANDOFF_SECONDS)
        self.assertEqual(client.follow_build.call_args.kwargs["receipt"], client.submit.call_args.args[1].accepted)
        self.assertEqual(client.submit.call_args.args[0]["CI_REF"],
                         f"ci:{self.sha}:gh-42-1:workflow_dispatch:{base}::")

    def test_dispatch_resumes_queue_and_receipt_without_resubmitting(self):
        client = bridge.Jenkins("http://localhost/job/ci", "user", "test")
        params = {"CI_REF": f"ci:{self.sha}:gh-42-1:push:::"}
        running = dict(queueId=2, building=True, result=None, actions=[
            {"parameters": [{"name": "CI_REF", "value": params["CI_REF"]}]}])
        with tempfile.TemporaryDirectory() as tmp, patch.object(hook.Jenkins, "from_env", return_value=client), \
                patch.object(hook, "github_get", return_value=self.job) as read, \
                patch.object(hook, "visible_job", return_value=(self.run, self.job)), \
                patch.object(hook, "inputs", return_value={}), patch.object(hook, "retry_exists", return_value=False), \
                patch.object(hook, "build_parameters", return_value=params), \
                patch.object(client, "request", return_value="/queue/item/2") as post, \
                patch.object(client, "poll", side_effect=[{}, {"executable": {"number": 7}}, running, running]) as poll, \
                patch.object(bridge.Cancellation, "wait", side_effect=AssertionError("executor held")), \
                patch.object(hook, "github_request"), patch.object(hook, "dispatch_failure", return_value=False), \
                patch.object(hook, "Path", side_effect=lambda name: Path(tmp) / name):
            checkpoint = Path(tmp) / "replay.txt"
            hook.main()
            queued = checkpoint.read_text()
            checkpoint.unlink()
            os.environ["HANDOFF_STATE"] = queued
            hook.main()
            started = checkpoint.read_text()
            self.assertNotEqual(queued, started)
            checkpoint.unlink()
            os.environ["HANDOFF_STATE"] = started
            poll.side_effect = [TimeoutError(), running]
            hook.main()
            os.environ["HANDOFF_STATE"] = checkpoint.read_text()
            checkpoint.unlink()
            read.return_value = dict(self.job, status="completed", conclusion="success")
            hook.main()
            self.assertFalse(checkpoint.exists())
            self.assertEqual(poll.call_count, 5)
            post.assert_called_once()
            os.environ["HOOK_RUN"] = "43"
            with self.assertRaises(ValueError):
                hook.main()
            post.assert_called_once()

    def test_expired_probe_rechecks_before_stopping(self):
        client = bridge.Jenkins("http://localhost/job/ci", "user", "test")
        params = {"CI_REF": f"ci:{self.sha}:gh-42-1:push:::"}
        running = dict(queueId=2, building=True, result=None, actions=[
            {"parameters": [{"name": "CI_REF", "value": params["CI_REF"]}]}])
        with patch.object(hook, "github_get", return_value=dict(self.job, status="completed", conclusion="success")) as get, \
                patch.object(client, "poll", side_effect=[running, dict(running, building=False, result="ABORTED")]), \
                patch.object(client, "request") as stop:
            hook.follow_request(client, params, self.sha, "gh-42-1", 2, 7, 1)
            get.assert_called_once()
            stop.assert_not_called()
            get.side_effect = TimeoutError()
            with self.assertRaisesRegex(RuntimeError, "unconfirmed"):
                hook.follow_request(client, params, self.sha, "gh-42-1", 2, 7, 1)
            stop.assert_not_called()

    def test_early_failure_only_notifies_verified_run(self):
        with patch.object(hook, "github_get", side_effect=lambda p: self.job if "jobs/" in p else self.run), \
                patch.object(hook, "dispatch_failure", return_value=False), patch.object(hook, "github_request") as send:
            with patch.dict(os.environ, HANDOFF_STATE="bad!"), self.assertRaises(ValueError):
                hook.main()
            self.assertEqual(send.call_args.kwargs["payload"]["head_sha"], self.sha)
            send.reset_mock()
            with patch.object(hook, "visible_job", side_effect=TimeoutError()), self.assertRaises(TimeoutError):
                hook.main()
            send.assert_called_once()
            send.reset_mock()
            with patch.dict(os.environ, HOOK_JOB="99", HANDOFF_STATE="bad!"), self.assertRaises(ValueError):
                hook.main()
            send.assert_not_called()

    def test_cancel_after_suspension_checks_queue_and_build(self):
        client = bridge.Jenkins("http://localhost/job/ci", "user", "test")
        params = {"CI_REF": f"ci:{self.sha}:gh-42-1:push:::"}
        running = dict(queueId=2, building=True, result=None, actions=[
            {"parameters": [{"name": "CI_REF", "value": params["CI_REF"]}]}])
        def state(number):
            return base64.b64encode(json.dumps(["8", params, 2, number, 9999999999]).encode()).decode()
        with patch.dict(os.environ, HANDOFF_CANCEL="true", HANDOFF_STATE=state(None)), \
                patch.object(hook.Jenkins, "from_env", return_value=client), patch.object(client, "request") as post, \
                patch.object(client, "poll") as poll, patch.object(hook, "dispatch_failure", return_value=True):
            poll.side_effect = [{}, {"cancelled": True}]
            with self.assertRaisesRegex(RuntimeError, "queue item cancelled"):
                hook.main()
            post.assert_called_once_with("/queue/cancelItem?id=2", {}, cancel=True)
            post.reset_mock()
            os.environ["HANDOFF_STATE"] = state(7)
            poll.side_effect = [dict(running, queueId=3)]
            with self.assertRaisesRegex(RuntimeError, "does not match"):
                hook.main()
            post.assert_not_called()
            poll.side_effect = [running, dict(running, building=False, result="ABORTED")]
            with self.assertRaisesRegex(RuntimeError, "during cancellation"):
                hook.main()
            post.assert_called_once_with("/job/ci/7/stop", {}, cancel=True)

    def test_initial_failure_is_visible_once_and_bound_to_request(self):
        notices = []
        def publish(path, *, payload):
            notices.append(dict(payload, app={"slug": "ci"}))
        with patch.dict(os.environ, BUILD_NUMBER="98"), \
                patch.object(hook, "visible_job", return_value=(self.run, self.job)), \
                patch.object(hook, "retry_exists", return_value=False), \
                patch.object(hook, "inputs", side_effect=[ValueError("Malformed selection"), ValueError("private detail")]), \
                patch.object(hook, "github_request", publish), patch.object(check_state, "check_runs", return_value=notices):
            for _ in range(2):
                with self.assertRaises(ValueError):
                    hook.main()
            self.assertEqual(len(notices), 1)
            self.assertNotIn("private detail", str(notices))
            url = replay.console("TGOSKits/System/tgoskits-webhook", "98")
            self.assertEqual(notices[0]["details_url"], url)
            self.assertIn("selection", notices[0]["output"]["summary"])
            self.assertIn(url, notices[0]["output"]["summary"])
            self.assertIsNone(check_state.hook_plan(self.sha, "gh-42-2", "ci", "ci", watch_dispatch=True))
            self.assertIsNone(check_state.hook_plan(self.sha, "gh-42-1", "other", "ci", watch_dispatch=True))
            with patch.dict(os.environ, TEST_SHA=self.sha, TEST_SELECTION="ci", EXPECTED_JENKINS_PLAN='{"static":["lint"]}'), \
                    patch.object(gate.time, "sleep", side_effect=AssertionError("Unexpected wait")), \
                    self.assertRaisesRegex(RuntimeError, "dispatch failed") as failed:
                gate.await_plan()
            self.assertIn(url, str(failed.exception))
            notices.clear()
            with patch.dict(os.environ, BUILD_NUMBER="bad/url"), \
                    patch.object(hook, "inputs", side_effect=ValueError("private detail")), self.assertRaises(ValueError):
                hook.main()
            self.assertEqual(len(notices), 1)
            self.assertNotIn("private detail", str(notices))
            self.assertNotIn("details_url", notices[0])

    def test_delivery_waits_for_visible_job_before_submission(self):
        queued = dict(self.job, status="queued")
        with patch.object(hook, "github_get", side_effect=[api.GitHubNotFound(), self.run, queued, self.run, self.job]), \
                patch.object(hook.time, "sleep"), patch.object(hook, "retry_exists", return_value=True) as lookup:
            hook.main()
            lookup.assert_called_once()
        with patch.object(hook, "github_get", side_effect=lambda path: queued if "jobs" in path else self.run), \
                patch.object(hook.time, "sleep"), patch.object(hook.Jenkins, "from_env") as client:
            with self.assertRaises(ValueError):
                hook.main()
            client.assert_not_called()

    def test_repository_queue_continuation_uses_only_a_matching_check(self):
        selected = dict(EXPECTED_SHA=self.sha, REQUEST_ID="gh-303-1", CI_EVENT="push", CI_REF="refs/heads/dev")
        params = bridge.build_parameters(selected)
        client = bridge.Jenkins("http://localhost/job/ci", "user", "test")
        running = dict(queueId=2, building=True, result=None, actions=[
            {"parameters": [{"name": "CI_REF", "value": params["CI_REF"]}]}])
        with (tempfile.TemporaryDirectory() as tmp, patch.dict(os.environ, HOOK_JOB="", HOOK_AFTER=self.sha, BUILD_NUMBER="3"),
              patch.object(hook, "github_get", side_effect=AssertionError("unexpected Actions read")),
              patch.object(hook.repository, "resolve", return_value=selected) as resolve,
              patch.object(hook, "retry_exists", return_value=False), patch.object(hook.Jenkins, "from_env", return_value=client),
              patch.object(client, "request", return_value="/queue/item/2") as post,
              patch.object(client, "poll", side_effect=[{}, {"executable": {"number": 7}}, running, running]),
              patch.object(check_state, "check_runs", return_value=[]),
              patch.object(bridge, "registered", side_effect=[False, True]) as registered,
              patch.object(hook, "Path", side_effect=lambda name: Path(tmp) / name)):
            checkpoint = Path(tmp) / "replay.txt"
            hook.main()
            for _ in range(2):
                os.environ["HANDOFF_STATE"] = checkpoint.read_text()
                checkpoint.unlink()
                hook.main()
            self.assertFalse(checkpoint.exists())
            post.assert_called_once()
            resolve.assert_called_once()
            registered.assert_called_with(self.sha, "gh-303-1", scope="ci", failed_build=False)
            with patch.dict(os.environ, BUILD_NUMBER="4"), self.assertRaises(ValueError):
                hook.main()
            post.assert_called_once()

    def test_selection_after_slow_upload_and_across_pages(self):
        artifact = {"name": "jenkins-input-1-ci_none", "expired": False, "id": 101}
        empty = {"artifacts": [], "total_count": 0}
        others = [dict(name="other", expired=False, id=i) for i in range(1, 101)]
        pages = [api.GitHubNotFound(), dict(self.job, status="queued")] + [item for _ in range(49) for item in (self.job, empty)]
        pages.extend([self.job, {"artifacts": others, "total_count": 101},
                      {"artifacts": [artifact], "total_count": 101}])
        with self.assertRaises(TimeoutError):
            hook.inputs(self.run, 0)
        with patch.object(hook, "github_get", side_effect=pages) as get, \
                patch.object(hook.time, "sleep"), patch.object(hook, "parameters", return_value={}) as params:
            for _ in range(49):
                with self.assertRaisesRegex(hook.Deferred, "^wait$"):
                    hook.inputs(self.run, hook.Attempt().deadline)
            hook.inputs(self.run, hook.Attempt().deadline)
            params.assert_called_once_with("ci", self.sha)
            self.assertIn("&page=2", get.call_args.args[0])
        with patch.object(hook, "github_get", side_effect=[
                self.job, {"artifacts": [artifact, *others[1:]], "total_count": 101},
                {"artifacts": [dict(artifact, id=102)], "total_count": 101}]), self.assertRaisesRegex(ValueError, "ambiguous"):
            hook.inputs(self.run, hook.Attempt().deadline)
        # An overlapping second page may have displaced a conflicting selection.
        with patch.object(hook, "github_get", side_effect=[
                self.job, {"artifacts": [artifact, *others[1:]], "total_count": 101},
                {"artifacts": [others[-1]], "total_count": 101}]), self.assertRaises(hook.Deferred):
            hook.inputs(self.run, hook.Attempt().deadline)
        # Give a slow upload time, but fail promptly after a confirmed upload stays missing.
        uploaded = dict(self.job, steps=[dict(name="Webhook dispatch", conclusion="success")])
        with patch.object(hook, "github_get", side_effect=[uploaded, empty, uploaded, empty]):
            with self.assertRaisesRegex(hook.Deferred, "PROBE_INPUTS"):
                hook.inputs(self.run, hook.Attempt().deadline)
            with patch.dict(os.environ, PROBE_INPUTS=str(gate.RETRY_POLLS)), self.assertRaisesRegex(
                    ValueError, "selection"):
                hook.inputs(self.run, hook.Attempt().deadline)

    def test_handoff_bound_to_attempt_and_app(self):
        data = dict(plan=[["static", "fmt", "Formatting"], ["static", "lint", "private token"]], build="17", heartbeat=9999999999, preflight=False)
        check = dict(name="Jenkins / CI", external_id="gh-42-1", head_sha=self.sha, app={"slug": "ci"},
                     output={"text": "<!-- tgoskits:v1 " + json.dumps(data) + " -->"}, status="in_progress")
        with patch.object(check_state, "check_runs", return_value=[check]):
            self.assertIsNone(check_state.hook_plan(self.sha, "gh-42-2", "ci", "ci"))
            self.assertIsNone(check_state.hook_plan(self.sha, "gh-42-1", "other", "ci"))
            self.assertEqual(check_state.hook_plan(self.sha, "gh-42-1", "ci", "ci"), ("17", {"static": [
                {"id": "fmt", "name": "Formatting"}, {"id": "lint", "name": "lint"}]}))

    def test_trigger_anchors_retries_to_the_first_accepted_plan_after_selection(self):
        run = dict(self.run, run_attempt=4)
        history = [dict(self.job, id=1, name="Select CI", conclusion="success"),
                   dict(self.job, id=2, conclusion="failure"),
                   dict(self.job, id=3, run_attempt=2, conclusion="success"),
                   dict(self.job, id=4, run_attempt=3, conclusion="success"),
                   dict(self.job, run_attempt=4)]
        def read(path, **kwargs):
            return dict(total_count=len(history), jobs=history)
        self.assertEqual(gate.trigger_origin(run, hook.TRIGGER, read), 2)
        history.append(dict(self.job, id=9, name="Select CI", run_attempt=4, conclusion="success"))
        self.assertIsNone(gate.trigger_origin(run, hook.TRIGGER, read))

    def test_hybrid_retry_only_resubmits_unfinished_rows(self):
        run = self.run | dict(path=hook.HYBRID, head_branch="feat/ci-jenkins-qemu", run_attempt=2)
        job = self.job | dict(name="Jenkins / On demand", run_attempt=2)
        history = {"jobs": [dict(self.job, id=6, name="Plan CI", conclusion="success"),
                            dict(self.job, id=7, conclusion="success"), job], "total_count": 3}

        def check(number, name, data, conclusion="failure", attempt=1):
            return dict(id=number, name=name, head_sha=self.sha, external_id=f"gh-42-{attempt}",
                        app={"slug": "ci"}, status="completed", conclusion=conclusion,
                        output={"text": "<!-- tgoskits:v1 " + json.dumps(data) + " -->"})

        metadata = dict(preflight=True, heartbeat=1, build="16",
                        plan=[["workspace", key, key] for key in ("done", "bad", "blocked")])
        records = [check(1, "Jenkins / CI", metadata),
                   check(2, "Workspace / done", [["done", "success", "-"]], "success"),
                   check(3, "Workspace / bad", [["bad", "failure", "-"]])]

        def read(path, **kwargs):
            if "/jobs?" in path:
                return history
            return job if "jobs/" in path else run

        with patch.dict(os.environ, HOOK_ATTEMPT="2"), patch.object(hook, "github_get", read), \
                patch.object(api, "github_get", side_effect=lambda *_a, **_k:
                             dict(check_runs=records, total_count=len(records))) as checks, \
                patch.object(hook, "retry_failed") as retry:
            hook.main()
            checks.assert_called_once()
            self.assertEqual(retry.call_args.args, (self.sha, "gh-42-1", "ci", {"bad", "blocked"}))
            preflight = dict(job, id=9, name="Verify Preflight")
            history["jobs"].append(preflight)
            history["total_count"] += 1
            with patch.dict(os.environ, HOOK_JOB="9"), patch.object(hook, "visible_job", return_value=(run, preflight)):
                hook.main()
            retry.assert_called_once()
            records.append(check(4, "Jenkins / CI", dict(metadata, build="17"), attempt=2))
            hook.main()
            retry.assert_called_once()
            retry.reset_mock()
            records.pop()
            rows = check_state.snapshot(self.sha, "gh-42-1", "ci", "Jenkins / CI", through=2, records=records)
            active = {"Jenkins / CI": dict(external_id="gh-42-1", result="running")}
            with patch.object(hook, "snapshot", side_effect=[({}, False), (active, False), rows]), \
                    patch.object(hook.Attempt, "wait", side_effect=AssertionError("executor held")), \
                    patch.object(hook, "Path") as path:
                for _ in range(2):
                    hook.main()
                    path.return_value.write_text.assert_called_with("PROBE_CHECKS")
                    retry.assert_not_called()
                hook.main()
            retry.assert_called_once()
            self.assertEqual(retry.call_args.args[-1], {"bad", "blocked"})
            old = {"building": True, "actions": [{"parameters": [
                {"name": "CI_REF", "value": f"ci:{self.sha}:gh-42-1:push:::"}]}]}
            with patch.object(bridge.Jenkins, "from_env") as client, patch.object(hook, "Path") as path, \
                    patch.object(hook.Attempt, "wait", side_effect=AssertionError("executor held")):
                client.return_value.read.return_value = old
                retry.side_effect = bridge.retry_failed
                hook.main()
                path.return_value.write_text.assert_called_once_with("PROBE_DRAIN")
                client.return_value.submit.assert_not_called()

    def test_unstable_history_restarts_then_reports_failure_without_submitting(self):
        run = dict(self.run, run_attempt=2)
        job = dict(self.job, run_attempt=2, name="Jenkins / On demand")
        first = [dict(self.job, id=100+i, name="other") for i in range(100)]
        first[0].update(name=hook.TRIGGER, conclusion="success")
        pages = []
        def read(path, **kwargs):
            if "/jobs?" in path:
                pages.append(path[-1])
                if path.endswith("=1"):
                    return dict(total_count=101, jobs=first)
                return dict(total_count=102, jobs=[job])
            return job if "jobs/" in path else run
        with patch.dict(os.environ, HOOK_ATTEMPT="2"), patch.object(hook, "github_get", read), \
                patch.object(hook.time, "sleep"), patch.object(hook, "hook_plan") as plan, \
                patch.object(check_state, "check_runs", return_value=[]), \
                patch.object(bridge.http.client, "HTTPSConnection") as conn, \
                patch.dict(os.environ, GITHUB_API_URL="https://api.github.com", GITHUB_TOKEN="test"):
            import io
            response = io.BytesIO(b'{}')
            response.status = 201
            response.getheader = lambda key, default: default
            conn.return_value.getresponse.return_value = response
            with self.assertRaises(api.ChecksPending):
                hook.main()
            plan.assert_not_called()
            self.assertEqual(pages, ["1", "2"] * 3)
            request = conn.return_value.request
            request.assert_called_once()
            self.assertEqual(request.call_args.args[:2], ("POST", "/repos/rcore-os/tgoskits/check-runs"))
            data = json.loads(request.call_args.kwargs["body"])
            self.assertEqual(data["external_id"], "dispatch:gh-42-2")
            self.assertEqual(data["head_sha"], self.sha)
            with patch.object(check_state, "check_runs", return_value=[dict(data, app={"slug": "ci"})]):
                with self.assertRaises(api.ChecksPending):
                    hook.main()
            request.assert_called_once()

    def test_finished_redelivery_does_not_dispatch(self):
        with patch.object(hook, "github_get", side_effect=[self.run, dict(self.job, status="completed")]), \
                patch.object(hook.Jenkins, "from_env") as client:
            hook.main()
            client.assert_not_called()

    def test_request_waits_for_actions_verdict_before_releasing_build(self):
        client = bridge.Jenkins("http://localhost/job/ci", "user", "test")
        params = {"CI_REF": "request"}
        running = dict(queueId=2, building=True, result=None,
                       actions=[{"parameters": [{"name": "CI_REF", "value": "request"}]}])
        for verdict in ("success", "failure", "cancelled", "timed_out"):
            active = hook.Attempt()
            completed = dict(self.job, status="completed", conclusion=verdict)
            polls = [running, running, dict(running, building=False, result="ABORTED")]
            states = [self.job, completed]
            if verdict == "success":
                polls = [running] + [TimeoutError()] * 4
                states = [self.job] * 4 + [completed]
            with self.subTest(verdict=verdict), patch.object(hook, "github_get", side_effect=states), \
                    patch.object(bridge, "registered", side_effect=AssertionError("Request already verified the plan")), \
                    patch.object(client, "request") as stop, \
                    patch.object(client, "poll", side_effect=polls), \
                    patch.object(bridge.Cancellation, "wait", side_effect=lambda _: setattr(active, "next_poll", 0)):
                if verdict == "success":
                    self.assertEqual(client.follow_build(params, active, 2, 7, retry_check=(self.sha, "gh-42-1", "ci"),
                                                         receipt=active.accepted), "SUBMITTED")
                    self.assertFalse(active.is_set())
                    stop.assert_not_called()
                else:
                    with self.assertRaises(RuntimeError):
                        client.follow_build(params, active, 2, 7, retry_check=(self.sha, "gh-42-1", "ci"),
                                            receipt=active.accepted)
                    stop.assert_called_once_with("/job/ci/7/stop", {}, cancel=True)

    def test_read_retries_only_temporary_errors(self):
        import io
        with patch.dict(os.environ, GITHUB_API_URL="https://api.github.com", GITHUB_TOKEN="test"), \
                patch.object(bridge.http.client, "HTTPSConnection") as conn, patch.object(bridge.time, "sleep"):
            response = io.BytesIO(b'{"id": 8}')
            response.status = 200
            response.getheader = lambda key, default: default
            get = conn.return_value.getresponse
            get.side_effect = [TimeoutError(), Mock(status=503), response, Mock(status=403)]
            self.assertEqual(api.github_get("actions/jobs/8"), {"id": 8})
            with self.assertRaises(ValueError):
                api.github_get("actions/jobs/8")
            self.assertEqual(get.call_count, 4)


class DispatcherDeployment(unittest.TestCase):
    @staticmethod
    def add_trigger(job):
        prop = ET.SubElement(job.find("properties"),
                             "org.jenkinsci.plugins.workflow.job.properties.PipelineTriggersJobProperty")
        trigger = ET.SubElement(ET.SubElement(prop, "triggers"), "org.jenkinsci.plugins.gwt.GenericTrigger")
        ET.SubElement(trigger, "silentResponse").text = "true"
        for key, value in config.HOOK_FILTER.items():
            ET.SubElement(trigger, key).text = value
        fields = ET.SubElement(trigger, "genericVariables")
        for key, path in config.HOOK_FIELDS.items():
            variable = ET.SubElement(fields, "variable")
            ET.SubElement(variable, "key").text = key
            ET.SubElement(variable, "value").text = path
        return prop

    def test_repair_only_identical_managed_trigger_properties(self):
        client = Mock()
        client.config.return_value = None
        client.state.return_value = dict(inQueue=False, builds=[])

        def save(path, data, **kwargs):
            client.config.return_value = ET.fromstring(data)

        def sync(apply):
            return deploy.sync_webhook(client, "b" * 40, apply=apply)

        client.create.side_effect = client.request.side_effect = save
        client.register.side_effect = lambda *args: self.add_trigger(client.config.return_value)
        self.assertEqual(sync(True), "create")
        job = client.config.return_value
        ET.SubElement(job.find("properties"), "unrelated").text = "keep"
        duplicate = self.add_trigger(job)
        ET.indent(job)
        # A different plugin option must not be dropped, even when the filter matches.
        option = ET.SubElement(duplicate.find("triggers/*"), "overrideQuietPeriod")
        option.text = "true"
        client.register.reset_mock(side_effect=True)
        with self.assertRaisesRegex(ValueError, "Unmanaged"):
            sync(True)
        duplicate.find("triggers/*").remove(option)
        foreign = ET.fromstring(ET.tostring(job))
        for trigger in foreign.findall(".//triggers/*"):
            trigger.find("regexpFilterExpression").text = "local filter"
        client.config.side_effect = [foreign, job, foreign]
        with self.assertRaisesRegex(ValueError, "Unmanaged"):
            sync(True)
        with self.assertRaisesRegex(ValueError, "changed during upgrade"):
            sync(True)
        client.config.side_effect = None
        before = ET.tostring(job)
        self.assertEqual(sync(False), "upgrade")
        self.assertEqual(ET.tostring(job), before)
        client.request.assert_not_called()
        client.register.assert_not_called()
        self.assertEqual(sync(True), "upgrade")
        saved = client.config.return_value
        self.assertEqual(len(saved.findall(".//triggers/*")), 1)
        self.assertEqual(saved.findtext("properties/unrelated"), "keep")
        self.assertEqual(sync(True), "unchanged")
        client.request.assert_called_once()
        client.register.assert_called_once()

    def test_only_check_dispatcher_plugins(self):
        client = Mock()
        client.state.return_value = {"plugins": [{"shortName": name, "active": True} for name in
            ("workflow-job", "workflow-cps", "workflow-basic-steps", "workflow-durable-task-step",
             "workflow-multibranch", "cloudbees-folder", "credentials-binding", "github-branch-source",
             "pipeline-build-step", "generic-webhook-trigger", "pipeline-utility-steps", "http_request", "lockable-resources")]}
        self.assertEqual(deploy.preflight(client, webhook=True, webhook_only=True), ([], []))
        client.state.return_value["plugins"].pop()
        self.assertIn("lockable-resources", deploy.preflight(client, webhook=True, webhook_only=True)[0][0])

    def test_migrate_and_run_without_checkout(self):
        client = Mock()
        client.state.return_value = dict(inQueue=False, builds=[])
        xml = ET.fromstring(config.scm_definition("maintenance"))
        sha = "d" * 40
        xml.find("description").text = "TGOSKits GitHub workflow_job dispatcher " + sha
        xml.find("definition/scriptPath").text = "scripts/jenkins/pipelines/system/webhook.groovy"
        xml.find("definition/scm/branches/*/name").text = sha
        xml.find("definition/lightweight").text = "false"
        client.config.return_value = xml
        def update(path, data, **kwargs):
            client.config.return_value = ET.fromstring(data)
        client.request.side_effect = update
        client.register.side_effect = lambda *args: self.add_trigger(client.config.return_value)
        def sync(apply):
            return deploy.sync_webhook(client, "b" * 40, apply=apply)
        xml.find("definition/scm/branches/*/name").text = "main"
        with self.assertRaisesRegex(ValueError, "Unmanaged"):
            sync(True)
        xml.find("definition/scm/branches/*/name").text = sha
        self.assertEqual(sync(False), "upgrade")
        client.request.assert_not_called()
        queued = dict(inQueue=True, builds=[])
        running = dict(inQueue=False, builds=[dict(number=98, building=True)])
        client.state.return_value = queued
        with (patch.object(deploy.time, "monotonic", side_effect=[0, 901]),
              patch.object(deploy.time, "sleep") as sleep, self.assertRaisesRegex(ValueError, "busy")):
            sync(True)
        sleep.assert_not_called()
        client.request.assert_not_called()
        client.register.assert_not_called()
        client.state.side_effect = [queued, running, dict(inQueue=False, builds=[])]
        with patch.object(deploy.time, "sleep") as sleep:
            sync(True)
        self.assertEqual(sleep.call_count, 2)
        client.state.side_effect = None
        client.state.return_value = dict(inQueue=False, builds=[])
        self.assertEqual(deploy.sync_webhook(client, "c" * 40, apply=True), "unchanged")
        client.request.assert_called_once()
        client.register.assert_called_once()
        job = client.config.return_value
        self.assertIsNone(job.find("definition/scm"))
        self.assertEqual(job.findtext("definition/sandbox"), "true")
        script = job.findtext("definition/script")
        self.assertNotIn("checkout", script)
        with tempfile.TemporaryDirectory() as tmp:
            app = Path(tmp) / "dispatcher.pyz"
            app.write_bytes(base64.b64decode(re.search(r"file: 'dispatcher[.]pyz', encoding: 'Base64', text: '([A-Za-z0-9+/=]{100,})'", script)[1], validate=True))
            result = subprocess.run([sys.executable, "-I", "-B", app], cwd=tmp,
                                    env={"HOOK_RUN": "invalid"}, capture_output=True, text=True)
            self.assertIn("ValueError: Invalid delivery", result.stderr)
        job.find(".//silentResponse").text = "false"
        self.assertEqual(sync(False), "refresh")
        job.find(".//silentResponse").text = "true"
        variable = job.find(".//genericVariables/*")
        for key, value in (("expressionType", "XPath"), ("regexpFilter", "[0-9]"), ("defaultValue", "1")):
            field = ET.SubElement(variable, key)
            field.text = value
            with self.subTest(key=key):
                self.assertEqual(sync(False), "refresh")
            variable.remove(field)
        job.find(".//regexpFilterExpression").text = "wrong filter"
        self.assertEqual(sync(False), "refresh")
        job.find("definition/script").text += " // manual change"
        with self.assertRaisesRegex(ValueError, "Unmanaged"):
            sync(True)

        # The job can also change while waiting to register the trigger after an upgrade.
        live = deploy.Jenkins("http://localhost", "user", "test")
        with (patch.object(live, "state", side_effect=[running, dict(inQueue=False, builds=[])]),
              patch.object(live, "config", return_value=job), patch.object(deploy.time, "sleep"),
              patch.object(live, "request", side_effect=AssertionError("ran changed webhook"))):
            with self.assertRaisesRegex(ValueError, "Unmanaged"):
                live.register(deploy.WEBHOOK, False, False)


class CaseReplayTests(unittest.TestCase):
    def test_repository_controller_retries_the_original_plan_without_an_actions_attempt(self):
        sha = "a" * 40
        def check(number, name, content, status="failure", attempt=1):
            return dict(id=number, name=name, app={"slug":"ci"}, head_sha=sha, external_id=f"gh-123-{attempt}",
                        status="completed", conclusion=status, completed_at="then",
                        output=dict(text="<!-- tgoskits:v1 " + json.dumps(content) + " -->"))
        keys = ("done", "blocked", "bad")
        metadata = dict(build="68", repository=True, preflight=True, heartbeat=1, failed_phases=["workspace"],
                        plan=[["workspace", key, key] for key in keys])
        checks = [check(1, "Jenkins / CI", metadata)]
        for number, (key, result) in enumerate(zip(keys, ("success", "cancelled", "failure")), 2):
            checks.append(check(number, "Workspace / " + key, [[key,result,"-"]], result))
        tail = f"pull_request:{'b'*40}::refs/pull/3/head:target=dev"
        root = f"ci:{sha}:gh-123-1:{tail}"
        params = dict(CI_REF=root)
        with (patch.dict(os.environ, HOOK_ACTION="requested_action", HOOK_CHECK="1", HOOK_REQUEST="gh-123-1",
                         HOOK_SENDER="owner", HOOK_FINISHED="then", HOOK_IDENTIFIER="failed-68",
                         HOOK_CHECK_NAME="Jenkins / CI", JENKINS_APP_SLUG="ci"),
              patch.object(replay, "github_get", side_effect=lambda path: checks[int(path.split("/")[1])-1]
                           if path.startswith("check-runs/") else dict(permission=role)),
              patch.object(replay, "check_runs", return_value=checks), patch.object(replay, "verify_parent", return_value=params),
              patch.object(hook.Jenkins, "from_env"), patch.object(hook, "follow_request") as follow,
              patch.object(hook, "retry_exists", return_value=False) as exists):
            role = "read"
            with self.assertRaisesRegex(ValueError, "permission"):
                hook.main()
            role = "write"
            # The Check detail endpoint may be ahead of the paged list.
            with (patch.object(replay, "check_runs", return_value=[dict(checks[0], status="in_progress"), *checks[1:]]),
                  patch.object(hook, "Path") as checkpoint):
                hook.main()
                checkpoint.return_value.write_text.assert_called_once_with("PROBE_CHECKS")
                follow.assert_not_called()
            # The final Check can appear before Jenkins releases the parent.
            with (patch.object(replay, "verify_parent", side_effect=bridge.RetryBusy("finishing")),
                  patch.object(hook, "Path") as checkpoint):
                hook.main()
                checkpoint.return_value.write_text.assert_called_once_with("PROBE_DRAIN")
                follow.assert_not_called()
            hook.main()
            self.assertEqual(follow.call_args.args[1:],
                             ({"CI_REF":f"ci:{sha}:gh-123-2:{tail}:retry=68.1.bad,blocked"}, sha, "gh-123-2"))
            follow.reset_mock()
            exists.return_value = True
            hook.main()
            exists.return_value = False
            with patch.dict(os.environ, HOOK_IDENTIFIER="all-67"):
                hook.main()
            follow.assert_not_called()
            with patch.dict(os.environ, HOOK_IDENTIFIER="all-68"):
                hook.main()
            self.assertEqual(follow.call_args.args[1]["CI_REF"], f"ci:{sha}:gh-123-2:{tail}")
            # A partial retry must not discard previous passes or accept an old button.
            checks += [check(5, "Jenkins / CI", dict(metadata, build="80", retry_of="68", plan=metadata["plan"][1:]), attempt=2),
                       check(6, "Workspace / bad", [["bad","success","-"]], "success", 2),
                       check(7, "Workspace / blocked", [["blocked","failure","-"]], attempt=2)]
            follow.reset_mock()
            hook.main()
            follow.assert_not_called()
            os.environ.update(HOOK_CHECK="5", HOOK_REQUEST="gh-123-2", HOOK_IDENTIFIER="failed-80")
            hook.main()
            self.assertEqual(follow.call_args.args[1]["CI_REF"], f"ci:{sha}:gh-123-3:{tail}:retry=68.1.blocked")
            os.environ.update(HOOK_ACTION="rerequested", HOOK_IDENTIFIER="")
            hook.main()
            self.assertEqual(follow.call_args.args[1]["CI_REF"], f"ci:{sha}:gh-123-3:{tail}")

    def test_only_original_case_can_replay_and_siblings_still_count(self):
        def check(number, name, content):
            return dict(id=number, head_sha="a"*40, app={"slug": "ci"}, external_id="gh-42-1",
                        name=name, status="completed", conclusion="failure", completed_at="then",
                        output=dict(text="<!-- tgoskits:v1 " + json.dumps(content) + " -->"))
        parent = check(1, "Jenkins / CI", dict(build="68", repository=True, preflight=True, repairable=True, failed_phases=["workspace"],
                       plan=[["workspace", key, key] for key in ("fmt", "lint")]))
        case = check(2, "Workspace / fmt", [["fmt","failure","-"]])
        sibling = check(3, "Workspace / lint", [["lint","failure","-"]])
        checks = [parent, case, sibling]

        def read(path):
            if not path.startswith("check-runs/"):
                return perm
            return next(row for row in checks if row["id"] == int(path.rsplit("/", 1)[1]))

        def send(path, payload, patch=False):
            if patch:
                target = read(path)
                # GitHub can accept a new summary without reopening a completed Check.
                if target["status"] == "completed" and payload["status"] != "completed":
                    payload.pop("status")
            else:
                self.assertEqual(path, "check-runs")
                target = dict(id=max(r["id"] for r in checks) + 1, app={"slug": "ci"}, conclusion=None, completed_at=None)
                checks.append(target)
            target.update(payload)
            if target["status"] == "completed":
                target["completed_at"] = "later"
            return target

        def latest(row):
            return next(item for item in reversed(checks)
                        if item["name"] == row["name"] and item["external_id"] == row["external_id"])

        def request(row, build):
            os.environ.update(HOOK_CHECK=str(row["id"]), HOOK_FINISHED=row["completed_at"], BUILD_NUMBER=build)

        with patch.dict(os.environ, HOOK_ACTION="requested_action", HOOK_CHECK="2",
                        HOOK_REQUEST="gh-42-1", HOOK_SENDER="owner", HOOK_FINISHED="then",
                        HOOK_IDENTIFIER="rerun-43", BUILD_NUMBER="123", JENKINS_APP_SLUG="ci"), \
                patch.object(replay, "github_get", side_effect=read), \
                patch.object(replay, "check_runs", return_value=checks), \
                patch.object(check_state, "check_runs", return_value=checks), \
                patch.object(replay, "github_request", side_effect=send), \
                patch.object(replay, "verify_parent") as verify:
            case["details_url"] = "https://jenkins.rcoreos.com/job/TGOSKits/job/Common/job/tgoskits-workspace/43/console"
            perm = dict(permission="read")
            with self.assertRaises(ValueError):
                replay.prepare()
            perm["permission"] = "write"
            with (patch.dict(os.environ, REPLAY_MODE="prepare", HOOK_CHECK_NAME=case["name"]),
                  patch.object(replay, "verify_parent", side_effect=bridge.RetryBusy("finishing")),
                  patch.object(replay, "Path") as checkpoint):
                hook.main()
                checkpoint.return_value.write_text.assert_called_once_with("wait\n")
                self.assertEqual(len(checks), 3)
            # The delivery can arrive before the list endpoint indexes the case or its parent.
            for partial in ([], [case], [parent, sibling], [parent, dict(case, status="in_progress"), sibling]):
                with (self.subTest(indexed=[row["name"] for row in partial]),
                      patch.dict(os.environ, REPLAY_MODE="prepare", HOOK_CHECK_NAME=case["name"]),
                      patch.object(replay, "check_runs", return_value=partial),
                      patch.object(replay, "Path") as checkpoint):
                    hook.main()
                    checkpoint.return_value.write_text.assert_called_once_with("wait\n")
                    verify.assert_not_called()
                    self.assertEqual(len(checks), 3)
            # A completed failure whose attempted in-place replay updated only
            # the text must neither grant a pass nor block a sibling replay.
            prior = replay.record(parent)
            prior.update(replay="122", previous="43", prior_result="failure")
            parent["output"] = check(1, "", prior)["output"]
            sibling["output"] = check(3, "", [["lint", "running", "Replaying"]])["output"]
            sibling["details_url"] = replay.console("TGOSKits/System/tgoskits-webhook", "122")
            sibling["conclusion"] = "success"
            with self.assertRaises(RuntimeError):
                replay.prepare()
            sibling["conclusion"] = "failure"
            # A separate manual job at the same SHA must not supersede this case.
            checks.append(dict(case, id=999, external_id="gh-99-1"))
            # If the child Check could not be registered, the replacement
            # controller still needs to offer both ways to retry the failed run.
            def fail_child(path, payload, patch=False):
                if payload.get("name") == case["name"]:
                    raise OSError("child unavailable")
                return send(path, payload, patch)

            with patch.dict(os.environ, BUILD_NUMBER="121"):
                with patch.object(replay, "github_request", side_effect=fail_child), self.assertRaises(OSError):
                    replay.prepare()
                replay.finish("ABORTED", "")
            parent = latest(parent)
            self.assertEqual(parent["conclusion"], "failure")
            self.assertEqual([item["identifier"] for item in parent["actions"]], ["failed-68", "all-68"])
            self.assertEqual(latest(case)["id"], case["id"])
            verify.reset_mock()
            self.assertEqual(replay.prepare()[:3], ("TGOSKits/Common/tgoskits-workspace","68","fmt"))
            checks.remove(read("check-runs/999"))
            verify.assert_called_once_with("68", "a"*40, "gh-42-1")
            self.assertEqual([row["status"] for row in (parent, case)], ["completed", "completed"])
            parent, case = latest(parent), latest(case)
            self.assertEqual(parent["status"], "in_progress")
            self.assertIsNone(case["conclusion"])
            with self.subTest(stage="before Jenkins assigns a build number"):
                self.assertEqual(case["status"], "queued")
                self.assertEqual(check_state.record(case)[0][1], "pending")
            self.assertTrue(case["details_url"].endswith("/tgoskits-webhook/123/console"))
            replay.started("44")
            self.assertEqual(case["status"], "in_progress")
            self.assertTrue(case["details_url"].endswith("/tgoskits-workspace/44/console"))
            self.assertTrue(case["output"]["summary"].startswith("[Console Output]("))
            replay.finish("SUCCESS", "44")
            self.assertIn("/tgoskits-ci/68/console", parent["output"]["summary"])
            self.assertTrue(parent["output"]["summary"].startswith("**❌ Failed**"))
            self.assertIn("Last replay", parent["output"]["summary"])
            self.assertEqual([(item["label"], item["identifier"]) for item in parent["actions"]],
                             [("Re-run failed jobs", "failed-68"), ("Re-run all jobs", "all-68")])
            self.assertIn("Re-run failed jobs", parent["output"]["summary"])
            self.assertIn("Workspace / fmt", parent["output"]["summary"])
            self.assertIn("/tgoskits-workspace/44/console", parent["output"]["summary"])
            self.assertEqual(case["conclusion"], "success")
            self.assertIn("/44/console", case["details_url"])
            self.assertEqual(parent["conclusion"], "failure")
            self.assertIn("[Workspace / lint](https://github.com/rcore-os/tgoskits/runs/3)", parent["output"]["summary"])
            self.assertEqual(read("check-runs/2")["conclusion"], "failure")
            rows, _ = check_state.snapshot("a"*40, "gh-42-1", "ci", "Jenkins / CI", through=1, records=reversed(checks))
            self.assertEqual(check_state.pending_ids(set(rows)-{"Jenkins / CI"}, rows), {"lint"})
            # A missing predecessor must not let an isolated green replay authorize a pass.
            with self.subTest(stage="incomplete history"), self.assertRaises(RuntimeError):
                check_state.snapshot("a"*40, "gh-42-1", "ci", "Jenkins / CI", through=1,
                              records=[row for row in checks if row["id"] != 2])
            # A duplicate delivery for the old ID cannot enqueue another child.
            self.assertIsNone(replay.prepare())
            self.assertEqual(verify.call_count, 1)
            # Only a chain of identified replacements may override the old failure.
            for conflict in (dict(case, id=500), dict(checks[0], id=500)):
                with self.assertRaises(RuntimeError):
                    check_state.snapshot("a"*40, "gh-42-1", "ci", "Jenkins / CI", through=1, records=checks+[conflict])
            self.assertEqual(check_state.hook_plan("a"*40, "gh-42-1", "ci", "ci")[0], "68")
            # GitHub can close a replacement while it still carries the last
            # progress message. It remains retryable, never an inherited pass.
            for status, message, conclusion in (("running", "Replaying", "cancelled"),
                                                ("pending", "Waiting for Jenkins build number", "timed_out")):
                previous = sibling
                sibling = check(max(c["id"] for c in checks) + 1, previous["name"],
                                dict(replaces=previous["id"], record=[["lint", status, message]]))
                sibling.update(details_url=previous["details_url"], conclusion=conclusion)
                checks.append(sibling)
                rows, _ = check_state.snapshot("a"*40, "gh-42-1", "ci", "Jenkins / CI", through=1, records=checks)
                self.assertEqual(check_state.pending_ids(set(rows)-{"Jenkins / CI"}, rows), {"lint"})
                self.assertEqual(check_state.record(sibling)[0][1], conclusion)
            os.environ.update(HOOK_ACTION="rerequested")
            request(sibling, "124")
            self.assertEqual(replay.prepare()[:3], ("TGOSKits/Common/tgoskits-workspace", "68", "lint"))
            # A missed live link followed by a failed parent write must not
            # leave a queued case or rewrite an already completed child.
            def fail_parent(path, payload, patch=False):
                if path == f"check-runs/{latest(parent)['id']}":
                    raise OSError("parent write unavailable")
                return send(path, payload, patch)

            with patch.object(replay, "github_request", side_effect=fail_parent), self.assertRaises(OSError):
                replay.finish("SUCCESS", "45")
            self.assertEqual(latest(sibling)["conclusion"], "success")
            with patch.object(replay, "github_request", side_effect=send) as retry:
                replay.finish("SUCCESS", "45")
                self.assertEqual([call.args[0] for call in retry.call_args_list],
                                 [f"check-runs/{latest(parent)['id']}"])
            parent, sibling = latest(parent), latest(sibling)
            self.assertEqual(sibling["status"], "completed")
            self.assertTrue(sibling["details_url"].endswith("/tgoskits-workspace/45/console"))
            self.assertEqual(parent["conclusion"], "success")
            self.assertEqual([item["identifier"] for item in parent["actions"]], ["all-68"])
            self.assertNotIn("Re-run failed jobs", parent["output"]["summary"])
            request(sibling, "125")
            self.assertEqual(replay.prepare()[:3], ("TGOSKits/Common/tgoskits-workspace", "68", "lint"))
            with patch.object(replay.Jenkins, "from_env") as client, patch.dict(os.environ,
                    JENKINS_JOB_URL="https://jenkins.rcoreos.com/job/ci", JENKINS_USER="test", JENKINS_API_TOKEN=""):
                import io
                def artifact(path, **kwargs):
                    self.assertIn("/46/artifact/target/jenkins/checks/lint/", path)
                    return kwargs["reader"](io.BytesIO(b"exit 1\n@E0308 tools/example.rs:1\nL123 cargo failed\nsecret value\n<script>\n---\ncommand 7s"))
                client.return_value.request.side_effect = artifact
                report = replay.replay_evidence("TGOSKits/Common/tgoskits-workspace", "46", "lint")
                self.assertEqual(report, ["exit 1", "@E0308 tools/example.rs:1", "L123 cargo failed", "---", "command 7s"])
                rendered = dict(summary="[Logs](https://jenkins.rcoreos.com/job/ci/46/execution/node/829/log/)\n\nL123 cargo failed",
                                annotations=[dict(path="tools/example.rs")],
                                data=[["lint", "failure", "exit 1"]])
                replay.finish("FAILURE", "46", rendered)
            parent, sibling = latest(parent), latest(sibling)
            self.assertTrue(sibling["output"]["summary"].startswith(rendered["summary"]))
            self.assertIn(f"[Jenkins / CI](https://github.com/rcore-os/tgoskits/runs/{parent['id']})",
                          sibling["output"]["summary"])
            self.assertNotIn("annotations", sibling["output"])
            self.assertIn("L123 cargo failed", sibling["output"]["summary"])
            self.assertNotIn("secret", sibling["output"]["summary"])
            self.assertNotIn("<script>", sibling["output"]["summary"])
            self.assertEqual(parent["conclusion"], "failure")
            self.assertIn(f"[Workspace / lint](https://github.com/rcore-os/tgoskits/runs/{sibling['id']})",
                          parent["output"]["summary"])
            # An infrastructure failure in another phase must survive a green replay.
            data = replay.record(parent)
            data.update(failed_phases=["workspace", "arceos"], repairable=True)
            data["plan"].append(["arceos", "boot", "Boot"])
            envelope = check_state.check_data(parent)
            envelope["record"] = data
            parent.update(output=check(1, "", envelope)["output"])
            boot = dict(check(4, "ArceOS / boot", [["boot", "success", "-"]]), conclusion="success")
            checks.append(boot)
            request(sibling, "126")
            replay.prepare()
            replay.finish("SUCCESS", "47")
            parent, sibling = latest(parent), latest(sibling)
            request(sibling, "127")
            self.assertEqual(parent["conclusion"], "failure")
            self.assertIn("unconfirmed", parent["output"]["summary"])
            self.assertEqual([item["identifier"] for item in parent["actions"]], ["all-68"])
            # A failed retry without a plan cannot authorize replay. Once a later
            # retry succeeds, that empty attempt must not block the surviving cases.
            empty = dict(check(8, "Jenkins / CI", dict(build="69", retry_of="68", plan=None)),
                         external_id="gh-42-2")
            checks.append(empty)
            with self.assertRaisesRegex(RuntimeError, "before publishing"):
                replay.prepare()
            newer = dict(check(5, "Jenkins / CI", dict(build="70", preflight=True, repairable=True,
                         retry_of="68", failed_phases=[], plan=[["arceos", "boot", "Boot"]])),
                         external_id="gh-42-3", conclusion="success")
            checks.extend([newer, dict(boot, id=6, external_id="gh-42-3")])
            self.assertEqual(replay.prepare()[1:3], ("68", "lint"))
            newer, sibling = latest(newer), latest(sibling)
            self.assertEqual(newer["status"], "in_progress")
            # A full rerun can register while the old single-case build waits.
            fresh = dict(check(7, "Jenkins / CI", dict(build="71", plan=[["workspace", "lint", "lint"]])),
                         external_id="gh-42-4", status="in_progress")
            checks.append(fresh)
            with patch.dict(os.environ, REPLAY_MODE="finish"):
                replay.finish("ABORTED", "")
            self.assertEqual(fresh["status"], "in_progress")
            with self.assertRaisesRegex(ValueError, "Superseded"):
                replay.prepare()
            checks.pop()
            self.assertEqual(sibling["conclusion"], "cancelled")
            self.assertEqual(newer["conclusion"], "failure")
            self.assertIn("/tgoskits-ci/70/console", newer["output"]["summary"])
            self.assertEqual(parent["conclusion"], "failure")
            # A stale green conclusion must not overrule a corrupt sibling record.
            case["output"]["text"] = "unverified"
            request(sibling, "128")
            with self.assertRaises(RuntimeError):
                replay.prepare()
