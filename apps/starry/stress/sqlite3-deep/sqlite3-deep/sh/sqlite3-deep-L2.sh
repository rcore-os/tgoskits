#!/bin/sh
set -eu

BASE_DIR="${SQLITE_BASE_DIR:-/var/tmp}"
WORKDIR="$BASE_DIR/sqlite3_deep_L2_$$"
DB1="$WORKDIR/l2_vacuum.db"
DB2="$WORKDIR/l2_autovacuum.db"

cleanup() {
    rm -rf "$WORKDIR"
}
trap cleanup EXIT INT TERM

file_size() {
    wc -c < "$1" | tr -d ' \t\r\n'
}

mkdir -p "$WORKDIR"

echo "=== L2_index_vacuum_truncate BEGIN (WORKDIR=$WORKDIR) ==="
t0="$(date +%s)"

# Part A: Composite + Unique indexes -> insert 2500 rows -> delete 80% -> VACUUM
sqlite3 -bail -batch "$DB1" << 'SQL'
CREATE TABLE records (
    id INTEGER PRIMARY KEY,
    tenant INTEGER NOT NULL,
    code TEXT NOT NULL,
    grp INTEGER NOT NULL,
    val INTEGER NOT NULL,
    pad TEXT NOT NULL
);
CREATE UNIQUE INDEX idx_records_tenant_code ON records(tenant, code);
CREATE INDEX idx_records_grp_val ON records(grp, val);

BEGIN;
WITH RECURSIVE cnt(x) AS (
    SELECT 1 UNION ALL SELECT x + 1 FROM cnt WHERE x < 2500
)
INSERT INTO records(id, tenant, code, grp, val, pad)
SELECT x, (x % 25), printf('CODE-%06d', x), (x % 50), x * 7,
       hex(zeroblob(256))
FROM cnt;
COMMIT;
SQL

# Verify UNIQUE composite index rejects duplicate
dup_err="$WORKDIR/dup.err"
if sqlite3 -bail -batch "$DB1" "INSERT INTO records(id, tenant, code, grp, val, pad) VALUES (99999, 1, 'CODE-000001', 1, 1, 'x');" 2>"$dup_err"; then
    echo "FAIL: duplicate composite unique key unexpectedly succeeded" >&2
    exit 1
fi
grep -qi "UNIQUE constraint failed" "$dup_err"

# Verify composite index is used by query planner
plan="$(sqlite3 -bail -batch "$DB1" "EXPLAIN QUERY PLAN SELECT id FROM records WHERE grp = 5 AND val > 1000;")"
echo "L2 query plan: $(printf '%s\n' "$plan" | tr '\n' ' ')"
printf '%s\n' "$plan" | grep -q "idx_records_grp_val"

size_before="$(file_size "$DB1")"
echo "L2 manual VACUUM size before delete: $size_before bytes"
test "$size_before" -gt 1000000

# Delete 80% of rows (keep id <= 500, delete 2000 rows)
sqlite3 -bail -batch "$DB1" "BEGIN; DELETE FROM records WHERE id > 500; COMMIT;"
cnt_after="$(sqlite3 -bail -batch "$DB1" "SELECT COUNT(*) FROM records;")"
test "$cnt_after" = "500"

sqlite3 -bail -batch "$DB1" "VACUUM;"
size_after="$(file_size "$DB1")"
echo "L2 manual VACUUM size after VACUUM: $size_after bytes"
test "$size_after" -lt $((size_before / 2))

ic1="$(sqlite3 -bail -batch "$DB1" "PRAGMA integrity_check;")"
echo "L2 DB1 integrity_check: $ic1"
test "$ic1" = "ok"

# Part B: PRAGMA auto_vacuum = FULL (must shrink on commit without manual VACUUM)
av_mode="$(sqlite3 -bail -batch "$DB2" << 'SQL'
PRAGMA auto_vacuum = FULL;
CREATE TABLE av_records (
    id INTEGER PRIMARY KEY,
    tenant INTEGER NOT NULL,
    code TEXT NOT NULL,
    pad TEXT NOT NULL
);
CREATE UNIQUE INDEX idx_av_tc ON av_records(tenant, code);

BEGIN;
WITH RECURSIVE cnt(x) AS (
    SELECT 1 UNION ALL SELECT x + 1 FROM cnt WHERE x < 2000
)
INSERT INTO av_records(id, tenant, code, pad)
SELECT x, (x % 20), printf('AV-%06d', x), hex(zeroblob(256))
FROM cnt;
COMMIT;
PRAGMA auto_vacuum;
SQL
)"
echo "L2 auto_vacuum mode: $av_mode"
test "$av_mode" = "1"

av_before="$(file_size "$DB2")"
echo "L2 auto_vacuum size before delete: $av_before bytes"
test "$av_before" -gt 800000

sqlite3 -bail -batch "$DB2" "BEGIN; DELETE FROM av_records WHERE id > 400; COMMIT;"
av_after="$(file_size "$DB2")"
echo "L2 auto_vacuum size after delete: $av_after bytes"
test "$av_after" -lt $((av_before / 2))

av_cnt="$(sqlite3 -bail -batch "$DB2" "SELECT COUNT(*) FROM av_records;")"
test "$av_cnt" = "400"

ic2="$(sqlite3 -bail -batch "$DB2" "PRAGMA integrity_check;")"
echo "L2 DB2 integrity_check: $ic2"
test "$ic2" = "ok"

t1="$(date +%s)"
echo "=== L2_index_vacuum_truncate PASS ($((t1 - t0))s) ==="
