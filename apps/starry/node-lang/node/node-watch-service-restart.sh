#!/bin/sh
# node-watch-service-restart.sh — verify `node --watch` hands a listening
# service from an old child process to a new child on the same port.
#
# Scenario (driven against watch-service-target.cjs, a persistent HTTP server):
#   1. start `node --watch` once; two requests to the real connection prove
#      the service is alive and stable (V1, same child pid, same port);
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
# POSIX sh / busybox compatible: runs unchanged on the Linux host and inside
# the StarryOS guest. All evidence is printed to stdout; raw watcher output is
# copied to $LOG_DIR (if set) before cleanup. Each group cleans up its own
# processes and temp dir; if run-owned processes survive the cleanup deadline,
# they are reported with pid and final state and the run fails — never with
# TEST PASSED. Only processes whose /proc cmdline references this run's temp
# dir are ever signaled. Waits use second-based deadlines (checked both
# before a request is issued and after it returns), not attempt counts.
# Budgets: driver defaults are 90s (Linux runs keep them); the no-KVM
# StarryOS config raises them to 240s, based on measured wait latency up to
# 140s in this environment.
set -u

NODE="${NODE:-/usr/bin/node}"
TARGET_SOURCE="${TARGET_SOURCE:-/usr/bin/watch-service-target.cjs}"
WORK_ROOT="${WORK_ROOT:-/tmp}"
LOG_DIR="${LOG_DIR:-}"
START_TIMEOUT="${START_TIMEOUT:-90}"
RESTART_TIMEOUT="${RESTART_TIMEOUT:-90}"
QUIET_SECS="${QUIET_SECS:-8}"
OLD_PID_TIMEOUT="${OLD_PID_TIMEOUT:-30}"
REAP_TIMEOUT="${REAP_TIMEOUT:-15}"

WATCHER_PID=""
PID1=""
PID2=""
PORT=""
RUN_ID=""
WORK=""
LOG=""
ERRLOG=""
TPL=""
TARGET=""
LAST_BODY=""
LAST_ERR=""
GROUP=""

say() { echo "WATCHSRV $*"; }
now() { date +%s; }

# pid_state: "gone" or "present:<state>" (Z = exited but not reaped).
pid_state() {
  p="$1"
  [ -n "$p" ] || { echo "unobserved"; return; }
  if [ -d "/proc/$p" ]; then
    st=$(sed 's/.*) //' "/proc/$p/stat" 2>/dev/null | cut -d" " -f1)
    if [ -n "$st" ]; then
      echo "present:$st"
    elif [ ! -d "/proc/$p" ] && ! kill -0 "$p" 2>/dev/null; then
      echo "gone"
    else
      echo "present:?"
    fi
  elif kill -0 "$p" 2>/dev/null; then
    echo "present:no_proc_entry"
  else
    echo "gone"
  fi
}

# kill_verified: signal only processes whose /proc cmdline references $WORK
# (i.e. provably created by this run). Returns 0 if a signal was sent.
kill_verified() {
  p="$1"
  [ -n "$p" ] || return 1
  [ -d "/proc/$p" ] || return 1
  if tr '\0' ' ' < "/proc/$p/cmdline" 2>/dev/null | grep -q "$WORK"; then
    kill "$p" 2>/dev/null
    return 0
  fi
  return 1
}

reap() {
  p="$1"
  end=$(( $(now) + REAP_TIMEOUT ))
  state=""
  while [ "$(now)" -lt "$end" ]; do
    state=$(pid_state "$p")
    case "$state" in gone|present:Z*) break ;; esac
    sleep 1
  done
  REAP_STATE="${state:-unobserved}"
  say "cleanup: pid $p final_state=$REAP_STATE"
}

# group_cleanup: end one group — signal only run-owned processes, wait for
# them to end, remove this group's temp dir, and reset per-group state.
# Returns 0 when every run-owned process is gone; returns 1 and reports pid
# and final state of any survivor. Idempotent: safe to call again from the
# EXIT trap after a normal or failed exit.
group_cleanup() {
  survivors=""
  seen=" "
  for p in "$PID1" "$PID2" "$WATCHER_PID"; do
    [ -n "$p" ] || continue
    case "$seen" in *" $p "*) continue ;; esac
    seen="$seen$p "
    if kill_verified "$p"; then
      say "cleanup: signaled verified run-owned pid $p"
    fi
  done
  seen=" "
  for p in "$PID1" "$PID2" "$WATCHER_PID"; do
    [ -n "$p" ] || continue
    case "$seen" in *" $p "*) continue ;; esac
    seen="$seen$p "
    REAP_STATE=""
    reap "$p"
    state="$REAP_STATE"
    # A zombie (Z) has exited; it only awaits reaping by its parent and
    # counts as cleaned, exactly like in reap(). Any other state (including
    # present:? or present:no_proc_entry) remains a survivor and fails cleanup.
    case "$state" in
      gone|present:Z*) ;;
      *) survivors="$survivors $p:$state" ;;
    esac
  done
  [ -n "$WORK" ] && rm -rf "$WORK"
  PID1=""; PID2=""; WATCHER_PID=""; WORK=""; LOG=""; ERRLOG=""; TPL=""; TARGET=""
  if [ -n "$survivors" ]; then
    say "CLEANUP_FAIL survivors=[$survivors]"
    return 1
  fi
  return 0
}

cleanup_fail() {
  say "cleanup deadline left run-owned processes alive (see CLEANUP_FAIL lines above)"
  echo "TEST FAILED"
  exit 1
}

on_exit() {
  group_cleanup || true
}
trap on_exit EXIT
trap 'exit 130' INT TERM

copy_evidence() {
  tag="$1"
  [ -n "$LOG_DIR" ] || return 0
  mkdir -p "$LOG_DIR" 2>/dev/null
  [ -f "$LOG" ] && cp "$LOG" "$LOG_DIR/watcher-$tag.log" 2>/dev/null
  [ -f "$ERRLOG" ] && cp "$ERRLOG" "$LOG_DIR/errors-$tag.log" 2>/dev/null
  return 0
}

fail() {
  say "FAIL [$GROUP] $1"
  say "FAIL_EVIDENCE last_http_body=[$LAST_BODY] last_http_err=[$LAST_ERR]"
  say "FAIL_EVIDENCE watcher_pid=$WATCHER_PID watcher_state=$(pid_state "$WATCHER_PID")"
  say "FAIL_EVIDENCE old_pid=$PID1 old_state=$(pid_state "$PID1") new_pid=${PID2:-unobserved}"
  [ -f "$LOG" ] && { say "--- watcher log ---"; cat "$LOG"; say "--- end watcher log ---"; }
  [ -f "$ERRLOG" ] && { say "--- http/probe errors ---"; cat "$ERRLOG"; say "--- end errors ---"; }
  copy_evidence "$GROUP-fail"
  group_cleanup || true
  echo "TEST FAILED"
  exit 1
}

# req: GET / on 127.0.0.1:$PORT. Body to stdout; HTTP-level problems (non-200
# status, transport error) go to $ERRLOG and set LAST_ERR.
req() {
  out=$("$NODE" -e '
    const http = require("http");
    const r = http.get({ host: "127.0.0.1", port: Number(process.env.WATCH_SERVICE_PORT), path: "/", timeout: 5000 }, (res) => {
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
  ' 2>>"$ERRLOG")
  rc=$?
  if [ "$rc" -ne 0 ]; then
    LAST_ERR="req_rc=$rc"
    return 1
  fi
  LAST_BODY="$out"
  LAST_ERR=""
  return 0
}

# bind_probe: prints FREE (exit 0), EADDRINUSE (exit 1), OTHER:<code> (exit 2).
bind_probe() {
  "$NODE" -e '
    const net = require("net");
    const s = net.createServer();
    s.listen({ host: "127.0.0.1", port: Number(process.env.WATCH_SERVICE_PORT), exclusive: true }, () => {
      s.close(() => { process.stdout.write("FREE"); process.exit(0); });
    });
    s.on("error", (e) => { process.stdout.write(e.code || "UNKNOWN"); process.exit(e.code === "EADDRINUSE" ? 1 : 2); });
  ' 2>>"$ERRLOG"
}

# check_body <marker> <body>: status was 200 (req checked it); body must be
# "<marker>:<numeric pid>:<this run id>:<expected port>".
check_body() {
  body="$2"
  f1=$(echo "$body" | cut -d: -f1)
  f2=$(echo "$body" | cut -d: -f2)
  f3=$(echo "$body" | cut -d: -f3)
  f4=$(echo "$body" | cut -d: -f4)
  [ "$f1" = "$1" ] || return 1
  case "$f2" in ''|*[!0-9]*) return 1 ;; esac
  [ "$f2" -gt 0 ] 2>/dev/null || return 1
  [ "$f3" = "$RUN_ID" ] || return 1
  [ "$f4" = "$PORT" ] || return 1
  return 0
}

# wait_marker <marker> <timeout_secs>: poll validated responses until the
# marker appears. The deadline is enforced BOTH before issuing a request AND
# after it returns: a valid response that arrives after the deadline must
# count as a timeout, not a success (a blocking connect can return well past
# the nominal budget). Fails fast if the watcher dies.
wait_marker() {
  marker="$1"; timeout="$2"
  t0=$(now)
  end=$(( t0 + timeout ))
  while [ "$(now)" -lt "$end" ]; do
    if ! kill -0 "$WATCHER_PID" 2>/dev/null; then
      LAST_ERR="watcher_exited_waited_$(( $(now) - t0 ))s"
      fail "watcher pid $WATCHER_PID exited while waiting for $marker"
    fi
    if req && check_body "$marker" "$LAST_BODY"; then
      if [ "$(now)" -ge "$end" ]; then
        LAST_ERR="deadline_exceeded_${timeout}s_late_response_$(( $(now) - t0 ))s"
        return 1
      fi
      say "wait: $marker observed after $(( $(now) - t0 ))s body=[$LAST_BODY]"
      return 0
    fi
    sleep 1
  done
  LAST_ERR="timeout_after_${timeout}s waited_$(( $(now) - t0 ))s"
  return 1
}

file_id() {
  stat -c %i "$1" 2>/dev/null || ls -i "$1" | awk '{print $1}'
}
marker_line() {
  grep "const MARKER" "$1" 2>/dev/null | head -1
}

# save_direct: generate V2 from the pristine template and write it back IN
# PLACE (truncate+write, inode preserved). Never reads the live target as
# input, so a half-written file can never become the new version.
save_direct() {
  say "SAVE method=direct write-back from pristine template (truncate+write in place; inode preserved)"
  ib=$(file_id "$TARGET"); mb=$(marker_line "$TARGET")
  say "SAVE before inode=$ib marker=[$mb]"
  sed "s/const MARKER = 'V1';/const MARKER = 'V2';/" "$TPL" > "$TARGET" || fail "direct save failed"
  ia=$(file_id "$TARGET"); ma=$(marker_line "$TARGET")
  say "SAVE after inode=$ia marker=[$ma]"
  [ "$ia" = "$ib" ] || say "SAVE note: inode changed $ib -> $ia (unexpected for direct write-back)"
  case "$ma" in *"'V2'"*) ;; *) fail "direct save: read-back marker not V2: [$ma]" ;; esac
}

start_watcher() {
  : > "$LOG"
  : > "$ERRLOG"
  "$NODE" --watch --watch-preserve-output "$TARGET" </dev/null >"$LOG" 2>&1 &
  WATCHER_PID=$!
  say "run=$GROUP watcher_pid=$WATCHER_PID"
}

# group_env <tag>: fresh exclusive temp dir, port, run id, pristine template.
# Per-group state is fully reset here: no HTTP response or error from a
# previous group may leak into this one. The temp dir is created with
# mktemp -d (unique per group) and removed only by this run's cleanup.
group_env() {
  GROUP="$1"
  PID1=""; PID2=""; LAST_BODY=""; LAST_ERR=""
  WORK=$(mktemp -d "$WORK_ROOT/watchsrv-$GROUP-XXXXXX") || fail "cannot create exclusive temp dir under $WORK_ROOT"
  [ -n "$WORK" ] && [ -d "$WORK" ] || fail "mktemp returned no directory: [$WORK]"
  LOG="$WORK/watcher.log"
  ERRLOG="$WORK/http-errors.log"
  TPL="$WORK/watch-service-target.tpl.cjs"
  TARGET="$WORK/watch-service-target.cjs"
  cp "$TARGET_SOURCE" "$TPL" || fail "cannot copy target source: $TARGET_SOURCE"
  RUN_ID="$(now)-$GROUP-$$"
  case "$GROUP" in
    A) PORT=$((40000 + ($$ % 5000))) ;;
    *) PORT=$((45000 + ($$ % 5000))) ;;
  esac
  export WATCH_SERVICE_PORT="$PORT" WATCH_SERVICE_RUN_ID="$RUN_ID"
  say "run=$GROUP port=$PORT run_id=$RUN_ID"
  probe=$(bind_probe)
  case "$probe" in
    FREE) ;;
    *) fail "port conflict: 127.0.0.1:$PORT probe=[$probe]" ;;
  esac
}

# run_control: no-edit control. Must stay V1, same pid, no restart.
run_control() {
  group_env A
  cp "$TPL" "$TARGET"
  start_watcher
  if ! wait_marker "V1" "$START_TIMEOUT"; then
    fail "control: no validated V1 within ${START_TIMEOUT}s"
  fi
  PID1=$(echo "$LAST_BODY" | cut -d: -f2)
  say "run=A req1=$LAST_BODY"
  sleep 1
  req || fail "control: second request failed"
  check_body "V1" "$LAST_BODY" || fail "control: second response invalid: [$LAST_BODY]"
  PID2=$(echo "$LAST_BODY" | cut -d: -f2)
  [ "$PID2" = "$PID1" ] || fail "control: child pid changed without edit: $PID1 -> $PID2"
  say "run=A req2=$LAST_BODY (pid stable, compared to $PID1)"
  sleep "$QUIET_SECS"
  req || fail "control: third request failed"
  check_body "V1" "$LAST_BODY" || fail "control: response invalid after quiet wait: [$LAST_BODY]"
  [ "$(echo "$LAST_BODY" | cut -d: -f2)" = "$PID1" ] || fail "control: pid changed during quiet wait"
  if grep -q "Restarting" "$LOG" 2>/dev/null; then
    fail "control: watcher restarted without any file edit"
  fi
  say "run=A req3=$LAST_BODY quiet=${QUIET_SECS}s (no restart, no false V2)"
  say "RESULT group=A inode=$(file_id "$TARGET") watcher_pid=$WATCHER_PID old_pid=$PID1 new_pid=unobserved port=$PORT last_response=[$LAST_BODY] old_exit=unobserved"
  copy_evidence "run-A"
  group_cleanup || cleanup_fail
}

# run_formal: the actual scenario — service listening, rewrite the entry in
# place, the same port serves V2 from a new child pid.
run_formal() {
  group_env B
  cp "$TPL" "$TARGET"
  start_watcher
  if ! wait_marker "V1" "$START_TIMEOUT"; then
    fail "formal: no validated V1 within ${START_TIMEOUT}s"
  fi
  PID1=$(echo "$LAST_BODY" | cut -d: -f2)
  say "run=B req1=$LAST_BODY"
  sleep 1
  req || fail "formal: second request failed"
  check_body "V1" "$LAST_BODY" || fail "formal: second response invalid: [$LAST_BODY]"
  PID2=$(echo "$LAST_BODY" | cut -d: -f2)
  [ "$PID2" = "$PID1" ] || fail "formal: child pid changed before save: $PID1 -> $PID2"
  say "run=B req2=$LAST_BODY (pid stable before save, compared to $PID1)"

  save_direct

  if ! wait_marker "V2" "$RESTART_TIMEOUT"; then
    fail "formal: no validated V2 within ${RESTART_TIMEOUT}s after save"
  fi
  PID2=$(echo "$LAST_BODY" | cut -d: -f2)
  say "run=B req_after_save=$LAST_BODY"
  [ "$PID2" != "$PID1" ] || fail "formal: child pid did not change after save (still $PID1)"
  # Same port twice in a row: the handoff must hold, not flap.
  req || fail "formal: second post-save request failed"
  check_body "V2" "$LAST_BODY" || fail "formal: second post-save response invalid: [$LAST_BODY]"
  [ "$(echo "$LAST_BODY" | cut -d: -f2)" = "$PID2" ] || fail "formal: child pid changed again: $PID2 -> $LAST_BODY"
  say "run=B req_post2=$LAST_BODY (same port, same new pid, consecutive V2)"
  # Exclusive ownership: ONLY an explicit EADDRINUSE is the expected rejection.
  probe=$(bind_probe)
  if [ "$probe" != "EADDRINUSE" ]; then
    fail "formal: second bind to $PORT probe=[$probe] (expected EADDRINUSE)"
  fi
  say "run=B port=$PORT exclusive (second bind: EADDRINUSE)"
  # Old process exit is its own observation with its own evidence.
  t0=$(now)
  end=$(( t0 + OLD_PID_TIMEOUT ))
  old_state=""
  while [ "$(now)" -lt "$end" ]; do
    old_state=$(pid_state "$PID1")
    case "$old_state" in gone) break ;; esac
    sleep 1
  done
  say "run=B old_pid=$PID1 state=$old_state after $(( $(now) - t0 ))s"
  case "$old_state" in
    gone) ;;
    *) fail "formal: old child $PID1 did not exit (state=$old_state); port reusable but process not gone" ;;
  esac
  # Watcher must still be alive (one watcher, never restarted by hand).
  kill -0 "$WATCHER_PID" 2>/dev/null || fail "formal: watcher pid $WATCHER_PID died during handoff"
  say "run=B watcher_pid=$WATCHER_PID still alive (state=$(pid_state "$WATCHER_PID"))"
  say "RESULT group=B inode=$(file_id "$TARGET") watcher_pid=$WATCHER_PID old_pid=$PID1 new_pid=$PID2 port=$PORT last_response=[$LAST_BODY] old_exit=observed"
  copy_evidence "run-B"
  group_cleanup || cleanup_fail
}

say "node $("$NODE" -p 'process.versions.node' 2>/dev/null) target_source=$TARGET_SOURCE"
say "=== control group (no file edit, must never see V2) ==="
run_control
say "=== formal group (service listening, rewrite entry in place, same port serves V2) ==="
run_formal
say "RESULT_SUMMARY control=PASS formal=PASS"
echo "TEST PASSED"
exit 0
