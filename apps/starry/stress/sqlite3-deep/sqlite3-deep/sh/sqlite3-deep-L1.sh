#!/bin/sh
set -eu

BASE_DIR="${SQLITE_BASE_DIR:-/var/tmp}"
WORKDIR="$BASE_DIR/sqlite3_deep_L1_$$"
DB="$WORKDIR/l1.db"

cleanup() {
    rm -rf "$WORKDIR"
}
trap cleanup EXIT INT TERM

mkdir -p "$WORKDIR"

echo "=== L1_crud_tx_blob BEGIN (WORKDIR=$WORKDIR) ==="
t0="$(date +%s)"

# 1. Single-transaction bulk insert of 2000 rows + 10 categories
sqlite3 -bail -batch "$DB" << 'SQL'
PRAGMA synchronous = FULL;
CREATE TABLE categories (
    id INTEGER PRIMARY KEY,
    label TEXT NOT NULL
);
CREATE TABLE items (
    id INTEGER PRIMARY KEY,
    cat_id INTEGER NOT NULL,
    name TEXT NOT NULL,
    score INTEGER NOT NULL,
    payload TEXT NOT NULL
);

BEGIN;
WITH RECURSIVE c(x) AS (
    SELECT 1 UNION ALL SELECT x + 1 FROM c WHERE x < 10
)
INSERT INTO categories(id, label)
SELECT x, 'cat-' || x FROM c;

WITH RECURSIVE cnt(x) AS (
    SELECT 1 UNION ALL SELECT x + 1 FROM cnt WHERE x < 2000
)
INSERT INTO items(id, cat_id, name, score, payload)
SELECT x, ((x - 1) % 10) + 1, 'item-' || x, x * 3,
       printf('payload-%04d-%s', x, hex(zeroblob(32)))
FROM cnt;
COMMIT;
SQL

# Verify counts and exact sum: sum(1..2000) * 3 = 2001000 * 3 = 6003000
res="$(sqlite3 -bail -batch "$DB" "SELECT COUNT(*), SUM(score) FROM items;")"
echo "L1 after bulk insert: $res"
test "$res" = "2000|6003000"

# 2. Multi-table JOIN + GROUP BY + HAVING
join_res="$(sqlite3 -bail -batch "$DB" "
SELECT COUNT(*), MIN(cnt), MAX(cnt), SUM(total_score) FROM (
    SELECT c.label, COUNT(i.id) AS cnt, SUM(i.score) AS total_score
    FROM categories c
    INNER JOIN items i ON i.cat_id = c.id
    GROUP BY c.id, c.label
    HAVING COUNT(i.id) = 200
);
")"
echo "L1 JOIN/GROUP BY: $join_res"
test "$join_res" = "10|200|200|6003000"

# 3. UPDATE 500 rows (+10 each => +5000), DELETE 400 rows (id > 1600), and ROLLBACK
# sum(1..1600) * 3 = 3842400; + 5000 = 3847400
sqlite3 -bail -batch "$DB" << 'SQL'
BEGIN;
UPDATE items SET score = score + 10, name = name || '-upd' WHERE id <= 500;
DELETE FROM items WHERE id > 1600;
COMMIT;

BEGIN;
INSERT INTO items(id, cat_id, name, score, payload) VALUES (9999, 1, 'rollback-row', 12345, 'temp');
UPDATE items SET score = 0 WHERE id <= 100;
ROLLBACK;
SQL

res="$(sqlite3 -bail -batch "$DB" "SELECT COUNT(*), SUM(score) FROM items;")"
echo "L1 after UPDATE/DELETE/ROLLBACK: $res"
test "$res" = "1600|3847400"

# 4. 64KB (65536B) and 256KB (262144B) deterministic binary BLOB write/read/reopen
sqlite3 -bail -batch "$DB" << 'SQL'
CREATE TABLE blobs (
    id INTEGER PRIMARY KEY,
    expected_len INTEGER NOT NULL,
    data BLOB NOT NULL
);

BEGIN;
WITH RECURSIVE p64(i, s) AS (
    SELECT 1, CAST('00112233445566778899AABBCCDDEEFF' AS TEXT)
    UNION ALL
    SELECT i + 1, s || s FROM p64 WHERE i < 13
)
INSERT INTO blobs(id, expected_len, data)
SELECT 1, 65536, unhex(s) FROM p64 WHERE i = 13;

WITH RECURSIVE p256(i, s) AS (
    SELECT 1, CAST('FFEEDDCCBBAA99887766554433221100' AS TEXT)
    UNION ALL
    SELECT i + 1, s || s FROM p256 WHERE i < 15
)
INSERT INTO blobs(id, expected_len, data)
SELECT 2, 262144, unhex(s) FROM p256 WHERE i = 15;
COMMIT;
SQL

blob_check="$(sqlite3 -bail -batch "$DB" << 'SQL'
WITH RECURSIVE
p64(i, s) AS (
    SELECT 1, CAST('00112233445566778899AABBCCDDEEFF' AS TEXT)
    UNION ALL SELECT i + 1, s || s FROM p64 WHERE i < 13
),
p256(i, s) AS (
    SELECT 1, CAST('FFEEDDCCBBAA99887766554433221100' AS TEXT)
    UNION ALL SELECT i + 1, s || s FROM p256 WHERE i < 15
)
SELECT
    (SELECT length(data) FROM blobs WHERE id = 1),
    (SELECT data = unhex((SELECT s FROM p64 WHERE i = 13)) FROM blobs WHERE id = 1),
    (SELECT length(data) FROM blobs WHERE id = 2),
    (SELECT data = unhex((SELECT s FROM p256 WHERE i = 15)) FROM blobs WHERE id = 2);
SQL
)"
echo "L1 BLOB check: $blob_check"
test "$blob_check" = "65536|1|262144|1"

# 5. Integrity check
ic="$(sqlite3 -bail -batch "$DB" "PRAGMA integrity_check;")"
echo "L1 integrity_check: $ic"
test "$ic" = "ok"

t1="$(date +%s)"
echo "=== L1_crud_tx_blob PASS ($((t1 - t0))s) ==="
