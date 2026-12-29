#!/usr/bin/env bash
# SPDX-License-Identifier: Apache-2.0
# Run or compare the Orange Pi 5 Plus KVM/AxVisor industrial tiered benchmark.

set -u -o pipefail
umask 077

SCRIPT_DIR=$(CDPATH= cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd -P)
REPO_ROOT=$(CDPATH= cd -- "$SCRIPT_DIR/../../../../.." && pwd -P)
BENCH_DIR=$SCRIPT_DIR

BUILD_CONFIG=tests/benchmarks/axvisor/board-orangepi-5-plus/industrial-tiered/build-aarch64-unknown-none-softfloat.toml
BOARD_CONFIG=tests/benchmarks/axvisor/board-orangepi-5-plus/industrial-tiered/board-orangepi-5-plus.toml
HOST_PREPARE=$BENCH_DIR/host/prepare.sh
AXVISOR_ELF=$REPO_ROOT/target/aarch64-unknown-linux-musl/release/axvisor

ASSET_MANIFEST=SHA256SUMS
ASSET_FILES=6
BOARD_TYPE=OrangePi-5-Plus
BOARD_ID=OrangePi-5-Plus-1
WAIT_TIMEOUT=3m

ALLOW_MISSING=0
MODE=run
COMPARE_KVM=
COMPARE_AX=
WORK_DIR=

usage() {
  cat <<'EOF'
Usage:
  bash run.sh [--allow-missing-dependencies]
  bash run.sh --compare KVM_LOG AXVISOR_LOG

Environment for a live run:
  HOST_IMAGE                    native Orange Pi 5 Plus Linux Image for the KVM host
  BUSYBOX                       static BusyBox binary for the KVM host initramfs
  INDUSTRIAL_TIERED_BOARD_DIR   prebuilt six-file asset directory with SHA256SUMS
                                (default: target/industrial-tiered-board)
  INDUSTRIAL_TIERED_RAW_DIR     optional log output directory
                                (default: target/benchmarks/industrial-tiered/<UTC>)
EOF
}

cleanup() {
  local rc=$?
  trap - EXIT INT TERM HUP
  if [[ -n ${WORK_DIR:-} && -d $WORK_DIR ]]; then
    case "$WORK_DIR" in
      */industrial-tiered.*) rm -rf -- "$WORK_DIR" ;;
    esac
  fi
  exit "$rc"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
trap 'exit 129' HUP

fail_now() {
  local backend=$1
  local reason=$2
  shift 2
  printf 'INDUSTRIAL_TIERED_FAIL backend=%s reason=%s\n' "$backend" "$reason"
  local detail
  for detail in "$@"; do
    printf 'industrial-tiered: %s\n' "$detail" >&2
  done
  exit 1
}

skip_or_fail() {
  local reason=$1
  local backend=$2
  local detail=${3:-missing dependency}
  if [[ $ALLOW_MISSING -eq 1 ]]; then
    printf 'INDUSTRIAL_TIERED_SKIP backend=%s reason=%s\n' "$backend" "$reason"
    printf 'industrial-tiered: skipped missing dependency: %s\n' "$detail" >&2
    exit 0
  fi
  fail_now "$backend" "$reason" "$detail"
}

redact_secrets() {
  sed -E \
    -e 's#(https?://)[^/@[:space:]]+:[^/@[:space:]]+@#\1[REDACTED]@#g' \
    -e 's#([Aa]uthorization:[[:space:]]*[Bb]earer[[:space:]]+)[^[:space:]]+#\1[REDACTED]#g' \
    -e 's#([Bb]earer[[:space:]]+)[A-Za-z0-9._~+/-]{16,}=*#\1[REDACTED]#g' \
    -e 's#(([Tt][Oo][Kk][Ee][Nn]|[Pp][Aa][Ss][Ss][Ww][Oo][Rr][Dd]|[Ss][Ee][Cc][Rr][Ee][Tt])[[:space:]]*[:=][[:space:]]*)[^[:space:]]+#\1[REDACTED]#g' \
    -e 's#([?&]([Tt][Oo][Kk][Ee][Nn]|[Pp][Aa][Ss][Ss][Ww][Oo][Rr][Dd]|[Ss][Ee][Cc][Rr][Ee][Tt])=)[^&[:space:]]+#\1[REDACTED]#g'
}

capture_file() {
  local log=$1
  local prelude=$2
  shift 2
  {
    [[ -z $prelude ]] || printf '%s\n' "$prelude"
    "$@"
  } 2>&1 | redact_secrets > "$log"
  local -a statuses=("${PIPESTATUS[@]}")
  if (( statuses[0] != 0 )); then
    return "${statuses[0]}"
  fi
  (( statuses[1] == 0 )) || return 1
}

run_tee() {
  local log=$1
  local prelude=$2
  shift 2
  {
    [[ -z $prelude ]] || printf '%s\n' "$prelude"
    "$@"
  } 2>&1 | redact_secrets | tee "$log"
  local -a statuses=("${PIPESTATUS[@]}")
  if (( statuses[0] != 0 )); then
    return "${statuses[0]}"
  fi
  (( statuses[1] == 0 && statuses[2] == 0 )) || return 1
}

verify_asset_manifest() {
  local asset_dir=$1
  local manifest=$asset_dir/$ASSET_MANIFEST
  local count=0 line="" relative=""
  local n_linux_image=0 n_linux_initramfs=0 n_run_kvm=0
  local n_zephyr_bin=0 n_zephyr_dtb=0 n_zephyr_kvm=0

  while IFS= read -r line || [[ -n $line ]]; do
    if [[ ! $line =~ ^([0-9a-fA-F]{64})[[:space:]](\*| )([^/].*)$ ]]; then
      return 2
    fi
    relative=${BASH_REMATCH[3]}
    case "/$relative/" in
      */../*|*/./*) return 2 ;;
    esac
    count=$((count + 1))
    case "$relative" in
      linux/Image) n_linux_image=$((n_linux_image + 1)) ;;
      linux/initramfs.cpio.gz) n_linux_initramfs=$((n_linux_initramfs + 1)) ;;
      run-kvm.sh) n_run_kvm=$((n_run_kvm + 1)) ;;
      zephyr/axvisor/zephyr.bin) n_zephyr_bin=$((n_zephyr_bin + 1)) ;;
      zephyr/axvisor/zephyr.dtb) n_zephyr_dtb=$((n_zephyr_dtb + 1)) ;;
      zephyr/kvm/zephyr.elf) n_zephyr_kvm=$((n_zephyr_kvm + 1)) ;;
      *) return 2 ;;
    esac
  done < "$manifest"

  if (( count != ASSET_FILES ||
        n_linux_image != 1 || n_linux_initramfs != 1 || n_run_kvm != 1 ||
        n_zephyr_bin != 1 || n_zephyr_dtb != 1 || n_zephyr_kvm != 1 )); then
    return 2
  fi
  (cd -- "$asset_dir" && sha256sum -c "$ASSET_MANIFEST" >/dev/null 2>&1) ||
    return 3

  local sum_line digest
  sum_line=$(sha256sum -- "$manifest") || return 3
  digest=${sum_line%% *}
  [[ $digest =~ ^[0-9a-fA-F]{64}$ ]] || return 3
  printf '%s\n' "$digest"
}

compare_logs() {
  python3 - "$1" "$2" <<'PY'
import math
import re
import sys
from collections import defaultdict
from pathlib import Path

BOARD_ID = "OrangePi-5-Plus-1"
BOARD_TYPE = "OrangePi-5-Plus"
REPEATS = 3
FILES = 6
MANIFEST = "SHA256SUMS"
THRESHOLD = 10.0
MIN_STABLE_DURATION_NS = 999_999_000
CLOSED_PHASE = "closed"
CLOSED_METRIC = "closed_transactions_per_s"
CLOSED_MULT = 100
RT_PERIOD_US = 1000
RT_REQUIRED = 1000
BG_REQUIRED = 100
BG_SAMPLES = 32768
PLAN_VALUES = {
    "protocol": "industrial-tiered",
    "period_ms": "10",
    "periods": "100",
    "repeats": "3",
    "max_batch": "32768",
    "search": "double-then-bisect",
    "settle_ms": "150",
    "rt_period_us": str(RT_PERIOD_US),
    "rt_required": str(RT_REQUIRED),
    "bg_required": str(BG_REQUIRED),
    "bg_samples": str(BG_SAMPLES),
}
REPEAT_FIELDS = {"backend", "repeat", "valid", CLOSED_METRIC}
SUMMARY_FIELDS = {"backend", "repeats", "valid", CLOSED_METRIC, "board"}
RUNTIME_FIELDS = {"backend", "version", "commit", "engine"}
RUNTIME_VERSION = "v4.4.1"
RUNTIME_COMMIT = "fe0ccceb95406c3ad35ad9aa6490966b8cd09be7"
RUNTIME_ENGINE = "plc_main"
SHA_RE = re.compile(r"^[0-9a-fA-F]{64}$")
INT_RE = re.compile(r"^-?[0-9]+$")
ANSI_RE = re.compile(r"\x1b\[[0-?]*[ -/]*[@-~]")
FIELD_RE = re.compile(
    r"""(?P<k>[A-Za-z_][A-Za-z0-9_]*)=(?P<v>"[^"]*"|'[^']*'|\[[^\]]*\]|\S+)"""
)
BOARD_RE = re.compile(
    r"(?<![A-Za-z0-9_])(?:META[ \t]+)?board_id[ \t]*[:=][ \t]*([A-Za-z0-9._-]+)"
)
TYPE_RE = re.compile(
    r"(?<![A-Za-z0-9_])board_type[ \t]*[:=][ \t]*([A-Za-z0-9._-]+)"
)
HOST_END_RE = re.compile(r"\bTIERED_HOST_END[ \t]+rc=(-?[0-9]+)\b")
PRINTK_POWER_DOWN_RE = re.compile(
    r"\[[ \t]+\d+\.\d{6}\] reboot: Power down$"
)
LOOP_RECORD_RE = re.compile(
    r"^INDUSTRIAL_TIERED_(PLAN|MANIFEST|RUNTIME|TRIAL|REPEAT|SUMMARY|DONE|FAIL|SKIP)\b"
)
PREFIXES = ("[VM 1] ", "[VM 2] ", "[test_output] ")
MARKERS = (
    ("INDUSTRIAL_TIERED_FAIL", "fails"),
    ("INDUSTRIAL_TIERED_SKIP", "skips"),
    ("INDUSTRIAL_TIERED_PLAN", "plans"),
    ("INDUSTRIAL_TIERED_MANIFEST", "manifests"),
    ("INDUSTRIAL_TIERED_RUNTIME", "runtimes"),
    ("INDUSTRIAL_TIERED_TRIAL", "trials"),
    ("INDUSTRIAL_TIERED_REPEAT", "repeats"),
    ("INDUSTRIAL_TIERED_SUMMARY", "summaries"),
    ("INDUSTRIAL_TIERED_DONE", "dones"),
)
FATAL = (
    re.compile(r"(?i)\bkernel panic\b"),
    re.compile(r"Failed to initialize guest VM"),
    re.compile(r"Failed to start VM"),
    re.compile(r"VFS: Cannot open root device"),
    re.compile(r"✗ VM\[\d+\] failed to start"),
    re.compile(r"✗ Failed to attach VM\[\d+\] console"),
    re.compile(r"^TIERED_HOST_FAIL\b"),
)
class ContractError(Exception):
    def __init__(self, reason, detail="", *, hard=False):
        super().__init__(detail or reason)
        self.reason = reason
        self.detail = detail
        self.hard = hard


def fail(reason, detail="", *, hard=False):
    raise ContractError(reason, detail, hard=hard)


def intv(value):
    if value is None or INT_RE.fullmatch(value) is None:
        return None
    return int(value)


def floatv(value):
    if value is None:
        return None
    try:
        number = float(value)
    except ValueError:
        return None
    return number if math.isfinite(number) else None


def need_int(fields, key, reason, *, minimum=None):
    value = intv(fields.get(key))
    if value is None or (minimum is not None and value < minimum):
        fail(reason, f"invalid {key}={fields.get(key)}")
    return value


def strip_line(raw):
    line = ANSI_RE.sub("", raw).strip()
    changed = True
    while changed:
        changed = False
        for prefix in PREFIXES:
            if line.startswith(prefix):
                line = line[len(prefix):].strip()
                changed = True
    return line


def split_eol(raw):
    body = raw.rstrip("\r\n")
    return body, raw[len(body):]


def record_kind(normalized):
    match = LOOP_RECORD_RE.match(normalized)
    if match is None or match.group(1) in ("FAIL", "SKIP"):
        return None
    return match.group(1)


def record_complete(kind, normalized):
    if kind == "TRIAL":
        return (
            re.search(r"\sbg_checksum=0x[0-9a-fA-F]{8}\s*$", normalized)
            is not None
        )
    if kind == "PLAN":
        return (
            re.search(r"\sbg_samples=32768\s*$", normalized) is not None
            or re.fullmatch(
                r"INDUSTRIAL_TIERED_PLAN\s+backend=(?:kvm|axvisor)\s*",
                normalized,
            )
            is not None
        )
    if kind == "MANIFEST":
        return (
            re.search(r"\ssha256=[0-9a-fA-F]{64}\s*$", normalized) is not None
        )
    if kind == "RUNTIME":
        return (
            re.search(r"\sengine=plc_main\s*$", normalized) is not None
        )
    if kind in ("REPEAT", "SUMMARY"):
        return (
            re.search(r"\sclosed_transactions_per_s=\d+\s*$", normalized)
            is not None
        )
    if kind == "DONE":
        return re.search(r"\sstatus=ok\s*$", normalized) is not None
    return False


def starts_record(raw):
    body, _ = split_eol(raw)
    return LOOP_RECORD_RE.match(strip_line(body)) is not None


def has_fragment(raw):
    body, _ = split_eol(raw)
    return bool(strip_line(body))


def logical_lines(stream):
    iterator = iter(stream)
    pending = None
    while True:
        if pending is not None:
            raw = pending
            pending = None
        else:
            raw = next(iterator, None)
            if raw is None:
                break
        body, _ = split_eol(raw)
        normalized = strip_line(body)
        kind = record_kind(normalized)
        if kind is None:
            yield raw
            continue
        printk = PRINTK_POWER_DOWN_RE.search(body)
        if printk is None:
            yield raw
            continue
        prefix = body[: printk.start()]
        if record_complete(kind, strip_line(prefix)):
            yield prefix
            continue
        next_raw = next(iterator, None)
        if next_raw is None:
            yield prefix
            continue
        if not has_fragment(next_raw) or starts_record(next_raw):
            pending = next_raw
            yield prefix
            continue
        yield prefix + next_raw


def marker_fields(line, marker):
    start = 0
    while True:
        position = line.find(marker, start)
        if position < 0:
            return None
        end = position + len(marker)
        if (position == 0 or line[position - 1].isspace()) and (
            end == len(line) or line[end].isspace()
        ):
            fields = {}
            for match in FIELD_RE.finditer(line[end:]):
                value = match.group("v").strip()
                if len(value) >= 2 and value[0] in "\"'" and value[-1] == value[0]:
                    value = value[1:-1]
                fields[match.group("k")] = value
            return fields
        start = end


def load_log(path, backend):
    data = {key: [] for _, key in MARKERS}
    data.update(
        backend=backend,
        board_ids=set(),
        board_types=set(),
        host_rcs=[],
        fatal=[],
        wrong_backend=[],
    )
    with Path(path).open(
        "r", encoding="utf-8", errors="replace", newline="\n"
    ) as stream:
        for raw in logical_lines(stream):
            line = strip_line(raw)
            if not line:
                continue
            data["board_ids"].update(m.group(1) for m in BOARD_RE.finditer(line))
            data["board_types"].update(m.group(1) for m in TYPE_RE.finditer(line))
            data["host_rcs"].extend(int(m.group(1)) for m in HOST_END_RE.finditer(line))
            for pattern in FATAL:
                if pattern.search(line):
                    data["fatal"].append(pattern.pattern)
                    break
            for marker, key in MARKERS:
                fields = marker_fields(line, marker)
                if fields is None:
                    continue
                data[key].append(fields)
                found_backend = fields.get("backend")
                if found_backend is not None and found_backend != backend:
                    data["wrong_backend"].append((marker, found_backend))
                if "board_id" in fields:
                    data["board_ids"].add(fields["board_id"])
                if "board_type" in fields:
                    data["board_types"].add(fields["board_type"])
                break
    return data


def check_trial(fields, batch):
    required = (
        "stage", "step", "period_ms", "periods", "expected", "completed",
        "effective", "overruns", "incorrect", "dropped", "protocol",
        "late_ns", "duration_ns", "consistent", "stable",
        "rt_completed", "rt_missed", "bg_completed",
    )
    values = {}
    for key in required:
        value = intv(fields.get(key))
        if value is None:
            fail("trial-invalid", f"missing or invalid {key}")
        values[key] = value
    if values["period_ms"] != 10 or values["periods"] != 100:
        fail("trial-mismatch", "period_ms/periods differ from 10/100")
    if values["expected"] != batch * 100:
        fail("trial-inconsistent", f"expected={values['expected']} batch={batch}")
    if values["stage"] not in (0, 1) or values["step"] < 0:
        fail("trial-invalid", f"stage={values['stage']} step={values['step']}")
    if any(
        values[key] < 0
        for key in (
            "expected", "completed", "effective", "overruns", "incorrect",
            "dropped", "protocol", "late_ns", "duration_ns", "rt_completed",
            "rt_missed", "bg_completed",
        )
    ):
        fail("trial-invalid", "negative trial counter")
    if values["rt_completed"] > RT_REQUIRED:
        fail(
            "trial-invalid",
            f"rt_completed={values['rt_completed']} exceeds {RT_REQUIRED}",
        )
    if values["bg_completed"] > BG_REQUIRED:
        fail(
            "trial-invalid",
            f"bg_completed={values['bg_completed']} exceeds {BG_REQUIRED}",
        )
    if (
        values["completed"] > values["expected"]
        or values["effective"] > values["completed"]
    ):
        fail("trial-inconsistent", "completion counters exceed bounds")
    if values["consistent"] not in (0, 1) or values["stable"] not in (0, 1):
        fail("trial-invalid", "consistent/stable must be 0 or 1")
    if values["consistent"] == 1 and (
        values["incorrect"] != 0
        or values["dropped"] != 0
        or values["protocol"] != 0
    ):
        fail("trial-inconsistent", "consistent=1 with failure counters")
    checksum = fields.get("checksum", "")
    if re.fullmatch(r"0x[0-9a-fA-F]{8}", checksum) is None:
        fail("trial-invalid", f"checksum={checksum}")
    bg_checksum = fields.get("bg_checksum", "")
    if re.fullmatch(r"0x[0-9a-fA-F]{8}", bg_checksum) is None:
        fail("trial-invalid", f"bg_checksum={bg_checksum}")
    values["checksum"] = checksum.lower()
    values["bg_checksum"] = bg_checksum.lower()
    derived_stable = (
        values["consistent"] == 1
        and values["completed"] == values["expected"]
        and values["effective"] == values["expected"]
        and values["overruns"] == 0
        and values["rt_completed"] == RT_REQUIRED
        and values["rt_missed"] == 0
        and values["bg_completed"] == BG_REQUIRED
        and int(values["bg_checksum"], 16) != 0
    )
    if int(derived_stable) != values["stable"]:
        fail(
            "trial-inconsistent",
            "stable does not match completion and real-time evidence",
        )
    if values["overruns"] == 0 and values["late_ns"] != 0:
        fail("trial-inconsistent", "late_ns without overrun")
    if values["stable"] == 1 and values["duration_ns"] < MIN_STABLE_DURATION_NS:
        fail(
            "trial-inconsistent",
            f"stable duration_ns={values['duration_ns']} < {MIN_STABLE_DURATION_NS}",
        )
    return values


def check_repeat(fields, repeat, repeat_rate):
    unexpected = set(fields) - REPEAT_FIELDS
    if unexpected:
        fail(
            "repeat-invalid",
            f"repeat={repeat} unexpected fields={sorted(unexpected)}",
        )
    if fields.get("valid") != "1":
        fail("repeat-invalid", f"repeat={repeat} valid={fields.get('valid')}")
    actual = floatv(fields.get(CLOSED_METRIC))
    if actual is None or abs(actual - repeat_rate) > 0.05:
        fail(
            "metric-mismatch",
            f"repeat={repeat} {CLOSED_METRIC}={fields.get(CLOSED_METRIC)} "
            f"expected={repeat_rate}",
        )


def validate(log):
    backend = log["backend"]
    if log["fails"]:
        fail("failure-marker", str(log["fails"][0]), hard=True)
    if log["skips"]:
        fail("skip-marker", str(log["skips"][0]))
    if log["fatal"]:
        fail("failure-line", log["fatal"][0], hard=True)
    if any(rc != 0 for rc in log["host_rcs"]):
        fail("host-end-failed", f"rc={log['host_rcs']}", hard=True)
    if log["wrong_backend"]:
        fail("backend-mismatch", str(log["wrong_backend"][0]))

    if len(log["runtimes"]) != 1:
        reason = "runtime-missing" if not log["runtimes"] else "runtime-invalid"
        fail(reason, f"found {len(log['runtimes'])} runtime markers")
    runtime = log["runtimes"][0]
    if set(runtime) != RUNTIME_FIELDS:
        fail("runtime-invalid", f"fields={sorted(runtime)}")
    expected_runtime = {
        "backend": backend,
        "version": RUNTIME_VERSION,
        "commit": RUNTIME_COMMIT,
        "engine": RUNTIME_ENGINE,
    }
    if runtime != expected_runtime:
        fail(
            "runtime-mismatch",
            f"runtime={runtime} expected={expected_runtime}",
        )

    if not log["dones"]:
        fail("done-missing", "no DONE marker", hard=True)
    for done in log["dones"]:
        if done.get("backend") != backend:
            fail("backend-mismatch", f"done backend={done.get('backend')}")
        if done.get("status") != "ok":
            fail("done-failed", f"status={done.get('status')}", hard=True)

    if not log["board_ids"]:
        fail("board-id-missing")
    if log["board_ids"] != {BOARD_ID}:
        fail("board-id-mismatch", f"board_id={sorted(log['board_ids'])}")
    if log["board_types"] and log["board_types"] != {BOARD_TYPE}:
        fail("board-type-mismatch", f"board_type={sorted(log['board_types'])}")

    if not log["manifests"]:
        fail("manifest-missing")
    manifests = set()
    for fields in log["manifests"]:
        name = fields.get("manifest", MANIFEST)
        files = intv(fields.get("files"))
        digest = fields.get("sha256", "")
        if name != MANIFEST or files != FILES or SHA_RE.fullmatch(digest) is None:
            fail("manifest-mismatch", f"invalid manifest marker {fields}")
        manifests.add((name, files, digest.lower()))
    if len(manifests) != 1:
        fail("manifest-mismatch", "conflicting manifest markers")
    manifest = next(iter(manifests))

    if not log["plans"]:
        fail("plan-missing")
    for fields in log["plans"]:
        if fields.get("backend") not in (None, backend):
            fail("backend-mismatch", f"plan backend={fields.get('backend')}")
    detailed_plans = [fields for fields in log["plans"] if len(fields) > 1]
    if not detailed_plans:
        fail("plan-missing", "detailed plan marker missing")
    plan = detailed_plans[-1]
    plan_base = {k: v for k, v in plan.items() if k != "backend"}
    for fields in detailed_plans[:-1]:
        if {k: v for k, v in fields.items() if k != "backend"} != plan_base:
            fail("plan-mismatch", "conflicting plan markers")
    for key, wanted in PLAN_VALUES.items():
        if plan.get(key) != wanted:
            fail("plan-mismatch", f"{key}={plan.get(key)}")

    if not log["trials"]:
        fail("repeats-missing", "no trial markers")
    groups = defaultdict(list)
    stable_checksums = {}
    seen = set()
    for trial in log["trials"]:
        if trial.get("backend") != backend:
            fail("backend-mismatch", f"trial backend={trial.get('backend')}")
        repeat = need_int(trial, "repeat", "trial-invalid", minimum=0)
        if repeat >= REPEATS:
            fail("trial-invalid", f"repeat={repeat}")
        phase = trial.get("phase")
        if phase != CLOSED_PHASE:
            fail("trial-invalid", f"phase={phase}")
        batch = need_int(trial, "batch", "trial-invalid", minimum=1)
        if batch > 32768:
            fail("trial-invalid", f"batch={batch}")
        values = check_trial(trial, batch)
        key = (repeat, phase, batch)
        if key in seen:
            fail("trial-invalid", f"duplicate trial {key}")
        seen.add(key)
        groups[(repeat, phase)].append(
            (values["step"], values["stage"], batch, values["stable"])
        )
        if values["stable"] == 1:
            stable_checksums[key] = {
                "business": values["checksum"],
                "background": values["bg_checksum"],
            }
    if {repeat for repeat, _ in groups} != set(range(REPEATS)):
        fail("repeats-missing", "trial repeats are incomplete")

    powers = [1 << shift for shift in range(16)]
    rates = []
    max_batches = {}
    for repeat in range(REPEATS):
        items = groups.get((repeat, CLOSED_PHASE), [])
        if not items:
            fail("search-incomplete", f"repeat={repeat} phase={CLOSED_PHASE}")
        if [item[0] for item in items] != list(range(len(items))):
            fail(
                "trial-invalid",
                f"repeat={repeat} phase={CLOSED_PHASE} step sequence",
            )
        stages = [item[1] for item in items]
        if stages[0] != 0 or stages != sorted(stages):
            fail(
                "search-incomplete",
                f"repeat={repeat} phase={CLOSED_PHASE} stage order",
            )
        stage0 = [(item[2], item[3]) for item in items if item[1] == 0]
        if (
            len(stage0) < 2
            or [batch for batch, _ in stage0] != powers[: len(stage0)]
        ):
            fail(
                "search-incomplete",
                f"repeat={repeat} phase={CLOSED_PHASE} doubling",
            )
        if (
            any(stable != 1 for _, stable in stage0[:-1])
            or stage0[-1][1] != 0
        ):
            fail(
                "trial-inconsistent",
                f"repeat={repeat} phase={CLOSED_PHASE} doubling result",
            )
        low0, high0 = stage0[-2][0], stage0[-1][0]
        for _, stage, batch, _ in items:
            if stage == 1 and not (low0 < batch < high0):
                fail(
                    "trial-invalid",
                    f"repeat={repeat} phase={CLOSED_PHASE} "
                    f"bisect batch={batch}",
                )
        stable_batches = [
            batch for _, _, batch, stable in items if stable == 1
        ]
        failed_batches = [
            batch for _, _, batch, stable in items if stable == 0
        ]
        if not stable_batches or not failed_batches:
            fail("search-incomplete", f"repeat={repeat} phase={CLOSED_PHASE}")
        low, high = max(stable_batches), min(failed_batches)
        if high != low + 1:
            fail(
                "search-incomplete",
                f"repeat={repeat} phase={CLOSED_PHASE} low={low} high={high}",
            )
        max_batches[(repeat, CLOSED_PHASE)] = low
        rates.append(low * CLOSED_MULT)

    repeat_markers = defaultdict(list)
    for fields in log["repeats"]:
        repeat = need_int(fields, "repeat", "repeat-invalid", minimum=0)
        if repeat >= REPEATS:
            fail("repeat-invalid", f"repeat={repeat}")
        repeat_markers[repeat].append(fields)
    if set(repeat_markers) != set(range(REPEATS)):
        fail("repeats-missing", f"repeat markers={sorted(repeat_markers)}")
    for repeat in range(REPEATS):
        repeat_rate = max_batches[(repeat, CLOSED_PHASE)] * CLOSED_MULT
        for fields in repeat_markers[repeat]:
            check_repeat(fields, repeat, repeat_rate)

    if len(log["summaries"]) != 1:
        fail("summary-missing", f"found {len(log['summaries'])}")
    summary = log["summaries"][0]
    if summary.get("backend") != backend:
        fail("backend-mismatch", f"summary backend={summary.get('backend')}")
    unexpected = set(summary) - SUMMARY_FIELDS
    if unexpected:
        fail("summary-invalid", f"unexpected fields={sorted(unexpected)}")
    if summary.get("valid") != "1" or intv(summary.get("repeats")) != REPEATS:
        fail("summary-invalid", f"valid={summary.get('valid')} repeats={summary.get('repeats')}")
    if "board" in summary and summary["board"] != BOARD_TYPE:
        fail("board-type-mismatch", f"summary board={summary['board']}")

    value = floatv(summary.get(CLOSED_METRIC))
    if value is None or value <= 0:
        fail("metric-nonpositive", f"{CLOSED_METRIC}={summary.get(CLOSED_METRIC)}")
    expected = min(rates)
    if abs(value - expected) > 0.05:
        fail("metric-mismatch", f"{CLOSED_METRIC}={value} expected={expected}")
    return {
        "backend": backend, "plan": plan, "manifest": manifest,
        "metric": value, "rates": rates,
        "stable_checksums": stable_checksums,
        "runtime": runtime,
    }


def compare(kvm, axvisor):
    kplan = {k: v for k, v in kvm["plan"].items() if k != "backend"}
    aplan = {k: v for k, v in axvisor["plan"].items() if k != "backend"}
    for key in sorted(set(kplan) & set(aplan)):
        if kplan[key] != aplan[key]:
            fail("plan-mismatch", f"{key}: kvm={kplan[key]} axvisor={aplan[key]}")
    for key in PLAN_VALUES:
        if (key in kplan or key in aplan) and kplan.get(key) != aplan.get(key):
            fail("plan-mismatch", f"plan field {key} differs")
    if kvm["manifest"] != axvisor["manifest"]:
        fail("manifest-mismatch", "KVM and AxVisor manifests differ")

    kvm_runtime = {
        key: value for key, value in kvm["runtime"].items() if key != "backend"
    }
    axvisor_runtime = {
        key: value for key, value in axvisor["runtime"].items() if key != "backend"
    }
    if kvm_runtime != axvisor_runtime:
        fail(
            "runtime-mismatch",
            f"kvm={kvm_runtime} axvisor={axvisor_runtime}",
        )

    kvm_checksums = kvm["stable_checksums"]
    axvisor_checksums = axvisor["stable_checksums"]
    for key in sorted(set(kvm_checksums) & set(axvisor_checksums)):
        repeat, phase, batch = key
        kvm_checks = kvm_checksums[key]
        axvisor_checks = axvisor_checksums[key]
        if kvm_checks["business"] != axvisor_checks["business"]:
            fail(
                "checksum-mismatch",
                f"repeat={repeat} phase={phase} batch={batch} "
                f"kvm={kvm_checks['business']} "
                f"axvisor={axvisor_checks['business']}",
            )
        if kvm_checks["background"] != axvisor_checks["background"]:
            fail(
                "background-checksum-mismatch",
                f"repeat={repeat} phase={phase} batch={batch} "
                f"kvm={kvm_checks['background']} "
                f"axvisor={axvisor_checks['background']}",
            )

    baseline = kvm["metric"]
    if baseline <= 0:
        fail("metric-nonpositive", f"kvm {CLOSED_METRIC}={baseline}")
    change = (axvisor["metric"] - baseline) / baseline * 100.0
    verdict = "pass" if change >= THRESHOLD else "below-threshold"

    print(
        "INDUSTRIAL_TIERED_RESULT comparable=1 "
        f"board={BOARD_TYPE} board_id={BOARD_ID} "
        "protocol=industrial-tiered period_ms=10 periods=100 settle_ms=150 "
        f"repeats={REPEATS} max_batch=32768 search=double-then-bisect "
        f"asset_manifest={kvm['manifest'][0]} "
        f"asset_manifest_files={kvm['manifest'][1]} "
        f"asset_manifest_sha256={kvm['manifest'][2]} "
        f"kvm_closed_transactions_per_s={kvm['metric']:.3f} "
        f"axvisor_closed_transactions_per_s={axvisor['metric']:.3f} "
        f"closed_change_percent={change:.3f} "
        f"improvement_percent={change:.3f} "
        f"threshold_percent={THRESHOLD:.3f} verdict={verdict}"
    )
    return 0


def main():
    try:
        kvm = validate(load_log(sys.argv[1], "kvm"))
        axvisor = validate(load_log(sys.argv[2], "axvisor"))
        return compare(kvm, axvisor)
    except ContractError as error:
        if error.hard:
            print(f"INDUSTRIAL_TIERED_FAIL reason={error.reason}")
        else:
            print(f"INDUSTRIAL_TIERED_RESULT comparable=0 reason={error.reason}")
        if error.detail:
            print(f"industrial-tiered compare: {error.detail}", file=sys.stderr)
        return 1 if error.hard else 2
    except OSError as error:
        print("INDUSTRIAL_TIERED_FAIL reason=read-log")
        print(f"industrial-tiered compare: {error}", file=sys.stderr)
        return 1


raise SystemExit(main())
PY
}

while (( $# > 0 )); do
  case "$1" in
    --allow-missing-dependencies)
      ALLOW_MISSING=1
      shift
      ;;
    --compare)
      if [[ $MODE != run || $# -ne 3 ]]; then
        usage >&2
        exit 2
      fi
      MODE=compare
      COMPARE_KVM=$2
      COMPARE_AX=$3
      shift 3
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    *)
      printf 'unknown argument: %s\n' "$1" >&2
      usage >&2
      exit 2
      ;;
  esac
done

if [[ $MODE == compare ]]; then
  [[ -n $COMPARE_KVM && -n $COMPARE_AX ]] || { usage >&2; exit 2; }
  [[ $COMPARE_KVM == /* ]] || COMPARE_KVM=$PWD/$COMPARE_KVM
  [[ $COMPARE_AX == /* ]] || COMPARE_AX=$PWD/$COMPARE_AX
  if ! command -v python3 >/dev/null 2>&1; then
    printf 'INDUSTRIAL_TIERED_FAIL reason=python3-missing\n'
    exit 1
  fi
  compare_logs "$COMPARE_KVM" "$COMPARE_AX"
  exit $?
fi

cd -- "$REPO_ROOT" || fail_now all repo-root-unavailable "$REPO_ROOT"
for required in "$HOST_PREPARE" "$REPO_ROOT/$BUILD_CONFIG" "$REPO_ROOT/$BOARD_CONFIG"; do
  [[ -f $required && -r $required ]] ||
    fail_now all missing-repository-file "$required"
done

command -v sha256sum >/dev/null 2>&1 ||
  skip_or_fail tool-missing all "required command not found: sha256sum"

asset_input=${INDUSTRIAL_TIERED_BOARD_DIR:-target/industrial-tiered-board}
if [[ $asset_input == /* ]]; then
  ASSET_DIR=$asset_input
else
  ASSET_DIR=$REPO_ROOT/$asset_input
fi
[[ -d $ASSET_DIR ]] ||
  skip_or_fail assets-missing all "INDUSTRIAL_TIERED_BOARD_DIR is not a directory: $ASSET_DIR"
[[ -f $ASSET_DIR/$ASSET_MANIFEST && -r $ASSET_DIR/$ASSET_MANIFEST ]] ||
  skip_or_fail manifest-missing all "missing $ASSET_DIR/$ASSET_MANIFEST"
ASSET_DIR=$(CDPATH= cd -- "$ASSET_DIR" && pwd -P) ||
  fail_now all assets-unresolvable "$asset_input"

manifest_sha=$(verify_asset_manifest "$ASSET_DIR" 2>/dev/null)
verify_rc=$?
if (( verify_rc == 2 )); then
  fail_now all asset-manifest-invalid \
    "$ASSET_DIR/$ASSET_MANIFEST must list exactly the six industrial-tiered assets"
elif (( verify_rc == 3 )); then
  fail_now all asset-manifest-mismatch \
    "SHA256SUMS verification failed under $ASSET_DIR"
elif (( verify_rc != 0 )) || [[ ! $manifest_sha =~ ^[0-9a-fA-F]{64}$ ]]; then
  fail_now all asset-manifest-error "cannot verify $ASSET_DIR/$ASSET_MANIFEST"
fi
printf 'verified manifest=%s files=%s sha256=%s\n' \
  "$ASSET_MANIFEST" "$ASSET_FILES" "$manifest_sha"

for tool in \
  python3 ostool cargo sed tee mktemp cp date \
  aarch64-linux-gnu-objcopy aarch64-linux-gnu-ld cpio gzip; do
  command -v "$tool" >/dev/null 2>&1 ||
    skip_or_fail tool-missing all "required command not found: $tool"
done

[[ -n ${HOST_IMAGE:-} ]] ||
  skip_or_fail host-image-missing all "HOST_IMAGE is not set"
[[ $HOST_IMAGE == /* ]] || HOST_IMAGE=$REPO_ROOT/$HOST_IMAGE
[[ -s $HOST_IMAGE && -r $HOST_IMAGE ]] ||
  skip_or_fail host-image-missing all "HOST_IMAGE is unreadable: $HOST_IMAGE"

[[ -n ${BUSYBOX:-} ]] ||
  skip_or_fail busybox-missing all "BUSYBOX is not set"
[[ $BUSYBOX == /* ]] || BUSYBOX=$REPO_ROOT/$BUSYBOX
[[ -s $BUSYBOX && -r $BUSYBOX ]] ||
  skip_or_fail busybox-missing all "BUSYBOX is unreadable: $BUSYBOX"

WORK_DIR=$(mktemp -d "${TMPDIR:-/tmp}/industrial-tiered.XXXXXX") ||
  fail_now all work-dir-unavailable "cannot create temporary directory"

if [[ -n ${INDUSTRIAL_TIERED_RAW_DIR:-} ]]; then
  raw_input=$INDUSTRIAL_TIERED_RAW_DIR
elif [[ -n ${RUNNER_TEMP:-} ]]; then
  raw_input=$RUNNER_TEMP/benchmark-raw/industrial-tiered
else
  raw_input=target/benchmarks/industrial-tiered/$(date -u +%Y%m%dT%H%M%SZ)
fi
[[ $raw_input == /* ]] && RAW_DIR=$raw_input || RAW_DIR=$REPO_ROOT/$raw_input
mkdir -p -- "$RAW_DIR" || fail_now all raw-dir-unavailable "cannot create $RAW_DIR"

kvm_manifest="INDUSTRIAL_TIERED_MANIFEST backend=kvm manifest=$ASSET_MANIFEST files=$ASSET_FILES sha256=$manifest_sha"
ax_manifest="INDUSTRIAL_TIERED_MANIFEST backend=axvisor manifest=$ASSET_MANIFEST files=$ASSET_FILES sha256=$manifest_sha"

kvm_out=$WORK_DIR/kvm
mkdir -p -- "$kvm_out" ||
  fail_now kvm work-dir-unavailable "cannot create $kvm_out"
printf '==> preparing KVM host payload\n'
capture_file "$RAW_DIR/kvm.prepare.log" "" \
  sh "$HOST_PREPARE" "$HOST_IMAGE" "$BUSYBOX" "$ASSET_DIR" "$kvm_out"
rc=$?
(( rc == 0 )) ||
  fail_now kvm prepare-failed "host/prepare.sh exit=$rc; log=$RAW_DIR/kvm.prepare.log"
[[ -s $kvm_out/host.toml && -s $kvm_out/board.toml ]] ||
  fail_now kvm prepare-incomplete "host.toml or board.toml is missing"

printf '==> KVM board run on %s\n' "$BOARD_ID"
run_tee "$RAW_DIR/kvm.raw.log" "$kvm_manifest" \
  ostool board run \
    --board "$BOARD_ID" \
    -b "$BOARD_TYPE" \
    --wait-timeout "$WAIT_TIMEOUT" \
    -c "$kvm_out/host.toml" \
    --board-config "$kvm_out/board.toml"
rc=$?
(( rc == 0 )) ||
  fail_now kvm ostool-run-failed "ostool exit=$rc; raw_log=$RAW_DIR/kvm.raw.log"

printf '==> building AxVisor guest bundle\n'
capture_file "$RAW_DIR/axvisor.build.log" "$ax_manifest" \
  env INDUSTRIAL_TIERED_BOARD_DIR="$ASSET_DIR" \
  cargo xtask axvisor build -c "$BUILD_CONFIG"
rc=$?
(( rc == 0 )) ||
  fail_now axvisor build-failed "build exit=$rc; log=$RAW_DIR/axvisor.build.log"

bundle_path=$(python3 - "$RAW_DIR/axvisor.build.log" "$REPO_ROOT" <<'PY'
import json
import re
import sys
from pathlib import Path

prefix = "AXBUILD_GUEST_BUNDLE: "
paths = set()
with Path(sys.argv[1]).open("r", encoding="utf-8", errors="replace") as stream:
    for raw in stream:
        line = re.sub(r"\x1b\[[0-?]*[ -/]*[@-~]", "", raw).strip()
        position = line.find(prefix)
        if position < 0:
            continue
        try:
            payload = json.loads(line[position + len(prefix):])
        except json.JSONDecodeError:
            continue
        if not isinstance(payload, dict):
            continue
        path = payload.get("path")
        digest = payload.get("sha256")
        if not isinstance(path, str) or not path:
            continue
        if not isinstance(digest, str) or re.fullmatch(r"[0-9a-fA-F]{64}", digest) is None:
            continue
        candidate = Path(path)
        if not candidate.is_absolute():
            candidate = Path(sys.argv[2]) / candidate
        paths.add(str(candidate))
if len(paths) != 1:
    raise SystemExit(2)
print(next(iter(paths)))
PY
)
rc=$?
(( rc == 0 )) ||
  fail_now axvisor bundle-missing \
    "AXBUILD_GUEST_BUNDLE not found in $RAW_DIR/axvisor.build.log"
[[ -s $bundle_path ]] ||
  fail_now axvisor bundle-missing "guest bundle is missing: $bundle_path"
[[ -s $AXVISOR_ELF ]] ||
  fail_now axvisor axvisor-elf-missing "missing built ELF: $AXVISOR_ELF"

ax_out=$WORK_DIR/axvisor
mkdir -p -- "$ax_out" ||
  fail_now axvisor work-dir-unavailable "cannot create $ax_out"
cp -- "$AXVISOR_ELF" "$ax_out/axvisor" ||
  fail_now axvisor axvisor-copy-failed "cannot copy $AXVISOR_ELF"

python3 - "$ax_out/build.toml" "$ax_out/board.toml" \
  "$ax_out/axvisor" "$bundle_path" "$BOARD_CONFIG" <<'PY'
import json
import re
import shlex
import sys
from pathlib import Path

build_path, board_path, elf_path, bundle_path, source_board = sys.argv[1:6]
Path(build_path).write_text(
    "[system.Custom]\n"
    f"build_cmd = {json.dumps('test -s ' + shlex.quote(elf_path))}\n"
    f"elf_path = {json.dumps(elf_path)}\n"
    "to_bin = false\n",
    encoding="utf-8",
)
lines = Path(source_board).read_text(encoding="utf-8").splitlines()
filtered = []
in_table = False
for line in lines:
    if line.strip().startswith("["):
        in_table = True
    if not in_table and re.match(r"^\s*initramfs\s*=", line):
        continue
    filtered.append(line)
Path(board_path).write_text(
    f"initramfs = {json.dumps(bundle_path)}\n\n"
    + "\n".join(filtered).rstrip()
    + "\n",
    encoding="utf-8",
)
PY
rc=$?
(( rc == 0 )) ||
  fail_now axvisor config-generation-failed "cannot generate temporary configs"

printf '==> AxVisor board run on %s\n' "$BOARD_ID"
run_tee "$RAW_DIR/axvisor.raw.log" "$ax_manifest" \
  env INDUSTRIAL_TIERED_BOARD_DIR="$ASSET_DIR" \
  ostool board run \
    --board "$BOARD_ID" \
    -b "$BOARD_TYPE" \
    --wait-timeout "$WAIT_TIMEOUT" \
    -c "$ax_out/build.toml" \
    --board-config "$ax_out/board.toml"
rc=$?
(( rc == 0 )) ||
  fail_now axvisor ostool-run-failed "ostool exit=$rc; raw_log=$RAW_DIR/axvisor.raw.log"

printf 'INDUSTRIAL_TIERED_RAW path=%s\n' "$RAW_DIR"
compare_logs "$RAW_DIR/kvm.raw.log" "$RAW_DIR/axvisor.raw.log"
exit $?
