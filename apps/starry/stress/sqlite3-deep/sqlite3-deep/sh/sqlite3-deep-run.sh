#!/bin/sh
set -eu

OK=0
CURRENT_MOD="init"
on_exit() {
    rc=$?
    if [ "$OK" -ne 1 ]; then
        [ "$rc" -ne 0 ] || rc=1
        echo "SQLITE3_DEEP_TEST_FAILED: step=${CURRENT_MOD} rc=${rc}"
    fi
}
trap on_exit EXIT INT TERM

DIR="$(cd "$(dirname "$0")" && pwd)"
export SQLITE_BASE_DIR="${SQLITE_BASE_DIR:-/var/tmp}"
mkdir -p "$SQLITE_BASE_DIR"

echo "SQLITE_DEEP_ENV_BEGIN"
sqlite3 --version
ls -ld "$SQLITE_BASE_DIR"
echo "SQLITE_DEEP_ENV_OK"

t_start="$(date +%s)"
passed=0
for mod in \
    sqlite3-deep-L1.sh \
    sqlite3-deep-L2.sh \
    sqlite3-deep-L3.sh \
    sqlite3-deep-L4.sh \
    sqlite3-deep-L5.sh \
    sqlite3-deep-L6.sh
do
    CURRENT_MOD="$mod"
    sh "$DIR/$mod"
    passed=$((passed + 1))
done

t_end="$(date +%s)"
echo "=== SQLITE3_DEEP_SUMMARY: passed=$passed/6 elapsed=$((t_end - t_start))s ==="
OK=1
echo "SQLITE3_DEEP_TEST_PASSED"
