#!/bin/sh
set -eu

BASE_DIR="${SQLITE_BASE_DIR:-/var/tmp}"
WORKDIR="$BASE_DIR/sqlite3_deep_L5_$$"
DB="$WORKDIR/l5_wal.db"
PID_RA=""
PID_CK=""

cleanup() {
    for p in $PID_RA $PID_CK; do
        kill -9 "$p" 2>/dev/null || true
        wait "$p" 2>/dev/null || true
    done
    exec 3>&- 2>/dev/null || true
    exec 4<&- 2>/dev/null || true
    exec 5>&- 2>/dev/null || true
    exec 6<&- 2>/dev/null || true
    rm -rf "$WORKDIR"
}
trap cleanup EXIT INT TERM

file_size() {
    wc -c < "$1" | tr -d ' \t\r\n'
}

last_line() {
    printf '%s\n' "$1" | tail -n 1
}

mkdir -p "$WORKDIR"

echo "=== L5_wal_snapshot_mmap BEGIN (WORKDIR=$WORKDIR) ==="
t0="$(date +%s)"

init_out="$(sqlite3 -bail -batch "$DB" << 'SQL'
PRAGMA journal_mode = WAL;
PRAGMA mmap_size = 16777216;
PRAGMA synchronous = NORMAL;
CREATE TABLE wal_t (
    id INTEGER PRIMARY KEY,
    tag TEXT NOT NULL,
    pad TEXT NOT NULL
);
BEGIN;
WITH RECURSIVE cnt(x) AS (
    SELECT 1 UNION ALL SELECT x + 1 FROM cnt WHERE x < 200
)
INSERT INTO wal_t(id, tag, pad)
SELECT x, 'seed-' || x, hex(zeroblob(128)) FROM cnt;
COMMIT;
SQL
)"
echo "L5 init output: $(printf '%s\n' "$init_out" | tr '\n' ' ')"
printf '%s\n' "$init_out" | grep -qix "wal"
printf '%s\n' "$init_out" | grep -qx "16777216"

# Part A: Cross-process MVCC snapshot isolation + real mmap(MAP_SHARED) proof via /proc/<pid>/maps
IN_FIFO="$WORKDIR/ra.in"
OUT_FIFO="$WORKDIR/ra.out"
mkfifo "$IN_FIFO" "$OUT_FIFO"

sqlite3 -bail -batch "$DB" < "$IN_FIFO" > "$OUT_FIFO" 2>"$WORKDIR/ra.err" &
PID_RA=$!
exec 3>"$IN_FIFO"
exec 4<"$OUT_FIFO"

cat >&3 << 'SQL'
PRAGMA mmap_size = 16777216;
BEGIN;
SELECT 'SNAP_BEFORE=' || COUNT(*) FROM wal_t;
SQL

snap_before=""
snap_before_seen=0
while IFS= read -r line <&4; do
    case "$line" in
        SNAP_BEFORE=*)
            snap_before="${line#SNAP_BEFORE=}"
            snap_before_seen=1
            break
            ;;
    esac
done
test "$snap_before_seen" -eq 1
echo "L5 Reader A before Writer B: $snap_before"
test "$snap_before" = "200"

# Prove real mmap(MAP_SHARED) for both -shm and main DB in Reader A's /proc/$PID_RA/maps
maps_ra="$(cat "/proc/$PID_RA/maps")"
shm_map="$(printf '%s\n' "$maps_ra" | grep -E ' [r-][w-][x-]s .*l5_wal\.db-shm$' || true)"
db_map="$(printf '%s\n' "$maps_ra" | grep -E ' [r-][w-][x-]s .*l5_wal\.db$' || true)"
echo "L5 /proc/$PID_RA/maps -shm: $(printf '%s\n' "$shm_map" | head -n 1)"
echo "L5 /proc/$PID_RA/maps db:   $(printf '%s\n' "$db_map" | head -n 1)"
test -n "$shm_map"
test -n "$db_map"

# Writer B commits 300 more rows while Reader A holds its snapshot
sqlite3 -bail -batch "$DB" << 'SQL' >/dev/null
PRAGMA mmap_size = 16777216;
PRAGMA busy_timeout = 5000;
BEGIN IMMEDIATE;
WITH RECURSIVE cnt(x) AS (
    SELECT 201 UNION ALL SELECT x + 1 FROM cnt WHERE x < 500
)
INSERT INTO wal_t(id, tag, pad)
SELECT x, 'writer-' || x, hex(zeroblob(128)) FROM cnt;
COMMIT;
SQL

test -f "${DB}-wal"
test -f "${DB}-shm"
wal_sz_active="$(file_size "${DB}-wal")"
shm_sz_active="$(file_size "${DB}-shm")"
echo "L5 active -wal=$wal_sz_active bytes, -shm=$shm_sz_active bytes"
test "$wal_sz_active" -gt 0
test "$shm_sz_active" -gt 0

# Reader C (fresh connection) must see all 500 rows
rc_raw="$(sqlite3 -bail -batch "$DB" "PRAGMA mmap_size = 16777216; SELECT COUNT(*) FROM wal_t;")"
rc_cnt="$(last_line "$rc_raw")"
echo "L5 Reader C (new snapshot): $rc_cnt"
test "$rc_cnt" = "500"

# Reader A (still inside original BEGIN) must STILL see 200 rows
cat >&3 << 'SQL'
SELECT 'SNAP_DURING=' || COUNT(*) FROM wal_t;
COMMIT;
.quit
SQL

snap_during=""
snap_during_seen=0
while IFS= read -r line <&4; do
    case "$line" in
        SNAP_DURING=*)
            snap_during="${line#SNAP_DURING=}"
            snap_during_seen=1
            break
            ;;
    esac
done
test "$snap_during_seen" -eq 1
echo "L5 Reader A during/after Writer B commit: $snap_during"
test "$snap_during" = "200"

exec 3>&-
wait "$PID_RA"
PID_RA=""
exec 4<&-

# Part B: Active PRAGMA wal_checkpoint(TRUNCATE) while a WAL connection holds -wal open
IN2="$WORKDIR/ck.in"
OUT2="$WORKDIR/ck.out"
mkfifo "$IN2" "$OUT2"
sqlite3 -bail -batch "$DB" < "$IN2" > "$OUT2" 2>"$WORKDIR/ck.err" &
PID_CK=$!
exec 5>"$IN2"
exec 6<"$OUT2"

cat >&5 << 'SQL'
PRAGMA mmap_size = 16777216;
INSERT INTO wal_t VALUES (501, 'post-ckpt', hex(zeroblob(128)));
SELECT 'WAL_WRITTEN';
SQL
wal_written_seen=0
while IFS= read -r line <&6; do
    if [ "$line" = "WAL_WRITTEN" ]; then
        wal_written_seen=1
        break
    fi
done
test "$wal_written_seen" -eq 1

wal_before_trunc="$(file_size "${DB}-wal")"
echo "L5 -wal before TRUNCATE (active conn): $wal_before_trunc bytes"
test "$wal_before_trunc" -gt 0

cat >&5 << 'SQL'
PRAGMA wal_checkpoint(TRUNCATE);
SELECT 'CKPT_DONE';
SQL
ckpt=""
ckpt_done_seen=0
while IFS= read -r line <&6; do
    if [ "$line" = "CKPT_DONE" ]; then
        ckpt_done_seen=1
        break
    fi
    ckpt="$line"
done
test "$ckpt_done_seen" -eq 1
echo "L5 active wal_checkpoint(TRUNCATE) result: $ckpt"
test "$ckpt" = "0|0|0"

wal_after_trunc="$(file_size "${DB}-wal")"
echo "L5 -wal after TRUNCATE (active conn): $wal_after_trunc bytes"
test "$wal_after_trunc" -eq 0

cat >&5 << 'SQL'
.quit
SQL
exec 5>&-
wait "$PID_CK"
PID_CK=""
exec 6<&-

# Final verification on fresh connection: 501 rows + integrity_check = ok
final_raw="$(sqlite3 -bail -batch "$DB" "PRAGMA mmap_size = 16777216; SELECT COUNT(*), MIN(id), MAX(id) FROM wal_t;")"
final_cnt="$(last_line "$final_raw")"
echo "L5 final check: $final_cnt"
test "$final_cnt" = "501|1|501"

ic_raw="$(sqlite3 -bail -batch "$DB" "PRAGMA mmap_size = 16777216; PRAGMA integrity_check;")"
ic="$(last_line "$ic_raw")"
echo "L5 integrity_check: $ic"
test "$ic" = "ok"

t1="$(date +%s)"
echo "=== L5_wal_snapshot_mmap PASS ($((t1 - t0))s) ==="
