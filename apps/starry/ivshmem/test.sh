#!/bin/sh

set -eu

app_dir=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
ivshmem_include=$(CDPATH= cd -- "$app_dir/../../common/ivshmem/include" && pwd)
test_dir=$(mktemp -d "${TMPDIR:-/tmp}/ivshmem-demo-test.XXXXXX")
trap 'rm -rf -- "$test_dir"' EXIT HUP INT TERM

cc=${HOST_CC:-${CC:-cc}}
demo_obj="$test_dir/ivshmem_demo.o"
runner_obj="$test_dir/demo_runner.o"
demo_bin="$test_dir/ivshmem-demo"
stdout_file="$test_dir/stdout"
stderr_file="$test_dir/stderr"
last_scenario=setup

fail() {
  printf 'IVSHMEM_DEMO_HOST_TEST_FAILED: scenario=%s: %s\n' \
    "$last_scenario" "$*" >&2
  printf 'stdout:\n' >&2
  dump_file "$stdout_file"
  printf 'stderr:\n' >&2
  dump_file "$stderr_file"
  exit 1
}

dump_file() {
  file=$1
  if [ -s "$file" ]; then
    sed 's/^/    /' "$file" >&2
  else
    printf '    <empty>\n' >&2
  fi
}

"$cc" -std=c11 -O2 -Wall -Wextra -Wpedantic -fno-common \
  -D_POSIX_C_SOURCE=200809L -I"$app_dir/src" -I"$ivshmem_include" \
  -Dmain=ivshmem_demo_main -c "$app_dir/src/ivshmem_demo.c" -o "$demo_obj" ||
  fail "failed to compile the production demo"
"$cc" -std=c11 -O2 -Wall -Wextra -Wpedantic -fno-common \
  -D_POSIX_C_SOURCE=200809L -I"$app_dir/src" -I"$ivshmem_include" \
  -c "$app_dir/tests/demo_runner.c" -o "$runner_obj" ||
  fail "failed to compile the host test runner"
"$cc" "$demo_obj" "$runner_obj" -o "$demo_bin" ||
  fail "failed to link the host test binary"

run_init() {
  scenario=$1
  last_scenario=$scenario
  : >"$stdout_file"
  : >"$stderr_file"
  if TGOS_IVSHMEM_DEMO="$demo_bin" IVSHMEM_TEST_SCENARIO="$scenario" \
    "$app_dir/init.sh" >"$stdout_file" 2>"$stderr_file"; then
    last_status=0
  else
    last_status=$?
  fi
}

expect_status() {
  expected=$1
  if [ "$last_status" -ne "$expected" ]; then
    fail "expected exit status $expected, got $last_status"
  fi
}

expect_contains() {
  file=$1
  text=$2
  grep -F -- "$text" "$file" >/dev/null ||
    fail "missing expected text in $file: $text"
}

expect_not_contains() {
  file=$1
  text=$2
  if grep -F -- "$text" "$file" >/dev/null; then
    fail "unexpected text in $file: $text"
  fi
}

expect_empty() {
  file=$1
  [ ! -s "$file" ] || fail "expected an empty $file"
}

run_init success
expect_status 0
expect_contains "$stdout_file" "IVSHMEM Starry peer pass"
for case_index in 0 1 2 3; do
  expect_contains "$stdout_file" "IVSHMEM Starry verified case=$case_index "
done
expect_empty "$stderr_file"

run_init malformed
expect_status 1
expect_contains "$stderr_file" \
  "IVSHMEM Starry peer failed reason=frame case=0 iteration=0 error=protocol"
expect_not_contains "$stdout_file" "IVSHMEM Starry peer pass"

run_init sequence
expect_status 1
expect_contains "$stderr_file" \
  "IVSHMEM Starry peer failed reason=sequence case=1 iteration=0 error=protocol"
expect_not_contains "$stdout_file" "IVSHMEM Starry peer pass"

printf 'IVSHMEM_DEMO_HOST_TEST_PASSED\n'
