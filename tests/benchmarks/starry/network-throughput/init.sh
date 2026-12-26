#!/bin/sh

network_failed='STARRY_NETWORK_BENCH_''FAILED'
network_passed='STARRY_NETWORK_BENCH_''PASSED'
bench_os=${TG_BENCH_OS:-}
case "$bench_os" in
  ''|linux|starry) ;;
  *)
    echo "$network_failed"
    exit 1
    ;;
esac
bench_mode=0
[ -z "$bench_os" ] || bench_mode=1

bootstrap_url=${STARRY_NETWORK_BENCH_BOOTSTRAP_URL:-}
bootstrap=/tmp/network-bench-bootstrap.sh
work_root=
verdict_printed=0

finish_run() {
  status=$?
  trap - EXIT HUP INT TERM
  if [ -n "$work_root" ]; then
    if ! rm -rf "$work_root"; then
      printf '\n%s\n' "$network_failed"
      verdict_printed=1
      status=1
    fi
    work_root=
  fi
  if [ "$verdict_printed" != 1 ]; then
    printf '\n%s\n' "$network_failed"
    verdict_printed=1
    [ "$status" -ne 0 ] || status=1
  fi
  exit "$status"
}

if [ "$bench_mode" = 1 ]; then
  [ -n "$bootstrap_url" ] || {
    echo "$network_failed"
    exit 1
  }
  work_root=$(mktemp -d "${TMPDIR:-/tmp}/network-bench.XXXXXX") || {
    echo "$network_failed"
    exit 1
  }
  bootstrap="${work_root%/}/bootstrap.sh"
  export STARRY_NETWORK_BENCH_WORKDIR="$work_root"
  export STARRY_NETWORK_BENCH_DEFER_PASSED=1
  export STARRY_NETWORK_BENCH_DEFER_FAILED=1
  trap finish_run EXIT
  trap 'exit 1' HUP INT TERM
fi

ready=0
attempt=1
while [ "$attempt" -le 30 ]; do
    if [ -n "$bootstrap_url" ] &&
        { { command -v wget >/dev/null 2>&1 &&
            wget -q -T 5 -O "$bootstrap" "$bootstrap_url"; } ||
          { command -v curl >/dev/null 2>&1 &&
            curl --connect-timeout 2 --max-time 5 -fsS "$bootstrap_url" -o "$bootstrap"; }; } &&
        [ -s "$bootstrap" ]; then ready=1; break; fi
    sleep 1
    attempt=$((attempt + 1))
done

if [ "$bench_mode" = 0 ]; then
  if [ "$ready" = 1 ]; then
    sh "$bootstrap"
  else
    echo "$network_failed"
  fi
  exit $?
fi

if [ "$ready" != 1 ]; then
  exit 1
fi
run_status=0
sh "$bootstrap" || run_status=$?
cleanup_failed=0
rm -rf "$work_root" || cleanup_failed=1
work_root=
if [ "$run_status" -eq 0 ] && [ "$cleanup_failed" -eq 0 ] && sync; then
  verdict_printed=1
  printf '\n%s\n' "$network_passed"
  exit 0
fi
verdict_printed=1
printf '\n%s\n' "$network_failed"
exit 1
