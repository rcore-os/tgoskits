#!/usr/bin/env bash
set -euo pipefail

die() { echo "error: $*" >&2; exit 2; }

kernel=
smoke=false
while (($#)); do
    case "$1" in
        --linux-kernel)
            [[ -n ${2:-} && -f $2 ]] || die "--linux-kernel requires an existing kernel file"
            kernel=$(realpath -- "$2")
            shift 2
            ;;
        --smoke) smoke=true; shift ;;
        *) die "usage: bash $0 [--smoke] [--linux-kernel PATH]" ;;
    esac
done

cd "$(dirname "${BASH_SOURCE[0]}")/../../../.."
for tool in python3 cargo rustc aarch64-linux-musl-gcc qemu-system-aarch64; do
    command -v "$tool" >/dev/null || die "$tool not found on PATH"
done
libdir=$(rustc --target aarch64-unknown-linux-musl --print target-libdir)
compgen -G "$libdir/libstd-*.rlib" >/dev/null ||
    die "missing Rust standard library; run rustup target add aarch64-unknown-linux-musl"

target=${CARGO_TARGET_DIR:-target}
if [[ -z $kernel ]]; then
    images="$target/axbuild/images"
    TGOS_IMAGE_EXTRACT_DIR="$images" cargo xtask image pull qemu-aarch64 >&2
    kernel="$images/qemu-aarch64/linux/linux-qemu"
fi
[[ -f $kernel && -s $kernel ]] || die "missing or empty Linux kernel: $kernel"

args=(--linux-kernel "$kernel")
if smem=$(type -P smem); then
    args+=(--smem "$smem")
else
    echo "smem not found on PATH; skipping optional PSS spot checks" >&2
fi
if $smoke; then
    args+=(--smoke)
fi
mkdir -p "$target/benchmarks"
output=$(mktemp -d "$target/benchmarks/runtime-memory.XXXXXXXX")/results
python3 tests/benchmarks/arceos/runtime-memory/run.py --output "$output" "${args[@]}"

if $smoke; then
    exit 0
fi
python3 - "$output/summary.json" <<'PY'
import json
import math
import sys

with open(sys.argv[1], encoding="utf-8") as stream:
    summary = json.load(stream)
gate = summary["gate"]
if summary["status"] != "passed" or not gate["formal"] or not gate["passed"]:
    sys.exit("expected a successful formal runtime-memory measurement")
linux = summary["sides"]["linux"]["median_round_mean_kb"] / 1024
arceos = summary["sides"]["arceos"]["median_round_mean_kb"] / 1024
reduction = gate["improvement_percent"]
if not all(math.isfinite(value) for value in (linux, arceos, reduction)):
    sys.exit("non-finite runtime-memory measurement")
print(f"ARCEOS_RUNTIME_MEMORY_RESULT linux_pss_mib={linux} "
      f"arceos_pss_mib={arceos} reduction_percent={reduction}")
PY
