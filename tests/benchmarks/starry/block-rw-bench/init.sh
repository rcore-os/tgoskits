#!/bin/sh

bench_error='block-rw-bench: err''or:'
bench_os=${TG_BENCH_OS:-}
case "$bench_os" in
  ''|linux|starry) ;;
  *)
    printf '%s unsupported TG_BENCH_OS=%s\n' "$bench_error" "$bench_os" >&2
    exit 1
    ;;
esac
bench_mode=0
[ -z "$bench_os" ] || bench_mode=1

url='${sessionFile:usr/bin/block-rw-bench}'
program="${BLOCK_RW_BENCH_PROGRAM:-/tmp/block-rw-bench}"
download="${program}.part"
helper_log="${program}.log"
staged_program="${BLOCK_RW_BENCH_STAGED_PROGRAM:-/usr/local/libexec/block-rw-bench}"
workdir="${BLOCK_RW_BENCH_WORKDIR:-/root/block-rw-bench}"
download_attempts="${BLOCK_RW_BENCH_DOWNLOAD_ATTEMPTS:-6}"
download_retry_seconds="${BLOCK_RW_BENCH_DOWNLOAD_RETRY_SECONDS:-5}"
helper_program=
helper_ready=0
helper_passed=0
run_root=
verdict_printed=0

export BLOCK_RW_BENCH_ROOT_DEVICE="${BLOCK_RW_BENCH_ROOT_DEVICE:-}"
export BLOCK_RW_BENCH_CONTROLLER="${BLOCK_RW_BENCH_CONTROLLER:-}"
if [ "$bench_mode" = 1 ] && [ -z "${BLOCK_RW_BENCH_SUCCESS_MARKER:-}" ]; then
  printf '%s BLOCK_RW_BENCH_SUCCESS_MARKER is required\n' "$bench_error" >&2
  exit 1
fi
if [ -z "${BLOCK_RW_BENCH_SUCCESS_MARKER:-}" ]; then
  BLOCK_RW_BENCH_SUCCESS_MARKER='BLOCK_RW_BENCH_''PASSED'
fi
export BLOCK_RW_BENCH_SUCCESS_MARKER
export BLOCK_RW_BENCH_MAX_TRANSFER_BYTES="${BLOCK_RW_BENCH_MAX_TRANSFER_BYTES:-}"
marker="${BLOCK_RW_BENCH_SUCCESS_MARKER%_PASSED}_SESSION"

cleanup_run_root() {
  if [ -n "$run_root" ]; then
    rm -rf "$run_root" || return 1
    run_root=
  fi
  return 0
}

finish_run() {
  status=$?
  trap - EXIT HUP INT TERM
  if [ "$verdict_printed" != 1 ]; then
    if ! cleanup_run_root; then
      printf '%s failed to clean benchmark run directory\n' "$bench_error" >&2
    fi
    printf '\n%s\n' "${marker}_FAILED"
    verdict_printed=1
    [ "$status" -ne 0 ] || status=1
  fi
  exit "$status"
}

resolve_verified_root_alias() {
  configured_source=$1
  case "$configured_source" in
    PARTLABEL=*)
      alias_name=${configured_source#PARTLABEL=}
      alias_path="/dev/disk/by-partlabel/$alias_name"
      ;;
    LABEL=*)
      alias_name=${configured_source#LABEL=}
      alias_path="/dev/disk/by-label/$alias_name"
      ;;
    UUID=*)
      alias_name=${configured_source#UUID=}
      alias_path="/dev/disk/by-uuid/$alias_name"
      ;;
    *) return 0 ;;
  esac
  [ -r /proc/mounts ] || return 0
  root_mount_source=
  while read -r mount_source mount_point mount_rest; do
    if [ "$mount_point" = / ]; then
      root_mount_source=$mount_source
      break
    fi
  done < /proc/mounts
  [ -n "$root_mount_source" ] || return 0
  [ "$root_mount_source" = "$configured_source" ] && return 0
  [ -e "$alias_path" ] || return 0
  alias_target=$(readlink -f "$alias_path" 2>/dev/null) || return 0
  mount_target=$(readlink -f "$root_mount_source" 2>/dev/null) || return 0
  [ -n "$alias_target" ] && [ "$alias_target" = "$mount_target" ] || return 0
  [ -b "$alias_target" ] || return 0
  printf '%s\n' "$alias_target"
}

if [ "$bench_mode" = 1 ]; then
  [ -n "$BLOCK_RW_BENCH_CONTROLLER" ] || {
    printf '%s BLOCK_RW_BENCH_CONTROLLER is required\n' "$bench_error" >&2
    exit 1
  }
  [ -n "$BLOCK_RW_BENCH_MAX_TRANSFER_BYTES" ] || {
    printf '%s BLOCK_RW_BENCH_MAX_TRANSFER_BYTES is required\n' "$bench_error" >&2
    exit 1
  }
  [ -n "$BLOCK_RW_BENCH_ROOT_DEVICE" ] || {
    printf '%s BLOCK_RW_BENCH_ROOT_DEVICE is required\n' "$bench_error" >&2
    exit 1
  }
  trap finish_run EXIT
  trap 'exit 1' HUP INT TERM

  if [ "$bench_os" = linux ]; then
    # Resolve an alias only when /dev/disk proves it names the mounted root
    # block device; Rust still validates the resolved expectation.
    resolved_root_device=$(resolve_verified_root_alias "$BLOCK_RW_BENCH_ROOT_DEVICE")
    if [ -n "$resolved_root_device" ]; then
      BLOCK_RW_BENCH_ROOT_DEVICE=$resolved_root_device
      export BLOCK_RW_BENCH_ROOT_DEVICE
    fi
    home_dir=${HOME:-}
    case "$home_dir" in
      /*) ;;
      *)
        printf '%s HOME must be an absolute path\n' "$bench_error" >&2
        exit 1
        ;;
    esac
    [ -d "$home_dir" ] && [ -w "$home_dir" ] || {
      printf '%s HOME %s is not a writable directory\n' "$bench_error" "$home_dir" >&2
      exit 1
    }
    root_device_id=$(stat -c %d / 2>/dev/null) || {
      printf '%s failed to inspect root filesystem\n' "$bench_error" >&2
      exit 1
    }
    home_device_id=$(stat -c %d "$home_dir" 2>/dev/null) || {
      printf '%s failed to inspect HOME filesystem\n' "$bench_error" >&2
      exit 1
    }
    [ "$home_device_id" = "$root_device_id" ] || {
      printf '%s HOME %s is not on the Linux root filesystem\n' \
        "$bench_error" "$home_dir" >&2
      exit 1
    }
    run_root=$(mktemp -d "${home_dir%/}/block-rw-bench.XXXXXX") || {
      printf '%s failed to create an exclusive directory under HOME\n' "$bench_error" >&2
      exit 1
    }
    run_device_id=$(stat -c %d "$run_root" 2>/dev/null) || {
      printf '%s failed to inspect benchmark directory\n' "$bench_error" >&2
      exit 1
    }
    [ "$run_device_id" = "$root_device_id" ] || {
      printf '%s benchmark directory is not on the root filesystem\n' "$bench_error" >&2
      exit 1
    }
  else
    run_parent=${BLOCK_RW_BENCH_WORKDIR:-${HOME:-${TMPDIR:-/tmp}}}
    case "$run_parent" in
      /*) ;;
      *)
        printf '%s benchmark workdir must be absolute\n' "$bench_error" >&2
        exit 1
        ;;
    esac
    mkdir -p "$run_parent" || {
      printf '%s failed to create %s\n' "$bench_error" "$run_parent" >&2
      exit 1
    }
    run_root=$(mktemp -d "${run_parent%/}/block-rw-bench.XXXXXX") || {
      printf '%s failed to create benchmark run directory\n' "$bench_error" >&2
      exit 1
    }
  fi

  program="${run_root%/}/block-rw-bench"
  download="${program}.part"
  helper_log="${program}.log"
  workdir="${run_root%/}/work"
fi

if [ "$bench_mode" = 0 ]; then
  echo "block-rw-bench: root_device=$BLOCK_RW_BENCH_ROOT_DEVICE controller=$BLOCK_RW_BENCH_CONTROLLER"
  request_bytes="${BLOCK_RW_BENCH_REQUEST_BYTES:-none}"
  max_transfer_bytes="${BLOCK_RW_BENCH_MAX_TRANSFER_BYTES:-default}"
  boundary_coverage=full
  case "${BLOCK_RW_BENCH_SKIP_BOUNDARY_CASES:-false}" in
    1|true|yes) boundary_coverage=partial ;;
  esac
  echo "block-rw-bench: io_model=buffered-file write_scope=write-syscalls fsync=${BLOCK_RW_BENCH_FSYNC:-true} request_bytes=${request_bytes} max_transfer_bytes=${max_transfer_bytes} boundary_coverage=${boundary_coverage} drop_caches=${BLOCK_RW_BENCH_DROP_CACHES:+true} boundary=full-file-stack-not-raw-request-latency"
fi

if [ "$bench_mode" = 0 ]; then
  rm -f "$download" "$helper_log"
  if [ "$program" != "$staged_program" ]; then
    rm -f "$program"
  fi
fi

case "$download_attempts" in
  ''|*[!0-9]*|0) download_attempts=0 ;;
esac
case "$download_retry_seconds" in
  ''|*[!0-9]*) download_retry_seconds=0 ;;
esac

attempt=1
while [ "$attempt" -le "$download_attempts" ]; do
  rm -f "$download" || break
  if {
    if command -v curl >/dev/null 2>&1; then
      curl --connect-timeout 10 --max-time 30 -fsSL "$url" -o "$download"
    elif command -v wget >/dev/null 2>&1; then
      wget -T 30 -O "$download" "$url"
    else
      break
    fi
  } && [ -s "$download" ]; then
    helper_ready=1
    echo "block-rw-bench: helper=session-http attempt=$attempt"
    break
  fi
  attempt=$(( attempt + 1 ))
  if [ "$attempt" -le "$download_attempts" ] && [ "$download_retry_seconds" -gt 0 ]; then
    sleep "$download_retry_seconds"
  fi
done
if [ "$helper_ready" = "1" ] &&
  mv "$download" "$program" &&
  chmod +x "$program"; then
  helper_program="$program"
else
  helper_ready=0
  rm -f "$download"
fi
if [ "$helper_ready" = "0" ] && [ "$bench_mode" = 0 ] &&
  [ "${BLOCK_RW_BENCH_REQUIRE_SESSION:-0}" = 0 ] && [ -s "$staged_program" ]; then
  helper_program="$staged_program"
  helper_ready=1
  echo "block-rw-bench: helper=linux-staged-fallback"
fi

if [ "$helper_ready" = "1" ] &&
  mkdir -p "$workdir"; then
  export BLOCK_RW_BENCH_WORKDIR="$workdir"
  if "$helper_program" >"$helper_log" 2>&1 &&
    grep -Fqx -e "$BLOCK_RW_BENCH_SUCCESS_MARKER" "$helper_log"; then
    helper_passed=1
  fi
  # The board runner ends the session on this marker, so keep the helper's
  # copy in its log and emit the serial verdict only after the final sync.
  grep -Fvx -e "$BLOCK_RW_BENCH_SUCCESS_MARKER" "$helper_log"
fi

if [ "$bench_mode" = 1 ]; then
  cleanup_failed=0
  cleanup_run_root || cleanup_failed=1
  if [ "$helper_passed" = "1" ] && [ "$cleanup_failed" = 0 ] && sync; then
    verdict_printed=1
    printf '\n%s\n' "$BLOCK_RW_BENCH_SUCCESS_MARKER"
    exit 0
  fi
  if [ "$cleanup_failed" = 1 ]; then
    printf '%s failed to clean benchmark run directory\n' "$bench_error" >&2
  fi
  verdict_printed=1
  printf '\n%s\n' "${marker}_FAILED"
  exit 1
fi

if [ "$helper_passed" = "1" ] && sync; then
  printf '\n%s\n' "$BLOCK_RW_BENCH_SUCCESS_MARKER"
else
  printf '\n%s\n' "${marker}_FAILED"
fi
