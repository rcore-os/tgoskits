#!/bin/sh
set -eu

script_dir=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
. "$script_dir/setup.sh"

export TERM=xterm-256color
export COLORTERM=truecolor
export CURSOR_CLI_TUI_LOG="$root/tui.log"

agent="${CURSOR_CLI_TEST_AGENT:-cursor-agent}"
driver="${CURSOR_CLI_TEST_TUI_DRIVER:-/usr/libexec/cursor-cli/cursor-tui-drive}"

if "$driver" "$agent"; then
    printf '%s\n' "STARRY_CURSOR_CLI_TUI_PASSED"
else
    status=$?
    printf '%s\n' "STARRY_CURSOR_CLI_TUI_FAILED"
    exit "$status"
fi
