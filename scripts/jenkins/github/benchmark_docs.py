"""Read one complete scheduled Jenkins benchmark build for the docs publisher."""

from datetime import datetime, timezone
import json
import os
from pathlib import Path
import re
import sys
import tempfile
import time
from urllib.parse import urlencode
from xml.etree import ElementTree as ET

ROOT = Path(__file__).resolve().parents[3]
sys.path[:0] = [str(ROOT / "scripts/jenkins"), str(ROOT / "tools/ci")]
from ci_perf_updates import collect_updates
from jenkins_client import Forbidden, JenkinsClient
from planning.layout import BENCHMARKS, job_path

JOB = job_path(BENCHMARKS)
TIMER = "hudson.triggers.TimerTrigger$TimerTriggerCause"


def timer_enabled(response):
    job = ET.parse(response).getroot()
    if job.tag != "flow-definition":
        raise ValueError("Unexpected benchmark job configuration")
    timers = job.findall("./triggers/hudson.triggers.TimerTrigger")
    timers += job.findall("./properties/*/triggers/hudson.triggers.TimerTrigger")
    return job.findtext("disabled") != "true" and any(t.findtext("spec", "").strip() for t in timers)


def scheduled_build(client, now, *, wait_seconds=0):
    job = client.root + JOB
    query = urlencode({"tree": "builds[number,timestamp,actions[causes[_class]]]{0,50}"})
    # Jenkins runs at 05:40 Asia/Shanghai. Keep the same slot across retries.
    slot = 21 * 3600 + 40 * 60
    earliest = now - (now - slot) % 86400 if wait_seconds else now - 86400
    for elapsed in range(0, wait_seconds + 1, 30):
        if elapsed:
            time.sleep(30)
        builds = client.request(f"{job}api/json?{query}")
        for item in builds["builds"]:
            causes = (c for action in item["actions"] if action for c in action.get("causes", []))
            if any(c.get("_class") == TIMER for c in causes):
                started = item["timestamp"] / 1000
                if started >= earliest and 0 <= now + elapsed - started < 86400:
                    return item["number"]
        if not elapsed and wait_seconds:
            # Prefer an existing run even if its timer was disabled after it started.
            try:
                if not client.request(f"{job}config.xml", reader=timer_enabled):
                    return None
            except Forbidden:
                print("Timer settings unavailable. Waiting for scheduled builds only.")
    if wait_seconds:
        return None
    raise ValueError("No scheduled Jenkins benchmark in the requested time window")


def export(client, number, output):
    if not re.fullmatch("[1-9][0-9]*", str(number)):
        raise ValueError("Invalid Jenkins build number")
    base = f"{client.root}{JOB}{number}"
    while True:
        build = client.request(base + "/api/json?tree=building,result,timestamp")
        if not build["building"]:
            break
        time.sleep(30)
    if build["result"] != "SUCCESS":
        raise ValueError("Benchmark build did not pass")
    archive = base + "/artifact/target/jenkins"
    matrix = client.request(archive + "/report/matrix.json")
    identity = matrix["identity"]
    sha = identity["PLAN_SHA"]
    if (identity["CI_EVENT"] != "schedule" or identity["PLAN_BUILD"] != str(number)
            or not re.fullmatch("[a-f0-9]{40}", sha)):
        raise ValueError("Unexpected benchmark build identity")
    sources = {}
    seen = set()
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        for row in matrix["rows"]:
            if row["phase"] == "starry_build":
                continue
            name = row["id"]
            source = row.get("performance_source")
            if (not row["performance_report"] or source not in ("arceos", "axvisor", "starry")
                    or not re.fullmatch("[a-z0-9-]+", name) or name in seen):
                raise ValueError("Invalid benchmark record")
            seen.add(name)
            metrics = client.request(f"{archive}/checks/{name}/performance.json")
            if not isinstance(metrics, list) or not metrics:
                raise ValueError(f"Missing metrics for {name}")
            sources.setdefault(source, []).append({"id": name, "performance_report": True})
            (root / source).mkdir(exist_ok=True)
            (root / source / f"{name}.json").write_text(json.dumps(metrics, allow_nan=False))
        if not sources:
            raise ValueError("No performance reports")
        results = collect_updates(
            [(s, root / s) for s in sorted(sources)], output,
            expected_matrices=[source + "=" + json.dumps({"include": checks})
                               for source, checks in sources.items()],
        )
    print(f"Jenkins benchmarks #{number}: {len(seen)} checks, {sum(r.count for r in results)} metrics")
    return sha, datetime.fromtimestamp(build["timestamp"] / 1000, timezone.utc).date()


def main():
    client = JenkinsClient.from_env()
    number = os.getenv("BENCHMARK_BUILD") or scheduled_build(
        client, time.time(), wait_seconds=1800 if os.getenv("GITHUB_EVENT_NAME") == "schedule" else 0
    )
    if number is None:
        print("::warning::No scheduled Jenkins benchmark in this window. Publishing docs with existing history.")
        return
    output = Path(tempfile.mkdtemp(prefix="benchmark-updates-", dir=os.environ["RUNNER_TEMP"]))
    sha, day = export(client, number, output)
    with open(os.environ["GITHUB_OUTPUT"], "a") as out:
        print(f"revision={sha}\ndate={day}\ndirectory={output}", file=out)


if __name__ == "__main__":
    try:
        main()
    except (OSError, RuntimeError, ET.ParseError, ValueError, KeyError, TypeError) as error:
        sys.exit(f"Benchmark export failed ({type(error).__name__}). Check the scheduled job and its reports.")
