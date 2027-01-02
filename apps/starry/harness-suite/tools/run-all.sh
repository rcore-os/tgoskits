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

# This round's exclusive scratch root: two checkouts (or two parallel runs of
# the same agent) must never share or delete each other's workspaces. The trap
# removes only this round's root, never a shared path.
run_root=$(mktemp -d "${TMPDIR:-/tmp}/harness-suite-run.XXXXXX")
trap 'rm -rf "$run_root"' EXIT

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
    # Run outside the repo tree (a workdir inside it makes claude raise an
    # external-imports trust dialog that wedges the TUI), then archive the
    # dimension workspaces + mock event.log evidence back into the output
    # directory so the documented layout holds.
    work_dir="$run_root/work-$agent"
    mkdir -p "$work_dir"
    status=0
    cargo run --quiet \
        --manifest-path "$root/runner/Cargo.toml" \
        --bin harness-suite -- \
        run --agent "$agent" \
        --registry "$root/agents.json" \
        --workdir "$work_dir" \
        --json-out "$json_file" || status=$?

    # Archive this round's evidence whatever the runner did: a failed run must
    # never leave the previous round's passing evidence on display. The
    # runner's original exit status decides pass/fail below.
    rm -rf "$out_dir/work-$agent"
    cp -a "$work_dir" "$out_dir/work-$agent"
    if [ "$status" -eq 0 ] && [ -f "$json_file" ]; then
        echo "run-all: $agent ok"
    else
        if [ "$status" -ne 0 ]; then
            echo "run-all: $agent failed (runner exit $status)" >&2
        else
            echo "run-all: $agent exited 0 but wrote no $json_file" >&2
        fi
        # Mark missing evidence explicitly so an absent workspace is never
        # mistaken for a passing round.
        if ! find "$out_dir/work-$agent" -name 'event.log' -print -quit | grep -q .; then
            echo "no event.log evidence from this round (runner exit $status)" \
                > "$out_dir/work-$agent/MISSING-EVIDENCE.txt"
        fi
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
