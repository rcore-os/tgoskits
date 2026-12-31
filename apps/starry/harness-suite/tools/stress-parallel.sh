#!/usr/bin/env bash
# Stress harness: outer parallelism — N concurrent agent sessions, each a
# full harness-suite run, one worker per process. `run-all.sh` owns a single
# output directory and clears it per round, so parallel rounds must not share
# it; this orchestrator drives `harness-suite run` directly with per-worker
# workdir and json-out instead. (In-session parallel tool-call storms are a
# separate knob and out of scope here.)
#
# Usage: tools/stress-parallel.sh [-n N] [--dry-run] [agent-id...]
#   -n N        concurrent sessions per agent id (default 2)
#   --dry-run   print the worker command lines without launching anything
#
# Evidence, not a gate: every worker's json lands under
# target/harness-suite/stress-parallel-<ts>/ together with report.json
# (per-worker exit code and wall time) and a one-line summary on stdout.
set -euo pipefail

script_dir=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
root=$(cd -- "$script_dir/.." && pwd)

rounds=2
dry_run=0
while [ "$#" -gt 0 ]; do
    case "$1" in
        -n)
            rounds=${2:?stress-parallel: -n needs a value}
            shift 2
            ;;
        --dry-run)
            dry_run=1
            shift
            ;;
        -*)
            echo "stress-parallel: unknown option '$1'" >&2
            exit 2
            ;;
        *)
            break
            ;;
    esac
done

case "$rounds" in
    '' | *[!0-9]* | 0)
        echo "stress-parallel: -n must be a positive integer" >&2
        exit 2
        ;;
esac

if [ "$#" -eq 0 ]; then
    set -- fake
fi

registry="$root/agents.json"
manifest="$root/runner/Cargo.toml"
out_root="$root/target/harness-suite/stress-parallel-$(date +%Y%m%d-%H%M%S)"

worker_line() {
    # worker <i>: harness-suite run --agent <a> --registry <r> --workdir <w> --json-out <j>
    printf 'worker %s: harness-suite run --agent %s --registry %s --workdir %s --json-out %s\n' \
        "$1" "$2" "$registry" "$3" "$4"
}

if [ "$dry_run" -eq 1 ]; then
    i=0
    for agent in "$@"; do
        for _ in $(seq 1 "$rounds"); do
            i=$((i + 1))
            worker_line "$i" "$agent" \
                "$out_root/work-$i" "$out_root/stress-$i.json"
        done
    done
    exit 0
fi

mkdir -p "$out_root"
cargo build --quiet --bins --manifest-path "$manifest"

pids=()
labels=()
i=0
for agent in "$@"; do
    for _ in $(seq 1 "$rounds"); do
        i=$((i + 1))
        work="$out_root/work-$i"
        json="$out_root/stress-$i.json"
        mkdir -p "$work"
        labels+=("$agent")
        (
            start=$(date +%s)
            status=0
            cargo run --quiet --manifest-path "$manifest" --bin harness-suite -- \
                run --agent "$agent" --registry "$registry" \
                --workdir "$work" --json-out "$json" \
                >"$out_root/worker-$i.log" 2>&1 || status=$?
            end=$(date +%s)
            printf '%s %s\n' "$status" "$((end - start))" >"$out_root/worker-$i.stat"
        ) &
        pids+=($!)
    done
done

for pid in "${pids[@]}"; do
    wait "$pid" || true
done

python3 - "$out_root" "${labels[@]}" <<'PY'
import json
import pathlib
import sys

out = pathlib.Path(sys.argv[1])
labels = sys.argv[2:]
rows = []
passed = 0
failed = 0
for i, label in enumerate(labels, 1):
    stat = (out / f"worker-{i}.stat").read_text().split()
    code, wall = int(stat[0]), int(stat[1])
    rows.append(
        {
            "worker": i,
            "agent": label,
            "exit_code": code,
            "wall_s": wall,
            "json": f"stress-{i}.json",
            "log": f"worker-{i}.log",
        }
    )
    if code == 0:
        passed += 1
    else:
        failed += 1
report = {"workers": rows, "passed": passed, "failed": failed}
(out / "report.json").write_text(json.dumps(report, indent=2) + "\n")
print(
    f"stress-parallel: workers={len(rows)} passed={passed} failed={failed} "
    f"report={out / 'report.json'}"
)
PY
