#!/bin/sh
set -eu

passed=0
trap 'if [ "$passed" -ne 1 ]; then echo STARRY_QODER_L1_FAILED; fi' EXIT
work=$(mktemp -d /tmp/qoder-level1.XXXXXX)
trap 'rm -rf "$work"; if [ "$passed" -ne 1 ]; then echo STARRY_QODER_L1_FAILED; fi' EXIT
cd "$work"

printf 'Guest: %s\n' "$(uname -smr)"
failed=0
for flag in --help --version; do
    printf '\n$ qodercli %s\n' "$flag"
    rc=0
    env -i HOME="$work" PATH=/usr/local/bin:/usr/bin:/bin LC_ALL=C \
        timeout -s KILL 180 qodercli "$flag" >stdout 2>stderr || rc=$?
    cat stdout
    cat stderr >&2
    printf 'qodercli %s exit=%s\n' "$flag" "$rc"
    if [ "$rc" -ne 0 ]; then
        failed=1
    elif [ "$flag" = --help ]; then
        grep -Fxq 'Usage: qodercli [options] [command] [query...]' stdout || failed=1
        grep -Fq 'Qoder CLI' stdout || failed=1
    else
        [ "$(cat stdout)" = '1.2.1' ] || failed=1
    fi
done

[ "$failed" -eq 0 ]
passed=1
echo STARRY_QODER_L1_PASSED
