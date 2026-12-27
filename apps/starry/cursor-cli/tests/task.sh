#!/bin/sh
set -eu

: "${CURSOR_CLI_TEST_PROMPT:?}"
: "${CURSOR_CLI_TEST_TOKEN:?}"

script_dir=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
. "$script_dir/setup.sh"

export TERM=dumb
export NO_COLOR=1

agent="${CURSOR_CLI_TEST_AGENT:-cursor-agent}"
"$agent" --disable-auto-update --print --trust --force --output-format text \
    "$CURSOR_CLI_TEST_PROMPT" > "$root/cli.out" 2> "$root/cli.err"

test -x hello.sh
test "$(cat note.txt)" = "starry_new_$CURSOR_CLI_TEST_TOKEN"
test "$(cat result.txt)" = "TASK_OUTPUT_$CURSOR_CLI_TEST_TOKEN"
grep -F "TASK_DONE_$CURSOR_CLI_TEST_TOKEN" "$root/cli.out" >/dev/null

printf '%s\n' "STARRY_CURSOR_CLI_TASK_PASSED"
