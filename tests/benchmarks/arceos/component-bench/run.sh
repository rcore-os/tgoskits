#!/usr/bin/env bash
set -euo pipefail

workspace="$(cd "$(dirname "${BASH_SOURCE[0]}")/../../../.." && pwd)"
cd -- "$workspace"

app_dir="tests/benchmarks/arceos/component-bench"
report_script="tools/ci/ci_perf_report.py"
log_dir="target/arceos-component-bench"
tail_lines=10

usage() {
    printf '%s\n' \
        "usage:" \
        "  $0 board load [--raw] [cargo xtask arceos board args...]" \
        "  $0 board call [--raw] [cargo xtask arceos board args...]" \
        "  $0 -h | --help" \
        "" \
        "load: dynamic loading (5 components, 31 rounds, 155 samples, μs)." \
        "call: integer interface call overhead (3 metrics, ns/call)." \
        "Default: run the selected OrangePi 5 Plus single-core benchmark," \
        "save the complete build and serial log to a new unique file" \
        "$log_dir/board.<mode>.XXXXXXXX.log (earlier logs are never overwritten)." \
        "Stream build, board, U-Boot, kernel and ArceOS boot lines as they arrive," \
        "hiding only the benchmark machine fields, markers and samples, then validate" \
        "the log with $report_script and print the medians and the log path." \
        "--raw: exec cargo xtask arceos board directly and stream the raw output." \
        "Any other board argument is passed through to cargo xtask arceos board."
}

strip_ansi() {
    sed -E $'s/\x1b\\[[0-9;?]*[A-Za-z]//g; s/\r$//'
}

# The report parser strips these prefixes, a trailing CR and surrounding
# whitespace before classifying a component benchmark record, so mirror it
# here: every build, board, boot and diagnostic line passes through unchanged
# and only the machine records, markers and samples stay in the log.
is_benchmark_record() {
    local line="${1%$'\r'}"
    line="${line#'[VM 1] '}"
    line="${line#'[test_output] '}"
    while [[ "$line" == [[:space:]]* ]]; do
        line="${line#?}"
    done
    while [[ "$line" == *[[:space:]] ]]; do
        line="${line%?}"
    done
    case "$line" in
        component_minus_inline_median_ns_per_call* | \
            direct_minus_inline_median_ns_per_call* | \
            extra_abstraction_median_ns_per_call* | \
            "component_bench "* | \
            component_dynamic_* | \
            COMPONENT_BENCH_* | \
            COMPONENT_DYNAMIC_* | \
            component_load* | \
            COMPONENT_LOAD_*)
            return 0
            ;;
    esac
    if [[ "$line" =~ ^ax[_-][a-zA-Z0-9_-]+_dynamic_ ]]; then
        return 0
    fi
    return 1
}

display_filter() {
    local line
    while IFS= read -r line || [[ -n "$line" ]]; do
        if ! is_benchmark_record "$line"; then
            printf '%s\n' "${line%$'\r'}"
        fi
    done
}

failure_reason() {
    grep -aiE '(^|[^[:alnum:]_])(error|fatal|panic|panicked|failed)([^[:alnum:]_]|$)' -- "$1" 2>/dev/null |
        strip_ansi |
        grep -av '^[[:space:]]*$' |
        tail -n 1 || true
}

print_failure() {
    local status="$1" reason="$2" log="$3"
    {
        printf 'FAIL  board benchmark failed (exit status %s)\n' "$status"
        if [[ -n "$reason" ]]; then
            printf '  reason  %s\n' "$reason"
        fi
        printf '  tail    last %s lines of %s:\n' "$tail_lines" "$log"
        tail -n "$tail_lines" -- "$log" 2>/dev/null | strip_ansi | awk '{print "    " $0}' || true
        printf '  log     %s\n' "$log"
    } >&2
}

run_board() {
    local status summary reason log_path
    local cargo_status tee_status filter_status
    local -a pipe_status
    mkdir -p -- "$log_dir"
    if ! log_path="$(mktemp "$log_dir/board.$mode.XXXXXXXX.log")"; then
        printf 'FAIL  board benchmark failed (cannot create a unique log under %s)\n' \
            "$log_dir" >&2
        exit 1
    fi
    set +e
    cargo "${board_args[@]}" "$@" 2>&1 | tee -- "$log_path" | display_filter
    pipe_status=("${PIPESTATUS[@]}")
    cargo_status=${pipe_status[0]:-1}
    tee_status=${pipe_status[1]:-1}
    filter_status=${pipe_status[2]:-1}
    set -e
    if ((cargo_status != 0)); then
        reason="$(failure_reason "$log_path")"
        if [[ -z "$reason" ]]; then
            reason="cargo xtask arceos board failed"
        fi
        print_failure "$cargo_status" "$reason" "$log_path"
        exit "$cargo_status"
    fi
    if ((tee_status != 0)); then
        print_failure "$tee_status" "tee failed while saving $log_path" "$log_path"
        exit "$tee_status"
    fi
    if ((filter_status != 0)); then
        print_failure "$filter_status" "display filter failed while saving $log_path" "$log_path"
        exit "$filter_status"
    fi
    set +e
    summary="$(python3 "$report_script" --summary --mode "$mode" --log "$log_path" 2>&1)"
    status=$?
    set -e
    if ((status != 0)); then
        print_failure "$status" "$summary" "$log_path"
        exit "$status"
    fi
    printf '\n%s\n' "$summary"
    printf 'log     %s\n' "$log_path"
}

case "${1:-}" in
    board)
        shift
        mode="${1:-}"
        case "$mode" in
            load)
                build_config=build-aarch64-unknown-none-softfloat.toml
                board_config=board-orangepi-5-plus.toml
                ;;
            call)
                build_config=call-build.toml
                board_config=call-board.toml
                ;;
            -h | --help)
                usage
                exit 0
                ;;
            *)
                printf 'expected benchmark mode: load or call\n' >&2
                usage >&2
                exit 2
                ;;
        esac
        shift
        board_args=(
            xtask arceos board
            --config "$app_dir/$build_config"
            --board-config "$app_dir/$board_config"
            --smp 1
        )
        if [[ "${1:-}" == "--raw" ]]; then
            shift
            exec cargo "${board_args[@]}" "$@"
        fi
        if [[ "${1:-}" == "-h" || "${1:-}" == "--help" ]]; then
            usage
            exit 0
        fi
        run_board "$@"
        ;;
    -h | --help)
        usage
        exit 0
        ;;
    "")
        usage >&2
        exit 2
        ;;
    *)
        printf 'unsupported benchmark target: %s\n' "$1" >&2
        usage >&2
        exit 2
        ;;
esac
