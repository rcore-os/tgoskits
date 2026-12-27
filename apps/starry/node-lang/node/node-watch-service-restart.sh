#!/bin/sh
# Check the shared helper and propagate the driver verdict. Only the driver owns cleanup.
set -u

SCRIPT_DIR="$(CDPATH= cd -- "$(dirname -- "$0")" 2>/dev/null && pwd)"
[ -n "$SCRIPT_DIR" ] || { echo "FATAL: cannot resolve script directory for $0"; echo "TEST FAILED"; exit 2; }

# The shared bounded-run helper is mandatory; a missing helper is an explicit
# failure, never a silent unbounded fallback.
HELPER="$SCRIPT_DIR/node-bounded-run.sh"
if [ ! -r "$HELPER" ]; then
  echo "FATAL: missing shared helper node-bounded-run.sh beside $0"
  echo "TEST FAILED"
  exit 2
fi
# shellcheck source=node-bounded-run.sh
. "$HELPER"

DRIVER="$SCRIPT_DIR/watch-service-driver.cjs"
if [ ! -r "$DRIVER" ]; then
  echo "FATAL: missing scenario driver watch-service-driver.cjs beside $0"
  echo "TEST FAILED"
  exit 2
fi

NODE="${NODE:-node}"
if [ -z "${TARGET_SOURCE:-}" ]; then
  TARGET_SOURCE="$SCRIPT_DIR/watch-service-target.cjs"
fi
if [ ! -r "$TARGET_SOURCE" ]; then
  echo "FATAL: TARGET_SOURCE is not readable: $TARGET_SOURCE"
  echo "TEST FAILED"
  exit 2
fi
export NODE TARGET_SOURCE

node_bounded_require_tools "$NODE" timeout kill grep sed tr date sleep || {
  echo "FATAL: required tools missing"
  echo "TEST FAILED"
  exit 2
}

# Bounded Node version self-check through the shared helper's run().
NODE_VER_TIMEOUT="${NODE_VER_TIMEOUT:-10}"
case "$NODE_VER_TIMEOUT" in ''|*[!0-9]*) NODE_VER_TIMEOUT=10 ;; esac
run "$NODE_VER_TIMEOUT" -- "$NODE" -p 'process.versions.node'
if node_bounded_is_timeout_rc "$RUN_RC"; then
  echo "WATCHSRV FAIL reason=[node_version_timeout budget=${NODE_VER_TIMEOUT}s]"
  echo "TEST FAILED"
  exit 2
fi
if [ "$RUN_RC" -ne 0 ]; then
  echo "WATCHSRV FAIL reason=[node_version_failed rc=${RUN_RC} out=[${RUN_OUT}]]"
  echo "TEST FAILED"
  exit 2
fi
NODE_VER="$(printf '%s' "$RUN_OUT" | tr -d '\r' | sed -n '1p')"
case "$NODE_VER" in
  [0-9]*.[0-9]*) : ;;
  *) echo "WATCHSRV FAIL reason=[node_version_unusable out=[${RUN_OUT}]]"; echo "TEST FAILED"; exit 2 ;;
esac
WATCHSRV_NODE_VER="$NODE_VER"
export WATCHSRV_NODE_VER

export WORK_ROOT="${WORK_ROOT:-${TMPDIR:-/tmp}}"

"$NODE" "$DRIVER"
driver_rc=$?
# A signal-terminated driver (rc >= 128, e.g. SIGKILL => 137) could not finish
# its own cleanup. Never claim cleanup happened; fail explicitly instead.
if [ "$driver_rc" -ge 128 ]; then
  echo "WATCHSRV CLEANUP_FAIL reason=[driver_terminated_by_signal rc=${driver_rc}; cleanup state unknown; recovery is the surrounding environment's task]"
  echo "TEST FAILED"
fi
exit "$driver_rc"
