#!/bin/sh
set -eu

: "${CURSOR_CLI_TEST_PROMPT:?}"
: "${CURSOR_CLI_TEST_TOKEN:?}"

script_dir=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
. "$script_dir/setup.sh"

export TERM=dumb
export NO_COLOR=1

agent="${CURSOR_CLI_TEST_AGENT:-cursor-agent}"
if ! "$agent" --disable-auto-update --print --trust --force --output-format text \
        "$CURSOR_CLI_TEST_PROMPT" > "$root/cli.out" 2> "$root/cli.err"; then
    echo "cursor-agent exited non-zero; cli.out:" >&2
    tail -n 80 "$root/cli.out" >&2 || true
    echo "cli.err:" >&2
    tail -n 80 "$root/cli.err" >&2 || true
    exit 1
fi

if ! grep -F "SUITE_DONE_$CURSOR_CLI_TEST_TOKEN" "$root/cli.out" >/dev/null; then
    echo "missing suite completion marker; cli.out:" >&2
    tail -n 120 "$root/cli.out" >&2 || true
    echo "cli.err:" >&2
    tail -n 40 "$root/cli.err" >&2 || true
    exit 1
fi

printf '%s\n' "STARRY_CURSOR_CLI_SUITE_PASSED"
