#!/bin/sh

session_asset_failed='UVC_SESSION_ASSET_''FAILED'
cleanup_failed_marker='UVC_CLEANUP_''FAILED'
helper_failed='UVC_HELPER_''FAILED'
frame_validation_failed='UVC_FRAME_VALIDATION_''FAILED'
bench_os=${TG_BENCH_OS:-}
case "$bench_os" in
  ''|linux|starry) ;;
  *)
    printf '\n%s\n' "$session_asset_failed"
    exit 1
    ;;
esac
bench_mode=0
[ -z "$bench_os" ] || bench_mode=1

url='${sessionFile:usr/bin/uvc-fps}'
download_attempts=12
download_retry_seconds=5
run_root=
frames_dir=
verdict_printed=0

cleanup_run_root() {
  if [ -n "$run_root" ]; then
    rm -rf "$run_root"
    cleanup_status=$?
    run_root=
    return "$cleanup_status"
  fi
  return 0
}

finish_run() {
  status=$?
  trap - EXIT HUP INT TERM
  if [ "$verdict_printed" != 1 ]; then
    if ! cleanup_run_root; then
      printf '\n%s\n' "$cleanup_failed_marker"
      status=1
    fi
    if [ "$verdict_printed" != 1 ]; then
      printf '\n%s\n' "$session_asset_failed"
      verdict_printed=1
      [ "$status" -ne 0 ] || status=1
    fi
  fi
  exit "$status"
}

fail_with_cleanup() {
  failure_marker=$1
  failure_status=$2
  if ! cleanup_run_root; then
    printf '\n%s\n' "$cleanup_failed_marker"
  fi
  verdict_printed=1
  printf '\n%s\n' "$failure_marker"
  exit "$failure_status"
}

if [ "$bench_mode" = 1 ]; then
  trap finish_run EXIT
  trap 'exit 1' HUP INT TERM
  run_root=$(mktemp -d "${TMPDIR:-/tmp}/uvc-fps.XXXXXX") ||
    fail_with_cleanup "$session_asset_failed" 1
  program="${run_root%/}/uvc-fps"
  download="${program}.part"
  frames_dir="${run_root%/}/frames"
else
  program=/tmp/uvc-fps
  download="${program}.part"
  frames_dir=/root/uvc-frames
  rm -f "$program" "$download"
fi

attempt=1
download_ready=0
while [ "$attempt" -le "$download_attempts" ]; do
  rm -f "$download" || break
  if {
    if command -v curl >/dev/null 2>&1; then
      curl --connect-timeout 10 --max-time 30 -fsSL "$url" -o "$download"
    else
      wget -T 30 -O "$download" "$url"
    fi
  } && [ -s "$download" ]; then
    download_ready=1
    break
  fi
  echo "uvc-fps: waiting for session asset attempt=$attempt/$download_attempts"
  attempt=$((attempt + 1))
  if [ "$attempt" -le "$download_attempts" ]; then
    sleep "$download_retry_seconds"
  fi
done
if [ "$download_ready" = 0 ]; then
  rm -f "$download"
  if [ "$bench_mode" = 1 ]; then
    fail_with_cleanup "$session_asset_failed" 1
  fi
  printf '\n%s%s\n' 'UVC_SESSION_ASSET_' 'FAILED'
  exit 1
fi
if ! mv "$download" "$program" || ! chmod +x "$program"; then
  if [ "$bench_mode" = 1 ]; then
    fail_with_cleanup "$session_asset_failed" 1
  fi
  printf '\n%s%s\n' 'UVC_SESSION_ASSET_' 'FAILED'
  exit 1
fi

if [ "$bench_mode" = 1 ]; then
  mkdir -p "$frames_dir" ||
    fail_with_cleanup "$session_asset_failed" 1
else
  rm -rf /root/uvc-frames
  mkdir -p /root/uvc-frames
fi
sleep 5
# Linux uvcvideo does not expose the raw descriptor bitrate used by
# libuvc's minimum-data selection. Request the board camera's matching mode.
# The paired report rejects any difference in format, size, rate or interval.
if [ "$bench_os" = linux ]; then
  set -- --width 160 --height 120 --fps 10
else
  set -- --auto-min-data
fi
if "$program" --device 0 --format mjpeg "$@" --interval-sec 1 \
  --duration-sec 3 --restart-rounds 3 --save-dir "$frames_dir" --save-last \
  --max-saved 1; then
  helper_status=0
else
  helper_status=$?
fi
if [ "$helper_status" -ne 0 ]; then
  if [ "$bench_mode" = 1 ]; then
    fail_with_cleanup "$helper_failed exit=$helper_status" "$helper_status"
  fi
  printf '\n%s%s exit=%s\n' 'UVC_HELPER_' 'FAILED' "$helper_status"
  exit "$helper_status"
fi
if [ "$bench_mode" = 1 ]; then
  sync || fail_with_cleanup "$cleanup_failed_marker" 1
else
  sync
fi
ls -l "$frames_dir"
set -- "$frames_dir"/frame-*.jpg
if [ "$#" -ne 1 ] || [ ! -s "$1" ]; then
  if [ "$bench_mode" = 1 ]; then
    fail_with_cleanup "$frame_validation_failed" 1
  fi
  printf '\n%s%s\n' 'UVC_FRAME_VALIDATION_' 'FAILED'
  exit 1
fi

if [ "$bench_mode" = 1 ]; then
  if ! cleanup_run_root || ! sync; then
    printf '\n%s\n' "$cleanup_failed_marker"
    verdict_printed=1
    exit 1
  fi
  verdict_printed=1
fi
printf '\n%s%s\n' 'UVC_ENDPOINT_' 'LIFECYCLE_OK'
