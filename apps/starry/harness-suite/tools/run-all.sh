#!/usr/bin/env bash
# Host orchestrator: run the harness suite for each agent and merge the
# per-agent JSON documents into one matrix.
#
# Usage: tools/run-all.sh [agent-id...]   (default: fake)
#
# Exit status is 0 only when every per-agent run passed and the merge
# succeeded.
set -euo pipefail

script_dir=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
root=$(cd -- "$script_dir/.." && pwd)
out_dir="$root/target/harness-suite"

if [ "$#" -eq 0 ]; then
    set -- fake
fi

mkdir -p "$out_dir"
# Drop stale documents first: the previous matrix (host-matrix.json) matches
# the host-*.json glob and must never be merged back into itself.
rm -f "$out_dir"/host-*.json

# `cargo run --bin harness-suite` only builds the main binary; adapter
# sidecars such as fake-agent live next to it, so build every bin up front.
# From a clean target this is what makes the run self-contained.
cargo build --quiet --bins --manifest-path "$root/runner/Cargo.toml"

failures=0
for agent in "$@"; do
    case "$agent" in
        */*)
            echo "run-all: invalid agent id '$agent' (must not contain /)" >&2
            failures=$((failures + 1))
            continue
            ;;
    esac
    json_file="$out_dir/host-$agent.json"
    # Keep dimension workspaces (and the mock's event.log evidence) inside the
    # output directory instead of a throwaway temp root.
    work_dir="$out_dir/work-$agent"
    if cargo run --quiet \
        --manifest-path "$root/runner/Cargo.toml" \
        --bin harness-suite -- \
        run --agent "$agent" \
        --registry "$root/agents.json" \
        --workdir "$work_dir" \
        --json-out "$json_file"; then
        if [ -f "$json_file" ]; then
            echo "run-all: $agent ok"
        else
            echo "run-all: $agent exited 0 but wrote no $json_file" >&2
            failures=$((failures + 1))
        fi
    else
        status=$?
        echo "run-all: $agent failed (runner exit $status)" >&2
        failures=$((failures + 1))
    fi
done

merge_status=0
python3 "$root/tools/merge.py" --out "$out_dir/host-matrix.json" \
    "$out_dir"/host-*.json || merge_status=$?

if [ "$failures" -ne 0 ] || [ "$merge_status" -ne 0 ]; then
    echo "run-all: FAILED (agent run failures: $failures, merge exit: $merge_status)" >&2
    exit 1
fi

echo "run-all: all agents passed; matrix at $out_dir/host-matrix.json"
