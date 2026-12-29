#!/bin/sh
set -eu

BASE_DIR="${SQLITE_BASE_DIR:-/var/tmp}"
WORKDIR="$BASE_DIR/sqlite3_deep_L6_$$"
DB="$WORKDIR/l6_wal_stress.db"
PIDS=""
RPIDS=""
HOLDER_PID=""

cleanup() {
    for p in $PIDS $RPIDS $HOLDER_PID; do
        kill -9 "$p" 2>/dev/null || true
        wait "$p" 2>/dev/null || true
    done
    exec 5>&- 2>/dev/null || true
    exec 6<&- 2>/dev/null || true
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

echo "=== L6_wal_concurrent_stress BEGIN (WORKDIR=$WORKDIR) ==="
t0="$(date +%s)"

init_out="$(sqlite3 -bail -batch "$DB" << 'SQL'
PRAGMA journal_mode = WAL;
PRAGMA synchronous = FULL;
PRAGMA wal_autocheckpoint = 10;
PRAGMA temp_store = FILE;
PRAGMA mmap_size = 16777216;
CREATE TABLE items (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    writer INTEGER NOT NULL,
    seq INTEGER NOT NULL,
    val INTEGER NOT NULL,
    payload TEXT NOT NULL,
    UNIQUE(writer, seq)
);
CREATE INDEX idx_items_writer_val ON items(writer, val);
CREATE TABLE counters (writer INTEGER PRIMARY KEY, total INTEGER NOT NULL);
INSERT INTO counters VALUES (1,0),(2,0),(3,0),(4,0);
SQL
)"
echo "L6 init: $(printf '%s\n' "$init_out" | tr '\n' ' ')"
printf '%s\n' "$init_out" | grep -qix "wal"
printf '%s\n' "$init_out" | grep -qx "10"
printf '%s\n' "$init_out" | grep -qx "16777216"

# Keep one idle WAL anchor connection open across worker exits so -wal is preserved for explicit truncation
H_IN="$WORKDIR/holder.in"
H_OUT="$WORKDIR/holder.out"
mkfifo "$H_IN" "$H_OUT"
sqlite3 -bail -batch "$DB" < "$H_IN" > "$H_OUT" 2>"$WORKDIR/holder.err" &
HOLDER_PID=$!
exec 5>"$H_IN"
exec 6<"$H_OUT"

cat >&5 << 'SQL'
PRAGMA busy_timeout = 30000;
SELECT COUNT(*) FROM counters;
SELECT 'H_READY';
SQL

h_ready=0
while IFS= read -r line <&6; do
    if [ "$line" = "H_READY" ]; then
        h_ready=1
        break
    fi
done
test "$h_ready" -eq 1

run_l6_reader() {
    r="$1"
    evt_fifo="$2"
    ack_fifo="$3"
    R_IN="$WORKDIR/r${r}_sql.in"
    R_OUT="$WORKDIR/r${r}_sql.out"
    mkfifo "$R_IN" "$R_OUT"
    RSQL_PID=""

    l6_r_cleanup() {
        if [ -n "$RSQL_PID" ]; then
            kill -9 "$RSQL_PID" 2>/dev/null || true
            wait "$RSQL_PID" 2>/dev/null || true
        fi
        exec 3>&- 2>/dev/null || true
        exec 4<&- 2>/dev/null || true
        exec 7<&- 2>/dev/null || true
        exec 9>&- 2>/dev/null || true
    }
    trap l6_r_cleanup EXIT INT TERM
    exec 5>&- 2>/dev/null || true
    exec 6<&- 2>/dev/null || true

    sqlite3 -bail -batch "$DB" < "$R_IN" > "$R_OUT" 2>"$WORKDIR/r${r}_sql.err" &
    RSQL_PID=$!
    exec 3>"$R_IN"
    exec 4<"$R_OUT"

    cat >&3 << 'SQL'
PRAGMA busy_timeout = 30000;
PRAGMA mmap_size = 16777216;
PRAGMA temp_store = FILE;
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

    exec 7<"$evt_fifo"
    exec 9>"$ack_fifo"
    prev=-1
    checks=0
    mid_uniq=0
    seen_mid="|"
    while IFS= read -r _tok <&7; do
        printf 'SELECT (SELECT COUNT(*) FROM items), (SELECT SUM(total) FROM counters);\n' >&3
        row=""
        if ! IFS= read -r row <&4; then
            echo "FAIL: reader $r EOF at check $checks" >&2
            exit 1
        fi
        case "$row" in
            ""|*[!0-9\|]*)
                echo "INVALID ROW in reader $r: '$row'" >&2
                exit 1
                ;;
        esac
        cnt="${row%%|*}"
        tot="${row##*|}"
        if [ -z "$cnt" ] || [ -z "$tot" ] || [ "${cnt}|${tot}" != "$row" ]; then
            echo "MALFORMED ROW in reader $r: '$row'" >&2
            exit 1
        fi
        if [ "$cnt" -ne "$tot" ]; then
            echo "TORN READ in reader $r check $checks: items=$cnt counters=$tot" >&2
            exit 1
        fi
        if [ "$cnt" -lt "$prev" ]; then
            echo "NON-MONOTONIC READ in reader $r: $cnt < $prev" >&2
            exit 1
        fi
        if [ "$cnt" -gt 0 ] && [ "$cnt" -lt 300 ]; then
            case "$seen_mid" in
                *"|${cnt}|"*) ;;
                *)
                    seen_mid="${seen_mid}${cnt}|"
                    mid_uniq=$((mid_uniq + 1))
                    ;;
            esac
        fi
        prev="$cnt"
        checks=$((checks + 1))
        if [ "$_tok" = "M" ]; then
            printf 'A\n' >&9
        fi
    done

    printf '.quit\n' >&3
    exec 3>&-
    exec 4<&-
    exec 7<&-
    exec 9>&-
    wait "$RSQL_PID"
    RSQL_PID=""
    test "$checks" -eq 30
    test "$mid_uniq" -ge 1
    echo "L6 reader $r: checks=$checks mid_uniq=$mid_uniq"
}

run_l6_writer() {
    w="$1"
    need_ack="$2"
    W_IN="$WORKDIR/w${w}_sql.in"
    W_OUT="$WORKDIR/w${w}_sql.out"
    mkfifo "$W_IN" "$W_OUT"
    WSQL_PID=""

    l6_w_cleanup() {
        if [ -n "$WSQL_PID" ]; then
            kill -9 "$WSQL_PID" 2>/dev/null || true
            wait "$WSQL_PID" 2>/dev/null || true
        fi
        exec 3>&- 2>/dev/null || true
        exec 4<&- 2>/dev/null || true
        exec 8>&- 2>/dev/null || true
        exec 9<&- 2>/dev/null || true
    }
    trap l6_w_cleanup EXIT INT TERM
    exec 5>&- 2>/dev/null || true
    exec 6<&- 2>/dev/null || true

    sqlite3 -bail -batch "$DB" < "$W_IN" > "$W_OUT" 2>"$WORKDIR/w${w}_sql.err" &
    WSQL_PID=$!
    exec 3>"$W_IN"
    exec 4<"$W_OUT"

    cat >&3 << 'SQL'
PRAGMA busy_timeout = 30000;
PRAGMA synchronous = FULL;
PRAGMA wal_autocheckpoint = 10;
PRAGMA temp_store = FILE;
PRAGMA mmap_size = 16777216;
SELECT 'W_READY';
SQL

    wready=0
    while IFS= read -r line <&4; do
        if [ "$line" = "W_READY" ]; then
            wready=1
            break
        fi
    done
    test "$wready" -eq 1

    i=1
    while [ "$i" -le 15 ]; do
        base=$(( (i - 1) * 5 ))
        cat >&3 << SQL
BEGIN IMMEDIATE;
INSERT INTO items(writer, seq, val, payload) VALUES
    ($w, $((base + 1)), $((base + 1)), hex(zeroblob(256))),
    ($w, $((base + 2)), $((base + 2)), hex(zeroblob(256))),
    ($w, $((base + 3)), $((base + 3)), hex(zeroblob(256))),
    ($w, $((base + 4)), $((base + 4)), hex(zeroblob(256))),
    ($w, $((base + 5)), $((base + 5)), hex(zeroblob(256)));
UPDATE counters SET total = total + 5 WHERE writer = $w;
COMMIT;
SELECT 'DONE_${i}';
SQL
        done_ok=0
        while IFS= read -r line <&4; do
            if [ "$line" = "DONE_${i}" ]; then
                done_ok=1
                break
            fi
        done
        test "$done_ok" -eq 1
        if [ "$need_ack" -eq 1 ] && [ "$i" -eq 1 ]; then
            printf 'M\n' >&8
            ack=""
            if ! IFS= read -r ack <&9 || [ "$ack" != "A" ]; then
                echo "FAIL: writer $w missed reader mid-point ACK (ack='$ack')" >&2
                exit 1
            fi
            exec 9<&-
        else
            printf 'T\n' >&8 2>/dev/null || true
        fi
        i=$((i + 1))
    done

    printf "SELECT 'SORT:' || COUNT(*) FROM (SELECT id, payload FROM items WHERE writer=%s ORDER BY payload DESC, seq DESC);\n" "$w" >&3
    sort_ok=0
    while IFS= read -r line <&4; do
        if [ "$line" = "SORT:75" ]; then
            sort_ok=1
            break
        fi
    done
    test "$sort_ok" -eq 1

    printf '.quit\n' >&3
    exec 3>&-
    exec 4<&-
    exec 8>&-
    wait "$WSQL_PID"
    WSQL_PID=""
}

EVT1_FIFO="$WORKDIR/evt1.fifo"
ACK1_FIFO="$WORKDIR/ack1.fifo"
EVT2_FIFO="$WORKDIR/evt2.fifo"
ACK2_FIFO="$WORKDIR/ack2.fifo"
mkfifo "$EVT1_FIFO" "$ACK1_FIFO" "$EVT2_FIFO" "$ACK2_FIFO"

# Pair 1: Reader 1 <- Writers 1 (need_ack=1) & 2 (need_ack=0)
run_l6_reader 1 "$EVT1_FIFO" "$ACK1_FIFO" > "$WORKDIR/r1.log" 2>&1 &
RPIDS="$RPIDS $!"
exec 8>"$EVT1_FIFO"
exec 9<"$ACK1_FIFO"
run_l6_writer 1 1 > "$WORKDIR/w1.log" 2>&1 &
PIDS="$PIDS $!"
exec 9<&-
run_l6_writer 2 0 > "$WORKDIR/w2.log" 2>&1 &
PIDS="$PIDS $!"
exec 8>&-

# Pair 2: Reader 2 <- Writers 3 (need_ack=1) & 4 (need_ack=0)
run_l6_reader 2 "$EVT2_FIFO" "$ACK2_FIFO" > "$WORKDIR/r2.log" 2>&1 &
RPIDS="$RPIDS $!"
exec 8>"$EVT2_FIFO"
exec 9<"$ACK2_FIFO"
run_l6_writer 3 1 > "$WORKDIR/w3.log" 2>&1 &
PIDS="$PIDS $!"
exec 9<&-
run_l6_writer 4 0 > "$WORKDIR/w4.log" 2>&1 &
PIDS="$PIDS $!"
exec 8>&-

FAIL=0
for pid in $PIDS $RPIDS; do
    if ! wait "$pid"; then
        FAIL=1
    fi
done
PIDS=""
RPIDS=""
if [ "$FAIL" -ne 0 ]; then
    echo "L6 worker failure!" >&2
    for f in "$WORKDIR"/w*.log "$WORKDIR"/r*.log "$WORKDIR"/*_sql.err; do
        [ -f "$f" ] || continue
        echo "--- $f ---" >&2
        cat "$f" >&2
    done
    exit 1
fi

cat "$WORKDIR/r1.log"
cat "$WORKDIR/r2.log"

# Verify active non-empty -wal is truncated to 0 bytes while HOLDER_PID stays open
test -f "${DB}-wal"
wal_pre="$(wc -c < "${DB}-wal" | tr -d ' \t\r\n')"
test "$wal_pre" -gt 0

ckpt_raw="$(sqlite3 -bail -batch "$DB" "PRAGMA busy_timeout = 30000; PRAGMA wal_checkpoint(TRUNCATE);")"
ckpt="$(last_line "$ckpt_raw")"
ckpt_busy="${ckpt%%|*}"
ckpt_rest="${ckpt#*|}"
ckpt_log="${ckpt_rest%%|*}"
ckpt_done="${ckpt_rest#*|}"
test -n "$ckpt_busy" && test -n "$ckpt_log" && test -n "$ckpt_done"
test "$ckpt_busy" -eq 0
test "$ckpt_log" -eq "$ckpt_done"

test -f "${DB}-wal"
wal_post="$(wc -c < "${DB}-wal" | tr -d ' \t\r\n')"
test "$wal_post" -eq 0
echo "L6 wal_checkpoint(TRUNCATE): $ckpt (wal_size: $wal_pre -> $wal_post bytes)"

printf '.quit\n' >&5
exec 5>&-
exec 6<&-
wait "$HOLDER_PID"
HOLDER_PID=""

final_raw="$(sqlite3 -bail -batch "$DB" "PRAGMA mmap_size = 16777216; PRAGMA temp_store = FILE; SELECT COUNT(*), SUM(val), (SELECT SUM(total) FROM counters) FROM items;")"
final="$(last_line "$final_raw")"
echo "L6 final (rows|sum_val|sum_counters): $final"
test "$final" = "300|11400|300"

ic="$(sqlite3 -bail -batch "$DB" "PRAGMA integrity_check;")"
echo "L6 integrity_check: $ic"
test "$ic" = "ok"

t1="$(date +%s)"
echo "=== L6_wal_concurrent_stress PASS ($((t1 - t0))s) ==="
