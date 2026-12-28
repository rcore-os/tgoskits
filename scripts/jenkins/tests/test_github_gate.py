"""Verify Jenkins handoff, Preflight and selective retry coverage."""

from contextlib import contextmanager, redirect_stdout
import io
import json
import os
from pathlib import Path
import sys
import tempfile
import unittest
from unittest.mock import patch

with patch.object(sys, "path", [str(Path(__file__).resolve().parents[1] / "github"), *sys.path]):
    import github_gate as gate
    import repository
    import check_state
    from github_bridge import Jenkins
    from jenkins_client import Cancellation, RetryBusy, TemporaryFailure


def output(data):
    # Display text can change independently of the gate protocol.
    return {"summary": "Any **presentation**", "text": "<!-- tgoskits:v1 " + json.dumps(data) + " -->"}


def controller(preflight=False, heartbeat=9999999999, *, plan=None):
    if plan is not None:
        return output(dict(preflight=preflight, heartbeat=heartbeat, build="17", plan=plan))
    return output(dict(preflight=preflight, heartbeat=heartbeat))


def grouped(check, phase, *entries):
    rows = [[key, result, "31s"] for key, result in entries]
    return dict(check, name="Jenkins / " + phase, output=output(rows))


@contextmanager
def monitor_clock():
    def advance(seconds):
        clock.return_value += seconds

    with (patch.object(gate.time, "monotonic", return_value=0) as clock,
          patch.object(gate.time, "sleep", side_effect=advance)):
        yield


class JenkinsGate(unittest.TestCase):
    def setUp(self):
        # Simulated system runs must not inherit the hosting workflow's hybrid policy.
        self.enterContext(patch.dict(os.environ, GITHUB_WORKFLOW_REF="", EXPECTED_JENKINS_PLAN=""))
        del os.environ["EXPECTED_JENKINS_PLAN"]

    def test_native_preflight_verifies_only_the_matching_repository_plan(self):
        sha, base = "a"*40, "b"*40
        request = repository.request_id(sha, "refs/pull/15/head", "dev", base)
        shared = dict(head_sha=sha, app={"slug":"ci"}, external_id=request)
        plan = [["static", "lint", "Lint"], ["starry", "qemu", "QEMU"]]
        metadata = dict(repository=True, build="13", preflight=True, heartbeat=9999999999, plan=plan)
        owner = dict(shared, id=1, name="Jenkins / CI", status="in_progress", output=output(metadata))
        passed = dict(shared, id=2, name="Preflight / lint", status="completed", conclusion="success",
                      output=output([["lint", "success", "ok"]]))
        with (patch.dict(os.environ, GITHUB_EVENT_NAME="pull_request", TEST_SHA=sha, JENKINS_APP_SLUG="ci",
                         GITHUB_BASE_REF="dev", GITHUB_HEAD_REF="", PR_BASE_SHA=base, PR_NUMBER="15", WAIT_FOR_PREFLIGHT="true",
                         EXPECTED_JENKINS_PLAN=json.dumps({"static":["lint"],"starry":["qemu"]})),
              monitor_clock(), patch.object(gate, "check_runs", return_value=[owner, passed]) as get,
              patch.object(Jenkins, "from_env", side_effect=AssertionError("native verifier must be read-only"))):
            self.assertEqual(gate.repository_preflight(), 0)
            with patch.dict(os.environ, PR_NUMBER="16"), self.assertRaisesRegex(RuntimeError, "matching"):
                gate.repository_preflight()
            with patch.dict(os.environ, EXPECTED_JENKINS_PLAN='{"static":["fmt"]}'), self.assertRaisesRegex(ValueError, "mismatch"):
                gate.repository_preflight()
            failed = dict(passed, conclusion="failure", output=output([["lint","failure","reason"]]))
            get.return_value = [dict(owner, status="completed", conclusion="failure"), failed]
            with self.assertRaisesRegex(RuntimeError, "Preflight"):
                gate.repository_preflight()
            # Results arrive across pages, sometimes before their controller or machine record.
            get.side_effect = [[passed], [dict(owner, output={})], [owner, passed]]
            self.assertEqual(gate.repository_preflight(), 0)
            get.side_effect = None
            get.reset_mock()
            get.return_value = [dict(owner, status="completed", conclusion="success")]
            with self.assertRaisesRegex(RuntimeError, "Preflight"):
                gate.repository_preflight()
            self.assertLess(get.call_count, 10)
            # A failed downstream test cannot revoke a verified Preflight.
            get.return_value = [dict(owner, status="completed", conclusion="failure"), passed]
            self.assertEqual(gate.repository_preflight(), 0)
            # The new controller is registered before the subset is checked.
            retry = dict(owner, id=3, external_id=request[:-1]+"2",
                         output=output(dict(metadata, retry_of="13", build="21", plan=[plan[1]])))
            get.return_value.append(retry)
            self.assertEqual(gate.repository_preflight(), 0)
            branch = "feat/ci-jenkins-qemu"
            ref = "refs/heads/" + branch
            fork = "d"*40
            push = repository.request_id(sha, ref, base=fork)
            with patch.dict(os.environ, GITHUB_EVENT_NAME="push", GITHUB_REF=ref, PUSH_FORK_POINT=fork):
                self.assertEqual(repository.verifier_requests(sha)[0], push)
                get.return_value = [dict(item, external_id=push) for item in (owner, passed)]
                self.assertEqual(gate.repository_preflight(), 0)
            with (patch.dict(os.environ, GITHUB_HEAD_REF=branch, PR_ACTION="synchronize"),
                  patch.object(repository.gh, "branch_pulls", side_effect=AssertionError("PR state can change")),
                  patch.object(repository, "policy", return_value={"mode":"hybrid"}) as policy,
                  patch.object(repository.gh, "github_get", side_effect=[
                      OSError("temporary failure"), {"merge_base_commit":{}},
                      {"merge_base_commit":{"sha":fork}}]) as compare):
                self.assertEqual(gate.repository_preflight(), 0)
                compare.assert_called_with(f"compare/{base}...{sha}?per_page=1", first_page=True)
                # A previous failed dispatch must not hide the valid, wider fallback.
                compare.side_effect = None
                compare.return_value = {"merge_base_commit":{"sha":fork}}
                full = repository.push_request(sha, branch, "")
                notice = dict(shared, name=check_state.DISPATCH, external_id="dispatch:" + push, conclusion="failure")
                get.return_value = [notice, *(dict(item, external_id=full) for item in (owner, passed))]
                self.assertEqual(gate.repository_preflight(), 0)
                get.return_value = [notice]
                with self.assertRaisesRegex(RuntimeError, "dispatch failed"):
                    gate.repository_preflight()
                # A dedicated PR is self-contained even while branch policy lookup is unavailable.
                get.return_value = [owner, passed]
                with patch.object(repository, "policy", side_effect=OSError("branch unavailable")):
                    self.assertEqual(gate.repository_preflight(), 0)
                # A full plan needs no comparison, but it still needs a matching branch policy.
                get.return_value = [dict(item, external_id=full) for item in (owner, passed)]
                compare.side_effect = OSError("comparison unavailable")
                self.assertEqual(gate.repository_preflight(), 0)
                policy.return_value = {"mode":"system"}
                with self.assertRaisesRegex(RuntimeError, "matching"):
                    gate.repository_preflight()
                self.assertEqual(repository.verifier_requests(sha), [request])
                policy.return_value = {"mode":"hybrid"}
                with patch.dict(os.environ, PR_ACTION="edited"):
                    self.assertEqual(repository.verifier_requests(sha), [request])

    def test_mainline_plan_allows_image_publication_only_with_a_live_controller(self):
        sha = "a" * 40
        request = repository.push_request(sha, "dev", "")
        metadata = dict(repository=True, build="13", preflight=False, heartbeat=9999999999)
        pending = dict(head_sha=sha, app={"slug":"ci"}, external_id=request, name="Jenkins / CI",
                       id=1, status="in_progress", output=output(metadata))
        planned = dict(pending, output=output(dict(metadata, plan=[["static", "lint", "Lint"]])))
        with (patch.dict(os.environ, GITHUB_EVENT_NAME="push", GITHUB_REF="refs/heads/dev", TEST_SHA=sha,
                         PUSH_FORK_POINT="", JENKINS_APP_SLUG="ci", WAIT_FOR_PREFLIGHT="false",
                         EXPECTED_JENKINS_PLAN='{"static":["lint"]}'),
              monitor_clock(), patch.object(gate, "check_runs") as get):
            get.side_effect = lambda _: [pending if gate.time.monotonic() < 60 * 60 else planned]
            self.assertEqual(gate.repository_preflight(), 0)
            get.side_effect = None
            get.return_value = [dict(pending, output=output(dict(metadata, heartbeat=1)))]
            with self.assertRaisesRegex(RuntimeError, "stopped updating"):
                gate.repository_preflight()
            get.return_value = []
            start = gate.time.monotonic()
            with self.assertRaisesRegex(RuntimeError, "matching"):
                gate.repository_preflight()
            self.assertEqual(gate.time.monotonic() - start, gate.HANDOFF_SECONDS)

    def test_individual_checks_preserve_sibling_passes_on_failure(self):
        sha = "a" * 40
        base = dict(head_sha=sha, app={"slug": "ci"}, status="completed", external_id="gh-42-1")
        rows = [dict(base, name="Jenkins / CI", output=controller(True), conclusion="failure", id=1)]
        for index, (phase, key, result) in enumerate([
                ("Preflight", "lint", "success"), ("Workspace", "fmt", "success"),
                ("Workspace", "build", "failure")], 2):
            rows.append(dict(base, name=f"{phase} / {key}", output=output([[key, result, "-"]]),
                             conclusion=result, id=index))
        def read():
            return gate.snapshot(sha, "gh-42-1", "ci", "Jenkins / CI", through=1, records=rows)
        checks, confirmed = read()
        self.assertTrue(confirmed)
        self.assertEqual(check_state.pending_ids(set(checks) - {"Jenkins / CI"}, checks), {"build"})
        # A retry can stop after publishing its plan, before its case Checks exist.
        # Preserve only passes outside that retry, even if the old rows appeared late.
        retry = dict(rows[0], id=5, external_id="gh-42-2",
                     output=controller(plan=[["static", "lint", "Lint"], ["workspace", "build", "Build"]]))
        latest, confirmed = gate.snapshot(sha, "gh-42-1", "ci", "Jenkins / CI", through=2,
                                          records=[retry, *rows])
        self.assertEqual(check_state.pending_ids(set(checks) - {"Jenkins / CI"}, latest), {"lint", "build"})
        self.assertFalse(confirmed)
        rows[0]["output"] = output(dict(preflight=False, heartbeat=9999999999,
                                        failed_phases=["static", "workspace"]))
        checks, confirmed = read()
        self.assertFalse(confirmed)
        self.assertEqual(check_state.pending_ids(set(checks) - {"Jenkins / CI"}, checks), {"lint", "build"})
        rows[-1]["name"] = "Workspace / unexpected"
        with self.assertRaises(RuntimeError):
            read()

    def test_retry_accumulates_only_same_run_success_and_runs_blocked_checks(self):
        sha = "a" * 40
        parent = "Jenkins / CI"
        def result(attempt, conclusion):
            return dict(name=parent, head_sha=sha, app={"slug": "ci"}, id=attempt, output=controller(),
                        external_id=f"gh-42-{attempt}", status="completed", conclusion=conclusion)
        rows = [grouped(result(1, "success"), "AxVisor", ("qemu", "success")),
                dict(result(2, "failure"), output=controller(True)),
                grouped(result(2, "success"), "Preflight", ("lint", "success")),
                grouped(result(2, "failure"), "Workspace", ("build", "success"), ("std-tests", "failure")),
                grouped(result(2, "cancelled"), "StarryOS", ("board", "cancelled")),
                dict(grouped(result(2, "success"), "AxVisor", ("qemu", "success")), external_id="gh-43-2")]
        plan = {"static": [{"id": "lint"}], "workspace": [{"id": "std-tests"}, {"id": "build"}],
                "starry": [{"id": "board"}], "axvisor": [{"id": "qemu"}]}
        env = dict(TEST_SHA=sha, REQUEST_ID="gh-42-2", GITHUB_RUN_ID="42", GITHUB_RUN_ATTEMPT="3",
                   JENKINS_APP_SLUG="ci", SELECTED=json.dumps(plan), GITHUB_STEP_SUMMARY=os.devnull)
        with patch.dict(os.environ, env), patch("github_api.github_get") as get, patch.object(
                gate, "retry_failed") as retry, patch.object(gate.time, "sleep"):
            def page(records):
                return dict(total_count=len(records), check_runs=records)
            retry_plan = [["workspace", "std-tests", "Std"], ["starry", "board", "Board"], ["axvisor", "qemu", "QEMU"]]
            again = rows + [dict(result(3, "failure"), output=controller(plan=retry_plan)),
                            grouped(result(3, "success"), "Workspace", ("std-tests", "success")),
                            grouped(result(3, "failure"), "StarryOS", ("board", "failure")),
                            grouped(result(3, "success"), "AxVisor", ("qemu", "success"))]
            starting = dict(result(3, None), status="in_progress")
            running = dict(starting, output=controller(plan=retry_plan))
            for conclusion in ("failure", "cancelled", "timed_out"):
                with self.subTest(conclusion=conclusion):
                    get.side_effect = [page(rows + [starting]), page(rows + [result(3, conclusion)])]
                    self.assertEqual(gate.main(), 1)
            wrong = dict(starting, output=controller(plan=[["starry", "extra", "Other"]]))
            get.side_effect = [page(rows + [wrong])]
            self.assertEqual(gate.main(), 1)
            get.side_effect = [page(rows + [starting]), page(rows + [running])]
            self.assertEqual(gate.main(), 0)
            self.assertEqual(list(get.side_effect), [])
            retry.assert_not_called()
            # Actions must release its runner after plan acceptance, including on a selective retry.
            for first, pages in (("3", [page([running])]), ("2", [page(rows), page(rows + [running])])):
                get.side_effect = pages
                with patch.dict(os.environ, REQUEST_ID="gh-42-" + first), redirect_stdout(io.StringIO()) as log:
                    self.assertEqual(gate.main(), 0)
                self.assertIn("Jenkins / CI", log.getvalue())
                self.assertNotIn("Passed", log.getvalue())
                self.assertEqual(retry.call_count, int(first == "2"))
                retry.reset_mock()
            with patch.dict(os.environ, USE_WEBHOOK="true"), redirect_stdout(io.StringIO()):
                get.side_effect = [page(rows), page([]), page(rows + [running])]
                self.assertEqual(gate.main(), 0)
                retry.assert_not_called()
            notice = dict(result(3, "neutral"), name="Jenkins / Dispatch", external_id="dispatch:gh-42-3")
            with patch.dict(os.environ, USE_WEBHOOK="true"), redirect_stdout(io.StringIO()) as log:
                get.side_effect = [page(rows), page(rows + [notice])]
                self.assertEqual(gate.main(), 1)
                self.assertIn("dispatch failed", log.getvalue())
                get.side_effect = [page(rows + [notice, running])]
                self.assertEqual(gate.main(), 0)
            with patch.dict(os.environ, USE_WEBHOOK="true", CAN_RETRY="false"), redirect_stdout(io.StringIO()):
                get.side_effect = [page(rows)]
                self.assertEqual(gate.main(), 1)
                retry.assert_not_called()
            with patch.dict(os.environ, REQUEST_ID="gh-42-3"), redirect_stdout(io.StringIO()):
                get.side_effect = [page([again[len(rows)]])]
                self.assertEqual(gate.main(), 0)
            bundle = {"identity": {"PLAN_REQUEST": "gh-42-2", "PLAN_SHA": sha, "TEST_SCOPE": "ci"},
                      "rows": [dict(entry, phase=phase) for phase, entries in plan.items() for entry in entries]}
            gate.verify_retry(bundle, rows, "ci", "gh-42-3", {"std-tests", "board", "qemu"})
            for ids in ({"board"}, {"board", "qemu", "std-tests", "build"}):
                with self.assertRaises(ValueError):
                    gate.verify_retry(bundle, rows, "ci", "gh-42-3", ids)
            with self.assertRaises(ValueError):
                gate.verify_retry(bundle, [], "ci", "gh-42-3", {"board"})
            # A rejected submission must fail the gate without waiting for a new Check.
            get.side_effect = [page(rows)]
            retry.side_effect = RuntimeError("unconfirmed submission")
            with redirect_stdout(io.StringIO()) as log:
                self.assertEqual(gate.main(), 1)
                self.assertIn("retry could not be confirmed", log.getvalue())
            retry.reset_mock(side_effect=True)
            with patch.dict(os.environ, RETRY_HANDOFF="gh-42-3"):
                get.side_effect = [page(rows), page(again)]
                self.assertEqual(gate.main(), 0)
            retry.assert_not_called()
            get.side_effect = [page(rows), page(again)]
            self.assertEqual(gate.main(), 0)
            self.assertEqual(retry.call_args.args[-1], {"std-tests", "board", "qemu"})
            retry.reset_mock()
            os.environ["GITHUB_RUN_ATTEMPT"] = "4"
            final = again + [dict(result(4, "success"), output=controller(plan=[["starry", "board", "Board"]])),
                             grouped(result(4, "success"), "StarryOS", ("board", "success"))]
            # A reused handoff is a lower bound even on a later retry.
            # A stale page would resubmit tests that passed in attempt 3.
            get.side_effect = [page(rows), page(again), page(final)]
            with patch.dict(os.environ, RETRY_HANDOFF="gh-42-3"):
                self.assertEqual(gate.main(), 0)
            retry.assert_called_once()
            self.assertEqual(retry.call_args.args[-1], {"board"})
            # Preflight may fail before producing a receipt. Once a later
            # attempt is visible, a stale response must not expand the retry.
            retry.reset_mock()
            get.reset_mock()
            get.side_effect = [page(rows + [running])] * 13
            self.assertEqual(gate.main(), 1)
            self.assertEqual(get.call_count, 13)
            retry.assert_not_called()
            for invalid in ("gh-41-3", "gh-42-5", "gh-42-2", "gh-invalid"):
                with patch.dict(os.environ, RETRY_HANDOFF=invalid), self.assertRaises(ValueError):
                    gate.main()
            retry.reset_mock()
            get.side_effect = [page(final)]
            self.assertEqual(gate.main(), 0)
            retry.assert_not_called()

            with patch.dict(os.environ, GITHUB_RUN_ATTEMPT="5", TEST_SELECTION="ci", GITHUB_OUTPUT=os.devnull), \
                    patch.object(gate, "trigger_origin", return_value=2), \
                    patch.object(gate, "hook_plan", return_value=("17", plan)):
                get.side_effect = [page(final)]
                self.assertEqual(gate.trigger(), 0)
                retry.assert_not_called()

            # A green progress row is not a final result. A later attempt
            # that omits it must not turn the workflow green.
            unfinished = grouped(dict(result(3, None), status="in_progress"),
                                 "AxVisor", ("qemu", "success"))
            interrupted = again[:-1] + [unfinished]
            retried = interrupted + final[-2:]
            completed = grouped(result(4, "success"), "AxVisor", ("qemu", "success"))
            get.side_effect = [page(interrupted), page(retried + [completed])]
            self.assertEqual(gate.main(), 0)
            self.assertEqual(retry.call_args.args[-1], {"board", "qemu"})
            incomplete = page(retried)
            get.side_effect = [incomplete, incomplete]
            self.assertNotEqual(gate.main(), 0)

            # A completed group can fail during finalization after every row passed.
            # A retry of another group must not conceal that failure.
            for conclusion in ("failure", "cancelled", "timed_out"):
                with self.subTest(conclusion=conclusion):
                    broken = again[:-1] + [dict(again[-1], conclusion=conclusion)]
                    get.side_effect = [page(broken), page(broken + final[-2:] + [completed])]
                    self.assertEqual(gate.main(), 0)
                    self.assertEqual(retry.call_args.args[-1], {"board", "qemu"})
                    incomplete = page(broken + final[-2:])
                    get.side_effect = [incomplete, incomplete]
                    self.assertNotEqual(gate.main(), 0)

            # The broken attempt only ran std-tests. The group's older build
            # result must not survive an unexplained group-level failure.
            broken = again.copy()
            broken[-3] = dict(again[-3], conclusion="failure")
            get.side_effect = [page(broken), page(broken + final[-2:] + [
                grouped(result(4, "success"), "Workspace", ("build", "success"), ("std-tests", "success"))])]
            self.assertEqual(gate.main(), 0)
            self.assertEqual(retry.call_args.args[-1], {"board", "build", "std-tests"})

    def test_failed_downstream_does_not_revoke_preflight(self):
        env = dict(TEST_SHA="a"*40, REQUEST_ID="gh-42-1", GITHUB_RUN_ID="42", GITHUB_RUN_ATTEMPT="1",
                   JENKINS_APP_SLUG="ci", SELECTED=json.dumps({"static": [{"id":"lint"}],
                   "workspace": [{"id":"clippy"}]}), GITHUB_STEP_SUMMARY=os.devnull)
        failure = dict(status="completed", output=controller(), conclusion="failure", id=1, external_id="gh-42-1",
                       app={"slug": "ci"}, head_sha=env["TEST_SHA"])
        rows = {"Jenkins / CI": failure, "Jenkins / Preflight": grouped(dict(failure, conclusion="success"), "Preflight", ("lint", "success")),
                "Jenkins / Workspace": grouped(failure, "Workspace", ("clippy", "failure"))}
        def response(*args, **kwargs):
            return dict(total_count=len(rows), check_runs=[dict(row, name=name) for name, row in rows.items()])
        with patch.dict(os.environ, env), patch("github_api.github_get", side_effect=response):
            # Green rows alone cannot confirm the child job's final result.
            with redirect_stdout(io.StringIO()) as log:
                self.assertEqual(gate.main(preflight=True), 1)
            self.assertNotIn("✅ Preflight", log.getvalue())
            self.assertIn("Preflight job not confirmed", log.getvalue())
            with patch.dict(os.environ, GITHUB_RUN_ATTEMPT="2"), patch.object(gate, "retry_failed") as retry:
                self.assertEqual(gate.main(preflight=True), 1)
                with patch.object(gate.time, "sleep", side_effect=AssertionError("unconfirmed retry")):
                    self.assertEqual(gate.main(), 1)
                retry.assert_not_called()
            failure["output"] = controller(True, plan=[["static", "lint", "Lint"], ["workspace", "clippy", "Clippy"]])
            self.assertEqual(gate.main(preflight=True), 0)
            self.assertEqual(gate.main(), 0)
            with patch.dict(os.environ, GITHUB_RUN_ATTEMPT="2"), patch.object(gate, "retry_failed") as retry:
                self.assertEqual(gate.main(preflight=True), 0)
                retry.assert_not_called()
            rows.pop("Jenkins / Preflight")
            self.assertEqual(gate.main(preflight=True), 1)

    def test_expired_controller_heartbeat_fails_closed(self):
        env = dict(TEST_SHA="a"*40, REQUEST_ID="gh-42-1", GITHUB_RUN_ID="42", GITHUB_RUN_ATTEMPT="1",
                   JENKINS_APP_SLUG="ci", SELECTED=json.dumps({"workspace": [{"id":"clippy"}]}),
                   GITHUB_STEP_SUMMARY=os.devnull)
        parent = dict(status="in_progress", external_id="gh-42-1", heartbeat=1000)
        with patch.dict(os.environ, env), patch.object(gate.time, "time", return_value=2000), patch.object(
                gate, "snapshot", return_value=({"Jenkins / CI": parent}, False)), patch.object(
                gate.time, "sleep", side_effect=AssertionError("stale controller")):
            self.assertEqual(gate.main(), 1)

        with patch.dict(os.environ, env), patch.object(gate, "snapshot", return_value=({}, False)), patch.object(
                gate.time, "monotonic", side_effect=[0, 1, 2, 800, 801, 802, 803, 804]), patch.object(
                gate.time, "sleep", side_effect=[None]):
            self.assertEqual(gate.main(), 1)

    def test_queued_is_not_running(self):
        self.assertEqual(gate.state({"status": "queued"}), "pending")
        self.assertEqual(gate.state({"status":"completed", "conclusion":"timed_out"}), "timed_out")

    def test_preflight_retry_waits_for_current_result(self):
        sha = "a" * 40
        plan = {"static": [{"id": "lint"}], "workspace": [{"id": "clippy"}]}
        base = dict(head_sha=sha, app={"slug": "ci"}, status="completed", conclusion="failure",
                    external_id="gh-42-1")
        rows = [dict(base, id=1, name="Jenkins / CI", output=controller()), grouped(dict(base, id=2), "Preflight", ("lint", "failure"))]
        running = dict(rows[0], id=3, external_id="gh-42-2", status="in_progress", conclusion=None,
                       output=controller(plan=[["static", "lint", "Lint"], ["workspace", "clippy", "Clippy"]]))
        passed = grouped(dict(rows[1], id=4, external_id="gh-42-2", conclusion="success"), "Preflight", ("lint", "success"))
        env = dict(TEST_SHA=sha, REQUEST_ID="gh-42-1", GITHUB_RUN_ID="42", GITHUB_RUN_ATTEMPT="2",
                   JENKINS_APP_SLUG="ci", SELECTED=json.dumps(plan), GITHUB_STEP_SUMMARY=os.devnull,
                   GITHUB_OUTPUT=os.devnull)
        with patch.dict(os.environ, env), patch("github_api.github_get") as get, patch.object(
                gate, "retry_failed") as retry, patch.object(gate.time, "sleep"):
            released = dict(running, output=controller(True))
            get.side_effect = [dict(total_count=len(page), check_runs=page) for page in
                               (rows, rows, rows + [running], rows + [released, passed])]
            with (tempfile.NamedTemporaryFile(mode="r") as report,
                  patch.dict(os.environ, GITHUB_STEP_SUMMARY=report.name)):
                self.assertEqual(gate.main(preflight=True), 0)
                self.assertEqual(report.read(), "")
            retry.assert_called_once_with(sha, "gh-42-1", "ci", {"clippy", "lint"})

            # Trigger submits once. Preflight must wait through stale snapshots.
            retry.reset_mock()
            old = dict(total_count=len(rows), check_runs=rows)
            with (tempfile.NamedTemporaryFile(mode="r") as output,
                  patch.dict(os.environ, GITHUB_OUTPUT=output.name, TEST_SELECTION="ci"),
                  patch.object(gate, "trigger_origin", return_value=1),
                  patch.object(gate, "hook_plan", return_value=("12", plan))):
                get.side_effect = [old, dict(total_count=3, check_runs=rows + [running])]
                self.assertEqual(gate.trigger(), 0)
                receipt = dict(line.rstrip().split("=", 1) for line in output)
                self.assertEqual(receipt["request"], "gh-42-1")
                self.assertEqual(receipt["handoff"], "gh-42-2")
                with patch.dict(os.environ, RETRY_HANDOFF=receipt["handoff"], CAN_RETRY="false"):
                    get.side_effect = [old, dict(total_count=4, check_runs=rows + [released, passed])]
                    self.assertEqual(gate.main(preflight=True), 0)
            retry.assert_called_once_with(sha, "gh-42-1", "ci", {"clippy", "lint"})

        # A previous cancellation after Preflight only needs downstream
        # work. Cancellation of the current attempt must still stop it.
        cancelled = [dict(rows[0], conclusion="cancelled", output=controller(True)),
                     grouped(dict(rows[1], conclusion="success"), "Preflight", ("lint", "success"))]
        old = dict(total_count=2, check_runs=cancelled)
        downstream = dict(running, output=controller(plan=[["workspace", "clippy", "Clippy"]]))
        active = dict(total_count=3, check_runs=cancelled + [downstream])
        with (
            tempfile.NamedTemporaryFile(mode="r") as out,
            patch.dict(os.environ, env, GITHUB_OUTPUT=out.name),
            patch("github_api.github_get", side_effect=[old, old, active]),
            patch.object(gate, "retry_failed") as retry,
            patch.object(gate.time, "sleep"),
        ):
            with patch.dict(os.environ, GITHUB_RUN_ATTEMPT="1"):
                self.assertEqual(gate.main(preflight=True), 1)
                retry.assert_not_called()
            self.assertEqual(gate.main(preflight=True), 0)
            retry.assert_called_once_with(sha, "gh-42-1", "ci", {"clippy"})
            self.assertEqual(out.read(), "")

    def test_retry_preserves_wire_parameters(self):
        sha = "a" * 40
        suffix = "incremental:" + "b"*40 + ":" + "c"*40 + ":refs/pull/7/head"
        ref = f"ci:{sha}:gh-42-1:{suffix}"
        old = {"building": False, "actions": [{"parameters": [{"name": "CI_REF", "value": ref}]}]}
        env = dict(ORIGINAL_BUILD="11", GITHUB_RUN_ID="42", GITHUB_RUN_ATTEMPT="3",
                   JENKINS_JOB_URL="http://localhost/job/ci", JENKINS_USER="user", JENKINS_API_TOKEN="test")

        def record(attempt, *, running=True, job="ci", run=42, commit=sha):
            value = f"ci:{commit}:gh-{run}-{attempt}:{suffix}"
            return {"building": running, "task": {"url": f"http://localhost/job/{job}/"},
                    "actions": [{"parameters": [{"name": "CI_REF", "value": value}]}]}

        queue = [record(2, job="other"), record(2, run=421)]
        builds = [record(2, running=False), record(2, commit="d" * 40)]

        def responses(path, **kwargs):
            if "/queue/api/" in path:
                return {"items": queue}
            if "/ci/api/" in path:
                return {"allBuilds": builds}
            if path.endswith("/consoleText"):
                return b""
            return old

        with patch.dict(os.environ, env), patch.object(Jenkins, "request", side_effect=responses), patch.object(
                Jenkins, "submit", return_value=(17, 18)) as submit:
            # A failed Preflight may have submitted a retry without returning a receipt.
            # A read-only Gate must not even query Jenkins with empty credentials.
            with patch.dict(os.environ, JENKINS_API_TOKEN=""), patch.object(Jenkins, "request") as read:
                with self.assertRaisesRegex(RetryBusy, "retry credentials"):
                    gate.retry_failed(sha, "gh-42-1", "ci", {"clippy"})
                read.assert_not_called()
                submit.assert_not_called()
            old["building"] = True
            with patch.object(Cancellation, "wait", return_value=True), self.assertRaisesRegex(RetryBusy, "cancelled"):
                gate.retry_failed(sha, "gh-42-1", "ci", {"clippy"})
            submit.assert_not_called()
            # A temporary read outage during deduplication must not lose or duplicate a retry.
            delayed = [TimeoutError(), dict(old, building=False), TemporaryFailure("HTTP 502"),
                       {"items": queue}, TimeoutError(), {"allBuilds": builds}]
            with patch.object(Jenkins, "request", side_effect=delayed), \
                    patch.object(Cancellation, "wait", return_value=False), \
                    patch.object(Jenkins, "follow_build", return_value="SUBMITTED"):
                gate.retry_failed(sha, "gh-42-1", "ci", {"clippy"})
                submit.assert_called_once()
                submit.reset_mock()
            with patch.object(Cancellation, "wait", side_effect=lambda _: old.update(building=False)) as wait, \
                    patch.object(Jenkins, "follow_build", return_value="SUBMITTED") as follow:
                gate.retry_failed(sha, "gh-42-1", "ci", {"lint", "clippy"})
                wait.assert_called_once()
                self.assertEqual(follow.call_args.kwargs["retry_check"], (sha, "gh-42-3", "ci"))
            self.assertEqual(submit.call_args.args[0]["CI_REF"], f"ci:{sha}:gh-42-3:{suffix}:retry=11.1.clippy,lint")
            with self.assertRaises(ValueError):
                gate.retry_failed(sha, "gh-43-1", "ci", {"clippy"})
            submit.assert_called_once()
            submit.reset_mock()
            for records in (queue, builds):
                records.append(record(2))
                with patch.object(Cancellation, "wait", return_value=False), \
                        self.assertRaisesRegex(RuntimeError, "gh-42-2"):
                    gate.retry_failed(sha, "gh-42-1", "ci", {"clippy"})
                submit.assert_not_called()
                records.pop()
                records.append(record(3))
                with patch.object(Jenkins, "recover_submission", return_value=(17, None)), patch.object(
                        Jenkins, "poll", return_value={"executable": {"number": 18}}), patch.object(
                        Jenkins, "follow_build", return_value="SUBMITTED") as follow:
                    gate.retry_failed(sha, "gh-42-1", "ci", {"clippy"})
                    self.assertEqual(follow.call_args.args[-2:], (17, 18))
                records.pop()
            submit.assert_not_called()

            def promoted(params, cancelled):
                cancelled.request(None, None)
                return 17, 18

            submit.side_effect = promoted
            params = dict(CI_REF=f"ci:{sha}:gh-42-3:{suffix}:retry=11.1.clippy", TEST_SCOPE="ci")
            actions = [{"parameters": [dict(name=k, value=v) for k, v in params.items()]}]
            running = dict(queueId=17, actions=actions, building=True, result=None)
            stopped = dict(running, building=False, result="ABORTED")
            submit.side_effect = None
            with patch.object(Jenkins, "poll", return_value=running), patch(
                    "github_bridge.registered", return_value=True) as check:
                gate.retry_failed(sha, "gh-42-1", "ci", {"clippy"})
                check.assert_called_once_with(sha, "gh-42-3", scope="ci", failed_build=False)
            with patch.object(Jenkins, "poll", return_value=stopped), patch(
                    "github_bridge.registered", return_value=False), patch(
                    "github_bridge.report_controller_failure"), self.assertRaisesRegex(RuntimeError, "#18"):
                gate.retry_failed(sha, "gh-42-1", "ci", {"clippy"})
            success = dict(running, building=False, result="SUCCESS")
            with self.subTest(check="delayed"), patch.object(Jenkins, "poll", return_value=success), patch(
                    "github_bridge.Cancellation.wait", return_value=False), patch(
                    "github_bridge.registered", side_effect=[OSError(), False, True]):
                gate.retry_failed(sha, "gh-42-1", "ci", {"clippy"})
            with patch.object(Jenkins, "poll", return_value=success), patch(
                    "github_bridge.Cancellation.wait", return_value=False), patch(
                    "github_bridge.registered", side_effect=[False] * 3), self.assertRaisesRegex(RetryBusy, "#18"):
                gate.retry_failed(sha, "gh-42-1", "ci", {"clippy"})
            with patch.object(Jenkins, "poll", side_effect=[running, stopped]) as poll, patch(
                    "github_bridge.registered", return_value=False), patch(
                    "github_bridge.time.monotonic", side_effect=[0] + [721] * 10), patch.object(
                    Jenkins, "request", side_effect=lambda path, *args, **kw: responses(path)) as calls:
                with self.assertRaisesRegex(RetryBusy, "#18"):
                    gate.retry_failed(sha, "gh-42-1", "ci", {"clippy"})
                stops = [c.args[0] for c in calls.call_args_list if c.args[0].endswith("/stop")]
                self.assertEqual(stops, ["/job/ci/18/stop"])
                self.assertEqual(poll.call_count, 2)
            submit.side_effect = promoted
            for first, reason in ((running, "during cancellation"), (dict(running, queueId=19), "does not match"),
                                  (dict(running, actions=[]), "does not match")):
                with patch.object(Jenkins, "poll", side_effect=[first, stopped]), patch.object(
                        Jenkins, "request", side_effect=lambda path, *args, **kw: responses(path)) as calls:
                    with self.assertRaisesRegex(RuntimeError, reason):
                        gate.retry_failed(sha, "gh-42-1", "ci", {"clippy"})
                    stops = [c.args[0] for c in calls.call_args_list if c.args[0].endswith("/stop")]
                    self.assertEqual(stops, ["/job/ci/18/stop"] if first is running else [])

    def test_later_page_contains_the_matching_build(self):
        old = dict(head_sha="old")
        current = dict(name="Jenkins / CI", head_sha="sha", output=controller(), external_id="gh-42-1", app={"slug": "ci"})
        first_page = [dict(old, id=i) for i in range(1, 101)]
        current["id"] = 101
        pages = [dict(total_count=101, check_runs=first_page), dict(total_count=101, check_runs=[current])]
        with patch("github_api.github_get", side_effect=pages) as get:
            checks, _ = gate.snapshot("sha", "gh-42-1", "ci", "Jenkins / CI", through=1)
            self.assertEqual(checks, {"Jenkins / CI": dict(current, preflight=False, heartbeat=9999999999)})
            self.assertIn("&page=2", get.call_args.args[0])
            # Page overlap can hide a newer result even when total_count is unchanged.
            get.side_effect = [pages[0], dict(total_count=101, check_runs=[first_page[-1]])]
            with self.assertRaises(gate.ChecksPending):
                gate.snapshot("sha", "gh-42-1", "ci", "Jenkins / CI", through=1)
            # A new run inserted before page two can displace another attempt.
            get.side_effect = [pages[0], dict(total_count=102, check_runs=[old, current])]
            with self.assertRaises(ValueError):
                gate.snapshot("sha", "gh-42-1", "ci", "Jenkins / CI", through=1)

    def test_gate_tracks_only_this_attempt_and_requires_complete_results(self):
        sha = "a" * 40
        request = "gh-42-1"
        base = dict(head_sha=sha, external_id=request, app={"slug": "ci"}, status="completed", conclusion="success")
        parent = dict(base, name="Jenkins / CI", id=123, output=controller(plan=[["workspace", "std-tests", "Tests"]]))
        child = grouped(dict(base, id=124), "Workspace", ("std-tests", "success"))
        stale = [dict(child, external_id="other"), dict(child, app={"slug": "other"}),
                 dict(child, head_sha="c" * 40)]
        plan = json.dumps({"workspace": [{"id": "std-tests"}]})
        with tempfile.TemporaryDirectory() as tmp, patch.dict(os.environ, TEST_SHA=sha, GITHUB_RUN_ID="42", GITHUB_RUN_ATTEMPT="1",
                JENKINS_APP_SLUG="ci", REQUEST_ID=request, SELECTED=plan,
                GITHUB_STEP_SUMMARY=tmp + "/report"), patch.object(gate.time, "sleep"):
            def run(*pages):
                def page(rows):
                    return dict(total_count=len(rows), check_runs=rows)
                with patch("github_api.github_get", side_effect=[page(rows) for rows in pages]):
                    return gate.main()
            static = grouped(dict(base, id=125), "Preflight", ("formatting", "success"))
            running = dict(parent, status="in_progress", conclusion=None)
            with patch.dict(os.environ, SELECTED=json.dumps({"static": [{"id": "formatting"}],
                                                             "workspace": [{"id": "std-tests"}]})):
                released = dict(running, output=controller(True))
                with patch("github_api.github_get", side_effect=[
                        dict(total_count=2, check_runs=[running, static]),
                        dict(total_count=2, check_runs=[released, static])]) as get:
                    self.assertEqual(gate.main(preflight=True), 0)
                    self.assertEqual(get.call_count, 2)
                with patch("github_api.github_get", return_value=dict(total_count=2, check_runs=[
                        running, grouped(dict(static, conclusion="failure"), "Preflight", ("formatting", "failure"))])):
                    self.assertNotEqual(gate.main(preflight=True), 0)
                failed = grouped(dict(static, conclusion="failure"), "Preflight", ("formatting", "failure"))
                report = Path(tmp, "report")
                report.write_text("")
                self.assertEqual(run([dict(parent, conclusion="failure"), failed]), 0)
                self.assertIn("/runs/123", report.read_text())
            with patch.object(gate.time, "sleep", side_effect=AssertionError("runner held")):
                self.assertEqual(run([running, *stale]), 0)
            live = dict(child, status="in_progress", conclusion=None)
            with patch("github_api.github_get", return_value=dict(total_count=2, check_runs=[running, live])):
                progress, _ = gate.snapshot(sha, request, "ci", "Jenkins / CI", through=1)
                self.assertEqual(gate.state(progress["Jenkins / workspace / std-tests"]), "success")
            # The last live update is not a final group result if monitoring stops.
            report.write_text("")
            stalled = dict(running, output=controller(heartbeat=1))
            busy = grouped(live, "Workspace", ("std-tests", "success"), ("lint", "running"))
            with patch.dict(os.environ, SELECTED=json.dumps({"workspace": [{"id": "std-tests"}, {"id": "lint"}]})):
                self.assertEqual(run([stalled, busy]), 1)
            self.assertEqual(run([live], [parent, live], [parent, child]), 0)
            self.assertNotEqual(run([parent, *stale], [parent, *stale]), 0)
            self.assertNotEqual(run([parent, child, dict(child, id=125)]), 0)
            self.assertNotEqual(run([parent, dict(child, conclusion="failure")]), 0)
            self.assertEqual(run([dict(parent, conclusion="cancelled"), child]), 0)

            Path(tmp, "report").write_text("")
            plan = {"workspace": [{"id": "std-tests", "name": "Host tests"}, {"id": "lint"}]}
            failed = dict(child, conclusion="timed_out", output=output([
                ["std-tests", "timed_out", "31s · command timed out"],
                ["lint", "cancelled", "2s · stopped after std-tests"]]))
            with patch.dict(os.environ, SELECTED=json.dumps(plan)), redirect_stdout(io.StringIO()) as log:
                self.assertEqual(run([dict(parent, conclusion="failure"), failed]), 0)
            self.assertIn("/runs/123", Path(tmp, "report").read_text())
            # A conflicting controller verdict must fail without losing the child evidence.
            Path(tmp, "report").write_text("")
            with patch.dict(os.environ, SELECTED=json.dumps(plan)), redirect_stdout(io.StringIO()) as log:
                self.assertEqual(run([parent, failed]), 1)
            self.assertIn("Unsuccessful Jenkins group", log.getvalue())
            for invalid in (dict(child, output={}), dict(child, output={"text": "<!-- tgoskits:v1 [ -->"}),
                            dict(child, output=output([["std-tests", "success", "31s\nextra"]])),
                            grouped(child, "Workspace", ("std-tests", "unknown")),
                            grouped(child, "Workspace", ("std-tests", "failure")),
                            grouped(child, "Workspace", ("std-tests", "success"), ("std-tests", "success")),
                            grouped(child, "Workspace", ("std-tests", "success"), ("extra", "success"))):
                self.assertNotEqual(run([parent, invalid]), 0)
