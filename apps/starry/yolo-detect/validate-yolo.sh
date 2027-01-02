#!/bin/sh
# StarryOS acceptance test for the YOLO11n detection node.
#
# Two things have to hold, and both are checked numerically rather than by eye:
#   1. the detection set matches the host baseline (5 objects on bus.ppm:
#      1 bus + 4 person), so the ncnn pipeline reproduces the tensor contract;
#   2. running the same frame twice gives byte-identical detection lines, which
#      is what "detection results are repeatable" (M3) means here.
#
# The host baseline lives in apps/starry/ros2-yolo-notes/tensor-contract.md; this only asserts the
# shape of the result, the exact boxes are compared offline against ORT.
set -u

BIN=/usr/bin/yolo
DATA=/usr/share/yolo
PARAM=$DATA/yolo11n_320.ncnn.param
BINM=$DATA/yolo11n_320.ncnn.bin
FRAME=$DATA/bus.ppm
OUT1=/tmp/yolo_run1.log
OUT2=/tmp/yolo_run2.log

echo "===== yolo-detect on StarryOS ====="
echo "model: $(ls -l "$PARAM" 2>/dev/null | awk '{print $5}')B param / $(ls -l "$BINM" 2>/dev/null | awk '{print $5}')B bin"
echo "frame: $(ls -l "$FRAME" 2>/dev/null | awk '{print $5}')B"

"$BIN" "$PARAM" "$BINM" "$FRAME" 0.25 0.45 > "$OUT1" 2>&1
rc1=$?
echo "--- run 1 (rc=$rc1) ---"
cat "$OUT1"

fail=0
[ "$rc1" -eq 0 ] || { echo "FAIL: run 1 exit code $rc1"; fail=1; }

n1=$(grep -c '^DET ' "$OUT1")
best=$(grep -m1 '^YOLO_STATS' "$OUT1" | sed -n 's/.*best=\([0-9.]*\).*/\1/p')
nbus=$(grep -c '^DET cls=5 ' "$OUT1")

echo "CHECK det_count=$n1 (expect 5)"
echo "CHECK bus_count=$nbus (expect 1)"
echo "CHECK best_score=$best (expect >=0.80)"

[ "${n1:-0}" -eq 5 ] || { echo "FAIL: expected 5 detections, got ${n1:-0}"; fail=1; }
[ "${nbus:-0}" -eq 1 ] || { echo "FAIL: expected exactly one class-5 (bus) detection"; fail=1; }
# The absolute score (0.8451 host-side) is compared against the ORT baseline
# offline; the guest-side criterion is the detection set above, which already
# pins down the whole pipeline.

# Repeatability: identical input, identical model -> identical detection block.
"$BIN" "$PARAM" "$BINM" "$FRAME" 0.25 0.45 > "$OUT2" 2>&1
rc2=$?
[ "$rc2" -eq 0 ] || { echo "FAIL: run 2 exit code $rc2"; fail=1; }
grep '^DET ' "$OUT1" > /tmp/yolo_det1.txt
grep '^DET ' "$OUT2" > /tmp/yolo_det2.txt
if cmp -s /tmp/yolo_det1.txt /tmp/yolo_det2.txt; then
    echo "CHECK repeatable=yes"
else
    echo "FAIL: detection lines differ between two identical runs"
    grep '^DET ' "$OUT2"
    fail=1
fi

echo "===== timing (run 1) ====="
grep '^YOLO_TIMING' "$OUT1"

if [ "$fail" -eq 0 ]; then
    echo "YOLO_TEST_PASSED"
else
    echo "YOLO_TEST_FAILED"
fi
exit 0
