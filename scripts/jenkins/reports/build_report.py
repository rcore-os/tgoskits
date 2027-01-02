"""Check the controller plan against child JUnit reports for synchronous runs."""
import http.client
import os
import re

from planning.layout import PROJECTS, job_path


def selected_checks(client, path):
    rows = client.request(path + "/artifact/target/jenkins/report/selected-checks.json", timeout=4)
    if not isinstance(rows, list) or not rows:
        raise ValueError("invalid plan")
    seen = set()
    for row in rows:
        if not isinstance(row, dict):
            raise ValueError("invalid check")
        phase, check = row.get("phase"), row.get("id")
        if (not isinstance(phase, str) or phase not in PROJECTS or not isinstance(check, str)
                or not re.fullmatch("[a-z0-9][a-z0-9-]*", check)):
            raise ValueError("unknown phase or check")
        # Retry selectors identify checks by ID alone, across all phases.
        if check in seen:
            raise ValueError("duplicate checks")
        seen.add(check)
        yield phase, check, row.get("name")


def junit_counts(report):
    """Accept both Jenkins build actions and testReport responses."""
    if not isinstance(report, dict):
        raise ValueError("Incomplete JUnit report")
    total, passed, failed, skipped = (
        report.get(key) for key in ("totalCount", "passCount", "failCount", "skipCount")
    )
    for count in [failed, skipped] + [n for n in (total, passed) if n is not None]:
        if type(count) is not int or count < 0:
            raise ValueError("Incomplete JUnit counts or invalid count value")
    if total is None:
        total = passed + failed + skipped if passed is not None else None
    if total is None or total == 0:
        raise ValueError("Incomplete JUnit report or no tests executed")
    if failed + skipped > total or (passed is not None and passed + failed + skipped != total):
        raise ValueError("Inconsistent JUnit counts")
    return total, failed, skipped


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
    elif stage == "check timed out" or stage.startswith("check timed out. "):
        labels.append("timed out")
    elif detail.startswith("check interrupted or timed out"):
        labels.append("interrupted or timed out")
    elif match := re.match(r"check failed \(exit ([0-9]{1,3})\)", detail):
        labels.append(f"exit {match[1]}")
    elif stage == "No board group executed":
        labels.append("no board group executed")
    elif detail.startswith("Board group failed"):
        labels.append("board group failed")
        if match := re.match(r"Board group failed \((SIGILL|SIGSEGV|SIGBUS|SIGFPE|serial connection failed)\)", detail):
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


def report_controller_failure(client, path):
    """Publish only known failure categories, never the controller text."""
    try:
        log = client.request(path + "/consoleText", timeout=3, reader=lambda response: response.read(1048576))
    except (RuntimeError, ValueError, OSError, http.client.HTTPException):
        return
    if b"Jenkins checkout verified" in log:
        return  # A later planning failure must not be blamed on a recovered fetch.
    log = log.rsplit(b"Jenkins bootstrap verified", 1)[-1].rsplit(b"Checking out Revision ", 1)[-1]
    # Prefer the final, classified retry over an earlier Git plugin error.
    for cause in ("TLS connection interrupted", "connection timed out", "DNS resolution failed",
                  "remote fetch failed", "pinned checkout failed"):
        message = "Git checkout failed · " + cause
        if message.encode() in log:
            report(message)
            return True
    if b"Git bootstrap timed out" in log:
        report("Git checkout failed · connection timed out")
        return True
    signals = (b"Error cloning remote repo", b"Error fetching remote repo", b"fatal: unable to access",
               b"fatal: expected flush", b"fatal: early EOF", b"error: RPC failed", b"fatal: couldn't find remote ref",
               b"fatal: remote error: upload-pack", b"fatal: Could not read from remote repository")
    if not any(signal in log for signal in signals):
        return
    causes = []
    if b"GnuTLS recv error (-110)" in log:
        causes.append("TLS connection interrupted")
    if b"curl 28" in log or b"Connection timed out" in log:
        causes.append("connection timed out")
    if b"Could not resolve host" in log:
        causes.append("DNS resolution failed")
    report("Git checkout failed" + (" · " + ", ".join(causes) if causes else ""))
    return True


def report_children(client, path, result, parent_total, parent_failed):
    """Reconcile the plan, completed jobs and actual JUnit classes."""
    controller = client.job.removesuffix(client.url.path)
    if result != "SUCCESS" and not ACTIONS:
        report(f"[Jenkins console]({controller}{path}/console)")
    errors = (OSError, KeyError, TypeError, ValueError, RuntimeError, http.client.HTTPException)
    expected = {}
    try:
        for phase, check, _ in selected_checks(client, path):
            expected.setdefault(PROJECTS[phase], set()).add("checks." + check)
    except errors:
        expected = {}
    try:
        children = client.request(path + "/artifact/jenkins-children.json", timeout=3)
    except errors:
        children = {}
    if not isinstance(children, dict):
        children = {}
    if not expected and not children and result == "FAILURE":
        if report_controller_failure(client, path) and parent_total is None:
            report("No tests were started.")
            return
    complete = 0
    passed = failed = skipped = 0
    only_preflight = False
    for project, number in children.items():
        if project not in PROJECTS.values() or type(number) is not int or number < 1:
            continue
        only_preflight = len(children) == 1 and project == PROJECTS["static"]
        child = client.root + job_path(project) + str(number)
        title = link(f"{project.rsplit('/', 1)[1]} #{number}", f"{controller}{child}/console")
        try:
            tree = "totalCount,passCount,failCount,skipCount,suites[cases[className,status,errorDetails]]"
            data = client.request(f"{child}/testReport/api/json?tree={tree}", timeout=3)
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


def report_build(client, path, result, actions, number):
    reports = [a for a in actions if a and "failCount" in a]
    counts = reports[0] if len(reports) == 1 else {}
    try:
        if any(counts.get(k) is None for k in ("totalCount", "failCount", "skipCount")):
            counts = client.request(
                f"{path}/testReport/api/json?tree=totalCount,passCount,failCount,skipCount", timeout=3
            )
        total, failed, skipped = junit_counts(counts)
    except (RuntimeError, ValueError, OSError, http.client.HTTPException):
        if result == "SUCCESS":
            raise
        report_children(client, path, result, None, None)
        return
    junit = link("Pipeline JUnit", f"{client.job}/{number}/testReport/")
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
        report_children(client, path, result, total, failed)
