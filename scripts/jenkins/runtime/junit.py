"""Publish Jenkins checks and verify the event stream for normal board tests."""
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import xml.etree.ElementTree as ET

from clippy_progress import parse_progress


def board_groups(path, selection):
    """Groups may start together and finish in a different order."""
    groups = {}
    total = None
    with path.open(encoding="utf-8") as stream:
        for line in stream:
            event = json.loads(line)
            if not isinstance(event, dict):
                raise ValueError("Invalid board event")
            name, status, count = (event.get(key) for key in ("name", "status", "total"))
            if (not isinstance(name, str) or not name.strip()
                    or re.search(r"[\x00-\x1f\ud800-\udfff\ufffe\uffff]", name)
                    or type(count) is not int or count < 1 or total not in (None, count)):
                raise ValueError("Invalid board group or inconsistent total")
            total = count
            if status == "running" and name not in groups:
                groups[name] = status
            elif status in ("passed", "skipped", "failed") and groups.get(name) == "running":
                groups[name] = status
            else:
                raise ValueError("Duplicate or unexpected board event")
    if total != len(groups) or "running" in groups.values():
        raise ValueError("Incomplete board test results")
    if selection is not None:
        labels = [name.rpartition("/") for name in groups]
        boards = {board for _, _, board in labels}
        cases = {case for case, _, _ in labels}
        if ("" in cases or boards != set(selection["boards"])
                or selection["cases"] and cases != set(selection["cases"])):
            raise ValueError(f"Board selection mismatch, expected {selection}, received {list(groups)}")
    return groups


def log_tail(out):
    log = out / "test.log"
    if not log.is_file():
        return ""
    with log.open("rb") as stream:
        stream.seek(max(0, os.fstat(stream.fileno()).st_size - 8192))
        return re.sub(r"[\x00-\x08\x0b-\x1f\ufffe\uffff]", "", stream.read().decode(errors="replace"))


def record_clippy(stats, event):
    if not stats:
        stats.update(workers=event["workers"], total=event["total"], completed=0,
                     worker_ms={}, slowest=[])
    if (event["completed"] != stats["completed"] + 1 or event["total"] != stats["total"]
            or event["workers"] != stats["workers"]):
        return
    stats["completed"] += 1
    worker = str(event["worker"])
    times = stats["worker_ms"]
    times[worker] = times.get(worker, 0) + event["elapsed_ms"]
    stats["slowest"].append(event)
    stats["slowest"].sort(key=lambda item: item["elapsed_ms"], reverse=True)
    del stats["slowest"][10:]


def worker_disk_bytes():
    try:
        result = subprocess.run(["du", "-sk", "--", "target/clippy-workers"],
                                capture_output=True, timeout=10, check=True)
        return int(result.stdout.split()[0]) * 1024
    except (OSError, ValueError, IndexError, subprocess.SubprocessError):
        return None


def write_metrics(out):
    def seconds(key):
        return int(os.environ[key]) / 1000 if key in os.environ else None

    cargo, cache, timings = [], {}, {}
    stages = {
        "starry-qemu": {"build", "prepare-qemu-cases"},
        "qemu-case": {"prepare-assets", "patch-rootfs", "qemu-run"},
    }
    jobs = os.getenv("CARGO_BUILD_JOBS", "")
    clippy = {}
    host_load = None
    cpu = peak = stall = None
    log = out / "test.log"
    if log.is_file():
        finished = re.compile(r"Finished .{1,200} profile .*? in (?:(\d{1,6})m )?(\d{1,8}(?:\.\d+)?)s$")
        usage = re.compile(r"Jenkins cgroup: cpu_usec=(\d{1,20}|-) memory_peak_bytes=(\d{1,20}|-) "
                           r"io_stall_usec=(\d{1,20}|-)")
        with log.open(errors="replace") as stream:
            # Only the launcher header can override the node's Cargo default.
            for index, line in enumerate(iter(lambda: stream.readline(8192), "")):
                if index == 0 and (match := re.fullmatch(
                        r"Benchmark host load: (\d+\.\d+) (\d+\.\d+) (\d+\.\d+) cpus=(\d+)", line.strip())):
                    host_load = dict(start=list(map(float, match.groups()[:3])),
                                     end=list(os.getloadavg()), cpus=int(match[4]))
                elif line.startswith("CLIPPY_PROGRESS ") and os.getenv("CHECK_ID") == "clippy":
                    if event := parse_progress(line.strip()):
                        record_clippy(clippy, event)
                elif line.startswith("AXBUILD_TIMING: "):
                    # Count outer phases only. Nested asset and rootfs timers overlap.
                    fields = dict(part.split("=", 1) for part in line.split() if "=" in part)
                    phase, elapsed = fields.get("phase"), fields.get("elapsed_s", "")
                    if (phase in stages.get(fields.get("scope"), ())
                            and re.fullmatch(r"\d{1,8}\.\d{3}", elapsed)):
                        timings[phase] = round(timings.get(phase, 0) + float(elapsed), 3)
                elif "Finished" in line and (match := finished.search(line.strip())):
                    cargo.append(int(match[1] or 0) * 60 + float(match[2]))
                elif match := re.fullmatch(r"Cache (hits|misses)\s+(\d{1,15})", line.strip()):
                    cache[match[1]] = int(match[2])
                elif index == 0 and (match := re.fullmatch(r"Clippy Cargo jobs: ([1-9][0-9]{0,9})", line.strip())):
                    jobs = match[1]
                elif match := usage.fullmatch(line.strip()):
                    cpu, peak, stall = (None if raw == "-" else int(raw) for raw in match.groups())
    hits, misses = cache.get("hits"), cache.get("misses")
    rate = hits / (hits + misses) if len(cache) == 2 and hits + misses else None
    image = None
    if control := os.getenv("CONTROL_DIR"):
        try:
            value = (Path(control) / "image-id").read_text(encoding="ascii").strip()
            if re.fullmatch(r"sha256:[0-9a-f]{64}", value):
                image = value
        except (OSError, UnicodeError):
            pass
    data = dict(node=os.getenv("NODE_NAME"), check=os.getenv("CHECK_ID"), docker_image_id=image,
                requested_cargo_jobs=int(jobs) if re.fullmatch(r"[1-9][0-9]{0,9}", jobs) else None,
                cpu_seconds=None if cpu is None else cpu / 1_000_000, memory_peak_bytes=peak,
                io_stall_seconds=None if stall is None else stall / 1_000_000,
                queue_seconds=seconds("CI_QUEUE_MS"), checkout_seconds=seconds("CI_CHECKOUT_MS"),
                command_seconds=float(os.environ["DURATION"]), cargo_reported_seconds=cargo,
                axbuild_seconds=timings,
                sccache_hits=hits, sccache_misses=misses, sccache_hit_rate=rate)
    if host_load:
        data["host_load"] = host_load
    if clippy:
        data["clippy"] = dict(clippy, disk_bytes=worker_disk_bytes())
    (out / "metrics.json").write_text(json.dumps(data, indent=2) + "\n")


def main():
    out = Path(os.environ["OUT"])
    if out.resolve() != out.absolute() or any(
        f.is_symlink() or (f.exists() and not f.is_file())
        for f in (out / "events.jsonl", out / "test.log", out / "report.xml", out / "metrics.json")
    ):
        raise SystemExit("Unsafe report directory or file")
    key = os.environ["JOB_KEY"]
    status = int(os.environ["RUN_STATUS"])
    suite = ET.Element("testsuite", name=key, errors="0", time=os.environ["DURATION"])
    node = os.getenv("NODE_NAME", "")
    tail = None

    def add(name, result, message="Board group failed"):
        nonlocal tail
        case = ET.SubElement(suite, "testcase", name=name, classname=key.replace("/", "."))
        if result == "skipped":
            ET.SubElement(case, "skipped")
        elif result == "failed":
            if tail is None:
                tail = log_tail(out)
            if re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9_.-]{0,62}", node):
                message += f" [node={node}]"
            ET.SubElement(case, "failure", message=message).text = tail

    events = out / "events.jsonl"
    execution_error = "check interrupted or timed out" if status == -1 else f"check failed (exit {status})"
    try:
        selection = None
        board = events.exists()
        if len(sys.argv) > 1:
            row = json.loads(Path(sys.argv[1]).read_text())
            board = row["board_events"]
            if board:
                selection = row["board_selection"]
                if not selection:
                    raise ValueError("Missing board selection")
        if board:
            groups = board_groups(events, selection)
            for name, result in groups.items():
                message = "Board group failed"
                # The console is shared by all groups. Attribute a signal only
                # when this check ran a single group and it already failed.
                if result == "failed" and len(groups) == 1:
                    tail = log_tail(out)
                    signal = re.search(r"Synchronous-exception fatal signal (SIGILL|SIGSEGV|SIGBUS|SIGFPE)\b", tail)
                    if signal:
                        message += f" ({signal[1]})"
                add(name, result, message)
        elif not status:
            if os.getenv("XTASK_STASH_FAILED") == "true":
                add("delivery", "failed", "Infrastructure failure during xtask stash")
            else:
                add("check", "passed")
    except (OSError, KeyError, TypeError, ValueError) as error:
        message = f"Invalid check results: {error}"
        if status:
            message = f"{execution_error}. {message}"
        print(message, file=sys.stderr)
        add("report", "failed", message)
    if status and suite.find("testcase/failure") is None:
        add("execution", "failed", execution_error)
    skipped = len(suite.findall("testcase/skipped"))
    if len(suite) == skipped:
        print("No board group executed", file=sys.stderr)
        add("execution", "failed", "No board group executed")
    # Only a single case owns the full command duration. Board groups can overlap.
    if len(suite) == 1:
        suite[0].set("time", suite.get("time"))
    failures = len(suite.findall("testcase/failure"))
    suite.attrib.update(tests=str(len(suite)), failures=str(failures), skipped=str(skipped))
    ET.ElementTree(suite).write(out / "report.xml", encoding="utf-8", xml_declaration=True)
    try:
        write_metrics(out)
    except (OSError, ValueError) as error:
        print(f"Metrics unavailable: {error}", file=sys.stderr)
    return int(bool(failures))


if __name__ == "__main__":
    sys.exit(main())
