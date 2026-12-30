#!/usr/bin/env bash
set -euo pipefail
export LC_ALL=C ENOUGH=100000
unset LMBENCH_SCHED ITERATIONS TIMING_O LOOP_O

die() {
    printf 'Error: %s\n' "$*" >&2
    exit 2
}

if [[ $# != 2 || ! $1 =~ ^(native|guest)$ || ! $2 =~ ^[[:alnum:]][[:alnum:]_.-]*$ ]]; then
    die "Usage: ./measure.sh native|guest run-09"
fi
[[ $EUID == 0 ]] || die "Run this script as root"

mode=$1
run_id=$2
cd -- "$(dirname -- "${BASH_SOURCE[0]}")"
bin=ubuntu-lmbench/usr/lib/lmbench/bin
output=results/$run_id
samples=$output/$mode.tsv
log=$output/$mode.log
rounds=10
tools=(timing_o loop_o lat_syscall lat_proc lat_ctx bw_mem lat_mem_rd lat_pipe bw_pipe lat_unix bw_unix lat_sem lat_sig lat_pagefault bw_file_rd bw_mmap_rd)
exec 9<.
flock -n 9 || die "Another measurement is running"
[[ ! -e $log && ! -e $samples ]] || die "$mode already recorded for $run_id; use a new run ID"

work=
restore_ro=0
mounted_proc=0
mounted_sys=0
cpufreq=/sys/devices/system/cpu/cpufreq
autogroup_sysctl=/proc/sys/kernel/sched_autogroup_enabled
saved_autogroup=
declare -A saved_min=()
frequency_mode=linux_cpufreq
policies=()

cleanup() {
    local policy status=$?
    trap '' INT TERM HUP
    for policy in "${!saved_min[@]}"; do
        echo "${saved_min[$policy]}" > "$policy/scaling_min_freq" || status=2
    done
    if [[ -n $saved_autogroup ]]; then
        echo "$saved_autogroup" > "$autogroup_sysctl" || status=2
    fi
    if [[ -n $work ]]; then
        rm -f -- "$work" || status=2
        sync -f "$output" || status=2
    fi
    if (( restore_ro )); then mount -o remount,ro / || status=2; fi
    if (( mounted_sys )); then umount /sys || status=2; fi
    if (( mounted_proc )); then umount /proc || status=2; fi
    exit "$status"
}
trap cleanup EXIT
trap 'exit 130' INT TERM HUP

prepare_environment() {
    local root_options policy rate
    # With init=/bin/sh there is no service manager to prepare these mounts.
    if ! mountpoint -q /proc; then
        mount -t proc proc /proc
        mounted_proc=1
    fi
    if ! mountpoint -q /sys; then
        mount -t sysfs sysfs /sys
        mounted_sys=1
    fi
    # Keep the interactive setsid shell, but exclude its autogroup from the
    # benchmark on both native and guest runs so CFS group scheduling does not add
    # wakeup latency asymmetrically.
    autogroup_note=unavailable
    if [[ -e $autogroup_sysctl ]]; then
        saved_autogroup=$(<"$autogroup_sysctl") || die "Cannot read sched_autogroup_enabled"
        echo 0 > "$autogroup_sysctl" || die "Cannot disable sched_autogroup_enabled"
        [[ $(<"$autogroup_sysctl") == 0 ]] || die "Failed to disable sched_autogroup_enabled"
        autogroup_note="disabled (was $saved_autogroup)"
    fi
    root_partuuid=$(blkid -s PARTUUID -o value "$(findmnt -nro SOURCE /)") ||
        die "Cannot identify the root partition"
    root_options=$(findmnt -nro OPTIONS /)
    if [[ ,$root_options, == *,ro,* ]]; then
        mount -o remount,rw /
        restore_ro=1
    fi
    mkdir -p "$output"
    work=$(mktemp "$output/.work.XXXXXX")

    # Native Linux exposes three cpufreq policies; the Host-fixed AxVisor guest
    # has no guest cpufreq device because physical CPU power bindings are stripped.
    shopt -s nullglob
    policies=("$cpufreq"/policy*)
    shopt -u nullglob
    if ((${#policies[@]} == 0)); then
        frequency_mode=host_fixed
        [[ ${HOST_FIXED_KHZ:-} =~ ^[0-9]+,[0-9]+,[0-9]+$ ]] ||
            die "Guest has no cpufreq policy (Host-fixed OPP); set HOST_FIXED_KHZ to the three delivered kHz values recorded from the host cpufreq log"
        target=$HOST_FIXED_KHZ
    else
        frequency_mode=linux_cpufreq
        # Raise only the lower bound, keeping each cluster's current upper limit.
        for policy in "${policies[@]}"; do
            saved_min[$policy]=$(<"$policy/scaling_min_freq")
            cat "$policy/scaling_max_freq" > "$policy/scaling_min_freq"
        done
        target=
        for policy in "${policies[@]}"; do
            rate=$(<"$policy/scaling_max_freq")
            target="${target:+$target,}$rate"
        done
    fi
}

cpu_frequencies() {
    local reading policy rate
    if [[ $frequency_mode == host_fixed ]]; then
        reading=$target
    else
        reading=
        for policy in "${policies[@]}"; do
            rate=$(<"$policy/cpuinfo_cur_freq") || die "Cannot read CPU frequencies"
            reading="${reading:+$reading,}$rate"
        done
        [[ $reading == "$target" ]] || die "INVALID: expected $target kHz, measured $reading kHz"
    fi
    echo "$reading"
}

measure() {
    local metric=$1 unit=$2 tool=$3
    shift 3
    local raw start elapsed value last_arg
    start=$(date +%s%N)
    raw=$(timeout 180 taskset -c 4 "$bin/$tool" -N 1 "$@" 2>&1) ||
        die "$metric failed: $raw"
    elapsed=$(( ($(date +%s%N) - start) / 1000000 ))
    last_arg=${!#}
    value=$(printf '%s\n' "$raw" | awk -v unit="$unit" -v tool="$tool" -v size="$last_arg" '
        tool == "lat_ctx" { if (NF == 2 && $1 == size) print $2; next }
        unit == "us" && / microseconds$/ { print $(NF - 1) }
        unit == "MB/s" && / MB\/sec$/ { print $(NF - 1) }
        unit == "MB/s" && NF == 2 && $1 ~ /^[0-9]+([.][0-9]+)?$/ { print $2 }
    ')
    record "$metric" "$unit" "$value" "$elapsed" "$raw"
}

record() {
    local metric=$1 unit=$2 value=$3 elapsed=$4 raw=$5
    [[ $value =~ ^[0-9]+([.][0-9]+)?$ ]] &&
        awk -v v="$value" 'BEGIN { exit !(v > 0) }' ||
        die "Invalid result for $metric: $raw"
    printf '%s\t%s\t%s\t%s\t%s\n' "$round" "$metric" "$unit" "$value" "$elapsed" >> "$samples"
    printf '[Round %s/%s] %-25s %12s %-5s (%s ms elapsed)\n' "$round" "$rounds" "$metric" "$value" "$unit" "$elapsed"
}

measure_memory_latencies() {
    local raw start elapsed metric size value
    # Jammy's lat_mem_rd sweeps all sizes up to 16 MiB at a 128-byte stride.
    start=$(date +%s%N)
    raw=$(timeout 180 taskset -c 4 "$bin/lat_mem_rd" -N 1 16 128 2>&1) ||
        die "Memory latency sweep failed: $raw"
    elapsed=$(( ($(date +%s%N) - start) / 1000000 ))
    for metric in 32k 256k 2m 16m; do
        case "$metric" in
            32k) size=0.03125 ;;
            256k) size=0.25000 ;;
            2m) size=2.00000 ;;
            16m) size=16.00000 ;;
        esac
        value=$(awk -v size="$size" 'NF == 2 && $1 == size { print $2 }' <<< "$raw")
        record "memory-latency-$metric" ns "$value" "$elapsed" "$raw"
    done
}

run_benchmarks() {
    local toolkit suite before after operation round attempt
    toolkit=$(cd "$bin" && sha256sum "${tools[@]}" | sha256sum)
    suite=$(sha256sum measure.sh)
    before=$(cpu_frequencies)
    dd if=/dev/zero of="$work" bs=1M count=8 status=none

    printf 'Run ID: %s\nMode: %s\n' "$run_id" "$mode"
    printf 'Rounds: %s\nTarget timing window: %d ms\n' "$rounds" "$((ENOUGH / 1000))"
    printf 'Frequency mode: %s\nCPU frequencies before (kHz): %s\n' "$frequency_mode" "$before"
    printf 'Scheduling autogroup: %s\n\n' "$autogroup_note"
    printf 'Calibrating LMBench timing on CPU 4...\n'
    TIMING_O=$(timeout 180 taskset -c 4 "$bin/timing_o") ||
        die "Invalid LMBench timing calibration"
    export TIMING_O
    LOOP_O=
    for attempt in 1 2 3; do
        LOOP_O=$(timeout 180 taskset -c 4 "$bin/loop_o") ||
            die "Invalid LMBench timing calibration"
        if [[ $LOOP_O =~ ^[0-9]+([.][0-9]+)?$ ]] &&
            awk -v value="$LOOP_O" 'BEGIN { exit !(value > 0) }'; then
            break
        fi
        printf 'Ignoring non-positive loop_o calibration %s (attempt %s/3)\n' "$LOOP_O" "$attempt"
        LOOP_O=
    done
    export LOOP_O
    [[ -n $LOOP_O && $TIMING_O =~ ^[0-9]+$ ]] ||
        die "Invalid LMBench timing calibration"
    printf 'Timing calibration: TIMING_O=%s LOOP_O=%s\n\n' "$TIMING_O" "$LOOP_O"
    {
        printf '# run_id=%s\n# mode=%s\n# rounds=%s\n# enough_us=%s\n' "$run_id" "$mode" "$rounds" "$ENOUGH"
        printf '# cpu_online=%s\n# root_partuuid=%s\n' "$(cat /sys/devices/system/cpu/online)" "$root_partuuid"
        printf '# kernel=%s\n# libc=%s\n' "$(uname -rvm)" "$(getconf GNU_LIBC_VERSION)"
        printf '# tools_sha256=%s\n# suite_sha256=%s\n' "${toolkit%% *}" "${suite%% *}"
        printf '# timing_overhead_us=%s\n# loop_overhead_us=%s\n' "$TIMING_O" "$LOOP_O"
        printf '# frequency_mode=%s\n# frequency_before_khz=%s\n' "$frequency_mode" "$before"
        printf 'round\tmetric\tunit\tvalue\telapsed_ms\n'
    } > "$samples"

    for ((round = 1; round <= rounds; round++)); do
        for operation in null read write; do
            measure "syscall-$operation" us lat_syscall "$operation"
        done
        for operation in open stat fstat; do
            measure "syscall-$operation" us lat_syscall "$operation" "$work"
        done
        measure process-fork us lat_proc fork
        measure context-switch-8 us lat_ctx -s 16 8
        measure memory-cp MB/s bw_mem 8m cp
        measure_memory_latencies
        measure pipe-latency us lat_pipe
        measure pipe-bandwidth MB/s bw_pipe
        measure unix-latency us lat_unix
        measure unix-bandwidth MB/s bw_unix
        measure semaphore us lat_sem
        measure signal-install us lat_sig install
        measure signal-catch us lat_sig catch
        measure page-fault us lat_pagefault "$work"
        measure file-read-cached MB/s bw_file_rd 8m io_only "$work"
        measure mmap-read-cached MB/s bw_mmap_rd 8m mmap_only "$work"
    done
    after=$(cpu_frequencies)
    printf '# frequency_after_khz=%s\n# status=complete\n' "$after" >> "$samples"

    python3 -B - "$samples" "$mode" <<'PY'
import sys
from pathlib import Path
from statistics import median
from compare import read_samples

_, samples = read_samples(Path(sys.argv[1]), sys.argv[2])
print(f"\n{'Metric':<25} {'Unit':<6} {'Samples':>8} {'Median':>12}")
for (metric, unit), values in samples.items():
    print(f"{metric:<25} {unit:<6} {len(values):8d} {median(values.values()):12.4f}")
PY
    printf 'CPU frequencies after (kHz): %s\n' "$after"
    printf 'Measurement complete.\nLog:     %s\nSamples: %s\n' "$log" "$samples"
}

# Keep setup and the EXIT trap in the same shell. Only pipe the benchmark
# output after the results directory exists, and propagate tee failures.
prepare_environment
run_benchmarks 2>&1 | tee "$log"
if [[ -f $output/native.tsv && -f $output/guest.tsv ]]; then
    python3 compare.py "$output/native.tsv" "$output/guest.tsv"
else
    other=guest
    if [[ $mode == guest ]]; then other=native; fi
    printf 'Next, run on the %s system: ./measure.sh %s %s\n' "$other" "$other" "$run_id"
fi
