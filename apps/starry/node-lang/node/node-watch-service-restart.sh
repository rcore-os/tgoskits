#!/bin/sh
# node-watch-service-restart.sh — verify `node --watch` hands a listening
# service from an old child process to a new child on the same port.
#
# Scenario (driven against watch-service-target.cjs, a persistent HTTP server):
#   1. start `node --watch` once in its own session/process group (setsid);
#      two requests to the real connection prove the service is alive and
#      stable (V1, same child pid, same port);
#   2. edit the entry file's marker V1 -> V2 in place while it is listening
#      — never kill the old child by hand, never start a second watcher; a
#      new connection to the SAME address:port must serve V2 with a DIFFERENT
#      child pid, on the same port (exclusive bind: a second bind attempt must
#      fail with EADDRINUSE);
#   3. the old child pid must actually exit — recorded as a separate
#      observation with its own evidence (port reuse and process exit are two
#      different facts).
#
# A control group performs the same steps WITHOUT editing the file and must
# never observe V2 (guards against false positives).
#
# Ownership & cleanup guarantees:
#   - Sources shared bounded-command helpers from node-bounded-run.sh
#     (run/runrc/run_split backed by `timeout -k 2`) and fails fast if required
#     tools or /proc are missing.
#   - Starts each group's watcher in an independent session/process group
#     (setsid) with a unique per-group work directory and exported
#     WATCHSRV_OWNER_TOKEN, tracking run-owned processes from startup across
#     the process tree, process group, exact fixed-string environ token, and
#     exact fixed-string workdir cmdline (never signaling the driver, init,
#     or unrelated processes).
#   - Preserves ownership evidence before stopping the watcher (preventing
#     orphan loss after reparenting), stops the watcher first to prevent
#     respawning, then cleans all verified run-owned child processes via
#     SIGTERM -> bounded wait -> SIGKILL -> bounded wait (with wait on direct
#     children) and verifies both zero active/unknown run-owned processes and
#     a real bounded TCP bind probe proving the port is FREE before removing
#     the temp directory, starting the next group, or printing TEST PASSED.
#   - Preserves diagnostic logs and the work directory on cleanup failure and
#     never masks CLEANUP_FAIL or starts the next group after cleanup failure.
#
# POSIX sh / busybox compatible: runs unchanged on the Linux host and inside
# the StarryOS guest. Budgets: driver defaults are 90s (Linux runs keep them);
# the no-KVM StarryOS config raises start/restart waits to 240s.
set -u

SCRIPT_DIR="$(CDPATH= cd -- "$(dirname -- "$0")" 2>/dev/null && pwd)"
if [ -z "$SCRIPT_DIR" ] || [ ! -r "$SCRIPT_DIR/node-bounded-run.sh" ]; then
  echo "FATAL: missing shared helper node-bounded-run.sh beside $0" >&2
  echo "TEST FAILED"
  exit 2
fi
. "$SCRIPT_DIR/node-bounded-run.sh"

NODE="${NODE:-/usr/bin/node}"
TARGET_SOURCE="${TARGET_SOURCE:-/usr/bin/watch-service-target.cjs}"
WORK_ROOT="${WORK_ROOT:-/tmp}"
LOG_DIR="${LOG_DIR:-}"
START_TIMEOUT="${START_TIMEOUT:-90}"
RESTART_TIMEOUT="${RESTART_TIMEOUT:-90}"
QUIET_SECS="${QUIET_SECS:-8}"
OLD_PID_TIMEOUT="${OLD_PID_TIMEOUT:-30}"
REAP_TIMEOUT="${REAP_TIMEOUT:-15}"
KILL_GRACE_TIMEOUT="${KILL_GRACE_TIMEOUT:-4}"
CLEANUP_TIMEOUT="${CLEANUP_TIMEOUT:-30}"
REQ_TIMEOUT="${REQ_TIMEOUT:-8}"
BIND_TIMEOUT="${BIND_TIMEOUT:-8}"
WATCHER_TERM_WAIT="${WATCHER_TERM_WAIT:-5}"
# Node version self-check budget. Kept separate from START_TIMEOUT/RESTART_TIMEOUT
# on purpose: the guest startup budget (90s Linux / 240s StarryOS) governs waiting
# for the service to answer, while this governs a single bounded `node -p` call.
# The Linux default stays 10s. A no-KVM StarryOS guest may need a larger value,
# which the dedicated QEMU config passes explicitly instead of changing this default.
NODE_VER_TIMEOUT="${NODE_VER_TIMEOUT:-10}"
# Wall-clock budget for a single discover_owned_pids /proc walk (default 5s,
# unchanged). Overridable only so a controlled test can force a truncated scan;
# the guarantee that an incomplete final scan never reports verified_clean does
# not depend on this value.
DISCOVER_SCAN_BUDGET="${DISCOVER_SCAN_BUDGET:-5}"

WATCHER_PID=""
WATCHER_PGID=""
DRIVER_PGID=""
PID1=""
PID2=""
PORT=""
RUN_ID=""
OWNER_TOKEN=""
WORK=""
LOG=""
ERRLOG=""
TPL=""
TARGET=""
LAST_BODY=""
LAST_ERR=""
PROBE_OUT=""
GROUP=""
GROUP_STARTED=0
OWNED_PIDS=""
PASS_CHECKS=0
FAIL_CHECKS=0
CONTROL_RESULT="NOT_RUN"
FORMAL_RESULT="NOT_RUN"
EXIT_HANDLED=0
CLEANUP_RUNNING=0
CLEANUP_FAILED=0
DIAG_DUMPED=0
DISCOVER_SCAN_COMPLETE=1

say() { echo "WATCHSRV $*"; }
now() { date +%s; }
ok_check() { PASS_CHECKS=$((PASS_CHECKS + 1)); say "OK $*"; }
bad_check() { FAIL_CHECKS=$((FAIL_CHECKS + 1)); say "FAIL $*"; }

emit_results_and_verdict() {
  verdict="$1"
  total=$((PASS_CHECKS + FAIL_CHECKS))
  say "RESULTS: PASS=$PASS_CHECKS FAIL=$FAIL_CHECKS SKIP=0 TOTAL=$total"
  say "RESULT_SUMMARY control=$CONTROL_RESULT formal=$FORMAL_RESULT"
  if [ "$verdict" -eq 0 ] && [ "$FAIL_CHECKS" -eq 0 ] && [ "$CONTROL_RESULT" = "PASS" ] && [ "$FORMAL_RESULT" = "PASS" ] && [ "$CLEANUP_FAILED" -eq 0 ]; then
    echo "TEST PASSED"
    return 0
  fi
  echo "TEST FAILED"
  return 1
}

startup_fatal() {
  say "FAIL [INIT] $1"
  FAIL_CHECKS=$((FAIL_CHECKS + 1))
  emit_results_and_verdict 1
  EXIT_HANDLED=1
  exit 2
}

# Verify required runtime tools and /proc availability upfront.
if [ ! -d "/proc" ] || [ ! -r "/proc/self/stat" ]; then
  startup_fatal "/proc filesystem is not readable"
fi
if ! node_bounded_require_tools timeout setsid env kill grep sed cut tr date mktemp sleep; then
  startup_fatal "required tools missing (see FATAL line above)"
fi
if [ "$have_timeout" != "1" ]; then
  startup_fatal "timeout command not available for bounded execution"
fi
# Bounded node startup self-check: run `node -p` under the NODE_VER_TIMEOUT
# budget, then validate both the exit status and that the output really looks like
# a version string. A timeout, a non-zero exit, or empty/garbage output is a
# fatal INIT failure; the message states the budget actually used so a slow target
# can be diagnosed without guessing.
NODE_VER_BUDGET="$NODE_VER_TIMEOUT"
case "$NODE_VER_BUDGET" in ''|*[!0-9]*) NODE_VER_BUDGET=10 ;; esac
[ "$NODE_VER_BUDGET" -ge 1 ] 2>/dev/null || NODE_VER_BUDGET=10
NODE_VER_T0=$(now)
run "$NODE_VER_BUDGET" -- "$NODE" -p 'process.versions.node'
NODE_VER_ELAPSED=$(( $(now) - NODE_VER_T0 ))
if [ "$RUN_TIMED_OUT" = "1" ] || node_bounded_is_timeout_rc "$RUN_RC"; then
  startup_fatal "cannot execute node ($NODE) within ${NODE_VER_BUDGET}s: timed out after ${NODE_VER_ELAPSED}s rc=$RUN_RC out=[$RUN_OUT]"
fi
if [ "$RUN_RC" -ne 0 ] || [ -z "$RUN_OUT" ]; then
  startup_fatal "cannot execute node ($NODE) within ${NODE_VER_BUDGET}s: rc=$RUN_RC out=[$RUN_OUT]"
fi
NODE_VER=$(printf '%s\n' "$RUN_OUT" | tr -d '\r' | sed -n '1p')
# A usable version must start with a digit and contain at least one dot.
case "$NODE_VER" in
  [0-9]*.[0-9]*) ;;
  *) startup_fatal "node ($NODE) returned an unusable version within ${NODE_VER_BUDGET}s: rc=$RUN_RC out=[$RUN_OUT]" ;;
esac
if ! printf '%s\n' "$NODE_VER" | grep -Eq '^[0-9]+\.[0-9]+(\.[0-9]+)?'; then
  startup_fatal "node ($NODE) returned an unusable version within ${NODE_VER_BUDGET}s: rc=$RUN_RC out=[$RUN_OUT]"
fi
DRIVER_PGID=$(sed 's/.*) //' "/proc/$$/stat" 2>/dev/null | cut -d' ' -f3 || true)

# pid_state: "unobserved", "gone", "present:<state>" (Z = exited but not reaped),
# "present:no_proc_entry", or "present:?" (unknown — never treated as clean).
pid_state() {
  p="${1:-}"
  [ -n "$p" ] || { echo "unobserved"; return; }
  case "$p" in ''|*[!0-9]*) echo "unobserved"; return ;; esac
  if [ -d "/proc/$p" ]; then
    st=$(sed 's/.*) //' "/proc/$p/stat" 2>/dev/null | cut -d' ' -f1)
    if [ -n "$st" ]; then
      echo "present:$st"
    elif [ ! -d "/proc/$p" ] && ! env kill -0 "$p" 2>/dev/null; then
      echo "gone"
    else
      echo "present:?"
    fi
  elif env kill -0 "$p" 2>/dev/null; then
    echo "present:no_proc_entry"
  else
    echo "gone"
  fi
}

# pid_stat_ppid_pgrp <pid>: populates STAT_STATE, STAT_PPID, STAT_PGRP.
pid_stat_ppid_pgrp() {
  p="$1"
  STAT_STATE=""
  STAT_PPID=""
  STAT_PGRP=""
  if [ -r "/proc/$p/stat" ]; then
    _rest=$(sed 's/.*) //' "/proc/$p/stat" 2>/dev/null || true)
    STAT_STATE=$(printf '%s\n' "$_rest" | cut -d' ' -f1)
    STAT_PPID=$(printf '%s\n' "$_rest" | cut -d' ' -f2)
    STAT_PGRP=$(printf '%s\n' "$_rest" | cut -d' ' -f3)
  fi
}

# pid_env_has_token <pid>: exact fixed-line match of WATCHSRV_OWNER_TOKEN in /proc/<pid>/environ.
# Uses `2>/dev/null <` so dash suppresses permission-denied errors on other users' /proc entries.
pid_env_has_token() {
  p="$1"
  [ -n "$OWNER_TOKEN" ] || return 1
  [ -r "/proc/$p/environ" ] || return 1
  tr '\0' '\n' 2>/dev/null < "/proc/$p/environ" 2>/dev/null | grep -Fxq -- "WATCHSRV_OWNER_TOKEN=$OWNER_TOKEN"
}

# pid_cmd_has_work <pid>: exact fixed-string match of unique $WORK in /proc/<pid>/cmdline.
pid_cmd_has_work() {
  p="$1"
  [ -n "$WORK" ] || return 1
  [ -r "/proc/$p/cmdline" ] || return 1
  tr '\0' ' ' 2>/dev/null < "/proc/$p/cmdline" 2>/dev/null | grep -Fq -- "$WORK"
}

pid_in_owned_list() {
  target_p="$1"
  [ -n "$target_p" ] || return 1
  case " $OWNED_PIDS " in
    *" $target_p "*) return 0 ;;
    *) return 1 ;;
  esac
}

record_owned_pid() {
  p="$1"
  case "$p" in ''|*[!0-9]*) return ;; esac
  # Never record init or the driver itself (parenthesized: && / || are equal
  # precedence and left-associative in POSIX sh, so the unparenthesized form
  # would let pid 1 fall through).
  if [ "$p" = "1" ] || [ "$p" = "$$" ]; then return; fi
  if ! pid_in_owned_list "$p"; then
    OWNED_PIDS="${OWNED_PIDS:+$OWNED_PIDS }$p"
  fi
}

# is_owned_pid <pid>: strict ownership verification combining unique fixed-string
# identity proofs (WATCHSRV_OWNER_TOKEN in environ and/or literal $WORK in cmdline)
# with structural ownership (independent watcher PGID, parent lineage, or
# startup-tracked PID). Never matches driver $$, init (1), or unrelated tasks.
is_owned_pid() {
  p="$1"
  case "$p" in ''|*[!0-9]*) return 1 ;; esac
  if [ "$p" = "1" ] || [ "$p" = "$$" ]; then return 1; fi
  [ -n "$WORK" ] && [ -n "$OWNER_TOKEN" ] || return 1
  [ -d "/proc/$p" ] || return 1

  pid_stat_ppid_pgrp "$p"
  [ -n "$STAT_STATE" ] || return 1

  has_env=0
  has_cmd=0
  has_pgid=0
  has_parent=0
  was_recorded=0

  if pid_env_has_token "$p"; then has_env=1; fi
  if pid_cmd_has_work "$p"; then has_cmd=1; fi

  if [ -n "$WATCHER_PGID" ] && [ -n "$DRIVER_PGID" ] && [ "$WATCHER_PGID" != "$DRIVER_PGID" ] && [ "$STAT_PGRP" = "$WATCHER_PGID" ]; then
    has_pgid=1
  fi
  if [ -n "$WATCHER_PID" ] && [ "$p" = "$WATCHER_PID" ] && [ "$STAT_PPID" = "$$" ]; then
    has_parent=1
  elif [ -n "$WATCHER_PID" ] && [ "$STAT_PPID" = "$WATCHER_PID" ]; then
    has_parent=1
  elif [ -n "$STAT_PPID" ] && pid_in_owned_list "$STAT_PPID"; then
    has_parent=1
  fi
  if [ "$p" = "$WATCHER_PID" ] || [ "$p" = "$PID1" ] || [ "$p" = "$PID2" ] || pid_in_owned_list "$p"; then
    was_recorded=1
  fi

  # Must carry at least one exact fixed-string proof belonging to this group.
  if [ "$has_env" -eq 0 ] && [ "$has_cmd" -eq 0 ]; then
    return 1
  fi
  # Accept with dual fixed-string proof, or single fixed-string proof + structural/recording match.
  if [ "$has_env" -eq 1 ] && [ "$has_cmd" -eq 1 ]; then
    return 0
  fi
  if [ "$has_env" -eq 1 ] && { [ "$has_pgid" -eq 1 ] || [ "$has_parent" -eq 1 ] || [ "$was_recorded" -eq 1 ]; }; then
    return 0
  fi
  if [ "$has_cmd" -eq 1 ] && { [ "$has_pgid" -eq 1 ] || [ "$has_parent" -eq 1 ] || [ "$was_recorded" -eq 1 ]; }; then
    return 0
  fi
  return 1
}

# discover_owned_pids: scans /proc within a strict wall-clock bound and records
# every process verified by is_owned_pid into OWNED_PIDS.
discover_owned_pids() {
  DISCOVER_SCAN_COMPLETE=1
  [ -n "$WORK" ] && [ -n "$OWNER_TOKEN" ] || return 0
  scan_end=$(( $(now) + DISCOVER_SCAN_BUDGET ))
  for d in /proc/[0-9]*; do
    if [ "$(now)" -ge "$scan_end" ]; then
      # Deadline hit mid-walk: /proc was NOT fully scanned. Record this so the
      # final cleanup verification can refuse verified_clean on a partial scan.
      DISCOVER_SCAN_COMPLETE=0
      say "ownership: scan_truncated budget=${DISCOVER_SCAN_BUDGET}s group=${GROUP:-?} (incomplete /proc walk)"
      break
    fi
    p="${d#/proc/}"
    case "$p" in ''|*[!0-9]*) continue ;; esac
    [ "$p" = "1" ] || [ "$p" = "$$" ] && continue
    [ -d "$d" ] || continue

    cand=0
    if [ "$p" = "$WATCHER_PID" ] || [ "$p" = "$PID1" ] || [ "$p" = "$PID2" ]; then
      cand=1
    elif pid_in_owned_list "$p"; then
      cand=1
    fi
    if [ "$cand" = "0" ] && [ -n "$WATCHER_PGID" ] && [ -n "$DRIVER_PGID" ] && [ "$WATCHER_PGID" != "$DRIVER_PGID" ]; then
      pid_stat_ppid_pgrp "$p"
      if [ "$STAT_PGRP" = "$WATCHER_PGID" ] || [ "$STAT_PPID" = "$WATCHER_PID" ]; then
        cand=1
      fi
    fi
    if [ "$cand" = "0" ] && pid_cmd_has_work "$p"; then cand=1; fi
    if [ "$cand" = "0" ] && pid_env_has_token "$p"; then cand=1; fi

    if [ "$cand" = "1" ] && is_owned_pid "$p"; then
      if ! pid_in_owned_list "$p"; then
        record_owned_pid "$p"
        pid_stat_ppid_pgrp "$p"
        say "ownership: discovered group=$GROUP pid=$p ppid=${STAT_PPID:-?} pgrp=${STAT_PGRP:-?} state=${STAT_STATE:-?}"
      fi
    fi
  done
}

copy_evidence() {
  tag="$1"
  [ -n "$LOG_DIR" ] || return 0
  mkdir -p "$LOG_DIR" 2>/dev/null || return 0
  [ -n "$LOG" ] && [ -f "$LOG" ] && cp "$LOG" "$LOG_DIR/watcher-$tag.log" 2>/dev/null
  [ -n "$ERRLOG" ] && [ -f "$ERRLOG" ] && cp "$ERRLOG" "$LOG_DIR/errors-$tag.log" 2>/dev/null
  [ -n "$WORK" ] && [ -f "$WORK/owned-before-stop.txt" ] && cp "$WORK/owned-before-stop.txt" "$LOG_DIR/owned-$tag.log" 2>/dev/null
  return 0
}

# dump_group_diagnostics: prints and optionally saves diagnostics BEFORE
# removing any directory or losing evidence.
dump_group_diagnostics() {
  tag="${1:-diag}"
  force="${2:-}"
  if [ "$force" != "force" ] && [ "$DIAG_DUMPED" = "1" ]; then
    return 0
  fi
  DIAG_DUMPED=1
  say "DIAG group=$GROUP tag=$tag workdir=${WORK:-none} watcher_pid=${WATCHER_PID:-none} watcher_pgid=${WATCHER_PGID:-none} owned_pids=[$OWNED_PIDS]"
  if [ -n "$WORK" ] && [ -d "$WORK" ]; then
    if [ -r "$WORK/owned-before-stop.txt" ]; then
      say "--- owned-before-stop ---"
      cat "$WORK/owned-before-stop.txt" 2>/dev/null || true
      say "--- end owned-before-stop ---"
    fi
    if [ -n "$LOG" ] && [ -f "$LOG" ]; then
      say "--- watcher log ---"
      cat "$LOG" 2>/dev/null || true
      say "--- end watcher log ---"
    fi
    if [ -n "$ERRLOG" ] && [ -f "$ERRLOG" ]; then
      say "--- http/probe errors ---"
      cat "$ERRLOG" 2>/dev/null || true
      say "--- end errors ---"
    fi
  fi
  copy_evidence "$tag"
}

# bind_probe [max_secs]: bounded TCP bind probe on 127.0.0.1:$PORT.
# Sets PROBE_OUT and returns:
#   0 => PROBE_OUT=FREE (rc=0)
#   1 => PROBE_OUT=EADDRINUSE (rc=1)
#   2 => PROBE_OUT=BIND_TIMEOUT:... or ERROR:... (rc!=0/1)
bind_probe() {
  max_s="${1:-$BIND_TIMEOUT}"
  cmd_tmo="$BIND_TIMEOUT"
  case "$max_s" in ''|*[!0-9]*) ;; *) [ "$max_s" -lt "$cmd_tmo" ] && cmd_tmo="$max_s" ;; esac
  [ "$cmd_tmo" -ge 1 ] 2>/dev/null || cmd_tmo=1
  # Timing is recorded for diagnostics only; it does not change the budget or
  # the verdict. A guest without KVM can take several seconds per probe, and the
  # first probe of a group is typically slower than later ones because it pays the
  # cost of starting a fresh Node process, so both are logged.
  bp_t0=$(now)
  run "$cmd_tmo" -- "$NODE" -e '
    const net = require("net");
    const s = net.createServer();
    s.listen({ host: "127.0.0.1", port: Number(process.env.WATCH_SERVICE_PORT), exclusive: true }, () => {
      s.close(() => { process.stdout.write("FREE"); process.exit(0); });
    });
    s.on("error", (e) => { process.stdout.write(e.code || "UNKNOWN"); process.exit(e.code === "EADDRINUSE" ? 1 : 2); });
  '
  PROBE_ELAPSED=$(( $(now) - bp_t0 ))
  say "timing: bind_probe port=${PORT:-unset} budget=${cmd_tmo}s elapsed=${PROBE_ELAPSED}s rc=$RUN_RC"
  if [ "$RUN_TIMED_OUT" = "1" ] || node_bounded_is_timeout_rc "$RUN_RC"; then
    PROBE_OUT="BIND_TIMEOUT:rc=$RUN_RC"
    return 2
  fi
  if [ "$RUN_RC" -eq 0 ] && [ "$RUN_OUT" = "FREE" ]; then
    PROBE_OUT="FREE"
    return 0
  fi
  if [ "$RUN_RC" -eq 1 ] && [ "$RUN_OUT" = "EADDRINUSE" ]; then
    PROBE_OUT="EADDRINUSE"
    return 1
  fi
  PROBE_OUT="ERROR:rc=$RUN_RC:out=$RUN_OUT"
  return 2
}

# req [max_secs]: bounded HTTP GET / on 127.0.0.1:$PORT.
# Uses outer `timeout -k 2` via run_split in addition to Node's socket timeout.
req() {
  max_s="${1:-$REQ_TIMEOUT}"
  cmd_tmo="$REQ_TIMEOUT"
  case "$max_s" in ''|*[!0-9]*) ;; *) [ "$max_s" -lt "$cmd_tmo" ] && cmd_tmo="$max_s" ;; esac
  [ "$cmd_tmo" -ge 1 ] 2>/dev/null || cmd_tmo=1
  sock_ms=$((cmd_tmo * 1000))
  [ "$sock_ms" -gt 4000 ] && sock_ms=4000
  req_out="$WORK/last-req.out"
  req_err="$WORK/last-req.err"
  : > "$req_out"
  : > "$req_err"
  # Diagnostic timing only: no budget or verdict change. The first HTTP probe of
  # a group is usually slower than later ones (it pays the cost of starting a
  # fresh Node process), so both are logged separately.
  req_t0=$(now)
  WATCHSRV_REQ_SOCK_MS="$sock_ms" run_split "$cmd_tmo" "$req_out" "$req_err" -- "$NODE" -e '
    const http = require("http");
    const tmo = Number(process.env.WATCHSRV_REQ_SOCK_MS || 4000);
    const r = http.get({ host: "127.0.0.1", port: Number(process.env.WATCH_SERVICE_PORT), path: "/", timeout: tmo }, (res) => {
      let b = "";
      res.on("data", (c) => (b += c));
      res.on("end", () => {
        if (res.statusCode !== 200) { console.error("HTTP_STATUS:" + res.statusCode); process.exit(3); }
        if (!b) { console.error("EMPTY_BODY"); process.exit(3); }
        process.stdout.write(b);
      });
    });
    r.on("timeout", () => { console.error("REQ_TIMEOUT"); r.destroy(); process.exit(2); });
    r.on("error", (e) => { console.error("REQ_ERR:" + e.message); process.exit(2); });
  '
  REQ_ELAPSED=$(( $(now) - req_t0 ))
  say "timing: http_req port=${PORT:-unset} budget=${cmd_tmo}s elapsed=${REQ_ELAPSED}s rc=$RUN_RC"
  if [ "$RUN_TIMED_OUT" = "1" ] || node_bounded_is_timeout_rc "$RUN_RC"; then
    LAST_BODY=""
    LAST_ERR="req_outer_timeout_${cmd_tmo}s_rc=$RUN_RC"
    printf '%s\n' "$LAST_ERR" >> "$ERRLOG" 2>/dev/null || true
    return 1
  fi
  if [ "$RUN_RC" -ne 0 ]; then
    LAST_BODY=""
    _e=$(cat "$req_err" 2>/dev/null | tr '\n' ' ' || true)
    LAST_ERR="req_rc=$RUN_RC${_e:+ $_e}"
    cat "$req_err" >> "$ERRLOG" 2>/dev/null || true
    return 1
  fi
  LAST_BODY=$(cat "$req_out" 2>/dev/null || true)
  LAST_ERR=""
  return 0
}

# check_body <marker> <body>: HTTP 200 with body "<marker>:<numeric pid>:<run_id>:<port>".
check_body() {
  want_marker="$1"
  body="$2"
  f1=$(printf '%s\n' "$body" | cut -d: -f1)
  f2=$(printf '%s\n' "$body" | cut -d: -f2)
  f3=$(printf '%s\n' "$body" | cut -d: -f3)
  f4=$(printf '%s\n' "$body" | cut -d: -f4)
  [ "$f1" = "$want_marker" ] || return 1
  case "$f2" in ''|*[!0-9]*) return 1 ;; esac
  [ "$f2" -gt 0 ] 2>/dev/null || return 1
  [ "$f3" = "$RUN_ID" ] || return 1
  [ "$f4" = "$PORT" ] || return 1
  return 0
}

# wait_marker <marker> <timeout_secs> <fail_ctx>:
# Polls validated responses until <marker> appears within <timeout_secs>.
# Enforces outer bounded timeout on each HTTP request and checks deadline both
# before issuing a request and after it returns. Continuously refreshes owned
# process discovery so children are tracked even if no valid response arrives.
wait_marker() {
  want_m="$1"
  tmo_s="$2"
  fail_ctx="$3"
  t0=$(now)
  end=$(( t0 + tmo_s ))
  last_bad_body=""
  while [ "$(now)" -lt "$end" ]; do
    discover_owned_pids
    if [ -n "$WATCHER_PID" ]; then
      wst=$(pid_state "$WATCHER_PID")
      case "$wst" in
        gone|present:Z*)
          LAST_ERR="watcher_exited_waited_$(( $(now) - t0 ))s"
          fail "$fail_ctx: watcher pid $WATCHER_PID exited while waiting for $want_m (state=$wst owned_pids=[$OWNED_PIDS])"
          ;;
      esac
    fi
    rem=$(( end - $(now) ))
    [ "$rem" -le 0 ] && break
    if req "$rem"; then
      discover_owned_pids
      if check_body "$want_m" "$LAST_BODY"; then
        if [ "$(now)" -ge "$end" ]; then
          LAST_ERR="deadline_exceeded_${tmo_s}s_late_response_$(( $(now) - t0 ))s"
          fail "$fail_ctx: $LAST_ERR body=[$LAST_BODY]"
        fi
        say "wait: $want_m observed after $(( $(now) - t0 ))s body=[$LAST_BODY]"
        return 0
      fi
      # If waiting for V2 and still seeing valid V1 from the exiting old child, keep polling.
      if [ "$want_m" = "V2" ] && check_body "V1" "$LAST_BODY"; then
        sleep 1
        continue
      fi
      # Malformed/unexpected HTTP 200 body from our bound server -> fail fast with clear reason.
      last_bad_body="$LAST_BODY"
      discover_owned_pids
      fail "$fail_ctx: invalid HTTP response while waiting for $want_m body=[$LAST_BODY] owned_pids=[$OWNED_PIDS]"
    else
      # Explicit HTTP error status (e.g. HTTP_STATUS:500) from our bound server -> fail fast.
      case "$LAST_ERR" in
        *"HTTP_STATUS:"*|*"EMPTY_BODY"*)
          discover_owned_pids
          fail "$fail_ctx: HTTP error while waiting for $want_m err=[$LAST_ERR] owned_pids=[$OWNED_PIDS]"
          ;;
      esac
    fi
    sleep 1
  done
  discover_owned_pids
  LAST_ERR="timeout_after_${tmo_s}s waited_$(( $(now) - t0 ))s"
  if [ -n "$last_bad_body" ]; then
    fail "$fail_ctx: no validated $want_m within ${tmo_s}s (invalid body=[$last_bad_body])"
  fi
  fail "$fail_ctx: no validated $want_m within ${tmo_s}s (last_err=[$LAST_ERR])"
}

file_id() {
  run 5 -- stat -c %i "$1"
  if [ "$RUN_RC" -eq 0 ] && [ -n "$RUN_OUT" ]; then
    printf '%s\n' "$RUN_OUT"
    return 0
  fi
  run 5 -- ls -i "$1"
  if [ "$RUN_RC" -eq 0 ]; then
    printf '%s\n' "$RUN_OUT" | awk '{print $1}'
    return 0
  fi
  echo "unknown"
}

marker_line() {
  run 5 -- grep "const MARKER" "$1"
  if [ "$RUN_RC" -eq 0 ] && [ -n "$RUN_OUT" ]; then
    printf '%s\n' "$RUN_OUT" | head -1
  fi
}

# save_direct: generate V2 from the pristine template and write it back IN
# PLACE (truncate+write, inode preserved).
save_direct() {
  say "SAVE method=direct write-back from pristine template (truncate+write in place; inode preserved)"
  ib=$(file_id "$TARGET")
  mb=$(marker_line "$TARGET")
  say "SAVE before inode=$ib marker=[$mb]"
  save_tmp="$TARGET.save.tmp"
  save_err="$TARGET.save.err"
  run_split 5 "$save_tmp" "$save_err" -- sed "s/const MARKER = 'V1';/const MARKER = 'V2';/" "$TPL"
  if [ "$RUN_RC" -ne 0 ] || [ "$RUN_TIMED_OUT" = "1" ]; then
    rm -f "$save_tmp" 2>/dev/null || true
    fail "direct save failed (rc=$RUN_RC timed_out=$RUN_TIMED_OUT)"
  fi
  cat "$save_tmp" > "$TARGET" || { rm -f "$save_tmp"; fail "direct save write failed"; }
  rm -f "$save_tmp" "$save_err" 2>/dev/null || true
  ia=$(file_id "$TARGET")
  ma=$(marker_line "$TARGET")
  say "SAVE after inode=$ia marker=[$ma]"
  [ "$ia" = "$ib" ] || say "SAVE note: inode changed $ib -> $ia (unexpected for direct write-back)"
  case "$ma" in *"'V2'"*) ;; *) fail "direct save: read-back marker not V2: [$ma]" ;; esac
}

start_watcher() {
  : > "$LOG"
  : > "$ERRLOG"
  setsid "$NODE" --watch --watch-preserve-output "$TARGET" </dev/null >"$LOG" 2>&1 &
  WATCHER_PID=$!
  WATCHER_PGID="$WATCHER_PID"
  GROUP_STARTED=1
  record_owned_pid "$WATCHER_PID"

  # Verify watcher startup identity (pid == pgid, owned by this group).
  v_end=$(( $(now) + 3 ))
  w_verified=0
  while [ "$(now)" -lt "$v_end" ]; do
    if [ -d "/proc/$WATCHER_PID" ]; then
      pid_stat_ppid_pgrp "$WATCHER_PID"
      if [ "$STAT_STATE" = "Z" ]; then
        wait "$WATCHER_PID" 2>/dev/null || true
        break
      fi
      if [ "$STAT_PGRP" = "$WATCHER_PID" ] && is_owned_pid "$WATCHER_PID"; then
        w_verified=1
        break
      fi
    else
      break
    fi
    sleep 1
  done
  if [ "$w_verified" = "1" ]; then
    say "run=$GROUP watcher_pid=$WATCHER_PID watcher_pgid=$WATCHER_PGID owner_token=$OWNER_TOKEN verified=yes"
  else
    wst=$(pid_state "$WATCHER_PID")
    say "run=$GROUP watcher_pid=$WATCHER_PID watcher_pgid=$WATCHER_PGID owner_token=$OWNER_TOKEN verified=no state=$wst"
  fi
  discover_owned_pids
}

# group_env <tag>: fresh exclusive temp dir, port, run id, owner token, pristine template.
group_env() {
  GROUP="$1"
  WATCHER_PID=""; WATCHER_PGID=""; PID1=""; PID2=""; LAST_BODY=""; LAST_ERR=""; PROBE_OUT=""
  OWNED_PIDS=""; DIAG_DUMPED=0; GROUP_STARTED=0
  WORK=$(mktemp -d "$WORK_ROOT/watchsrv-$GROUP-XXXXXX") || fail "cannot create exclusive temp dir under $WORK_ROOT"
  [ -n "$WORK" ] && [ -d "$WORK" ] || fail "mktemp returned no directory: [$WORK]"
  LOG="$WORK/watcher.log"
  ERRLOG="$WORK/http-errors.log"
  TPL="$WORK/watch-service-target.tpl.cjs"
  TARGET="$WORK/watch-service-target.cjs"
  cp "$TARGET_SOURCE" "$TPL" || fail "cannot copy target source: $TARGET_SOURCE"
  RUN_ID="$(now)-$GROUP-$$"
  OWNER_TOKEN="watchsrv-owner-${RUN_ID}-${WORK##*/}"
  case "$GROUP" in
    A) PORT=$((40000 + ($$ % 5000))) ;;
    *) PORT=$((45000 + ($$ % 5000))) ;;
  esac
  export WATCH_SERVICE_PORT="$PORT"
  export WATCH_SERVICE_RUN_ID="$RUN_ID"
  export WATCHSRV_OWNER_TOKEN="$OWNER_TOKEN"
  say "run=$GROUP port=$PORT run_id=$RUN_ID owner_token=$OWNER_TOKEN work=$WORK"
  bind_probe "$BIND_TIMEOUT"
  prc=$?
  if [ "$prc" -ne 0 ] || [ "$PROBE_OUT" != "FREE" ]; then
    fail "port conflict or probe failure on 127.0.0.1:$PORT probe=[$PROBE_OUT]"
  fi
}

# owned_pids_all_clean <pid_list>: returns 0 iff every PID in list is gone or present:Z*.
owned_pids_all_clean() {
  plist="$1"
  for p in $plist; do
    [ -n "$p" ] || continue
    st=$(pid_state "$p")
    case "$st" in
      gone|present:Z*) ;;
      *) return 1 ;;
    esac
  done
  return 0
}

# group_cleanup: bounded, watcher-first, identity-verified cleanup with real
# port-release bind probe. Returns 0 ONLY when verified clean (0 active owned
# processes, 0 unknown states, port verified FREE). Returns 1 and preserves
# diagnostics + workdir if cleanup fails or evidence is incomplete.
group_cleanup() {
  [ "$CLEANUP_RUNNING" = "1" ] && return 1
  CLEANUP_RUNNING=1
  CLEANUP_FAILED=0

  # Nothing started for this group (e.g. failed in mktemp/port probe before start_watcher).
  if [ "$GROUP_STARTED" != "1" ]; then
    if [ -n "$WORK" ] && [ -d "$WORK" ]; then
      dump_group_diagnostics "${GROUP:-env}-fail"
      rm -rf "$WORK"
    fi
    WATCHER_PID=""; WATCHER_PGID=""; PID1=""; PID2=""; PORT=""; RUN_ID=""; OWNER_TOKEN=""
    WORK=""; LOG=""; ERRLOG=""; TPL=""; TARGET=""; OWNED_PIDS=""; GROUP=""; DIAG_DUMPED=0
    CLEANUP_RUNNING=0
    return 0
  fi

  cleanup_start=$(now)
  cleanup_deadline=$(( cleanup_start + CLEANUP_TIMEOUT ))
  survivors=""
  problems=""
  escalated_kill=""

  # Phase 1: Capture ownership evidence BEFORE stopping watcher (prevent orphan loss).
  discover_owned_pids
  if [ -n "$WORK" ] && [ -d "$WORK" ]; then
    {
      echo "group=$GROUP run_id=$RUN_ID owner_token=$OWNER_TOKEN watcher_pid=$WATCHER_PID watcher_pgid=$WATCHER_PGID"
      for p in $OWNED_PIDS; do
        [ -n "$p" ] || continue
        pid_stat_ppid_pgrp "$p"
        echo "pid=$p state=${STAT_STATE:-?} ppid=${STAT_PPID:-?} pgrp=${STAT_PGRP:-?}"
      done
    } > "$WORK/owned-before-stop.txt" 2>/dev/null || true
  fi
  say "cleanup: ownership_before_watcher_stop group=$GROUP pids=[$OWNED_PIDS] watcher_pid=${WATCHER_PID:-none} watcher_pgid=${WATCHER_PGID:-none}"

  # Phase 2: Stop watcher FIRST to prevent respawning, with bounded TERM -> KILL -> wait.
  if [ -n "$WATCHER_PID" ]; then
    wst=$(pid_state "$WATCHER_PID")
    case "$wst" in
      gone|present:Z*)
        wait "$WATCHER_PID" 2>/dev/null || true
        say "cleanup: watcher pid=$WATCHER_PID already_exited state=$(pid_state "$WATCHER_PID")"
        ;;
      *)
        if is_owned_pid "$WATCHER_PID"; then
          env kill -TERM "$WATCHER_PID" 2>/dev/null; wtrc=$?
          say "cleanup: watcher SIGTERM pid=$WATCHER_PID rc=$wtrc"
          w_wait_end=$(( $(now) + WATCHER_TERM_WAIT ))
          [ "$w_wait_end" -gt "$cleanup_deadline" ] && w_wait_end="$cleanup_deadline"
          while [ "$(now)" -lt "$w_wait_end" ]; do
            wst=$(pid_state "$WATCHER_PID")
            case "$wst" in gone|present:Z*) break ;; esac
            sleep 1
          done
          wst=$(pid_state "$WATCHER_PID")
          case "$wst" in
            gone|present:Z*)
              wait "$WATCHER_PID" 2>/dev/null || true
              ;;
            *)
              if is_owned_pid "$WATCHER_PID"; then
                env kill -KILL "$WATCHER_PID" 2>/dev/null; wkrc=$?
                say "cleanup: escalated watcher SIGKILL pid=$WATCHER_PID rc=$wkrc prev_state=$wst"
                escalated_kill="${escalated_kill:+$escalated_kill }$WATCHER_PID"
                w_kill_end=$(( $(now) + KILL_GRACE_TIMEOUT ))
                [ "$w_kill_end" -gt "$cleanup_deadline" ] && w_kill_end="$cleanup_deadline"
                while [ "$(now)" -lt "$w_kill_end" ]; do
                  wst=$(pid_state "$WATCHER_PID")
                  case "$wst" in gone|present:Z*) break ;; esac
                  sleep 1
                done
              else
                problems="$problems watcher_unverified_alive:$WATCHER_PID:state=$wst"
              fi
              wst=$(pid_state "$WATCHER_PID")
              case "$wst" in gone|present:Z*) wait "$WATCHER_PID" 2>/dev/null || true ;; esac
              ;;
          esac
        else
          wst2=$(pid_state "$WATCHER_PID")
          case "$wst2" in
            gone|present:Z*) wait "$WATCHER_PID" 2>/dev/null || true ;;
            *) problems="$problems watcher_unverified_alive:$WATCHER_PID:state=$wst2" ;;
          esac
        fi
        ;;
    esac
    wst_final=$(pid_state "$WATCHER_PID")
    say "cleanup: watcher pid=$WATCHER_PID final_state=$wst_final"
    case "$wst_final" in
      gone|present:Z*) ;;
      *) survivors="$survivors $WATCHER_PID:$wst_final" ;;
    esac
  fi

  # Phase 3: Re-discover ALL verified run-owned child processes (including unresponded,
  # restarting, and reparented orphans) and clean with TERM -> bounded wait -> KILL -> wait.
  discover_owned_pids
  if [ -n "$PID1" ] && is_owned_pid "$PID1"; then record_owned_pid "$PID1"; fi
  if [ -n "$PID2" ] && is_owned_pid "$PID2"; then record_owned_pid "$PID2"; fi
  say "cleanup: owned_after_watcher_stop group=$GROUP pids=[$OWNED_PIDS]"

  # No process-group signal is issued here. A negative-PGID kill is unsafe and
  # redundant:
  #   - WATCHER_PGID is only *assumed* to be $! after `setsid` and was verified
  #     once, at startup (see start_watcher); it is never re-verified here, and
  #     the old guard `[ "$WATCHER_PGID" = "$WATCHER_PID" ]` was a self-comparison
  #     that proved nothing. If setsid failed or the process was reparented, the
  #     PGID may name the driver's own group, so the group signal would terminate
  #     this driver and unrelated processes sharing it.
  #   - procps-ng kill (e.g. 4.0.4) mis-parses a negative PGID without `--` and
  #     can issue kill(-1, SIGTERM), broadcasting SIGTERM to every permitted
  #     process. Adding `--` fixes that argument parsing but does not remove the
  #     "wrong group" risk above.
  # Ownership coverage does not depend on it: discover_owned_pids scans all of
  # /proc and is_owned_pid requires an exact fixed-string proof (the unique
  # WATCHSRV_OWNER_TOKEN environ line or the unique $WORK cmdline), so
  # unresponsive and reparented children are still found and reaped below with
  # verified positive PIDs only.

  # Collect non-watcher owned PIDs.
  child_pids=""
  for p in $OWNED_PIDS; do
    [ -n "$p" ] || continue
    [ "$p" = "$WATCHER_PID" ] && continue
    child_pids="$child_pids $p"
  done

  # Pass 3a: Individual verified SIGTERM to each owned child PID.
  for p in $child_pids; do
    st=$(pid_state "$p")
    case "$st" in
      gone|present:Z*)
        say "cleanup: child pid=$p already_exited state=$st"
        continue
        ;;
    esac
    if is_owned_pid "$p"; then
      env kill -TERM "$p" 2>/dev/null; trc=$?
      say "cleanup: child SIGTERM pid=$p rc=$trc"
      if [ "$trc" -ne 0 ]; then
        st2=$(pid_state "$p")
        case "$st2" in
          gone|present:Z*) ;;
          *) problems="$problems child_term_fail:$p:rc=$trc:state=$st2" ;;
        esac
      fi
    else
      problems="$problems child_unverified_alive:$p:state=$st"
    fi
  done

  # Bounded wait after SIGTERM (up to half of REAP_TIMEOUT, clamped to cleanup_deadline).
  term_wait=$(( (REAP_TIMEOUT / 2) + 1 ))
  t_end=$(( $(now) + term_wait ))
  [ "$t_end" -gt "$cleanup_deadline" ] && t_end="$cleanup_deadline"
  rescanned=0
  while [ "$(now)" -lt "$t_end" ]; do
    if owned_pids_all_clean "$OWNED_PIDS"; then break; fi
    if [ "$rescanned" = "0" ] && [ $(( t_end - $(now) )) -le $(( term_wait / 2 )) ]; then
      discover_owned_pids
      rescanned=1
    fi
    sleep 1
  done

  # Pass 3b: Re-discover and escalate to SIGKILL for any still-active verified owned process.
  discover_owned_pids
  need_kill=0
  for p in $OWNED_PIDS; do
    [ -n "$p" ] || continue
    [ "$p" = "$WATCHER_PID" ] && continue
    st=$(pid_state "$p")
    case "$st" in gone|present:Z*) continue ;; esac
    if is_owned_pid "$p"; then
      env kill -KILL "$p" 2>/dev/null; krc=$?
      say "cleanup: escalated SIGKILL pid=$p kill_rc=$krc prev_state=$st"
      escalated_kill="${escalated_kill:+$escalated_kill }$p"
      need_kill=1
      if [ "$krc" -ne 0 ]; then
        st2=$(pid_state "$p")
        case "$st2" in
          gone|present:Z*) ;;
          *) problems="$problems child_kill_fail:$p:rc=$krc:state=$st2" ;;
        esac
      fi
    else
      problems="$problems child_unverified_alive:$p:state=$st"
    fi
  done

  if [ "$need_kill" = "1" ]; then
    k_end=$(( $(now) + KILL_GRACE_TIMEOUT ))
    [ "$k_end" -gt "$cleanup_deadline" ] && k_end="$cleanup_deadline"
    while [ "$(now)" -lt "$k_end" ]; do
      if owned_pids_all_clean "$OWNED_PIDS"; then break; fi
      sleep 1
    done
  fi

  # Phase 4: Final verification — fresh /proc scan, final per-PID states, deadline check, and real bind probe.
  discover_owned_pids
  # A truncated final /proc scan is a hard failure: a partial walk cannot prove
  # that no owned process survived, so refuse verified_clean and keep diagnostics.
  if [ "$DISCOVER_SCAN_COMPLETE" != "1" ]; then
    problems="$problems final_scan_incomplete:${DISCOVER_SCAN_BUDGET}s"
    say "cleanup: final_scan_incomplete budget=${DISCOVER_SCAN_BUDGET}s group=$GROUP — /proc walk truncated; refusing verified_clean"
  fi
  for p in $OWNED_PIDS; do
    [ -n "$p" ] || continue
    st=$(pid_state "$p")
    say "cleanup: pid $p final_state=$st"
    case "$st" in
      gone|present:Z*) ;;
      *) survivors="$survivors $p:$st" ;;
    esac
  done

  if [ -n "$PID1" ] && ! pid_in_owned_list "$PID1"; then
    st=$(pid_state "$PID1")
    say "cleanup: pid $PID1 final_state=$st"
    case "$st" in
      gone|present:Z*) ;;
      *) survivors="$survivors $PID1:$st" ;;
    esac
  fi
  if [ -n "$PID2" ] && [ "$PID2" != "$PID1" ] && ! pid_in_owned_list "$PID2"; then
    st=$(pid_state "$PID2")
    say "cleanup: pid $PID2 final_state=$st"
    case "$st" in
      gone|present:Z*) ;;
      *) survivors="$survivors $PID2:$st" ;;
    esac
  fi

  # The overall cleanup budget is a hard requirement, not an advisory bound.
  # Exceeding cleanup_deadline is a failure ON ITS OWN: each phase has its own
  # wait budget (WATCHER_TERM_WAIT, REAP_TIMEOUT/2, KILL_GRACE_TIMEOUT, plus the
  # bounded /proc scans), so their sum can exceed CLEANUP_TIMEOUT. If every owned
  # process happens to have exited and the port is released by the time we get
  # here, that is NOT proof of a clean bounded cleanup — the budget was already
  # blown. Reporting verified_clean in that case would mask an unbounded cleanup.
  # So record the overrun unconditionally, and let it fail the verdict below.
  if [ "$(now)" -ge "$cleanup_deadline" ]; then
    problems="$problems cleanup_deadline_exceeded:${CLEANUP_TIMEOUT}s"
    say "cleanup: deadline_exceeded budget=${CLEANUP_TIMEOUT}s elapsed=$(( $(now) - cleanup_start ))s survivors=[$survivors]"
  fi

  # Real bounded bind probe proving the listening port is released.
  # The probe must never outlive the overall cleanup budget:
  #   - check the remaining budget BEFORE probing; if the deadline already passed,
  #     do not probe at all (the old code clamped a negative remainder up to 1s and
  #     probed anyway);
  #   - re-check the deadline AFTER probing, because the probe can legitimately
  #     start just before the deadline and return FREE only after it passed. In
  #     that case the budget was blown, so verified_clean would be a false report
  #     even though every owned process has exited and the port is free.
  PROBE_OUT=""
  prc=0
  if [ -n "$PORT" ]; then
    rem_c=$(( cleanup_deadline - $(now) ))
    if [ "$rem_c" -le 0 ]; then
      problems="$problems port_probe_skipped_past_deadline:$PORT"
      say "cleanup: port_check port=$PORT skipped reason=past_deadline budget=${CLEANUP_TIMEOUT}s elapsed=$(( $(now) - cleanup_start ))s"
    else
      bind_probe "$rem_c"
      prc=$?
      say "cleanup: port_check port=$PORT result=[$PROBE_OUT] rc=$prc remaining_budget=${rem_c}s"
      if [ "$prc" -ne 0 ] || [ "$PROBE_OUT" != "FREE" ]; then
        problems="$problems port_not_released:$PORT:$PROBE_OUT"
      fi
      if [ "$(now)" -ge "$cleanup_deadline" ]; then
        problems="$problems cleanup_deadline_exceeded_after_probe:${CLEANUP_TIMEOUT}s"
        say "cleanup: deadline_exceeded_after_probe budget=${CLEANUP_TIMEOUT}s elapsed=$(( $(now) - cleanup_start ))s probe=[$PROBE_OUT]"
      fi
    fi
  fi

  if [ -n "$survivors" ] || [ -n "$problems" ]; then
    say "CLEANUP_FAIL group=$GROUP survivors=[$survivors] problems=[$problems] escalated_kill=[$escalated_kill]"
    dump_group_diagnostics "${GROUP:-cleanup}-cleanup-fail" force
    if [ -n "$WORK" ] && [ -d "$WORK" ]; then
      say "cleanup: preserved workdir=$WORK for diagnostics"
    fi
    CLEANUP_FAILED=1
    CLEANUP_RUNNING=0
    return 1
  fi

  say "cleanup: verified_clean group=$GROUP owned_procs=0 port=${PORT:-none} bind=${PROBE_OUT:-none} escalated_kill=[$escalated_kill]"
  if [ -n "$WORK" ] && [ -d "$WORK" ]; then
    rm -rf "$WORK"
  fi
  WATCHER_PID=""; WATCHER_PGID=""; PID1=""; PID2=""; PORT=""; RUN_ID=""; OWNER_TOKEN=""
  WORK=""; LOG=""; ERRLOG=""; TPL=""; TARGET=""; OWNED_PIDS=""; GROUP_STARTED=0; DIAG_DUMPED=0
  CLEANUP_FAILED=0
  CLEANUP_RUNNING=0
  return 0
}

cleanup_fail() {
  say "cleanup failed: run-owned processes or port left uncleaned (see CLEANUP_FAIL above)"
  FAIL_CHECKS=$((FAIL_CHECKS + 1))
  if [ "$GROUP" = "A" ] && [ "$CONTROL_RESULT" = "NOT_RUN" ]; then CONTROL_RESULT="CLEANUP_FAIL"; fi
  if [ "$GROUP" = "B" ] && [ "$FORMAL_RESULT" = "NOT_RUN" ]; then FORMAL_RESULT="CLEANUP_FAIL"; fi
  EXIT_HANDLED=1
  emit_results_and_verdict 1
  exit 1
}

fail() {
  reason="$1"
  say "FAIL [$GROUP] $reason"
  if [ "$GROUP" = "A" ]; then
    CONTROL_RESULT="FAIL"
  elif [ "$GROUP" = "B" ]; then
    FORMAL_RESULT="FAIL"
  fi
  discover_owned_pids
  say "FAIL_EVIDENCE last_http_body=[$LAST_BODY] last_http_err=[$LAST_ERR]"
  say "FAIL_EVIDENCE watcher_pid=$WATCHER_PID watcher_pgid=$WATCHER_PGID watcher_state=$(pid_state "$WATCHER_PID")"
  say "FAIL_EVIDENCE old_pid=${PID1:-unobserved} old_state=$(pid_state "$PID1") new_pid=${PID2:-unobserved} owned_pids=[$OWNED_PIDS]"

  # Save diagnostics BEFORE cleanup touches anything.
  dump_group_diagnostics "${GROUP:-fail}-fail"

  # Attempt full bounded cleanup; never mask cleanup failure!
  if ! group_cleanup; then
    say "FAIL [$GROUP] cleanup_after_fail=CLEANUP_FAIL"
  fi

  FAIL_CHECKS=$((FAIL_CHECKS + 1))
  EXIT_HANDLED=1
  emit_results_and_verdict 1
  exit 1
}

handle_signal() {
  sig_name="$1"
  sig_rc="$2"
  say "INTERRUPT signal=$sig_name group=${GROUP:-none}"
  if [ -n "$GROUP" ] && [ "$GROUP_STARTED" = "1" ]; then
    if ! group_cleanup; then
      say "INTERRUPT cleanup=CLEANUP_FAIL"
    fi
  fi
  if [ "$GROUP" = "A" ] && [ "$CONTROL_RESULT" = "NOT_RUN" ]; then CONTROL_RESULT="INTERRUPTED"; fi
  if [ "$GROUP" = "B" ] && [ "$FORMAL_RESULT" = "NOT_RUN" ]; then FORMAL_RESULT="INTERRUPTED"; fi
  FAIL_CHECKS=$((FAIL_CHECKS + 1))
  EXIT_HANDLED=1
  emit_results_and_verdict 1
  exit "$sig_rc"
}

on_exit() {
  orig_rc=$?
  [ "$EXIT_HANDLED" = "1" ] && exit "$orig_rc"
  if [ -n "$GROUP" ] && [ "$GROUP_STARTED" = "1" ]; then
    if ! group_cleanup; then
      say "ON_EXIT cleanup=CLEANUP_FAIL"
      CLEANUP_FAILED=1
    fi
  fi
  if [ "$orig_rc" -eq 0 ]; then
    orig_rc=1
  fi
  if [ "$GROUP" = "A" ] && [ "$CONTROL_RESULT" = "NOT_RUN" ]; then CONTROL_RESULT="ABORTED"; fi
  if [ "$GROUP" = "B" ] && [ "$FORMAL_RESULT" = "NOT_RUN" ]; then FORMAL_RESULT="ABORTED"; fi
  [ "$FAIL_CHECKS" -eq 0 ] && FAIL_CHECKS=1
  EXIT_HANDLED=1
  emit_results_and_verdict 1
  exit "$orig_rc"
}

trap on_exit EXIT
trap 'handle_signal INT 130' INT
trap 'handle_signal TERM 143' TERM

# run_control: no-edit control. Must stay V1, same pid, no restart.
run_control() {
  group_env A
  cp "$TPL" "$TARGET" || fail "cannot copy pristine target"
  start_watcher
  wait_marker "V1" "$START_TIMEOUT" "control"
  PID1=$(printf '%s\n' "$LAST_BODY" | cut -d: -f2)
  record_owned_pid "$PID1"
  ok_check "control/req1_valid body=[$LAST_BODY]"
  sleep 1
  req "$REQ_TIMEOUT" || fail "control: second request failed (err=[$LAST_ERR])"
  check_body "V1" "$LAST_BODY" || fail "control: second response invalid: [$LAST_BODY]"
  PID2=$(printf '%s\n' "$LAST_BODY" | cut -d: -f2)
  [ "$PID2" = "$PID1" ] || fail "control: child pid changed without edit: $PID1 -> $PID2"
  ok_check "control/req2_same_pid body=[$LAST_BODY]"
  sleep "$QUIET_SECS"
  req "$REQ_TIMEOUT" || fail "control: third request failed (err=[$LAST_ERR])"
  check_body "V1" "$LAST_BODY" || fail "control: response invalid after quiet wait: [$LAST_BODY]"
  p3=$(printf '%s\n' "$LAST_BODY" | cut -d: -f2)
  [ "$p3" = "$PID1" ] || fail "control: pid changed during quiet wait: $PID1 -> $p3"
  if run 5 -- grep -Fq "Restarting" "$LOG" && [ "$RUN_RC" -eq 0 ]; then
    fail "control: watcher restarted without any file edit"
  fi
  ok_check "control/quiet_no_restart quiet=${QUIET_SECS}s body=[$LAST_BODY]"
  run 5 -- stat -c %i "$TARGET"
  inode_a="$RUN_OUT"
  say "RESULT group=A inode=$inode_a watcher_pid=$WATCHER_PID watcher_pgid=$WATCHER_PGID old_pid=$PID1 new_pid=unobserved port=$PORT last_response=[$LAST_BODY] old_exit=unobserved owned_pids=[$OWNED_PIDS]"
  copy_evidence "run-A"
  if ! group_cleanup; then
    cleanup_fail
  fi
  ok_check "control/cleanup_clean"
  CONTROL_RESULT="PASS"
}

# run_formal: the actual scenario — service listening, rewrite the entry in
# place, the same port serves V2 from a new child pid.
run_formal() {
  group_env B
  cp "$TPL" "$TARGET" || fail "cannot copy pristine target"
  start_watcher
  wait_marker "V1" "$START_TIMEOUT" "formal"
  PID1=$(printf '%s\n' "$LAST_BODY" | cut -d: -f2)
  record_owned_pid "$PID1"
  ok_check "formal/req1_v1 body=[$LAST_BODY]"
  sleep 1
  req "$REQ_TIMEOUT" || fail "formal: second request failed (err=[$LAST_ERR])"
  check_body "V1" "$LAST_BODY" || fail "formal: second response invalid: [$LAST_BODY]"
  PID2=$(printf '%s\n' "$LAST_BODY" | cut -d: -f2)
  [ "$PID2" = "$PID1" ] || fail "formal: child pid changed before save: $PID1 -> $PID2"
  ok_check "formal/req2_v1_same_pid body=[$LAST_BODY]"

  save_direct

  wait_marker "V2" "$RESTART_TIMEOUT" "formal"
  PID2=$(printf '%s\n' "$LAST_BODY" | cut -d: -f2)
  record_owned_pid "$PID2"
  say "run=B req_after_save=$LAST_BODY"
  [ "$PID2" != "$PID1" ] || fail "formal: child pid did not change after save (still $PID1)"
  ok_check "formal/req_after_save_v2_new_pid body=[$LAST_BODY]"

  # Same port twice in a row: the handoff must hold, not flap.
  req "$REQ_TIMEOUT" || fail "formal: second post-save request failed (err=[$LAST_ERR])"
  check_body "V2" "$LAST_BODY" || fail "formal: second post-save response invalid: [$LAST_BODY]"
  p2_again=$(printf '%s\n' "$LAST_BODY" | cut -d: -f2)
  [ "$p2_again" = "$PID2" ] || fail "formal: child pid changed again: $PID2 -> $LAST_BODY"
  ok_check "formal/req_post2_consecutive_v2 body=[$LAST_BODY]"

  # Exclusive ownership: ONLY an explicit EADDRINUSE is the expected rejection.
  bind_probe "$BIND_TIMEOUT"
  prc=$?
  if [ "$prc" -ne 1 ] || [ "$PROBE_OUT" != "EADDRINUSE" ]; then
    fail "formal: second bind to $PORT probe=[$PROBE_OUT] rc=$prc (expected EADDRINUSE)"
  fi
  ok_check "formal/port_exclusive bind=$PROBE_OUT"

  # Old process exit is its own observation with its own evidence.
  t0=$(now)
  end=$(( t0 + OLD_PID_TIMEOUT ))
  old_state=""
  while [ "$(now)" -lt "$end" ]; do
    discover_owned_pids
    old_state=$(pid_state "$PID1")
    case "$old_state" in gone) break ;; esac
    sleep 1
  done
  say "run=B old_pid=$PID1 state=$old_state after $(( $(now) - t0 ))s"
  case "$old_state" in
    gone) ok_check "formal/old_pid_gone pid=$PID1" ;;
    *) fail "formal: old child $PID1 did not exit (state=$old_state); port reusable but process not gone" ;;
  esac

  # Watcher must still be alive (one watcher, never restarted by hand).
  env kill -0 "$WATCHER_PID" 2>/dev/null || fail "formal: watcher pid $WATCHER_PID died during handoff"
  wst_now=$(pid_state "$WATCHER_PID")
  case "$wst_now" in
    present:R*|present:S*) ok_check "formal/watcher_alive pid=$WATCHER_PID state=$wst_now" ;;
    *) fail "formal: watcher pid $WATCHER_PID unexpected state=$wst_now during handoff" ;;
  esac

  run 5 -- stat -c %i "$TARGET"
  inode_b="$RUN_OUT"
  say "RESULT group=B inode=$inode_b watcher_pid=$WATCHER_PID watcher_pgid=$WATCHER_PGID old_pid=$PID1 new_pid=$PID2 port=$PORT last_response=[$LAST_BODY] old_exit=observed owned_pids=[$OWNED_PIDS]"
  copy_evidence "run-B"
  if ! group_cleanup; then
    cleanup_fail
  fi
  ok_check "formal/cleanup_clean"
  FORMAL_RESULT="PASS"
}

say "node $NODE_VER target_source=$TARGET_SOURCE"
say "=== control group (no file edit, must never see V2) ==="
run_control
say "=== formal group (service listening, rewrite entry in place, same port serves V2) ==="
run_formal
EXIT_HANDLED=1
emit_results_and_verdict 0
exit 0
