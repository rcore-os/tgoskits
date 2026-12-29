#!/bin/sh
set -eu

BASE_DIR="${SQLITE_BASE_DIR:-/var/tmp}"
WORKDIR="$BASE_DIR/sqlite3_deep_L4_$$"
DB="$WORKDIR/l4.db"
PID_A=""
PID_W1=""
PID_W2=""
PID_R1=""

cleanup() {
    for p in $PID_A $PID_W1 $PID_W2 $PID_R1; do
        kill -9 "$p" 2>/dev/null || true
        wait "$p" 2>/dev/null || true
    done
    exec 3>&- 2>/dev/null || true
    exec 4<&- 2>/dev/null || true
    exec 7<&- 2>/dev/null || true
    exec 8>&- 2>/dev/null || true
    exec 9<&- 2>/dev/null || true
    exec 9>&- 2>/dev/null || true
    rm -rf "$WORKDIR"
}
trap cleanup EXIT INT TERM

NL='
'
last_line() {
    printf '%s' "${1##*"$NL"}"
}

mkdir -p "$WORKDIR"

echo "=== L4_concurrency_fcntl_lock BEGIN (WORKDIR=$WORKDIR) ==="
t0="$(date +%s)"

sqlite3 -bail -batch "$DB" << 'SQL' >/dev/null
PRAGMA journal_mode = DELETE;
CREATE TABLE lock_test (id INTEGER PRIMARY KEY, who TEXT NOT NULL);
CREATE TABLE counters (id INTEGER PRIMARY KEY, val INTEGER NOT NULL);
CREATE TABLE audit (id INTEGER PRIMARY KEY AUTOINCREMENT, worker INTEGER NOT NULL, step INTEGER NOT NULL);
INSERT INTO counters VALUES (1, 0);
SQL

# Part A: Process A holds BEGIN EXCLUSIVE; Process B (busy_timeout=0) must get SQLITE_BUSY
IN_FIFO="$WORKDIR/a.in"
OUT_FIFO="$WORKDIR/a.out"
mkfifo "$IN_FIFO" "$OUT_FIFO"

sqlite3 -bail -batch "$DB" < "$IN_FIFO" > "$OUT_FIFO" 2>"$WORKDIR/a.err" &
PID_A=$!
exec 3>"$IN_FIFO"
exec 4<"$OUT_FIFO"

cat >&3 << 'SQL'
BEGIN EXCLUSIVE;
INSERT INTO lock_test VALUES (1, 'holder');
SELECT 'LOCK_HELD';
SQL

held=0
while IFS= read -r line <&4; do
    if [ "$line" = "LOCK_HELD" ]; then
        held=1
        break
    fi
done
test "$held" -eq 1

b_rc=0
sqlite3 -bail -batch "$DB" "PRAGMA busy_timeout = 0; INSERT INTO lock_test VALUES (2, 'contender');" >"$WORKDIR/b.out" 2>"$WORKDIR/b.err" || b_rc=$?
echo "L4 contender exit=$b_rc stderr=$(cat "$WORKDIR/b.err")"
test "$b_rc" -ne 0
grep -qi "database is locked" "$WORKDIR/b.err"

cat >&3 << 'SQL'
COMMIT;
.quit
SQL
exec 3>&-
wait "$PID_A"
PID_A=""
exec 4<&-

lt_res="$(sqlite3 -bail -batch "$DB" "SELECT COUNT(*), GROUP_CONCAT(who) FROM lock_test;")"
echo "L4 after lock release: $lt_res"
test "$lt_res" = "1|holder"

# Part B: 2 writers (5 sessions x 5 txns each) + 1 persistent event-driven FIFO reader
EVT_FIFO="$WORKDIR/evt.fifo"
ACK_FIFO="$WORKDIR/ack.fifo"
mkfifo "$EVT_FIFO" "$ACK_FIFO"

run_writer() {
    wid="$1"
    sess=1
    while [ "$sess" -le 5 ]; do
        printf 'T\n' >&8 2>/dev/null || true
        {
            printf 'PRAGMA busy_timeout = 30000;\n'
            txn=1
            while [ "$txn" -le 5 ]; do
                i=$(( (sess - 1) * 5 + txn ))
                cat << SQL
BEGIN IMMEDIATE;
UPDATE counters SET val = val + 1 WHERE id = 1;
WITH RECURSIVE s(k) AS (
    SELECT 1 UNION ALL SELECT k + 1 FROM s WHERE k < 10
)
INSERT INTO audit(worker, step) SELECT ${wid}, (${i} * 100) + k FROM s;
COMMIT;
SQL
                txn=$((txn + 1))
            done
        } | sqlite3 -bail -batch "$DB" >/dev/null
        if [ "$wid" -eq 1 ] && [ "$sess" -eq 1 ]; then
            printf 'M\n' >&8
            ack=""
            if ! IFS= read -r ack <&9 || [ "$ack" != "A" ]; then
                echo "FAIL: writer 1 missed reader mid-point ACK (ack='$ack')" >&2
                exit 1
            fi
            exec 9<&-
        else
            printf 'T\n' >&8 2>/dev/null || true
        fi
        sess=$((sess + 1))
    done
    exec 8>&- 2>/dev/null || true
}

run_reader() {
    R_IN="$WORKDIR/r_sql.in"
    R_OUT="$WORKDIR/r_sql.out"
    mkfifo "$R_IN" "$R_OUT"
    SQL_PID=""

    reader_cleanup() {
        if [ -n "$SQL_PID" ]; then
            kill -9 "$SQL_PID" 2>/dev/null || true
            wait "$SQL_PID" 2>/dev/null || true
        fi
        exec 3>&- 2>/dev/null || true
        exec 4<&- 2>/dev/null || true
        exec 7<&- 2>/dev/null || true
        exec 9>&- 2>/dev/null || true
    }
    trap reader_cleanup EXIT INT TERM

    sqlite3 -bail -batch "$DB" < "$R_IN" > "$R_OUT" 2>"$WORKDIR/r_sql.err" &
    SQL_PID=$!
    exec 3>"$R_IN"
    exec 4<"$R_OUT"

    cat >&3 << 'SQL'
PRAGMA busy_timeout = 30000;
SELECT 'R_READY';
SQL

    ready=0
    while IFS= read -r line <&4; do
        if [ "$line" = "R_READY" ]; then
            ready=1
            break
        fi
    done
    test "$ready" -eq 1

    exec 7<"$EVT_FIFO"
    exec 9>"$ACK_FIFO"
    prev=-1
    checks=0
    mid_uniq=0
    seen_mid="|"
    while IFS= read -r _tok <&7; do
        k=1
        while [ "$k" -le 2 ]; do
            printf 'SELECT val, (SELECT COUNT(*) FROM audit) FROM counters WHERE id = 1;\n' >&3
            row=""
            if ! IFS= read -r row <&4; then
                echo "FAIL: reader EOF waiting for query row (checks=$checks)" >&2
                exit 1
            fi
            case "$row" in
                ""|*[!0-9\|]*)
                    echo "FAIL: invalid reader row: '$row'" >&2
                    exit 1
                    ;;
            esac
            v="${row%%|*}"
            ac="${row##*|}"
            if [ -z "$v" ] || [ -z "$ac" ] || [ "${v}|${ac}" != "$row" ]; then
                echo "FAIL: malformed reader row: '$row'" >&2
                exit 1
            fi
            if [ "$v" -lt "$prev" ]; then
                echo "FAIL: non-monotonic counter read: $v < $prev" >&2
                exit 1
            fi
            if [ "$ac" -ne $((v * 10)) ]; then
                echo "FAIL: torn transaction visible to reader: val=$v audit_count=$ac" >&2
                exit 1
            fi
            if [ "$v" -gt 0 ] && [ "$v" -lt 50 ]; then
                case "$seen_mid" in
                    *"|${v}|"*) ;;
                    *)
                        seen_mid="${seen_mid}${v}|"
                        mid_uniq=$((mid_uniq + 1))
                        ;;
                esac
            fi
            prev="$v"
            checks=$((checks + 1))
            k=$((k + 1))
        done
        if [ "$_tok" = "M" ]; then
            printf 'A\n' >&9
        fi
    done

    printf '.quit\n' >&3
    exec 3>&-
    exec 4<&-
    exec 7<&-
    exec 9>&-
    wait "$SQL_PID"
    SQL_PID=""

    test "$checks" -ge 20
    test "$mid_uniq" -ge 1
    echo "L4 reader: checks=$checks mid_uniq=$mid_uniq"
}

run_reader >"$WORKDIR/r1.out" 2>"$WORKDIR/r1.err" &
PID_R1=$!
exec 8>"$EVT_FIFO"
exec 9<"$ACK_FIFO"
run_writer 1 >"$WORKDIR/w1.out" 2>"$WORKDIR/w1.err" &
PID_W1=$!
exec 9<&-
run_writer 2 >"$WORKDIR/w2.out" 2>"$WORKDIR/w2.err" &
PID_W2=$!
exec 8>&-

fail=0
wait "$PID_W1" || { echo "FAIL: writer 1 failed: $(cat "$WORKDIR/w1.err")" >&2; fail=1; }
PID_W1=""
wait "$PID_W2" || { echo "FAIL: writer 2 failed: $(cat "$WORKDIR/w2.err")" >&2; fail=1; }
PID_W2=""
wait "$PID_R1" || { echo "FAIL: reader failed: $(cat "$WORKDIR/r1.err") $(cat "$WORKDIR/r_sql.err" 2>/dev/null || true)" >&2; fail=1; }
PID_R1=""
test "$fail" -eq 0
cat "$WORKDIR/r1.out"

final="$(sqlite3 -bail -batch "$DB" "SELECT val, (SELECT COUNT(*) FROM audit) FROM counters WHERE id = 1;")"
echo "L4 concurrent final (val|audit): $final"
test "$final" = "50|500"

ic="$(sqlite3 -bail -batch "$DB" "PRAGMA integrity_check;")"
echo "L4 integrity_check: $ic"
test "$ic" = "ok"

t1="$(date +%s)"
echo "=== L4_concurrency_fcntl_lock PASS ($((t1 - t0))s) ==="
