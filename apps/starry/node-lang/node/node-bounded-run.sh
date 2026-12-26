#!/bin/sh
# node-bounded-run.sh — shared POSIX shell bounded-command helpers for
# node-lang test scripts (sourced by node-cli-carpet.sh and
# node-watch-service-restart.sh).
#
# Intentionally side-effect free: defines only TIMEOUT_S, have_timeout, and
# bounded execution helpers (run, runrc, run_split, node_bounded_is_timeout_rc,
# node_bounded_require_tools). Does not install traps, create directories, or
# execute tests.

TIMEOUT_S="${TIMEOUT_S:-180}"
have_timeout=0
if command -v timeout >/dev/null 2>&1; then have_timeout=1; fi

# node_bounded_is_timeout_rc <rc>
# Returns 0 when <rc> indicates a timeout kill under GNU timeout (124 / 137)
# or BusyBox timeout (143 / 137).
node_bounded_is_timeout_rc() {
  case "${1:-}" in
    124|137|143) return 0 ;;
    *) return 1 ;;
  esac
}

# node_bounded_require_tools <cmd>...
# Verifies every required command exists in PATH; prints missing names to
# stderr and returns 1 if any is missing.
node_bounded_require_tools() {
  missing=""
  for _t in "$@"; do
    if ! command -v "$_t" >/dev/null 2>&1; then
      missing="$missing $_t"
    fi
  done
  if [ -n "$missing" ]; then
    echo "FATAL: missing required tool(s):$missing" >&2
    return 1
  fi
  return 0
}

# run [secs] [--] <cmd> [args...]
# Runs <cmd> under `timeout -k 2 <secs>` with stdin from /dev/null, capturing
# combined stdout+stderr in $RUN_OUT, exit code in $RUN_RC, and timeout flag
# in $RUN_TIMED_OUT (1 if timed out / killed by timeout, else 0).
run() {
  local secs="$TIMEOUT_S"
  case "${1:-}" in ''|*[!0-9]*) ;; *) secs="$1"; shift ;; esac
  if [ "${1:-}" = "--" ]; then shift; fi
  case "$secs" in ''|*[!0-9]*) secs=1 ;; esac
  [ "$secs" -ge 1 ] 2>/dev/null || secs=1
  if [ "$have_timeout" = "1" ]; then
    RUN_OUT="$(timeout -k 2 "$secs" "$@" </dev/null 2>&1)"; RUN_RC=$?
  else
    RUN_OUT="$("$@" </dev/null 2>&1)"; RUN_RC=$?
  fi
  RUN_TIMED_OUT=0
  if node_bounded_is_timeout_rc "$RUN_RC"; then
    RUN_TIMED_OUT=1
    RUN_OUT="${RUN_OUT}
[TIMEOUT after ${secs}s]"
  fi
  return 0
}

# runrc [secs] [--] <cmd> [args...]
# Like run(), but discards stdout+stderr to /dev/null. Sets $RUN_RC and
# $RUN_TIMED_OUT.
runrc() {
  local secs="$TIMEOUT_S"
  case "${1:-}" in ''|*[!0-9]*) ;; *) secs="$1"; shift ;; esac
  if [ "${1:-}" = "--" ]; then shift; fi
  case "$secs" in ''|*[!0-9]*) secs=1 ;; esac
  [ "$secs" -ge 1 ] 2>/dev/null || secs=1
  if [ "$have_timeout" = "1" ]; then
    timeout -k 2 "$secs" "$@" </dev/null >/dev/null 2>&1; RUN_RC=$?
  else
    "$@" </dev/null >/dev/null 2>&1; RUN_RC=$?
  fi
  RUN_TIMED_OUT=0
  if node_bounded_is_timeout_rc "$RUN_RC"; then
    RUN_TIMED_OUT=1
  fi
  return 0
}

# run_split <secs> <stdout_file> <stderr_file> [--] <cmd> [args...]
# Runs <cmd> under `timeout -k 2 <secs>` with stdin from /dev/null, writing
# stdout and stderr to separate files. Sets $RUN_RC and $RUN_TIMED_OUT.
run_split() {
  local secs="$1" out_f="$2" err_f="$3"
  shift 3
  if [ "${1:-}" = "--" ]; then shift; fi
  case "$secs" in ''|*[!0-9]*) secs=1 ;; esac
  [ "$secs" -ge 1 ] 2>/dev/null || secs=1
  if [ "$have_timeout" = "1" ]; then
    timeout -k 2 "$secs" "$@" </dev/null >"$out_f" 2>"$err_f"; RUN_RC=$?
  else
    "$@" </dev/null >"$out_f" 2>"$err_f"; RUN_RC=$?
  fi
  RUN_TIMED_OUT=0
  if node_bounded_is_timeout_rc "$RUN_RC"; then
    RUN_TIMED_OUT=1
  fi
  return 0
}
