"""Read one Jenkins child console for the current Actions attempt."""

from collections import deque
from contextlib import nullcontext
import gzip
import html
import http.client
import json
import os
import re
import tempfile
import time
import zlib

from runtime.clippy_progress import parse_progress
from github_bridge import (
    Jenkins, NotFound, PROJECTS, TRANSIENT, child_results, github_get, matches, request_id,
)

# Only publish tagged test output. Jenkins setup, shell tracing, arbitrary guest
# data and credentials must never be copied verbatim into public Actions logs.
TAG = re.compile(r"^(?:\[[^\]\r\n]{1,100}\] )*?\[tg:([a-z0-9-]{1,128})\] (.*)$")
ANSI = re.compile(r"\x1b\[[0-9;]*m")
PUBLIC = re.compile(
    r"(?:Compiling|Checking|Documenting|Downloaded|Installing) [\w-]+ v?[0-9][\w.+-]*"
    r"|Finished (?:`[\w-]+`|[\w-]+) profile [\w +.()\[\]-]+"
    r'|warning: `[\w-]+`(?: \(test "[\w-]+"\)| \(lib\))? generated [0-9]+ warnings?'
    r"|test_[\w]+ \([\w.]+\) \.\.\. (?:ok|FAIL|ERROR)"
    r"|Ran [0-9]+ tests? in [0-9.]+s"
    r"|running [0-9]+ tests?"
    r"|running (?:starry|arceos|axvisor) qemu cases for arch: [\w]+ \(target: [\w.-]+, cases: [0-9]+\)"
    r"|(?:starry|arceos|axvisor) qemu test summary:"
    r"|all (?:starry|arceos|axvisor) qemu tests passed"
    r"|result: [0-9]+/[0-9]+ (?:case|suite|group|test)\(s\) passed"
    r"|total: [0-9.]+(?:ms|s)"
    r"|(?:\[[0-9]+/[0-9]+\]|ok:) [\w-]+ \((?:base|feature: [\w.-]+|configuration: [\w.-]+, features: [\w.,-]*)(?:, target: [\w.-]+)?\)"
    r"|clippy elapsed: (?:[0-9]+h )?(?:[0-9]+m )?[0-9]+s"
    r"|\[axbuild\] starry build package=[\w-]+ target=[\w.-]+ arch=[\w]+ \.\.\.(?: done \([0-9.]+[a-z]+\))?"
    r"|\[axbuild\] board run prepared artifact \.\.\."
    r"|Converting ELF to BIN format\.\.\.|Uploading image \(TFTP\) \[#+\] done|Starting kernel \.\.\."
    r"|Allocated board session:|Illegal instruction \(core dumped\)"
    r"|Blocking waiting for file lock on (?:package cache|build directory|artifact directory)"
    r"|(?:not )?ok [0-9]+ [\w:.-]+"
    r"|\[axtest\] (?:all QEMU execution units passed|[0-9]+ execution unit\(s\) failed:|"
    r"execution plan \([0-9]+ unit\(s\)\):|(?:running|failed) package=[\w-]+ test=[\w-]+ target=[\w.-]+)"
    r"|\[axbuild\] (?:qemu run|cargo build) package=[\w-]+ target=[\w.-]+(?: \.\.\.(?: done \([0-9.]+[a-z]+\))?)?"
    r"|\[virq\] cloning Zephyr [a-f0-9]{40}"
    r"|test [\w:.-]+ \.\.\. (?:ok|FAILED|ignored)"
    r"|test result: (?:ok|FAILED)\. [0-9 .;a-z]+"
    r"|(?:Starting QEMU|Initializing hypervisor|Booting guest OS)\.*"
    r"|error: could not compile `[\w-]+`(?: \(lib\))?(?: due to [0-9]+ previous errors?)?"
    r"|==> [\w .(),+-]{1,160}", re.ASCII)
PRIVATE = re.compile(
    r"password|passwd|secret|token|credential|authorization|cookie|private|api.?key|bearer|"
    r"qcls|tgci|(?:\d+\.){3}\d+|[a-f0-9]{48,}|##\[", re.I)


CASE = r"(?:qemu|boot|board)/[a-zA-Z0-9_-]+(?:/[a-zA-Z0-9_-]+){0,5}"
OUTCOME = re.compile(
    rf"(?:PASS|FAIL) {CASE}(?: \([0-9.]+(?:ms|s)\))?"
    rf"|\[axbuild\] board boot [0-9]+/[0-9]+: [0-9]+ member\(s\): {CASE}(?:, {CASE})*"
)
TIMING = re.compile(
    rf"AXBUILD_TIMING: scope=([a-z0-9-]+)(?: case=({CASE}))?"
    r"(?: build_group=[a-z0-9_-]+)? phase=([a-z0-9-]+)"
    r"(?: pipeline=[a-z0-9-]+)?(?: cache=(?:hit|miss))? elapsed_s=([0-9.]+)"
)


def public_line(line):
    if len(line) > 4096:
        return None
    match = TAG.fullmatch(ANSI.sub("", line))
    if not match:
        return None
    check, body = match.groups()
    if PRIVATE.search(check):
        return None
    body = body.strip()
    if event := parse_progress(body):
        if PRIVATE.search(body):
            return None
        return (f"[{check}] Clippy · {event['completed']}/{event['total']} · "
                f"{event['status']} {event['package']} · {event['elapsed_ms'] / 1000:.1f}s · "
                f"Worker {event['worker']}/{event['workers']}")
    if body.startswith("no clippy packages selected from ") and body.endswith("; skipping"):
        return f"[{check}] Clippy · No affected packages"
    if match := re.fullmatch(r"Clippy Cargo jobs: ([1-9][0-9]{0,9})", body):
        return f"[{check}] Clippy · Cargo jobs {match[1]}"
    if match := re.fullmatch(r"running clippy for (\d+) package\(s\) with (\d+) check\(s\) from .+", body):
        return f"[{check}] Clippy · {match[1]} packages · {match[2]} checks"
    if match := re.fullmatch(r"incremental clippy since `([a-f0-9]{40}|)` (.*)", body):
        base, reason = match.groups()
        if reason.startswith("fell back to full workspace: "):
            cause = "missing base" if not base else "incremental selection unavailable"
            return f"[{check}] Clippy · Full · {cause}"
        if counts := re.fullmatch(r"selected (\d+) changed package\(s\) and (\d+) affected OS root package\(s\)", reason):
            return f"[{check}] Clippy · {base[:8]} · {counts[1]} changed · {counts[2]} OS roots"
    if body.startswith(("fatal: unable to access", "error: RPC failed")):
        if "GnuTLS recv error (-110)" in body:
            return f"[{check}] Git TLS connection interrupted"
        if "curl 28 Failed to connect" in body:
            return f"[{check}] Git connection timed out"
    if not PRIVATE.search(body):
        if OUTCOME.fullmatch(body):
            return f"[{check}] {body}"
        timing = TIMING.fullmatch(body)
        if timing:
            scope, case, phase, seconds = timing.groups()
            return f"[{check}] {case or scope} · {phase} · {seconds}s"
    # Never forward the guest output that follows a board failure.
    outcome = re.match(rf"^(passed|failed): ({CASE})(?:: |$)", body)
    if outcome and not PRIVATE.search(outcome[2]):
        return f"[{check}] {outcome[1]}: {outcome[2]}"
    # Cargo appends the absolute source path to local dependencies.
    body = body.partition(" (/")[0]
    if body.startswith("[axtest] failed "):
        body = body.partition(": ")[0]
    elif body.startswith("[virq] cloning Zephyr "):
        body = body.partition(" into ")[0]
    elif body.startswith("[axbuild] "):
        body = re.sub(r"target=scripts/targets/[\w/-]+/([\w.-]+)", r"target=\1", body.partition(" config=")[0])
    if re.match(r"^error\[E[0-9]{4}\]:", body):
        code = body.split(":", 1)[0]
        reason = {"error[E0308]": "mismatched types", "error[E0382]": "use of moved value",
                  "error[E0597]": "borrowed value does not live long enough"}.get(code)
        return f"[{check}] {code}: {reason}" if reason else f"[{check}] {code}"
    if PUBLIC.fullmatch(body) and not PRIVATE.search(body):
        return f"[{check}] {body}"


def read_page(response, pending=b"", target=None):
    # Jenkins offsets count stored bytes, including hidden console annotations.
    size = response.getheader("X-Text-Size")
    if not size or not re.fullmatch(r"[0-9]{1,19}", size):
        raise http.client.HTTPException("invalid console offset")
    offset = int(size)
    more = response.getheader("X-More-Data", "").lower() == "true"
    return read_lines(response, pending, target, offset, more)


def read_lines(response, pending, target, offset, more, *, archived=False):
    encoding = response.getheader("Content-Encoding", "identity").lower()
    if encoding not in ("identity", "gzip"):
        raise http.client.HTTPException("unsupported log encoding")
    lines = tempfile.SpooledTemporaryFile(max_size=1 << 20, mode="w+t", encoding="utf-8")
    try:
        with gzip.GzipFile(fileobj=response) if encoding == "gzip" else nullcontext(response) as stream:
            pending = filter_lines(stream, pending, target, more, archived, lines)
        if response.length:
            raise OSError("incomplete console page")
        # A generator is truthy even if the progressive page is idle.
        if not lines.tell():
            lines.close()
            return offset, more, (), pending
        lines.seek(0)
    except BaseException as error:
        lines.close()
        if isinstance(error, (EOFError, zlib.error)):
            raise OSError("invalid compressed log") from error
        raise
    return offset, more, public_lines(lines), pending


def public_lines(lines):
    with lines:
        for line in lines:
            yield line.rstrip("\n")


def filter_lines(stream, pending, target, more, archived, lines):
    # Publish only after the whole response has been verified, so retries
    # cannot duplicate a partial page. Only sanitized lines reach the spool.
    tag = f"[tg:{target}] ".encode() if target else None
    while True:
        part = stream.readline(65536)
        if not part and (more or not pending):
            break
        if pending is not None:
            pending += part
            if len(pending) > 16384:
                pending = None  # Discard the rest of this overlong line, even across pages.
        if part and not part.endswith(b"\n"):
            continue
        if pending and archived:
            # tee saves the command output before Jenkins adds the check tag.
            pending = tag + pending
        if pending and (not tag or tag in pending):
            clean = public_line(pending.rstrip(b"\r\n").decode("utf-8", "replace"))
            if clean and (not target or clean.startswith(f"[{target}] ")):
                lines.write(clean + "\n")
        pending = b""
    return pending


def archived_log(client, base, target):
    path = f"{base}/artifact/target/jenkins/checks/{target}/test.log"

    def read_archive(response):
        return read_lines(response, b"", target, 0, False, archived=True)

    try:
        return client.request(path, timeout=10, compressed=True, reader=read_archive)
    except (RuntimeError, *TRANSIENT):
        # Artifacts may be pending, expired or unavailable to this account.
        return None


def flow_node_log(client, base, target, interval):
    """Resolve the labeled shell step within this check's stage, never a neighboring sh."""
    stage_id = None
    try:
        for attempt in range(13):
            if attempt:
                time.sleep(interval)
            if stage_id is None:
                run = client.request(f"{base}/wfapi/describe", timeout=3)
                stages = [s for s in run["stages"] if s["name"] == target]
                if not stages and run.get("status") == "IN_PROGRESS":
                    continue
                if len(stages) != 1:
                    return None
                stage_id = stages[0]["id"]
                if not re.fullmatch(r"[1-9][0-9]{0,18}", stage_id):
                    return None
            stage = client.request(f"{base}/execution/node/{stage_id}/wfapi/describe", timeout=3)
            if stage["id"] != stage_id or stage["name"] != target:
                return None
            steps = [s for s in stage["stageFlowNodes"] if s["name"] == f"tg-check-{target}"]
            if not steps and stage.get("status") == "IN_PROGRESS":
                continue
            if len(steps) != 1 or not re.fullmatch(r"[1-9][0-9]{0,18}", steps[0]["id"]):
                return None
            return f"{base}/execution/node/{steps[0]['id']}/log/logText/progressiveText"
    except (KeyError, TypeError, ValueError, RuntimeError, *TRANSIENT):
        # Pipeline REST API is optional. Older runs have no labeled step.
        return None
    return None


def observer_request_id():
    """A partial rerun can leave Summary in an earlier attempt of this run."""
    attempt = int(os.environ["GITHUB_RUN_ATTEMPT"])
    run = os.environ["GITHUB_RUN_ID"]
    while attempt > 1:
        for retry in range(3):
            try:
                page = github_get(f"actions/runs/{run}/attempts/{attempt}/jobs?per_page=100")
                jobs = page["jobs"]
                if not jobs or len(jobs) != page["total_count"]:
                    raise ValueError("incomplete attempt")
                summaries = [job for job in jobs if job["name"].startswith("Jenkins / Summary / ")]
                if len(summaries) > 1:
                    raise ValueError("ambiguous Summary")
                break
            except TRANSIENT:
                if retry == 2:
                    raise
                time.sleep(1 << retry)
        if summaries:
            break
        attempt -= 1
    return request_id(attempt)


def find_build(client, path, expected):
    tree = "builds[number,building,actions[failCount,parameters[name,value]]]%7B0,30%7D"
    page = client.request(f"{path}/api/json?tree={tree}", timeout=4)
    found = [b for b in page["builds"] if matches(b, expected)]
    if not found:
        return None
    if len(found) != 1 or type(found[0].get("number")) is not int or found[0]["number"] <= 0:
        raise ValueError("ambiguous build")
    return found[0]


def read_plan(client, parent):
    path = f"{client.url.path}/{parent}/artifact/target/jenkins/report/selected-checks.json"
    rows = client.request(path, timeout=4)
    if not isinstance(rows, list) or not rows:
        raise ValueError("invalid plan")
    selected = {}
    checks = {}
    for row in rows:
        phase, check = row["phase"], row["id"]
        if phase not in PROJECTS or not re.fullmatch("[a-z0-9][a-z0-9-]*", check):
            raise ValueError("unknown phase or check")
        key = "checks." + check
        selected.setdefault(phase, set()).add(key)
        title = row.get("name")
        if (isinstance(title, str) and re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9 .·_()+,-]{0,119}", title)
                and not PRIVATE.search(title)):
            name = title
        else:
            name = check
        checks.setdefault(phase, []).append({"id": check, "name": name})
    if sum(map(len, selected.values())) != len(rows):
        raise ValueError("duplicate checks")
    return selected, checks


JUNIT_TREE = "totalCount,passCount,failCount,skipCount,suites[duration,cases[className,status,duration]]"


def check_results(selected, report):
    """Aggregate test groups under their validated check IDs."""
    cases = {key: [] for key in selected}
    durations = {}
    for suite in report["suites"]:
        keys = {case["className"] for case in suite["cases"]}
        duration = suite.get("duration")
        if len(keys) == 1 and type(duration) in (int, float) and duration > 0:
            key = next(iter(keys))
            durations[key] = durations.get(key, 0) + duration
        for case in suite["cases"]:
            if case["className"] in cases:
                cases[case["className"]].append(case)
    for key, rows in sorted(cases.items()):
        failed = sum(c["status"] in ("FAILED", "REGRESSION") for c in rows)
        skipped = sum(c["status"] == "SKIPPED" for c in rows)
        passed = len(rows) - failed - skipped
        status = "FAILED" if failed else "PASSED" if passed else "SKIPPED" if skipped else "MISSING"
        seconds = durations.get(key)
        if not seconds and rows and all(type(c.get("duration")) in (int, float) for c in rows):
            seconds = sum(c["duration"] for c in rows)
        elapsed = f" · {seconds:.1f}s" if seconds and seconds > 0 else ""
        name = key.removeprefix("checks.")
        yield name, status, f"{status} · {name}{elapsed}", f"{passed} passed · {failed} failed · {skipped} skipped"


def check_verdict(selected, planned, actual, executed, failures):
    """Single jobs judge only their own evidence. Summary verifies the whole phase."""
    if not selected <= actual <= planned:
        return None
    return selected <= executed and not selected.intersection(failures)


def progress(client, base, selected, seen, *, planned=None):
    """Each branch publishes all its cases in a single junit step after execution."""
    try:
        report = client.request(f"{base}/testReport/api/json?tree={JUNIT_TREE}", timeout=2)
        _, _, _, actual, executed, failures = child_results(report)
        if planned is not None and not actual <= planned:
            return None
        for name, status, title, counts in check_results(selected, report):
            if status != "MISSING" and seen.get(name) != (status, counts):
                print(f"JUnit · {title} · {counts}", flush=True)
                seen[name] = (status, counts)
        if planned is not None:
            passed = check_verdict(selected, planned, actual, executed, failures)
            if passed is not None:
                return report, passed
    except (KeyError, TypeError, ValueError, RuntimeError, *TRANSIENT):
        pass


def check_metrics(client, base, target):
    """Resource data is optional and must not change the JUnit verdict."""
    if not target or not os.getenv("GITHUB_STEP_SUMMARY"):
        return ""
    path = f"{base}/artifact/target/jenkins/checks/{target}/metrics.json"
    try:
        data = client.request(path, timeout=2)
    except (RuntimeError, ValueError, *TRANSIENT):
        return ""
    if not isinstance(data, dict) or data.get("check") != target:
        return ""
    fields = []
    for key, label, scale, unit in (
        ("queue_seconds", "Queue", 1, "s"),
        ("checkout_seconds", "Checkout", 1, "s"),
        ("command_seconds", "Elapsed", 1, "s"),
        ("cpu_seconds", "CPU", 1, "s"),
        ("memory_peak_bytes", "Peak memory", 2 ** 30, " GiB"),
        ("sccache_hit_rate", "sccache hits", 0.01, "%"),
    ):
        value = data.get(key)
        if type(value) in (int, float) and 0 <= value <= (1 if unit == "%" else 2 ** 63):
            fields.append(f"{label} {value / scale:.1f}{unit}")
    phases = data.get("axbuild_seconds")
    if isinstance(phases, dict):
        for key, label in (("build", "Build"), ("prepare-qemu-cases", "Prepare cases"),
                           ("prepare-assets", "Assets"), ("patch-rootfs", "Patch rootfs"), ("qemu-run", "QEMU")):
            value = phases.get(key)
            if type(value) in (int, float) and 0 <= value <= 2 ** 63:
                fields.append(f"{label} {value:.1f}s")
    stats = data.get("clippy")
    if isinstance(stats, dict):
        done, total, workers = (stats.get(key) for key in ("completed", "total", "workers"))
        if all(type(v) is int and 0 < v < 10**8 for v in (done, total, workers)) and done <= total:
            fields.append(f"Clippy {done}/{total} · Workers {workers}")
    jobs = data.get("requested_cargo_jobs")
    if type(jobs) is int and 0 < jobs < 10 ** 10:
        fields.append(f"Cargo jobs {jobs}")
    return " · ".join(fields)


def check_summary(selected, report, tails, *, single_check=False, metrics=""):
    """Show check-level evidence without publishing untrusted Jenkins messages."""
    summary = os.getenv("GITHUB_STEP_SUMMARY")
    budget = 700000 // max(1, len(selected))
    with open(summary, "a", encoding="utf-8") if summary else nullcontext() as output:
        for name, status, title, counts in check_results(selected, report):
            lines = tails.get(name, ())
            print(f"::group::{title}")
            print(counts)
            if metrics:
                print(metrics)
            for line in lines:
                print(line if single_check else f"[{name}] {line}")
            print("::endgroup::", flush=True)
            if output:
                opened = "" if status == "PASSED" else " open"
                print(f"<details{opened}><summary>{title}</summary>\n", file=output)
                print(f"{counts}\n", file=output)
                if metrics:
                    print(metrics + "\n", file=output)
                if lines:
                    excerpt = html.escape("\n".join(lines))[-budget:]
                    print(f"<pre>{excerpt}</pre>", file=output)
                print("</details>\n", file=output)


def follow(client, phase, expected, *, interval=5, deadline=900):
    """Only the Plan job can skip a phase. Started jobs require matching test evidence."""
    limit = time.monotonic() + deadline
    target = os.getenv("LOG_CHECK")
    selected = child = ready = None
    tails, seen = {}, {}
    next_progress = 0
    next_notice = time.monotonic() + 60
    stream = True
    offset = errors = shown = 0
    pending = b""
    replay = node_log = None
    while True:
        try:
            if child is None:
                parent = find_build(client, client.url.path, expected)
                if parent is None:
                    if time.monotonic() >= limit:
                        print("::error::No matching Jenkins controller.")
                        return False
                    time.sleep(interval)
                    continue
                if selected is None:
                    try:
                        selected, checks = read_plan(client, parent["number"])
                    except NotFound:
                        if parent["building"] is False:
                            print("::error::Jenkins finished without a test plan. See Summary.")
                            return False
                        time.sleep(interval)
                        continue
                    if phase == "plan":
                        with open(os.environ["GITHUB_OUTPUT"], "a", encoding="utf-8") as output:
                            print(f"checks={json.dumps(checks)}", file=output)
                            for key in PROJECTS:
                                print(f"{key}={str(key in selected).lower()}", file=output)
                                print(f"{key} · {len(selected.get(key, []))} selected")
                        return True
                    if phase not in selected:
                        print("::error::Phase missing from the current plan.")
                        return False
                    visible = {"checks." + target} if target else selected[phase]
                    if not visible <= selected[phase]:
                        print("::error::Check missing from the current plan.")
                        return False
                    for key in sorted(visible):
                        name = key.removeprefix("checks.")
                        tails[name] = deque(maxlen=80)
                        print(f"Selected · {name}", flush=True)
                    path = client.root + "/job/" + "/job/".join(PROJECTS[phase].split("/"))
                    identity = dict(expected, PARENT_BUILD=str(parent["number"]))
                child = find_build(client, path, identity)
                if child is None:
                    if parent["building"] is False:
                        print("::error::Jenkins ended without the selected child build.")
                        return False
                    time.sleep(interval)
                    continue
                base = f"{path}/{child['number']}"
                print(f"{phase} #{child['number']}", flush=True)
                if target and (child["building"] is False or any(
                        isinstance(action, dict) and "failCount" in action for action in child["actions"])):
                    replay = archived_log(client, base, target)
                if target and replay is None and child["building"] is True:
                    node_log = flow_node_log(client, base, target, interval)
                    print("Following check FlowNode." if node_log else "Following shared console.", flush=True)
            if stream:
                if replay is not None:
                    end, more, lines, fragment = replay
                    replay = None
                    print("Reading archived check output.", flush=True)
                else:
                    source = node_log or f"{base}/logText/progressiveText"
                    try:
                        end, more, lines, fragment = client.request(
                            f"{source}?start={offset}", reader=lambda response: read_page(response, pending, target),
                            timeout=10, compressed=True)
                        if end < offset or (more and end == offset and (lines or fragment != pending)):
                            raise http.client.HTTPException("invalid console offset")
                        if node_log and not more and not lines and not shown:
                            raise http.client.HTTPException("empty FlowNode log")
                    except (RuntimeError, *TRANSIENT):
                        if not node_log:
                            raise
                        # Node and build offsets are unrelated. Replay the shared log
                        # from its start rather than dropping output at the switch.
                        print("FlowNode unavailable. Replaying shared console.", flush=True)
                        node_log, offset, pending = None, 0, b""
                        tails[target].clear()
                        continue
                offset, pending = end, fragment
                previous = shown
                for clean in lines:
                    name, _, body = clean[1:].partition("] ")
                    if target and name != target:
                        continue
                    if name in tails:
                        tails[name].append(body)
                    shown += 1
                    print(body if target else clean, flush=True)
                now = time.monotonic()
                if shown != previous:
                    next_notice = now + 60
                elif more and now >= next_notice:
                    print(f"Following {phase} #{child['number']} · waiting for public output.", flush=True)
                    next_notice = now + 60
                stream = more
                if not more:
                    print(f"Console complete · {shown} public lines.", flush=True)
            if not stream or ready is not None:
                tree = "number,building,result,actions[parameters[name,value]]"
                state = client.request(f"{base}/api/json?tree={tree}", timeout=4)
                if state["number"] != child["number"] or not matches(state, identity):
                    raise ValueError("child identity mismatch")
                if state["building"] is True and ready is not None:
                    report, passed = ready
                    check_summary(visible, report, tails, single_check=True,
                                  metrics=check_metrics(client, base, target))
                    return passed
                ready = None
                if not stream and state["building"] is False:
                    report = client.request(f"{base}/testReport/api/json?tree={JUNIT_TREE}", timeout=4)
                    total, bad, skipped, actual, executed, failures = child_results(report)
                    check_summary(visible, report, tails, single_check=bool(target),
                                  metrics=check_metrics(client, base, target))
                    if target:
                        passed = check_verdict(visible, selected[phase], actual, executed, failures)
                        if passed is None:
                            print("::error::Missing check or unexpected Jenkins check IDs.")
                            return False
                        return passed
                    print(f"{total} total, {bad} failed, {skipped} skipped")
                    if state["result"] != "SUCCESS":
                        result = state["result"]
                        if result not in ("FAILURE", "ABORTED", "UNSTABLE", "NOT_BUILT"):
                            result = "UNKNOWN"
                        print(f"::error::Jenkins {phase} #{child['number']} · {result}. See Summary.")
                        return False
                    if bad or actual != selected[phase] or executed != actual:
                        print("::error::JUnit results do not satisfy the selected checks.")
                        return False
                    return True
            # Read one more console page after publication to include the last
            # command output, then recheck the child identity before returning.
            if (stream or target) and time.monotonic() >= next_progress:
                ready = progress(client, base, visible, seen, planned=selected[phase] if target else None)
                next_progress = time.monotonic() + 15
            errors = 0
        except (RuntimeError, *TRANSIENT):
            errors += 1
            if errors >= 4:
                if child and stream:
                    print("::warning::Console unavailable. Checking Jenkins and JUnit directly.")
                    stream = False
                    errors = 0
                else:
                    print("::error::Cannot verify Jenkins results. See Summary.")
                    return False
        time.sleep(interval)


if __name__ == "__main__":
    try:
        client = Jenkins(os.environ["JENKINS_JOB_URL"], os.environ["JENKINS_USER"],
                         os.environ["JENKINS_API_TOKEN"])
        success = follow(client, os.environ["LOG_PHASE"], {"REQUEST_ID": observer_request_id(),
                                                           "EXPECTED_SHA": os.environ["TEST_SHA"]})
    except (KeyError, ValueError, TypeError, AttributeError, *TRANSIENT):
        print("::error::Cannot verify Jenkins source or test evidence. See Summary.")
        success = False
    raise SystemExit(0 if success else 1)
