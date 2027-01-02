"""Measure Jenkins check timings, compiler cache use and resource usage."""
import json
import os
from pathlib import Path
import re
import subprocess

from clippy_progress import parse_progress


def keep_slowest(samples, event, key):
    samples.append(event)
    samples.sort(key=lambda item: item[key], reverse=True)
    del samples[10:]


def record_clippy(stats, event):
    if not stats:
        stats.update(workers=event["workers"], total=event["total"], completed=0,
                     missing_records=0, worker_ms={}, slowest=[])
    if (event["completed"] <= stats["completed"] or event["total"] != stats["total"]
            or event["workers"] != stats["workers"]):
        return
    # The driver numbers completions serially, even with multiple workers.
    stats["missing_records"] += event["completed"] - stats["completed"] - 1
    stats["completed"] = event["completed"]
    worker = str(event["worker"])
    times = stats["worker_ms"]
    times[worker] = times.get(worker, 0) + event["elapsed_ms"]
    keep_slowest(stats["slowest"], event, "elapsed_ms")


def worker_disk_bytes():
    try:
        result = subprocess.run(["du", "-sk", "--", "target/clippy-workers"],
                                capture_output=True, timeout=10, check=True)
        return int(result.stdout.split()[0]) * 1024
    except (OSError, ValueError, IndexError, subprocess.SubprocessError):
        return None


def log_lines(stream):
    """Keep one record per physical line, even for a very long serial message."""
    while chunk := stream.readline(8192):
        if len(chunk) == 8192 and not chunk.endswith("\n"):
            # Keep the diagnostic prefix and any trailing failure reason together.
            head, tail = chunk[:4096], chunk[4096:]
            while chunk and not chunk.endswith("\n"):
                chunk = stream.readline(8192)
                tail = (tail + chunk)[-4096:]
            yield head + " ... " + tail
        else:
            yield chunk


def write_metrics(out, evidence):
    def seconds(key):
        return int(os.environ[key]) / 1000 if key in os.environ else None

    cargo, cache, timings, assets = [], {}, {}, {}
    stages = {
        "starry-qemu": {"build", "prepare-qemu-cases"},
        "qemu-case": {"prepare-assets", "patch-rootfs", "qemu-run"},
    }
    # These timers are nested in prepare-assets. Keep them out of the outer totals.
    asset_stages = {
        "qemu-asset": {"rootfs-cache-key", "cache-hit-copy", "copy-shared-rootfs", "save-rootfs-cache"},
        "qemu-asset-grouped": {"extract-rootfs", "sync-runtime-deps", "inject-overlay"},
        "grouped-c": {"prebuild", "compile-total"},
        "qemu-asset-c": {"extract-rootfs", "prebuild", "cmake-configure", "cmake-build", "cmake-install",
                         "sync-runtime-deps", "inject-overlay"},
    }
    jobs = os.getenv("CARGO_BUILD_JOBS", "")
    clippy = {}
    package_ms = {}
    qemu_slowest = []
    host_load = None
    cpu = peak = stall = None
    log = out / "test.log"
    if log.is_file():
        finished = re.compile(r"Finished .{1,200} profile .*? in (?:(\d{1,6})m )?(\d{1,8}(?:\.\d+)?)s$")
        usage = re.compile(r"Jenkins cgroup: cpu_usec=(\d{1,20}|-) memory_peak_bytes=(\d{1,20}|-) "
                           r"io_stall_usec=(\d{1,20}|-)")
        with log.open(errors="replace", newline="\n") as stream:
            # Only the launcher header can override the node's Cargo default.
            for index, line in enumerate(log_lines(stream)):
                clippy_failure = None
                if line.startswith("CLIPPY_PROGRESS ") and os.getenv("CHECK_ID") == "clippy":
                    if event := parse_progress(line.strip()):
                        record_clippy(clippy, event)
                        if event["status"] == "FAIL":
                            clippy_failure = event["package"]
                if evidence:
                    evidence.observe(line.strip(), clippy_failure=clippy_failure)
                if index == 0 and (match := re.fullmatch(
                        r"Benchmark host load: (\d+\.\d+) (\d+\.\d+) (\d+\.\d+) cpus=(\d+)", line.strip())):
                    host_load = dict(start=list(map(float, match.groups()[:3])),
                                     end=list(os.getloadavg()), cpus=int(match[4]))
                elif line.startswith("STD_TEST_TIMING "):
                    if match := re.fullmatch(r"STD_TEST_TIMING package=([\w-]{1,128}) elapsed_ms=(\d{1,12})", line.strip()):
                        package_ms[match[1]] = int(match[2])
                elif line.startswith("AXBUILD_TIMING: "):
                    fields = dict(part.split("=", 1) for part in line.split() if "=" in part)
                    scope, phase = fields.get("scope"), fields.get("phase")
                    elapsed = fields.get("elapsed_s", "")
                    if not re.fullmatch(r"\d{1,8}\.\d{3}", elapsed):
                        continue
                    if phase in stages.get(scope, ()):
                        totals = timings
                    elif phase in asset_stages.get(scope, ()):
                        totals = assets
                    else:
                        continue
                    duration = float(elapsed)
                    totals[phase] = round(totals.get(phase, 0) + duration, 3)
                    case = fields.get("case")
                    if phase == "qemu-run" and case and len(case) <= 256:
                        keep_slowest(qemu_slowest, dict(case=case, seconds=duration), "seconds")
                elif "Finished" in line and (match := finished.search(line.strip())):
                    cargo.append(int(match[1] or 0) * 60 + float(match[2]))
                elif line.strip() == "Stopping sccache server...":
                    # Discard any statistics printed by nested commands.
                    cache.clear()
                elif match := re.fullmatch(
                        r"Cache (hits|misses|read errors|write errors|errors|timeouts)\s+(\d{1,15})", line.strip()):
                    cache[match[1]] = int(match[2])
                elif match := re.fullmatch(r"(Cache|Max cache) size\s+(\d+(?:\.\d+)? (?:[KMGT]i?)?B)", line.strip()):
                    cache["size" if match[1] == "Cache" else "max_size"] = match[2]
                elif match := re.fullmatch(r"Base directories\s+(.+)", line.strip()):
                    cache["basedirs"] = match[1] != "(none)"
                elif index == 0 and (match := re.fullmatch(r"(?:Clippy|Check) Cargo jobs: ([1-9][0-9]{0,9})", line.strip())):
                    jobs = match[1]
                elif match := usage.fullmatch(line.strip()):
                    cpu, peak, stall = (None if raw == "-" else int(raw) for raw in match.groups())
    hits, misses = cache.get("hits"), cache.get("misses")
    rate = hits / (hits + misses) if hits is not None and misses is not None and hits + misses else None

    def control_digest(name, prefix=""):
        if control := os.getenv("CONTROL_DIR"):
            try:
                value = (Path(control) / name).read_text(encoding="ascii").strip()
            except (OSError, UnicodeError):
                return None
            if re.fullmatch(prefix + r"[0-9a-f]{64}", value):
                return value
        return None

    data = dict(node=os.getenv("NODE_NAME"), executor=os.getenv("EXECUTOR_NUMBER"),
                check=os.getenv("CHECK_ID"), docker_image_id=control_digest("image-id", "sha256:"),
                requested_cargo_jobs=int(jobs) if re.fullmatch(r"[1-9][0-9]{0,9}", jobs) else None,
                cpu_seconds=None if cpu is None else cpu / 1_000_000, memory_peak_bytes=peak,
                io_stall_seconds=None if stall is None else stall / 1_000_000,
                queue_seconds=seconds("CI_QUEUE_MS"), checkout_seconds=seconds("CI_CHECKOUT_MS"),
                command_seconds=float(os.environ["DURATION"]), cargo_reported_seconds=cargo,
                axbuild_seconds=timings,
                sccache_key=control_digest("sccache-key"), sccache_basedirs=cache.get("basedirs"),
                sccache_size=cache.get("size"), sccache_max_size=cache.get("max_size"),
                sccache_read_errors=cache.get("read errors"), sccache_write_errors=cache.get("write errors"),
                sccache_errors=cache.get("errors"), sccache_timeouts=cache.get("timeouts"),
                sccache_hits=hits, sccache_misses=misses, sccache_hit_rate=rate)
    if package_ms:
        data["std_package_ms"] = package_ms
    if assets:
        data["qemu_asset_seconds"] = assets
    if qemu_slowest:
        data["qemu_slowest"] = qemu_slowest
    if host_load:
        data["host_load"] = host_load
    if clippy:
        data["clippy"] = dict(clippy, disk_bytes=worker_disk_bytes())
    (out / "metrics.json").write_text(json.dumps(data, indent=2) + "\n")
    # Durations can overlap. Do not subtract nested Cargo timers from wall time.
    samples = {key: data[key + "_seconds"] for key in ("queue", "checkout", "command")}
    if cargo:
        samples["cargo-sum"] = sum(cargo)
    samples.update(timings)
    print(f"Timing [{data['check']}]", *(f"{k}={v:.2f}s" for k, v in samples.items() if v is not None))
    return data
