#!/bin/sh
set -eu

BASE_DIR="${SQLITE_BASE_DIR:-/var/tmp}"
WORKDIR="$BASE_DIR/sqlite3_deep_L3_$$"
CHILD_PID=""

cleanup() {
    if [ -n "$CHILD_PID" ]; then
        kill -9 "$CHILD_PID" 2>/dev/null || true
        wait "$CHILD_PID" 2>/dev/null || true
    fi
    exec 3>&- 2>/dev/null || true
    exec 4<&- 2>/dev/null || true
    rm -rf "$WORKDIR"
}
trap cleanup EXIT INT TERM

file_size() {
    wc -c < "$1" | tr -d ' \t\r\n'
}

mkdir -p "$WORKDIR"

echo "=== L3_rollback_fsync_hotjournal BEGIN (WORKDIR=$WORKDIR) ==="
t0="$(date +%s)"

# Part A: Journal modes DELETE / TRUNCATE / PERSIST + SAVEPOINT + ON CONFLICT ROLLBACK
for mode in delete truncate persist; do
    DB="$WORKDIR/l3_${mode}.db"
    res="$(sqlite3 -bail -batch "$DB" << SQL
PRAGMA journal_mode = ${mode};
PRAGMA synchronous = FULL;
CREATE TABLE acc (
    id INTEGER PRIMARY KEY,
    tag TEXT UNIQUE NOT NULL,
    val INTEGER NOT NULL CHECK(val >= 0)
);
INSERT INTO acc VALUES (1, 'a', 10), (2, 'b', 20);

BEGIN;
INSERT INTO acc VALUES (3, 'c', 30);
SAVEPOINT sp1;
INSERT INTO acc VALUES (4, 'd', 40);
SAVEPOINT sp2;
UPDATE acc SET val = 999 WHERE id = 1;
INSERT INTO acc VALUES (5, 'e', 50);
ROLLBACK TO sp2;
RELEASE sp2;
INSERT INTO acc VALUES (6, 'f', 60);
ROLLBACK TO sp1;
RELEASE sp1;
COMMIT;

SELECT COUNT(*), SUM(val) FROM acc;
SQL
)"
    echo "L3 mode=$mode after nested savepoints: $(printf '%s\n' "$res" | tr '\n' ' ')"
    printf '%s\n' "$res" | grep -qi "^${mode}$"
    printf '%s\n' "$res" | grep -qx "3|60"

    # ON CONFLICT ROLLBACK via UNIQUE violation inside multi-statement transaction
    errf="$WORKDIR/err_${mode}_uniq.txt"
    if sqlite3 -bail -batch "$DB" << SQL >/dev/null 2>"$errf"
PRAGMA journal_mode = ${mode};
PRAGMA synchronous = FULL;
BEGIN;
INSERT INTO acc VALUES (10, 'ok_before_uniq', 100);
INSERT OR ROLLBACK INTO acc VALUES (11, 'a', 200);
COMMIT;
SQL
    then
        echo "FAIL: UNIQUE ON CONFLICT ROLLBACK unexpectedly succeeded ($mode)" >&2
        exit 1
    fi
    grep -qi "UNIQUE constraint failed" "$errf"
    after_uniq="$(sqlite3 -bail -batch "$DB" "SELECT COUNT(*), SUM(val) FROM acc;")"
    test "$after_uniq" = "3|60"

    # ON CONFLICT ROLLBACK via CHECK violation inside multi-statement transaction
    errf2="$WORKDIR/err_${mode}_chk.txt"
    if sqlite3 -bail -batch "$DB" << SQL >/dev/null 2>"$errf2"
PRAGMA journal_mode = ${mode};
PRAGMA synchronous = FULL;
BEGIN;
INSERT INTO acc VALUES (12, 'ok_before_chk', 100);
INSERT OR ROLLBACK INTO acc VALUES (13, 'neg', -5);
COMMIT;
SQL
    then
        echo "FAIL: CHECK ON CONFLICT ROLLBACK unexpectedly succeeded ($mode)" >&2
        exit 1
    fi
    grep -qi "CHECK constraint failed" "$errf2"
    after_chk="$(sqlite3 -bail -batch "$DB" "SELECT COUNT(*), SUM(val) FROM acc;")"
    test "$after_chk" = "3|60"

    # Perform a committed write in the selected journal mode and verify journal file semantics
    sqlite3 -bail -batch "$DB" "PRAGMA journal_mode = ${mode}; PRAGMA synchronous = FULL; BEGIN; UPDATE acc SET val = val WHERE id = 1; COMMIT;" >/dev/null
    case "$mode" in
        delete)
            test ! -e "${DB}-journal"
            ;;
        truncate)
            test -f "${DB}-journal"
            jsz="$(file_size "${DB}-journal")"
            echo "L3 mode=truncate journal size: $jsz"
            test "$jsz" -eq 0
            ;;
        persist)
            test -f "${DB}-journal"
            jsz="$(file_size "${DB}-journal")"
            echo "L3 mode=persist journal size: $jsz"
            test "$jsz" -gt 0
            ;;
    esac

    ic="$(sqlite3 -bail -batch "$DB" "PRAGMA integrity_check;")"
    test "$ic" = "ok"
done

# Part B: Real Hot Journal recovery via SIGKILL mid-transaction with main-DB spill proof
HJDB="$WORKDIR/hotjournal.db"
sqlite3 -bail -batch "$HJDB" << 'SQL' >/dev/null
PRAGMA journal_mode = DELETE;
PRAGMA synchronous = FULL;
CREATE TABLE hj (
    id INTEGER PRIMARY KEY,
    val INTEGER NOT NULL,
    pad TEXT NOT NULL
);
BEGIN;
WITH RECURSIVE cnt(x) AS (
    SELECT 1 UNION ALL SELECT x + 1 FROM cnt WHERE x < 500
)
INSERT INTO hj(id, val, pad)
SELECT x, x, replace(hex(zeroblob(256)), '00', 'AA') FROM cnt;
COMMIT;
SQL

# Baseline: count=500, sum=500*501/2 = 125250
base="$(sqlite3 -bail -batch "$HJDB" "SELECT COUNT(*), SUM(val) FROM hj;")"
db_sz_base="$(file_size "$HJDB")"
echo "L3 hot-journal baseline: $base (db_size=$db_sz_base bytes)"
test "$base" = "500|125250"

IN_FIFO="$WORKDIR/hj.in"
OUT_FIFO="$WORKDIR/hj.out"
mkfifo "$IN_FIFO" "$OUT_FIFO"

sqlite3 -bail -batch "$HJDB" < "$IN_FIFO" > "$OUT_FIFO" 2>"$WORKDIR/hj.err" &
CHILD_PID=$!

exec 3>"$IN_FIFO"
exec 4<"$OUT_FIFO"

# Force tiny cache so dirty pages genuinely spill into the main DB and -journal
cat >&3 << 'SQL'
PRAGMA journal_mode = DELETE;
PRAGMA synchronous = FULL;
PRAGMA cache_size = 5;
BEGIN IMMEDIATE;
UPDATE hj SET val = val + 10000, pad = replace(pad, 'AA', 'BB');
WITH RECURSIVE extra(x) AS (
    SELECT 501 UNION ALL SELECT x + 1 FROM extra WHERE x < 800
)
INSERT INTO hj(id, val, pad)
SELECT x, x * 100, replace(hex(zeroblob(256)), '00', 'CC') FROM extra;
SELECT 'HOT_JOURNAL_ARMED';
SQL

armed=0
while IFS= read -r line <&4; do
    if [ "$line" = "HOT_JOURNAL_ARMED" ]; then
        armed=1
        break
    fi
done
test "$armed" -eq 1

test -f "${HJDB}-journal"
jsz_pre="$(file_size "${HJDB}-journal")"
db_sz_pre="$(file_size "$HJDB")"
echo "L3 before SIGKILL: journal=$jsz_pre bytes, db=$db_sz_pre bytes (baseline=$db_sz_base)"
test "$jsz_pre" -gt 0
test "$db_sz_pre" -gt "$db_sz_base"

# Crash child immediately with SIGKILL while holding open dirty transaction
kill -9 "$CHILD_PID"
wait "$CHILD_PID" 2>/dev/null || true
CHILD_PID=""
exec 3>&-
exec 4<&-

test -f "${HJDB}-journal"
jsz_post="$(file_size "${HJDB}-journal")"
echo "L3 hot journal size after SIGKILL: $jsz_post bytes"
test "$jsz_post" -gt 0

# Next connection must automatically recover the hot journal to exact pre-crash state
recovered="$(sqlite3 -bail -batch "$HJDB" "SELECT COUNT(*), SUM(val) FROM hj;")"
echo "L3 after hot-journal recovery: $recovered"
test "$recovered" = "500|125250"

test ! -e "${HJDB}-journal"

ic_hj="$(sqlite3 -bail -batch "$HJDB" "PRAGMA integrity_check;")"
echo "L3 hot-journal integrity_check: $ic_hj"
test "$ic_hj" = "ok"

t1="$(date +%s)"
echo "=== L3_rollback_fsync_hotjournal PASS ($((t1 - t0))s) ==="
