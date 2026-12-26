"""Execute a stashed CI row with the workspace and tools selected by Jenkins."""

from contextlib import nullcontext
import json
import os
from pathlib import Path
import re
import subprocess
import sys
from urllib.parse import urlsplit


def configure_jobs(check):
    from matrix import APP_CLIPPY_CHECKS, CLIPPY_CHECKS
    if check not in CLIPPY_CHECKS | APP_CLIPPY_CHECKS:
        return
    override = os.getenv("TGOSKITS_CLIPPY_JOBS")
    jobs = override if override is not None else os.getenv("CARGO_BUILD_JOBS") or "4"
    if not re.fullmatch(r"[1-9][0-9]{0,9}", jobs):
        raise SystemExit("Clippy Cargo jobs must be a positive integer")
    jobs = jobs if override else str(min(int(jobs), 4))
    os.environ["CARGO_BUILD_JOBS"] = jobs
    return jobs


def container_usage(root=Path("/sys/fs/cgroup"), membership=Path("/proc/self/cgroup")):
    """Only report counters from the check's own cgroup v2 namespace."""
    try:
        if membership.read_text().strip() != "0::/":
            return None
    except OSError:
        return None

    def counter(name, pattern):
        try:
            match = re.search(pattern, (root / name).read_text(), re.MULTILINE)
            return match[1] if match else "-"
        except OSError:
            return "-"

    cpu = counter("cpu.stat", r"^usage_usec (\d+)$")
    peak = counter("memory.peak", r"^(\d+)$")
    stall = counter("io.pressure", r"^some .* total=(\d+)$")
    return f"Jenkins cgroup: cpu_usec={cpu} memory_peak_bytes={peak} io_stall_usec={stall}"


def shell_command(row):
    command = row["command"]
    binary = Path("target/jenkins/prepared/tg-xtask")
    if row["phase"] in ("starry_performance", "starry_board_performance") and str(binary) in command:
        if not binary.is_file() or binary.is_symlink():
            raise SystemExit("Missing or invalid StarryOS benchmark tg-xtask")
        binary.chmod(0o755)
        return command
    if (row["phase"] not in ("workspace", "starry", "axvisor", "arceos")
            or "cargo xtask" not in command or not binary.is_file() or binary.is_symlink()):
        return command
    try:
        binary.chmod(0o755)
        subprocess.run([binary, "--help"], check=True, timeout=15, stdout=subprocess.DEVNULL)
    except (OSError, subprocess.SubprocessError):
        print("Preflight tg-xtask unavailable in this image; using cargo xtask", flush=True)
        return command
    print("Using tg-xtask from Preflight", flush=True)
    # Only intercept this shell's xtask alias. Never retry a failed test.
    return """readonly prepared_xtask="$PWD/target/jenkins/prepared/tg-xtask"
cargo() {
    if [[ "${1:-}" == xtask ]]; then
        shift
        "$prepared_xtask" "$@"
    else
        command cargo "$@"
    fi
}
""" + command


def execute(row):
    os.environ["PATH"] = os.environ["CARGO_HOME"] + "/bin:" + os.environ["PATH"]
    board = "board" in row["runs_on"]
    if (row["phase"] == "starry" and not board) or row.get("id") == "sync-lint":
        # Keep dev assertions but avoid generating debug symbols for the host xtask.
        os.environ.setdefault("CARGO_PROFILE_DEV_DEBUG", "0")
    server = os.getenv("OSTOOL_SERVER", "")
    if board and not server:
        raise SystemExit("Set OSTOOL_SERVER for board checks")
    host = urlsplit(server if "://" in server else "//" + server).hostname if board else None
    if board and not host:
        raise SystemExit("Invalid OSTOOL_SERVER")
    if row["board_events"]:
        # Direct axbuild's per-group events to this check's private archive.
        out = Path(os.environ["OUT"]).resolve()
        if (out / "events.jsonl").exists():
            raise SystemExit("Unexpected events from a previous board check")
        os.environ["TG_EXECUTION_DIR"] = str(out)
    elif row.get("id") == "clippy":
        # Jenkins already records the merged stream. A second pair of xtask
        # forwarders can splice progress lines into chunks of Cargo stderr.
        os.environ["TG_EXECUTION_DIR"] = str(Path(os.environ["OUT"]).resolve())
    report = row["performance_report"]
    log = Path(os.environ["OUT"]) / "performance.log" if report else None
    command = ["bash", "-euo", "pipefail", "-c", shell_command(row)]
    if board or report:
        with subprocess.Popen(command, stdout=subprocess.PIPE, stderr=subprocess.STDOUT) as child:
            with log.open("wb") if report else nullcontext() as output:
                for line in child.stdout:
                    if board:
                        line = line.replace(server.encode(), b"[board-server]").replace(host.encode(), b"[board-host]")
                    sys.stdout.buffer.write(line)
                    sys.stdout.buffer.flush()
                    if output:
                        output.write(line)
            status = child.wait()
    else:
        status = subprocess.call(command)
    if status:
        return status if status > 0 else 128 - status
    if report:
        return subprocess.call([sys.executable, "scripts/test/ci_perf_report.py",
                                "--check-id", row["id"], "--check-name", row["name"],
                                *(["--metric-family", report] if isinstance(report, str) else []),
                                "--log", log, "--output", log.with_suffix(".md"),
                                "--json-output", log.with_suffix(".json")])
    if row["phase"] == "starry_build" or row.get("id") == "sync-lint":
        dest = Path("target/jenkins/prepared")
        try:
            dest.mkdir(parents=True, exist_ok=True)
            partial = dest / "tg-xtask.tmp"
            subprocess.run(["strip", "-o", partial, "target/debug/tg-xtask"], check=True)
            partial.replace(dest / "tg-xtask")
        except (OSError, subprocess.CalledProcessError):
            if row["phase"] == "starry_build":
                return 1
            print("Preflight tool unavailable; downstream checks will use cargo xtask", file=sys.stderr)
    return 0


def main():
    row = json.loads(Path(sys.argv[1]).read_text())
    sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "runtime"))
    if sys.argv[2:] == ["--inside"]:
        from cargo_cache import compiler_server
        from docker_run import image_registry
        from input_cache import needs_images
        registry = image_registry() if needs_images(row["phase"], row.get("host_only")) else nullcontext()
        try:
            with compiler_server(), registry:
                sys.exit(execute(row))
        finally:
            usage = container_usage()
            if usage:
                print("\n" + usage, file=sys.stderr)
    from matrix import NIX, NIX_CHECKS
    from resources import admit
    if row.get("benchmark"):
        load = " ".join(f"{value:.2f}" for value in os.getloadavg())
        print(f"Benchmark host load: {load} cpus={os.cpu_count() or 0}", flush=True)
    if jobs := configure_jobs(row["id"]):
        print(f"Clippy Cargo jobs: {jobs}", flush=True)
    admit(heavy=row["id"] not in ("jenkins-tests", "test-jenkins", "ci-config"))
    if row["container_image"] == NIX or row["id"] in NIX_CHECKS:
        if (row["id"] not in NIX_CHECKS or row["phase"] != "starry_apps"
                or row["container_image"] != NIX or os.getenv("CI_EVENT") == "pull_request"):
            raise SystemExit("NixOS launches are restricted to the trusted apps job")
        from docker_run import launch_nix
        sys.exit(launch_nix(NIX, row["command"]))
    os.environ.update(
        MATRIX_PHASE=row["phase"],
        MATRIX_HOST_ONLY=str(row.get("host_only", False)).lower(),
        MATRIX_TEMPLATE=row.get("template", row["id"]),
        MATRIX_VIRQ=str(row.get("virq_guest", False)).lower(),
        MATRIX_IMAGE=row["container_image"],
        MATRIX_WIFI=str(row["wifi_secrets"]).lower(),
        SINCE_REF=row["since"], STARRY_APK_REGION=row["apk_region"] or "china",
        STARRY_APK_MIRROR=row["apk_mirror"],
    )
    if "board" not in row["runs_on"]:
        os.environ.pop("OSTOOL_SERVER", None)
    script = Path(__file__).resolve()
    os.execv(sys.executable, [sys.executable, str(script.parents[1] / "runtime/docker_run.py"),
                              str(script), sys.argv[1], "--inside"])


if __name__ == "__main__":
    main()
