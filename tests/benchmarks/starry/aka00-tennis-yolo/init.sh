#!/bin/sh
# The Starry app-board runner merges the board config prelude before this
# file and treats its console output as the whole benchmark evidence. The
# validator therefore comes from the deploy archive that CI built from this
# checkout, not from the binary preinstalled in the persistent rootfs: an
# outdated preinstalled validator printed per-image timing lines but no
# `AKARS_TENNIS_BENCH_RESULT` summary, which silently turned a stale smoke run
# into a "benchmark" result.
set -u

bench_failed='STARRY_AKA00_TENNIS_BENCH_''FAILED'
bench_passed='STARRY_AKA00_TENNIS_BENCH_''PASSED'
bench_os=${TG_BENCH_OS:-}
case "$bench_os" in
  ''|linux|starry) ;;
  *)
    printf '\n%s reason=unsupported_bench_os\n' "$bench_failed"
    exit 1
    ;;
esac
bench_mode=0
[ -z "$bench_os" ] || bench_mode=1

deploy_url="${AKARS_TENNIS_DEPLOY_URL:-}"
workdir="${AKARS_TENNIS_WORKDIR:-/tmp/akars-tennis-bench}"
archive="${AKARS_TENNIS_ARCHIVE:-/tmp/akars-tennis-deploy.tar}"
log="${AKARS_TENNIS_LOG:-/tmp/akars-tennis-bench.log}"
attempts="${AKARS_TENNIS_DOWNLOAD_ATTEMPTS:-20}"
retry_seconds="${AKARS_TENNIS_DOWNLOAD_RETRY_SECONDS:-2}"
warmup="${AKARS_TENNIS_WARMUP:-1}"
repeat="${AKARS_TENNIS_REPEAT:-5}"

# The fixed validation set is committed with three images, so the benchmark
# aggregation must report exactly `repeat * 3` samples.
expected_images=3
samples=$((repeat * expected_images))
model_rel=model/yolov8n_tennis_v2.cvimodel
images_rel=validation/images.txt
expected_rel=validation/expected.txt
run_root=
verdict_printed=0

cleanup_run_root() {
  if [ -n "$run_root" ]; then
    cd / 2>/dev/null || :
    rm -rf "$run_root"
    cleanup_status=$?
    run_root=
    return "$cleanup_status"
  fi
  return 0
}

failed() {
  failure_reason=$1
  if [ "$bench_mode" = 1 ] && ! cleanup_run_root; then
    failure_reason="${failure_reason}_cleanup_failed"
  fi
  verdict_printed=1
  printf '\n%s reason=%s\n' "$bench_failed" "$failure_reason"
  exit 1
}

finish_run() {
  status=$?
  trap - EXIT HUP INT TERM
  if [ -n "$run_root" ] && ! cleanup_run_root; then
    printf '\n%s reason=cleanup_failed\n' "$bench_failed"
    verdict_printed=1
    status=1
  fi
  if [ "$verdict_printed" != 1 ]; then
    printf '\n%s reason=unexpected_exit\n' "$bench_failed"
    verdict_printed=1
    [ "$status" -ne 0 ] || status=1
  fi
  exit "$status"
}

if [ "$bench_mode" = 1 ]; then
  trap finish_run EXIT
  trap 'exit 1' HUP INT TERM
fi

[ -n "$deploy_url" ] || failed missing_deploy_url
[ "$warmup" -gt 0 ] || failed "invalid_warmup=$warmup"
[ "$repeat" -gt 0 ] || failed "invalid_repeat=$repeat"

if [ "$bench_mode" = 1 ]; then
  run_root=$(mktemp -d "${TMPDIR:-/tmp}/akars-tennis-bench.XXXXXX") ||
    failed workdir_create
  workdir=$run_root
  archive="${run_root%/}/deploy.tar"
  log="${run_root%/}/bench.log"
  if [ "$bench_os" = linux ]; then
    [ -e /dev/cvi-tpu0 ] || failed tpu_device_missing
    [ -r /dev/cvi-tpu0 ] && [ -w /dev/cvi-tpu0 ] ||
      failed tpu_device_permission_denied
  fi
else
  rm -rf "$workdir" "$archive"
  mkdir -p "$workdir" || failed workdir_create
fi

# The board only gets its address after boot, so retry the download with a
# bound instead of assuming the network is already usable. A download is only
# accepted once the archive is readable as a tar, so a transfer cut off by
# `--max-time` is retried instead of being extracted as a partial file.
attempt=1
ready=0
while [ "$attempt" -le "$attempts" ]; do
  rm -f "$archive"
  if command -v wget >/dev/null 2>&1; then
    wget -T 30 -O "$archive" "$deploy_url" || true
  elif command -v curl >/dev/null 2>&1; then
    curl --connect-timeout 5 --max-time 120 -fsSL "$deploy_url" -o "$archive" || true
  else
    failed wget_or_curl_missing
  fi
  if [ -s "$archive" ] && tar -tf "$archive" >/dev/null 2>&1; then
    ready=1
    break
  fi
  echo "akars-tennis: waiting for session deploy archive attempt=$attempt/$attempts"
  attempt=$((attempt + 1))
  if [ "$attempt" -le "$attempts" ] && [ "$retry_seconds" -gt 0 ]; then
    sleep "$retry_seconds"
  fi
done
[ "$ready" = 1 ] || failed deploy_download

tar -xf "$archive" -C "$workdir" || failed deploy_extract
rm -f "$archive"

[ -x "$workdir/akars-tennis-validator" ] || failed validator_missing
[ -d "$workdir/lib" ] || failed runtime_libraries_missing
[ -s "$workdir/$model_rel" ] || failed model_missing
[ -s "$workdir/$images_rel" ] || failed image_list_missing
[ -s "$workdir/$expected_rel" ] || failed expected_missing

cd "$workdir" || failed workdir_missing
export LD_LIBRARY_PATH="$workdir/lib:${LD_LIBRARY_PATH:-}"

./akars-tennis-validator \
  "$model_rel" \
  "$images_rel" \
  "$expected_rel" \
  --classes 1 \
  --conf 0.5 \
  --iou 0.5 \
  --warmup "$warmup" \
  --repeat "$repeat" >"$log" 2>&1
status=$?
cat "$log"

[ "$status" = 0 ] || failed "validator_status=$status"
grep -E -q "^AKARS_TENNIS_VALIDATE_PASS images=${expected_images}[[:space:]]*$" "$log" ||
  failed validate_marker
# The aggregation is the benchmark result: without it the run proved only the
# single-pass smoke path.
grep -E -q "^AKARS_TENNIS_BENCH_RESULT .*measured_runs=${repeat} images=${expected_images} samples=${samples} " "$log" ||
  failed bench_result_marker

if [ "$bench_mode" = 1 ]; then
  if ! cleanup_run_root; then
    verdict_printed=1
    printf '\n%s reason=cleanup_failed\n' "$bench_failed"
    exit 1
  fi
  verdict_printed=1
fi
printf '\n%s\n' "$bench_passed"
