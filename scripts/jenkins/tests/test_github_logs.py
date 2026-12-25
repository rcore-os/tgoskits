"""Exercise read-only Actions log streaming with a local Jenkins API."""

from contextlib import redirect_stdout
from http.server import BaseHTTPRequestHandler, HTTPServer
from io import BytesIO, StringIO
import gzip
import http.client
import json
import os
from pathlib import Path
import sys
import tempfile
import threading
import unittest
from unittest.mock import Mock, patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
try:
    import github_logs as logs
finally:
    sys.path.pop(0)


class LogTest(unittest.TestCase):
    def test_stream(self):
        offsets = []
        archives = []
        encodings = []
        request = {"REQUEST_ID": "current", "EXPECTED_SHA": "a" * 40}

        class Handler(BaseHTTPRequestHandler):
            def log_message(self, *args):
                pass

            def do_GET(self):
                self.send_response(200)
                if "/logText/progressiveText" in self.path:
                    offsets.append(self.path)
                    encodings.append(self.headers.get("Accept-Encoding"))
                    if len(offsets) == 1:
                        data = b"Running on secret\n[tg:build]    Compiling foo v1.0.0\n[tg:unit] running 3 te"
                        self.send_header("X-Text-Size", "501")
                        self.send_header("X-More-Data", "true")
                    else:
                        data = (b"sts\n[tg:unit] PASS qemu/aarch64/general (302.48s)\n"
                                b"[tg:unit] [1/2] rdif-cpufreq (base)\n"
                                b"[tg:unit] [axbuild] board boot 1/1: 1 member(s): boot/bananapi-k3\n"
                                b"[tg:unit] failed: boot/bananapi-k3: unsafe http://10.1.2.3\n"
                                b"[tg:unit] FAIL qemu/aarch64/secret (0.02s)\n"
                                b"[tg:unit] PASS /srv/private (0.02s)\n"
                                b"[tg:unit] result: 4/4 case(s) passed\n"
                                b"[tg:unit] AXBUILD_TIMING: scope=qemu-asset case=qemu/aarch64/general phase=create-layout pipeline=sh elapsed_s=0.012\n"
                                b"[tg:build] error: password=unsafe\n"
                                b"[tg:build] error: http://10.1.2.3:1234\n"
                                b"[tg:build] error: /srv/private\n"
                                b"[tg:build] ::warning::unsafe\n"
                                b"[tg:build] error: qcls2-02\n"
                                b"[2026-12-12T00:00:00Z] [tg:unit] test driver::probe ... ok\n")
                        self.send_header("X-Text-Size", "999")
                    if len(offsets) == 1:
                        data = gzip.compress(data)
                        self.send_header("Content-Encoding", "gzip")
                elif self.path.endswith("/artifact/target/jenkins/checks/unit/test.log"):
                    archives.append(self.path)
                    data = gzip.compress(b"Compiling archived v1.2.3\npassword=unsafe\n[tg:other] running 4 tests\n")
                    self.send_header("Content-Encoding", "gzip")
                elif "/artifact/" in self.path:
                    data = b'[{"phase":"workspace","id":"unit"}]'
                elif "/8/api/json" in self.path:
                    params = dict(request, PARENT_BUILD="11")
                    data = json.dumps(dict(number=8, building=False, result="SUCCESS", actions=[
                        dict(parameters=[dict(name=k, value=v) for k, v in params.items()])])).encode()
                elif "/8/testReport/" in self.path:
                    data = b'{"passCount":1,"skipCount":0,"failCount":0,"suites":[{"cases":[{"className":"checks.unit","status":"PASSED"}]}]}'
                else:
                    parent = self.path.startswith("/job/ci/")
                    def build(number, **params):
                        return dict(number=number, building=True, actions=[dict(failCount=0), dict(parameters=[
                            dict(name=k, value=v) for k, v in params.items()])])
                    builds = ([build(11, **request)] if parent else [
                        build(9, **request, PARENT_BUILD="12"), build(8, **request, PARENT_BUILD="11")])
                    data = json.dumps({"builds": builds}).encode()
                self.end_headers()
                self.wfile.write(data)

        with HTTPServer(("127.0.0.1", 0), Handler) as server:
            thread = threading.Thread(target=server.serve_forever, args=(0.01,))
            thread.start()
            client = logs.Jenkins(f"http://127.0.0.1:{server.server_port}/job/ci", "user", "key")
            output = StringIO()
            try:
                with redirect_stdout(output):
                    self.assertTrue(logs.follow(client, "workspace", request, interval=0, deadline=2))
                with patch.dict(os.environ, LOG_CHECK="unit"), redirect_stdout(StringIO()) as replay:
                    self.assertTrue(logs.follow(client, "workspace", request, interval=0, deadline=2))
            finally:
                server.shutdown()
                thread.join()
        path = "/job/TGOSKits/job/Common/job/tgoskits-workspace/8/logText/progressiveText?start="
        self.assertEqual(offsets, [path + "0", path + "501"])
        self.assertEqual(encodings, ["gzip", "gzip"])
        self.assertEqual(len(archives), 1)
        self.assertIn("Compiling archived v1.2.3", replay.getvalue())
        self.assertNotIn("unsafe", replay.getvalue())
        self.assertNotIn("running 4 tests", replay.getvalue())
        text = output.getvalue()
        self.assertEqual(text.count("Compiling foo v1.0.0"), 1)
        self.assertIn("[unit] running 3 tests", text)
        self.assertIn("[unit] PASS qemu/aarch64/general (302.48s)", text)
        self.assertIn("[unit] [1/2] rdif-cpufreq (base)", text)
        self.assertIn("[unit] [axbuild] board boot 1/1: 1 member(s): boot/bananapi-k3", text)
        self.assertIn("[unit] failed: boot/bananapi-k3", text)
        self.assertIn("[unit] result: 4/4 case(s) passed", text)
        self.assertIn("[unit] qemu/aarch64/general · create-layout · 0.012s", text)
        self.assertIn("[unit] test driver::probe ... ok", text)
        self.assertLess(text.index("JUnit · PASSED · unit"), text.index("Console complete"))
        self.assertIn("::group::PASSED · unit", text)
        self.assertIn("::endgroup::", text)
        for private in ("unsafe", "10.1.2.3", "/srv", "qcls", "secret"):
            self.assertNotIn(private, text)

    def test_console_pages_keep_fragments_and_large_backlogs(self):
        def page(data, more, pending=b""):
            response = BytesIO(data)
            response.length = 0
            response.getheader = {"X-Text-Size": "999", "X-More-Data": str(more)}.get
            return logs.read_page(response, pending, "unit")

        _, more, idle, _ = page(b"", True)
        self.assertTrue(more)
        self.assertFalse(idle)
        _, _, lines, pending = page(b"x" * (17 * 1024**2) + b"\n[tg:unit] Compiling fo", True)
        self.assertFalse(list(lines))
        _, _, lines, pending = page(b"o v1.0.0\n[tg:other] running 8 tests\n[tg:unit] running 2 tests", False, pending)
        self.assertEqual(list(lines), ["[unit] Compiling foo v1.0.0", "[unit] running 2 tests"])
        self.assertFalse(pending)
        _, _, lines, _ = page(b"o v1.0.0 password=unsafe\n", False, b"[tg:unit] Compiling fo")
        self.assertFalse(list(lines))
        _, _, lines, _ = page(b"[tg:unit] running 1 test\n" * 60000, False)
        self.assertEqual(sum(1 for _ in lines), 60000)
        truncated = BytesIO(gzip.compress(b"[tg:unit] running 4 tests\n")[:-4])
        truncated.getheader = {"Content-Encoding": "gzip", "X-Text-Size": "90"}.get
        truncated.length = 0
        with self.assertRaises(OSError):
            logs.read_page(truncated)

    def test_resource_summary_only_uses_this_checks_numeric_fields(self):
        client = Mock()
        with patch.dict(os.environ, GITHUB_STEP_SUMMARY="summary"):
            client.request.return_value = dict(check="clippy", node="private", requested_cargo_jobs=4,
                                               command_seconds=10, cpu_seconds=float("nan"),
                                               sccache_hit_rate=0.5, memory_peak_bytes=2**30)
            self.assertEqual(logs.check_metrics(client, "/1", "clippy"),
                             "Elapsed 10.0s · Peak memory 1.0 GiB · sccache hits 50.0% · Cargo jobs 4")
            client.request.return_value["clippy"] = dict(completed=3, total=5, workers=4)
            self.assertIn("Clippy 3/5 · Workers 4", logs.check_metrics(client, "/1", "clippy"))
            client.request.return_value = dict(check="starry-qemu-riscv64", checkout_seconds=2.5,
                                               axbuild_seconds={"build": 104, "qemu-run": 32, "private": 5})
            self.assertEqual(logs.check_metrics(client, "/1", "starry-qemu-riscv64"),
                             "Checkout 2.5s · Build 104.0s · QEMU 32.0s")
            self.assertEqual(logs.check_metrics(client, "/1", "other"), "")
            client.request.side_effect = logs.NotFound()
            self.assertEqual(logs.check_metrics(client, "/1", "clippy"), "")

    def test_grouped_check_results(self):
        selected = {"checks.lint", "checks.unit", "checks.missing"}
        cases = [{"className": "checks.lint", "status": "FAILED", "duration": 3.5},
                 {"className": "checks.unit", "status": "PASSED", "duration": 1}]
        report = dict(suites=[dict(cases=cases), dict(duration=12.3, cases=[
            dict(className="checks.board", status="PASSED", duration=0),
            dict(className="checks.board", status="PASSED", duration=0)])])
        selected.add("checks.board")
        with tempfile.TemporaryDirectory() as folder, redirect_stdout(StringIO()):
            summary = Path(folder) / "summary"
            with patch.dict(os.environ, GITHUB_STEP_SUMMARY=str(summary)):
                logs.check_summary(selected, report, {"unit": ["test inner::case ... ok"]})
            text = summary.read_text()
            self.assertIn("FAILED · lint", text)
            self.assertIn("PASSED · unit", text)
            self.assertIn("MISSING · missing", text)
            self.assertIn("test inner::case ... ok", text)
            self.assertIn("PASSED · board · 12.3s", text)
            self.assertEqual(text.count("<details"), 4)

    def test_plan_outputs_only_selected_phases(self):
        client = Mock(root="", url=Mock(path="/job/ci"))
        parent = {"number": 11, "building": True,
                  "actions": [{"parameters": [{"name": "REQUEST_ID", "value": "42"}]}]}
        client.request.side_effect = [{"builds": [parent]}, logs.NotFound("pending"),
                                      {"builds": [parent]}, [
                                          {"phase": "starry", "id": "sg2002", "name": "Board SG2002 · Boot"},
                                          {"phase": "starry", "id": "legacy"},
                                          {"phase": "starry", "id": "hidden", "name": "http://10.1.2.3"}]]
        with tempfile.TemporaryDirectory() as folder, redirect_stdout(StringIO()):
            output = Path(folder) / "outputs"
            with patch.dict(os.environ, GITHUB_OUTPUT=str(output)):
                self.assertTrue(logs.follow(client, "plan", {"REQUEST_ID": "42"}, interval=0))
            outputs = dict(line.split("=") for line in output.read_text().splitlines())
            self.assertEqual(json.loads(outputs.pop("checks")), {"starry": [
                {"id": "sg2002", "name": "Board SG2002 · Boot"},
                {"id": "legacy", "name": "legacy"},
                {"id": "hidden", "name": "hidden"},
            ]})
            self.assertEqual(outputs,
                             {key: "true" if key == "starry" else "false" for key in logs.PROJECTS})

    def test_plan_or_child_missing(self):
        client = Mock(root="", url=Mock(path="/job/ci"))
        params = {"REQUEST_ID": "42"}
        parent = {"number": 11, "building": False,
                  "actions": [{"parameters": [{"name": "REQUEST_ID", "value": "42"}]}]}
        plan = [{"phase": "static", "id": "lint"}]
        for replies in ([{"builds": [parent]}, logs.NotFound("plan")],
                        [{"builds": [parent]}, plan, {"builds": []}],
                        OSError("private network failure")):
            client.request.side_effect = replies
            with redirect_stdout(StringIO()) as output:
                self.assertIs(logs.follow(client, "static", params, interval=0), False)
            self.assertNotIn("private", output.getvalue())
        for call in client.request.call_args_list:
            self.assertEqual(len(call.args), 1)
            self.assertNotIn("params", call.kwargs)
            self.assertNotIn("buildWithParameters", call.args[0])

    def test_only_verified_child_passes(self):
        client = Mock(root="", url=Mock(path="/job/ci"))
        params = {"REQUEST_ID": "42"}
        def build(number, **values):
            return dict(number=number, building=False, actions=[dict(parameters=[
                dict(name=k, value=v) for k, v in dict(params, **values).items()])])
        child = build(8, PARENT_BUILD="11")
        for result, case, status in (("FAILURE", "lint", "PASSED"), ("UNSTABLE", "lint", "PASSED"),
                                     ("ABORTED", "lint", "PASSED"), ("SUCCESS", "other", "PASSED"),
                                     ("SUCCESS", "lint", "FAILED"), ("SUCCESS", "lint", "SKIPPED")):
            with self.subTest(result=result, case=case, status=status):
                report = dict(passCount=int(status == "PASSED"), failCount=int(status == "FAILED"),
                              skipCount=int(status == "SKIPPED"),
                              suites=[dict(cases=[dict(className="checks." + case, status=status)])])
                client.request.side_effect = [
                    {"builds": [build(11)]}, [{"phase": "static", "id": "lint"}], {"builds": [child]},
                    (0, False, [], b""), dict(child, result=result), report]
                with redirect_stdout(StringIO()):
                    self.assertIs(logs.follow(client, "static", params, interval=0), False)

        plan = [{"phase": "static", "id": name} for name in ("unit", "lint")]
        report = dict(passCount=1, failCount=1, skipCount=0, suites=[dict(cases=[
            dict(className="checks.lint", status="FAILED"),
            dict(className="checks.unit", status="PASSED")])])
        for name in ("unit", "lint", "unknown"):
            client.request.side_effect = [
                {"builds": [build(11)]}, plan, {"builds": [child]},
                logs.NotFound("archive expired"),
                (99, False, ["[unit] running 2 tests", "[lint] running 3 tests"], b""),
                dict(child, result="FAILURE"), report]
            with patch.dict(os.environ, LOG_CHECK=name), redirect_stdout(StringIO()) as output:
                self.assertIs(logs.follow(client, "static", params, interval=0), name == "unit")
            lines = output.getvalue().splitlines()
            for item, count in (("unit", 2), ("lint", 3)):
                self.assertNotIn(f"[{item}] running", output.getvalue())
                self.assertEqual(lines.count(f"running {count} tests"), 2 if item == name else 0)

    def test_check_finishes_while_clippy_is_running(self):
        params = {"REQUEST_ID": "42", "EXPECTED_SHA": "a" * 40}
        def build(number, **values):
            return dict(number=number, building=True, result=None, actions=[dict(parameters=[
                dict(name=k, value=v) for k, v in dict(params, **values).items()])])

        child = build(8, PARENT_BUILD="11")
        plan = [{"phase": "workspace", "id": name} for name in ("unit", "clippy")]

        def report(*statuses):
            return dict(passCount=statuses.count("PASSED"), failCount=statuses.count("FAILED"),
                        skipCount=statuses.count("SKIPPED"), suites=[dict(cases=[
                            dict(className="checks.unit", status=status) for status in statuses])])

        for statuses, expected in [(("PASSED",), True), (("PASSED", "FAILED"), False),
                                   (("PASSED", "SKIPPED"), True), (("SKIPPED",), False)]:
            with self.subTest(statuses=statuses):
                client = Mock(root="", url=Mock(path="/job/ci"))
                client.request.side_effect = [
                    {"builds": [build(11)]}, plan, {"builds": [child]}, logs.NotFound("no wfapi"),
                    (42, True, [], b""), report(*statuses),
                    (80, True, ["[unit] running 2 tests"], b""), child,
                ]
                with patch.dict(os.environ, LOG_CHECK="unit"), redirect_stdout(StringIO()) as output:
                    self.assertIs(logs.follow(client, "workspace", params, interval=0), expected)
                self.assertIn("::group::", output.getvalue())
                self.assertNotIn("clippy", output.getvalue())
                self.assertIn("running 2 tests", output.getvalue())

        for state in ("FAILURE", "ABORTED"):
            client.request.side_effect = [
                {"builds": [build(11)]}, plan, {"builds": [child]}, logs.NotFound("no wfapi"),
                (42, False, [], b""), dict(child, building=False, result=state), report("PASSED"),
            ]
            with patch.dict(os.environ, LOG_CHECK="unit"), redirect_stdout(StringIO()):
                self.assertTrue(logs.follow(client, "workspace", params, interval=0))

        # Missing, inconsistent or unrelated evidence cannot release this job.
        other = report("PASSED")
        other["suites"][0]["cases"][0]["className"] = "checks.clippy"
        unexpected = report("PASSED", "PASSED")
        unexpected["suites"][0]["cases"][1]["className"] = "checks.unknown"
        for partial in (other, unexpected, dict(report("PASSED"), passCount=2)):
            client.request.side_effect = [
                {"builds": [build(11)]}, plan, {"builds": [child]}, logs.NotFound("no wfapi"),
                (42, True, [], b""), partial, (42, False, [], b""),
                dict(child, building=False, result="ABORTED"), other,
            ]
            with patch.dict(os.environ, LOG_CHECK="unit"), redirect_stdout(StringIO()):
                self.assertFalse(logs.follow(client, "workspace", params, interval=0))

    def test_flow_node_stream_and_fallback(self):
        params = {"REQUEST_ID": "request"}
        parent = dict(number=11, building=True, actions=[dict(parameters=[dict(name="REQUEST_ID", value="request")])])
        child = dict(number=8, building=True, actions=[dict(parameters=[
            dict(name="REQUEST_ID", value="request"), dict(name="PARENT_BUILD", value="11")])])
        plan = [dict(phase="workspace", id="unit")]
        report = dict(passCount=1, failCount=0, skipCount=0,
                      suites=[dict(cases=[dict(className="checks.unit", status="PASSED")])])
        stages = dict(status="IN_PROGRESS", stages=[dict(id="41", name="other"), dict(id="42", name="unit")])
        step = dict(name="tg-check-unit", id="55")
        for mode in ("node", "ambiguous", "lost"):
            with self.subTest(mode=mode):
                client = Mock(root="", url=Mock(path="/job/ci"))
                nodes = [dict(name="Shell Script", id="54"), step]
                if mode == "ambiguous":
                    nodes.append(dict(step, id="56"))
                pages = [(80, True, ["[unit] running 2 tests"], b""), report]
                if mode == "lost":
                    pages.append(logs.NotFound("node removed"))
                pages += [(124, True, ["[unit] test demo ... ok"], b""), child]
                client.request.side_effect = [
                    {"builds": [parent]}, plan, {"builds": [child]}, stages,
                    dict(id="42", name="unit", status="IN_PROGRESS", stageFlowNodes=[]),
                    dict(id="42", name="unit", status="IN_PROGRESS", stageFlowNodes=nodes), *pages]
                with patch.dict(os.environ, LOG_CHECK="unit"), redirect_stdout(StringIO()) as output:
                    self.assertTrue(logs.follow(client, "workspace", params, interval=0))
                urls = [c.args[0].split("/8/")[-1] for c in client.request.call_args_list
                        if "progressiveText" in c.args[0]]
                shared = "logText/progressiveText?start="
                node = "execution/node/55/log/" + shared
                expected = {"node": [node+"0", node+"80"], "ambiguous": [shared+"0", shared+"80"],
                            "lost": [node+"0", node+"80", shared+"0"]}
                self.assertEqual(urls, expected[mode])
                self.assertIn("test demo ... ok", output.getvalue())

    def test_public_diagnostics_keep_causes_without_raw_details(self):
        self.assertIsNone(logs.public_line(
            "[tg:clippy] CLIPPY_PROGRESS 1/2 PASS private worker=1 workers=2 check=1 elapsed_ms=1200"
        ))
        for message, expected in [
            ("incremental clippy since `` fell back to full workspace: incremental base ref is empty",
             "Clippy · Full · missing base"),
            ("CLIPPY_PROGRESS 1/17 FAIL ax-build worker=2 workers=4 check=3 elapsed_ms=1200",
             "Clippy · 1/17 · FAIL ax-build · 1.2s · Worker 2/4"),
            ("running clippy for 3 package(s) with 17 check(s) from /srv/private",
             "Clippy · 3 packages · 17 checks"),
            ("fatal: unable to access https://private.local: GnuTLS recv error (-110)",
             "Git TLS connection interrupted"),
            ("error: RPC failed; curl 28 Failed to connect to 10.1.2.3 port 443", "Git connection timed out"),
            ("error[E0308]: mismatched types in /srv/private", "error[E0308]: mismatched types"),
            ("error[E1234]: private content", "error[E1234]"),
            ("warning: `axvisor` (test \"axtest\") generated 9 warnings",
             "warning: `axvisor` (test \"axtest\") generated 9 warnings"),
        ]:
            self.assertEqual(logs.public_line("[tg:build] " + message), "[build] " + expected)

    def test_invalid_console_offset_keeps_verdict_checks(self):
        response = Mock()
        for header in ("abc", "9" * 5000, "-1", "", None):
            response.getheader.return_value = header
            with self.assertRaises(http.client.HTTPException):
                logs.read_page(response)
        response.read.assert_not_called()

        client = Mock(root="", url=Mock(path="/job/ci"))
        params = {"REQUEST_ID": "42"}
        parent = dict(number=11, building=True, actions=[dict(parameters=[dict(name="REQUEST_ID", value="42")])])
        child = dict(number=8, building=False, actions=[dict(parameters=[
            dict(name="REQUEST_ID", value="42"), dict(name="PARENT_BUILD", value="11")])])
        for result in ("SUCCESS", "FAILURE"):
            client.request.side_effect = [
                {"builds": [parent]}, [{"phase": "static", "id": "lint"}], {"builds": [child]},
                *[http.client.HTTPException("bad offset") for _ in range(4)], dict(child, result=result),
                dict(passCount=1, failCount=0, skipCount=0,
                     suites=[dict(cases=[dict(className="checks.lint", status="PASSED")])])]
            with redirect_stdout(StringIO()):
                self.assertIs(logs.follow(client, "static", params, interval=0), result == "SUCCESS")

    def test_attempt_identity(self):
        with patch.dict(os.environ, GITHUB_REPOSITORY="example/project", GITHUB_RUN_ID="42",
                        GITHUB_RUN_ATTEMPT="1", GITHUB_ACTIONS="true"):
            first = logs.request_id()
            self.assertEqual(first, logs.request_id())
            os.environ["GITHUB_RUN_ATTEMPT"] = "2"
            second = logs.request_id()
            self.assertNotEqual(first, second)
            def page(*names):
                return {"total_count": len(names), "jobs": [{"name": name} for name in names]}
            summary = "Jenkins / Summary / ci"
            with patch.object(logs, "github_get") as get:
                get.return_value = page(summary, "Jenkins / AxVisor")
                self.assertEqual(logs.observer_request_id(), second)
                get.assert_called_once_with("actions/runs/42/attempts/2/jobs?per_page=100")
                os.environ["GITHUB_RUN_ATTEMPT"] = "3"
                get.side_effect = [page("Jenkins / AxVisor"), page("Jenkins / Plan"), page(summary)]
                self.assertEqual(logs.observer_request_id(), first)
                get.side_effect = [page("Jenkins / AxVisor"), page(summary)]
                self.assertEqual(logs.observer_request_id(), second)
                get.side_effect = [{"total_count": 2, "jobs": [{"name": "Jenkins / Plan"}]}]
                with self.assertRaises(ValueError):
                    logs.observer_request_id()
