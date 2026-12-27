#!/bin/sh
# Shared fixture setup for the Cursor CLI task, suite and TUI scripts.

: "${CURSOR_CLI_TEST_ROOT:?}"
: "${CURSOR_CLI_TEST_ENDPOINT:?}"

root="$CURSOR_CLI_TEST_ROOT"
work="$root/work"
home="$root/home"

rm -rf "$root"
mkdir -p "$work" "$home/.cursor"

# Force the agent stream onto HTTP/1.1. Cursor otherwise requires HTTP/2 for
# the stream, which is not part of this app's supported path yet.
printf '%s\n' '{"version":1,"network":{"useHttp1ForAgent":true}}' \
    > "$home/.cursor/cli-config.json"

export HOME="$home"
export USER=root
export SHELL=/bin/sh
export PATH=/usr/local/bin:/usr/bin:/bin:/sbin
export CURSOR_API_ENDPOINT="$CURSOR_CLI_TEST_ENDPOINT"
export CURSOR_API_KEY=starry-cursor-mock-key
export CURSOR_INVOKED_AS=cursor-agent
unset http_proxy https_proxy all_proxy HTTP_PROXY HTTPS_PROXY ALL_PROXY NO_COLOR || true

cd "$work"
