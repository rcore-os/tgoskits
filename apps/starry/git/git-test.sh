#!/bin/sh
set -eu

workdir=
finish() {
    rc=$?
    if [ -n "$workdir" ]; then
        rm -rf "$workdir" || rc=1
    fi
    if [ "$rc" -eq 0 ]; then
        echo "GIT_TEST_PASSED"
    else
        echo "GIT_TEST_FAILED"
    fi
    exit "$rc"
}
trap finish EXIT

if ! command -v git >/dev/null 2>&1; then
    echo "=== install git ==="
    apk add git
fi

echo "=== test git workflow ==="
workdir=$(mktemp -d /tmp/git-test.XXXXXX)
git init -b main "$workdir/source"
cd "$workdir/source"
git config user.email "test@starry.os"
git config user.name "Test"
echo "hello" > hello.txt
git add hello.txt
git commit -m "initial commit"
git log --oneline

git checkout -b feature
echo "feature" > feature.txt
git add feature.txt
git commit -m "add feature"
git checkout main
git merge --ff-only feature
merged_head=$(git rev-parse HEAD)

echo "modified" >> hello.txt
git diff
status=$(git status --porcelain)
echo "$status"
test "$status" = " M hello.txt"

# Exercise pack transfer and check that only committed changes reach the clone.
echo "=== test git clone ==="
git clone --quiet --no-local "$workdir/source" "$workdir/clone"
cd "$workdir/clone"
test "$(git rev-parse HEAD)" = "$merged_head"
test "$(cat feature.txt)" = "feature"
test "$(cat hello.txt)" = "hello"
status=$(git status --porcelain)
test -z "$status"
