#!/bin/sh
set -u

MAX_ATTEMPTS=3
APK_TIMEOUT=60

fail() {
    echo "GCC_TEST_ERROR: $*"
    echo "GCC_TEST_FAILED"
    exit 1
}

show_repositories() {
    echo "=== /etc/apk/repositories ==="
    if [ -f /etc/apk/repositories ]; then
        cat /etc/apk/repositories
    else
        echo "(missing)"
    fi
}

retry_apk() {
    desc="$1"
    shift
    attempt=1
    while [ "$attempt" -le "$MAX_ATTEMPTS" ]; do
        if timeout "$APK_TIMEOUT" apk --timeout "$APK_TIMEOUT" "$@"; then
            return 0
        fi
        echo "GCC_TEST_RETRY: $desc attempt=$attempt/$MAX_ATTEMPTS failed"
        attempt=$((attempt + 1))
        sleep 3
    done
    return 1
}

show_repositories

echo "=== installing gcc toolchain ==="
retry_apk "apk update" update || fail "apk update failed"
retry_apk "apk add gcc musl-dev binutils" add gcc musl-dev binutils ||
    fail "apk add gcc musl-dev binutils failed"

echo "=== compiling test-gcc ==="
gcc -Wall -Wextra -Werror -o /usr/bin/test-gcc /usr/src/test-gcc/main.c ||
    fail "failed to compile /usr/src/test-gcc/main.c"

echo "=== running test-gcc ==="
/usr/bin/test-gcc || fail "test-gcc reported failures"
