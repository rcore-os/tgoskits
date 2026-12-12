#!/bin/sh
# Ubuntu guest entry for the populated columns in the reference LMBench report.
# The raw output can be read by the upstream scripts/getsummary.
set -eu
export LC_ALL=C ENOUGH="${ENOUGH:-50000}"
export PATH="/guest-tests/lmbench/bin/Linux:$PATH"
repetitions=${LMBENCH_REPETITIONS:-1}
fs_enough=${LMBENCH_FS_ENOUGH:-5000}
script_dir=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
summary_tool=$script_dir/getsummary
if [ ! -r "$summary_tool" ]; then
    printf '[FAIL] Missing summary tool: %s\n' "$summary_tool" >&2
    exit 1
fi

for tool in perl tee mhz lat_syscall lat_select lat_sig lat_proc lat_ctx lat_pipe lat_unix \
    lat_udp lat_tcp lat_connect lat_fs lat_mmap lat_pagefault bw_pipe bw_unix \
    bw_tcp bw_file_rd bw_mmap_rd bw_mem timeout; do
    command -v "$tool" >/dev/null || { printf '[FAIL] Missing tool: %s\n' "$tool" >&2; exit 1; }
done

results=$(mktemp -d /var/tmp/lmbench-results.XXXXXX)
raw=$results/$(uname -n)
summary=$results/summary.txt
work=$(mktemp -d /var/tmp/lmbench-reference.XXXXXX)
servers=
hello_created=
passed=0
failed=0
skipped=0

cleanup() {
    for server in $servers; do
        timeout 10 "$server" -S localhost >/dev/null 2>&1 || :
    done
    if [ -n "$hello_created" ]; then
        rm -f -- /tmp/hello
    fi
    rm -rf -- "$work"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' HUP TERM

# Keep headings required by getsummary in the raw file, apart from progress.
printf '[lmbench3.0 results for %s]\n' "$(uname -a)" > "$raw"
printf '[REFERENCE ENOUGH=%s fs_ENOUGH=%s repetitions=%s block=8MiB]\n' \
    "$ENOUGH" "$fs_enough" "$repetitions" >> "$raw"
printf '[SYNC_MAX: 1]\n' >> "$raw"
printf '[INFO] LMBench | ENOUGH=%s fs_ENOUGH=%s repetitions=%s\n' \
    "$ENOUGH" "$fs_enough" "$repetitions"
cache_line=/sys/devices/system/cpu/cpu0/cache/index0/coherency_line_size
if [ -r "$cache_line" ]; then
    printf '[LINE_SIZE: %s]\n' "$(cat "$cache_line")" >> "$raw"
fi

run() {
    title=$1
    expected=$2
    shift 2
    printf '\n[RUN] %s\n$' "$title"
    printf ' %s' "$@"
    printf '\n'
    # tee forwards both streams live. The side file retains the command status.
    : > "$work/status"
    {
        rc=0
        "$@" || rc=$?
        printf '%s\n' "$rc" > "$work/status"
    } 2>&1 | tee "$work/output"
    cat "$work/output" >> "$raw"
    last_status=$(cat "$work/status")
    if [ "$last_status" -eq 0 ] && [ -n "$expected" ] &&
        ! grep -Eq "$expected" "$work/output"; then
        last_status=1
        printf '[FAIL] %s (missing measurement)\n' "$title"
    elif [ "$last_status" -ne 0 ]; then
        printf '[FAIL] %s (exit %s)\n' "$title" "$last_status"
    else
        printf '[PASS] %s\n' "$title"
    fi
    if [ "$last_status" -eq 0 ]; then
        passed=$((passed + 1))
    else
        failed=$((failed + 1))
    fi
}

measure() {
    label=$1
    pattern=$2
    shift 2
    run "$label" "$pattern" timeout -k 5 150 "$@"
}

network_measure() {
    server_name=$1
    network_label=$2
    network_pattern=$3
    shift 3
    case " $servers " in
        *" $server_name "*) measure "$network_label" "$network_pattern" "$server_name" "$@" ;;
        *)
            printf '[SKIP] %s (server unavailable)\n' "$network_label"
            skipped=$((skipped + 1))
            ;;
    esac
}

timing='[0-9]+(\.[0-9]+)? microseconds$'
bandwidth='[0-9]+(\.[0-9]+)? MB/sec$'
pair='^[0-9]+(\.[0-9]+)?[[:space:]]+[0-9]+(\.[0-9]+)?([[:space:]]|$)'

measure "Estimated CPU frequency" '^[0-9]+ MHz,' mhz
if [ "$last_status" -eq 0 ]; then
    frequency=$(awk '$2 == "MHz," { print $1; exit }' "$work/output")
    printf '[MHZ: %s]\n' "$frequency" >> "$raw"
fi

file=$work/file
dd if=/dev/zero of="$file" bs=1M count=8 conv=fsync status=none
mkdir "$work/fs"
for op in null read write; do
    measure "System call ($op)" "$timing" lat_syscall -N "$repetitions" "$op"
done
for op in stat open; do
    measure "System call ($op)" "$timing" lat_syscall -N "$repetitions" "$op" "$file"
done
measure "File select (100 descriptors)" "$timing" lat_select -N "$repetitions" -n 100 file
measure "TCP select (100 descriptors)" "$timing" lat_select -N "$repetitions" -n 100 tcp
measure "Signal handler installation" "$timing" lat_sig -N "$repetitions" install
measure "Signal handler overhead" "$timing" lat_sig -N "$repetitions" catch
measure "Protection fault" "$timing" lat_sig -N "$repetitions" prot /guest-tests/lmbench/bin/Linux/lat_sig
# lat_proc uses the fixed helper path /tmp/hello for fork/exec and fork/shell.
if (set -C; cat /guest-tests/lmbench/bin/Linux/hello > /tmp/hello); then
    hello_created=yes
    chmod 0755 /tmp/hello
else
    printf '[FAIL] Could not create /tmp/hello\n' >&2
    exit 1
fi
for op in fork exec shell; do
    measure "Process creation ($op)" "$timing" lat_proc -N "$repetitions" "$op"
done

measure "Context switch (0 KiB)" "$pair" lat_ctx -N "$repetitions" -s 0 2
measure "Context switch (16 KiB)" "$pair" lat_ctx -N "$repetitions" -s 16 2 8 16
measure "Context switch (64 KiB)" "$pair" lat_ctx -N "$repetitions" -s 64 2 8 16
printf '\n' >> "$raw"
measure "Pipe latency" "$timing" lat_pipe -N "$repetitions"
measure "Unix socket latency" "$timing" lat_unix -N "$repetitions"
for server in lat_udp lat_tcp lat_connect bw_tcp; do
    if timeout -k 5 150 "$server" -s; then
        servers="$servers $server"
    else
        printf '[FAIL] Start %s server (exit %s)\n' "$server" "$?"
        failed=$((failed + 1))
    fi
done
network_measure lat_udp "UDP loopback latency" "$timing" -N "$repetitions" localhost
network_measure lat_tcp "TCP loopback latency" "$timing" -N "$repetitions" localhost
network_measure lat_connect "TCP connection latency" "$timing" -N "$repetitions" localhost

printf '"File system latency\n' >> "$raw"
run "File creation and deletion (0, 1, 4, 10 KiB)" '^10k[[:space:]]+[0-9]+[[:space:]]+[0-9]+[[:space:]]+[0-9]+$' \
    env "ENOUGH=$fs_enough" timeout -k 5 300 lat_fs -N "$repetitions" "$work/fs"
printf '\n"mappings\n' >> "$raw"
measure "Memory mapping latency" "$pair" lat_mmap -N "$repetitions" 8m "$file"
printf '\n' >> "$raw"
measure "Page fault latency" "$timing" lat_pagefault -N "$repetitions" "$file"

measure "Pipe bandwidth" "$bandwidth" bw_pipe -N "$repetitions"
measure "Unix socket bandwidth" "$bandwidth" bw_unix -N "$repetitions"
printf 'Socket bandwidth using localhost\n' >> "$raw"
network_measure bw_tcp "TCP loopback bandwidth" "$pair" -N "$repetitions" -m 10M localhost
printf '\n"read bandwidth\n' >> "$raw"
measure "File reread bandwidth" "$pair" bw_file_rd -N "$repetitions" 8m io_only "$file"
printf '\n"Mmap read bandwidth\n' >> "$raw"
measure "Mapped file reread bandwidth" "$pair" bw_mmap_rd -N "$repetitions" 8m mmap_only "$file"
printf '\n"libc bcopy unaligned\n' >> "$raw"
measure "libc memory copy bandwidth" "$pair" bw_mem -N "$repetitions" 4m bcopy
printf '\n"unrolled bcopy unaligned\n' >> "$raw"
measure "Unrolled memory copy bandwidth" "$pair" bw_mem -N "$repetitions" 4m fcp
printf '\nMemory read bandwidth\n' >> "$raw"
measure "Memory read bandwidth" "$pair" bw_mem -N "$repetitions" 8m frd
printf '\nMemory write bandwidth\n' >> "$raw"
measure "Memory write bandwidth" "$pair" bw_mem -N "$repetitions" 8m fwr
printf '\n' >> "$raw"

printf '\n[SUMMARY] passed=%s failed=%s skipped=%s\n' "$passed" "$failed" "$skipped"
if perl "$summary_tool" "$raw" > "$summary"; then
    cat "$summary"
else
    printf '[FAIL] Summary generation\n' >&2
    failed=$((failed + 1))
fi
printf '[RESULTS] %s\n' "$results"
if [ "$failed" -ne 0 ] || [ "$skipped" -ne 0 ]; then
    exit 1
fi
printf 'LMBENCH_REFERENCE_DONE\n'
