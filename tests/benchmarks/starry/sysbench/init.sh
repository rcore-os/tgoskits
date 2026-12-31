#!/bin/sh
sh -eu <<'SYSBENCH_SCRIPT'
bench_os=${TG_BENCH_OS:-}
case "$bench_os" in
    ''|linux|starry) ;;
    *) exit 1 ;;
esac
bench_mode=0
[ -z "$bench_os" ] || bench_mode=1
done_marker='SYSBENCH_''DONE'

work=$(mktemp -d /tmp/sysbench.XXXXXX)
trap 'if [ -n "$work" ]; then rm -rf "$work"; fi' EXIT
url='${sessionFile:share/sysbench.tar.gz}'
attempt=1
while ! wget -T 30 -O "$work/bundle.part" "$url"; do
    [ "$attempt" -lt 6 ] || exit 1
    attempt=$((attempt + 1))
    sleep 5
done
mv "$work/bundle.part" "$work/bundle.tar.gz"
SYSBENCH_BUNDLE_SHA256=$(sha256sum "$work/bundle.tar.gz" | cut -d ' ' -f 1)
export SYSBENCH_BUNDLE_SHA256
mkdir "$work/tools"
tar -xzf "$work/bundle.tar.gz" -C "$work/tools"

if [ "$bench_mode" = 1 ]; then
    if sh "$work/tools/run.sh" board >"$work/run.log" 2>&1; then
        run_status=0
    else
        run_status=$?
    fi
    emit_run_log() {
        grep -Fvx "$done_marker" "$work/run.log" || true
    }
    [ "$run_status" -eq 0 ] || {
        emit_run_log
        exit "$run_status"
    }
    done_count=$(grep -Fxc "$done_marker" "$work/run.log" || true)
    [ "$done_count" -eq 1 ] || {
        emit_run_log
        exit 1
    }
    emit_run_log
    rm -rf "$work" || exit 1
    work=
    printf '%s\n' "$done_marker"
else
    sh "$work/tools/run.sh" board
fi
SYSBENCH_SCRIPT
status=$?
if [ "$status" -ne 0 ]; then
    printf '\nSYSBENCH_%s\n' BOARD_FAILED
    exit "$status"
fi
