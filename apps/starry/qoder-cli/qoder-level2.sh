#!/bin/sh
set -eu

passed=0
finish() {
    if [ "$passed" -ne 1 ]; then
        echo STARRY_QODER_L2_FAILED
    fi
}
trap finish EXIT
trap 'exit 1' INT TERM

/usr/bin/qoder-level1.sh
echo "L2: running non-interactive qodercli scenario"
/usr/local/bin/qoder-cli-runner l2

passed=1
