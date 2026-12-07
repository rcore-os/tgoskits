#!/bin/sh
set -u

MAX_ATTEMPTS=3
APK_TIMEOUT=60

fail() {
    echo "TOP_TEST_ERROR: $*"
    echo "TOP_TEST_FAILED"
    exit 1
}

echo "=== /etc/apk/repositories ==="
if [ -f /etc/apk/repositories ]; then
    cat /etc/apk/repositories
else
    echo "(missing)"
fi

echo "=== install procps ==="
attempt=1
while [ "$attempt" -le "$MAX_ATTEMPTS" ]; do
    if timeout "$APK_TIMEOUT" apk --timeout "$APK_TIMEOUT" add procps; then
        break
    fi
    echo "TOP_TEST_RETRY: apk add procps attempt=$attempt/$MAX_ATTEMPTS failed"
    attempt=$((attempt + 1))
    sleep 3
done
if [ "$attempt" -gt "$MAX_ATTEMPTS" ]; then
    fail "apk add procps failed"
fi

echo "=== test top requires TERM ==="
output="/tmp/top_output.txt"
errors="/tmp/top_errors.txt"
rm -f "$output" "$errors"
top -n 1 > "$output" 2> "$errors"
status=$?
if [ -s "$errors" ]; then
    echo "=== top stderr ==="
    cat "$errors"
fi
if [ "$status" -ne 0 ]; then
    rm -f "$output" "$errors"
    fail "top exited with status $status"
fi

if [ ! -s "$output" ]; then
	rm -f "$output"
    rm -f "$errors"
    fail "top produced no output (TERM may not be set)"
fi

rm -f "$output" "$errors"
echo "TOP_TEST_PASSED"
