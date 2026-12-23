#!/bin/sh
set -eu

export PATH="/usr/local/bin:/opt/rust-toolchain/bin:/usr/sbin:/usr/bin:/bin:/sbin"
export LC_ALL=C

INNER_ACCEL="auto"
COMPARE_ALL=0
MULTI_VM=0
L1_ONLY=0
SELF_ONLY=0
SELF_LABEL="self"
THREADS=2
STREAM_MIB=60
SYSBENCH_SEC=2
SYSBENCH_PRIME=20000

while [ $# -gt 0 ]; do
    case "$1" in
        --accel)
            INNER_ACCEL="$2"
            shift 2
            ;;
        --kvm)
            INNER_ACCEL="kvm"
            shift
            ;;
        --tcg)
            INNER_ACCEL="tcg"
            shift
            ;;
        --compare)
            COMPARE_ALL=1
            shift
            ;;
        --multi-vm)
            MULTI_VM="$2"
            shift 2
            ;;
        --l1-only)
            L1_ONLY=1
            shift
            ;;
        --self-only)
            SELF_ONLY=1
            shift
            ;;
        --label)
            SELF_LABEL="$2"
            shift 2
            ;;
        --threads)
            THREADS="$2"
            shift 2
            ;;
        --stream-mib)
            STREAM_MIB="$2"
            shift 2
            ;;
        --sysbench-sec)
            SYSBENCH_SEC="$2"
            shift 2
            ;;
        -h|--help)
            cat <<EOF
Usage: bench-inner-spec [OPTIONS]

Runs the open-source sysbench + SPECint/SPECfp/STREAM compute & memory suite:
  1. spec-compute-bench (1-thread & N-thread):
     - SPECint 505.mcf_r style 16 MiB pointer-chasing & potential relaxation (Mops/s)
     - SPECint 557.xz_r  style LZ77 dictionary compression + roundtrip verify (MiB/s)
     - SPECfp  DGEMM     FP64 cache-tiled matrix multiply with AVX2/FMA verify (GFLOPS)
     - STREAM  Triad     60 MiB 4-level NPT memory bandwidth (GiB/s) & first-touch (ms)
  2. Alpine official sysbench 1.0.20:
     - cpu (1-thread & N-thread prime sieve, max-prime=$SYSBENCH_PRIME)
     - memory (sequential 1 MiB block write, 512 MiB total)
     - threads (scheduler yield & lock handoff)
     - mutex (contended mutex acquisition)

Modes:
  (default)             Measure L1 outer KVM StarryOS + L2 inner StarryOS (--accel auto|kvm|tcg).
  --compare             Measure L1 KVM, L2 pure-Rust KVM, and L2 software TCG back-to-back
                        and print a three-tier comparison table.
  --multi-vm <N>        Launch N concurrent nested L2 KVM VMs in parallel (2 GiB RAM each)
                        running the full SPEC + sysbench suite simultaneously and report
                        per-VM retention and aggregate multi-VM throughput scaling.
  --l1-only             Measure L1 outer StarryOS only.
  --self-only           Internal single-tier runner invoked inside L1 or L2 (--label NAME).
EOF
            exit 0
            ;;
        *)
            echo "error: unknown option: $1" >&2
            exit 1
            ;;
    esac
done

command -v spec-compute-bench >/dev/null 2>&1 || {
    echo "error: /usr/local/bin/spec-compute-bench is not installed" >&2
    exit 1
}
command -v sysbench >/dev/null 2>&1 || {
    echo "error: sysbench is not installed" >&2
    exit 1
}

run_single_tier() {
    tier_label="$1"
    tmp_out="$(mktemp /tmp/spec-tier.XXXXXX)"
    echo "--- [${tier_label}] SPECint / SPECfp / STREAM (1T & ${THREADS}T) ---"
    spec-compute-bench --label "${tier_label}-1t" --threads 1 --stream-mib "$STREAM_MIB"
    if [ "$THREADS" -gt 1 ]; then
        spec-compute-bench --label "${tier_label}-${THREADS}t" --threads "$THREADS" --stream-mib "$STREAM_MIB"
    fi

    echo "--- [${tier_label}] Official sysbench (cpu / memory / threads / mutex) ---"
    sysbench --version

    sysbench cpu --cpu-max-prime="$SYSBENCH_PRIME" --threads=1 --time="$SYSBENCH_SEC" run >"$tmp_out" 2>&1
    cpu1_eps="$(awk '/events per second:/ {print $NF; exit}' "$tmp_out")"

    cpuN_eps="$cpu1_eps"
    if [ "$THREADS" -gt 1 ]; then
        sysbench cpu --cpu-max-prime="$SYSBENCH_PRIME" --threads="$THREADS" --time="$SYSBENCH_SEC" run >"$tmp_out" 2>&1
        cpuN_eps="$(awk '/events per second:/ {print $NF; exit}' "$tmp_out")"
    fi

    sysbench memory --threads="$THREADS" --memory-block-size=1M --memory-total-size=512M \
        --memory-oper=write --memory-access-mode=seq run >"$tmp_out" 2>&1
    mem_mibs="$(awk '/MiB transferred/ {gsub(/[()]/, ""); for (i=1;i<=NF;i++) if ($i=="MiB/sec") print $(i-1); exit}' "$tmp_out")"

    sysbench threads --threads="$THREADS" --thread-yields=200 --thread-locks=4 --time="$SYSBENCH_SEC" run >"$tmp_out" 2>&1
    thr_eps="$(awk '/total time:/ {t=$NF; sub(/s$/,"",t)} /total number of events:/ {e=$NF} /events per second:/ {eps=$NF} END {if (eps != "") print eps; else if (t+0 > 0) printf "%.2f", (e+0)/(t+0); else print "0.00"}' "$tmp_out")"

    sysbench mutex --threads="$THREADS" --mutex-num=64 --mutex-locks=50000 --mutex-loops=100 run >"$tmp_out" 2>&1
    mtx_ms="$(awk '/total time:/ {gsub(/s$/, "", $NF); printf "%.2f", ($NF + 0.0) * 1000.0; exit}' "$tmp_out")"

    rm -f "$tmp_out"
    printf 'SYSBENCH_SUMMARY label=%s threads=%s cpu_1t_eps=%s cpu_%st_eps=%s mem_write_mibs=%s threads_eps=%s mutex_total_ms=%s\n' \
        "$tier_label" "$THREADS" "$cpu1_eps" "$THREADS" "$cpuN_eps" "$mem_mibs" "$thr_eps" "$mtx_ms"
}

if [ "$SELF_ONLY" -eq 1 ]; then
    run_single_tier "$SELF_LABEL"
    exit 0
fi

SUITE_LOG="$(mktemp /tmp/spec-suite.XXXXXX)"
cleanup() {
    rm -f "$SUITE_LOG"
}
trap cleanup EXIT INT TERM

echo "=== [Tier 1] L1 Outer KVM StarryOS ==="
run_single_tier "l1-kvm" | tee -a "$SUITE_LOG"

if [ "$L1_ONLY" -eq 1 ]; then
    echo "SPEC_COMPUTE_BENCH_SUITE_PASSED"
    exit 0
fi

L2_BASE_CMD="bench-inner-spec --self-only --threads $THREADS --stream-mib $STREAM_MIB --sysbench-sec $SYSBENCH_SEC"

if [ "$COMPARE_ALL" -eq 1 ]; then
    echo "=== [Tier 2] L2 Inner StarryOS via Pure-Rust /dev/kvm (--kvm --smp $THREADS) ==="
    run-inner-starry --kvm --smp "$THREADS" --agent-cmd "$L2_BASE_CMD --label l2-kvm" | tee -a "$SUITE_LOG"

    echo "=== [Tier 3] L2 Inner StarryOS via QEMU Software TCG (--tcg --smp $THREADS) ==="
    run-inner-starry --tcg --smp "$THREADS" --agent-cmd "$L2_BASE_CMD --label l2-tcg" | tee -a "$SUITE_LOG"

    python3 - "$SUITE_LOG" "$THREADS" <<'PYEOF'
import re
import sys
from pathlib import Path

text = Path(sys.argv[1]).read_text(encoding="utf-8", errors="replace").replace("\r", "")
nthr = sys.argv[2]

spec = {}
for m in re.finditer(
    r"SPEC_METRIC label=(\S+) threads=(\d+) specint_mcf_mops=([\d.]+) "
    r"specint_lz_mibs=([\d.]+) specfp_dgemm_gflops=([\d.]+) "
    r"stream_triad_gibs=([\d.]+) firsttouch_ms=([\d.]+)",
    text,
):
    spec[m.group(1)] = {
        "mcf": float(m.group(3)),
        "lz": float(m.group(4)),
        "fp": float(m.group(5)),
        "triad": float(m.group(6)),
        "ft": float(m.group(7)),
    }

sb = {}
for m in re.finditer(
    r"SYSBENCH_SUMMARY label=(\S+) threads=\d+ cpu_1t_eps=([\d.]+) "
    r"cpu_\d+t_eps=([\d.]+) mem_write_mibs=([\d.]+) threads_eps=([\d.]+) mutex_total_ms=([\d.]+)",
    text,
):
    sb[m.group(1)] = {
        "cpu1": float(m.group(2)),
        "cpuN": float(m.group(3)),
        "mem": float(m.group(4)),
        "thr": float(m.group(5)),
        "mtx": float(m.group(6)),
    }

rows = [
    ("SPECint MCF Pointer-Chasing (1T, Mops/s)", spec["l1-kvm-1t"]["mcf"], spec["l2-kvm-1t"]["mcf"], spec["l2-tcg-1t"]["mcf"], True),
    (f"SPECint MCF Pointer-Chasing ({nthr}T, Mops/s)", spec[f"l1-kvm-{nthr}t"]["mcf"], spec[f"l2-kvm-{nthr}t"]["mcf"], spec[f"l2-tcg-{nthr}t"]["mcf"], True),
    ("SPECint LZ77 Compression (1T, MiB/s)", spec["l1-kvm-1t"]["lz"], spec["l2-kvm-1t"]["lz"], spec["l2-tcg-1t"]["lz"], True),
    (f"SPECint LZ77 Compression ({nthr}T, MiB/s)", spec[f"l1-kvm-{nthr}t"]["lz"], spec[f"l2-kvm-{nthr}t"]["lz"], spec[f"l2-tcg-{nthr}t"]["lz"], True),
    ("SPECfp DGEMM AVX2/FMA (1T, GFLOPS)", spec["l1-kvm-1t"]["fp"], spec["l2-kvm-1t"]["fp"], spec["l2-tcg-1t"]["fp"], True),
    (f"SPECfp DGEMM AVX2/FMA ({nthr}T, GFLOPS)", spec[f"l1-kvm-{nthr}t"]["fp"], spec[f"l2-kvm-{nthr}t"]["fp"], spec[f"l2-tcg-{nthr}t"]["fp"], True),
    ("STREAM Triad 60 MiB NPT (1T, GiB/s)", spec["l1-kvm-1t"]["triad"], spec["l2-kvm-1t"]["triad"], spec["l2-tcg-1t"]["triad"], True),
    (f"STREAM Triad 60 MiB NPT ({nthr}T, GiB/s)", spec[f"l1-kvm-{nthr}t"]["triad"], spec[f"l2-kvm-{nthr}t"]["triad"], spec[f"l2-tcg-{nthr}t"]["triad"], True),
    ("STREAM First-Touch Faults (60 MiB, ms)", spec[f"l1-kvm-{nthr}t"]["ft"], spec[f"l2-kvm-{nthr}t"]["ft"], spec[f"l2-tcg-{nthr}t"]["ft"], False),
    ("sysbench CPU Prime (1T, events/s)", sb["l1-kvm"]["cpu1"], sb["l2-kvm"]["cpu1"], sb["l2-tcg"]["cpu1"], True),
    (f"sysbench CPU Prime ({nthr}T, events/s)", sb["l1-kvm"]["cpuN"], sb["l2-kvm"]["cpuN"], sb["l2-tcg"]["cpuN"], True),
    (f"sysbench Memory Seq Write ({nthr}T, MiB/s)", sb["l1-kvm"]["mem"], sb["l2-kvm"]["mem"], sb["l2-tcg"]["mem"], True),
    (f"sysbench Threads Yield/Lock ({nthr}T, events/s)", sb["l1-kvm"]["thr"], sb["l2-kvm"]["thr"], sb["l2-tcg"]["thr"], True),
]

print("\n=== Three-Tier Compute & Memory Benchmark Summary (L1 KVM vs L2 Pure-Rust KVM vs L2 TCG) ===")
print(f"{'Workload':<44} | {'L1 KVM':>10} | {'L2 KVM':>10} | {'L2 TCG':>10} | {'KVM/TCG':>9} | {'L2/L1':>8}")
print("-" * 106)
for name, v_l1, v_kvm, v_tcg, higher_better in rows:
    if higher_better:
        speedup = v_kvm / max(v_tcg, 1e-9)
        retain = (v_kvm / max(v_l1, 1e-9)) * 100.0
    else:
        speedup = v_tcg / max(v_kvm, 1e-9)
        retain = (v_l1 / max(v_kvm, 1e-9)) * 100.0
    print(f"{name:<44} | {v_l1:10.2f} | {v_kvm:10.2f} | {v_tcg:10.2f} | {speedup:8.2f}x | {retain:7.1f}%")
print("-" * 106)
PYEOF
else
    echo "=== [Tier 2] L2 Inner StarryOS (--accel $INNER_ACCEL --smp $THREADS) ==="
    run-inner-starry --accel "$INNER_ACCEL" --smp "$THREADS" --agent-cmd "$L2_BASE_CMD --label l2-${INNER_ACCEL}" | tee -a "$SUITE_LOG"
fi

if [ "$MULTI_VM" -gt 1 ]; then
    echo "=== [Multi-VM] Launching $MULTI_VM Concurrent Nested L2 Pure-Rust KVM VMs (${THREADS} vCPUs, 2G RAM each) ==="
    PIDS=""
    idx=1
    while [ "$idx" -le "$MULTI_VM" ]; do
        ssh_p=$((2220 + idx * 10))
        vm_log="/tmp/spec-multivm-${idx}.log"
        rm -f "$vm_log"
        run-inner-starry --kvm --smp "$THREADS" --mem 2G --inner-ssh-port "$ssh_p" \
            --agent-cmd "$L2_BASE_CMD --label l2-kvm-vm${idx}" >"$vm_log" 2>&1 &
        PIDS="$PIDS $!"
        idx=$((idx + 1))
    done

    MULTI_RC=0
    for pid in $PIDS; do
        if ! wait "$pid"; then
            MULTI_RC=1
        fi
    done

    idx=1
    while [ "$idx" -le "$MULTI_VM" ]; do
        vm_log="/tmp/spec-multivm-${idx}.log"
        cat "$vm_log" >> "$SUITE_LOG"
        grep -E "SPEC_STREAM|SPEC_METRIC|SYSBENCH_SUMMARY|INNER_STARRY_AGENTS_PASSED" "$vm_log" || true
        rm -f "$vm_log"
        idx=$((idx + 1))
    done
    if [ "$MULTI_RC" -ne 0 ]; then
        echo "error: one or more concurrent nested L2 KVM VMs failed" >&2
        exit 1
    fi

    python3 - "$SUITE_LOG" "$THREADS" "$MULTI_VM" <<'PYEOF'
import re
import sys
from pathlib import Path

text = Path(sys.argv[1]).read_text(encoding="utf-8", errors="replace").replace("\r", "")
nthr = sys.argv[2]
nvm = int(sys.argv[3])

spec = {}
for m in re.finditer(
    r"SPEC_METRIC label=(\S+) threads=(\d+) specint_mcf_mops=([\d.]+) "
    r"specint_lz_mibs=([\d.]+) specfp_dgemm_gflops=([\d.]+) "
    r"stream_triad_gibs=([\d.]+) firsttouch_ms=([\d.]+)",
    text,
):
    spec[m.group(1)] = {
        "mcf": float(m.group(3)),
        "lz": float(m.group(4)),
        "fp": float(m.group(5)),
        "triad": float(m.group(6)),
    }

sb = {}
for m in re.finditer(
    r"SYSBENCH_SUMMARY label=(\S+) threads=\d+ cpu_1t_eps=([\d.]+) "
    r"cpu_\d+t_eps=([\d.]+) mem_write_mibs=([\d.]+) threads_eps=([\d.]+)",
    text,
):
    sb[m.group(1)] = {
        "cpuN": float(m.group(3)),
        "mem": float(m.group(4)),
        "thr": float(m.group(5)),
    }

single_spec_key = f"l2-kvm-{nthr}t" if f"l2-kvm-{nthr}t" in spec else f"l2-auto-{nthr}t"
single_sb_key = "l2-kvm" if "l2-kvm" in sb else "l2-auto"

metrics = [
    (f"SPECint MCF ({nthr}T, Mops/s)", single_spec_key, "mcf", True),
    (f"SPECint LZ77 ({nthr}T, MiB/s)", single_spec_key, "lz", True),
    (f"SPECfp DGEMM ({nthr}T, GFLOPS)", single_spec_key, "fp", True),
    (f"STREAM Triad ({nthr}T, GiB/s)", single_spec_key, "triad", True),
    (f"sysbench CPU ({nthr}T, events/s)", single_sb_key, "cpuN", False),
    (f"sysbench Memory ({nthr}T, MiB/s)", single_sb_key, "mem", False),
    (f"sysbench Threads ({nthr}T, events/s)", single_sb_key, "thr", False),
]

print(f"\n=== Concurrent Nested KVM Scaling (1 x L2 KVM VM vs {nvm} x Concurrent L2 KVM VMs) ===")
print(f"{'Workload':<36} | {'1x L2 KVM':>10} | {'Avg/VM':>10} | {'Aggregate':>11} | {'Total Scale':>11}")
print("-" * 90)
for title, skey, field, is_spec in metrics:
    table = spec if is_spec else sb
    base = table[skey][field]
    vals = []
    for idx in range(1, nvm + 1):
        k = f"l2-kvm-vm{idx}-{nthr}t" if is_spec else f"l2-kvm-vm{idx}"
        vals.append(table[k][field])
    agg = sum(vals)
    avg = agg / len(vals)
    scale = agg / max(base, 1e-9)
    print(f"{title:<36} | {base:10.2f} | {avg:10.2f} | {agg:11.2f} | {scale:10.2f}x")
print("-" * 90)
PYEOF
fi

echo "SPEC_COMPUTE_BENCH_SUITE_PASSED"
