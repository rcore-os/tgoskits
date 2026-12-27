#!/bin/sh
# Guest-side non-interactive PicoClaw agent smoke.  The host-side runner
# exports PICOCLAW_TEST_TOKEN and PICOCLAW_TEST_PROMPT in
# /etc/picoclaw-test-env and runs a matching mock model API.
set -eu

. /etc/picoclaw-test-env

export HOME=/root
export USER=root
export SHELL=/bin/sh
export TERM=dumb
export NO_COLOR=1
export PATH=/usr/local/bin:/usr/bin:/bin:/sbin
export PICOCLAW_HOME=/root/.picoclaw
export PICOCLAW_CONFIG=/root/.picoclaw/config.json

unset http_proxy https_proxy all_proxy HTTP_PROXY HTTPS_PROXY ALL_PROXY

out=/tmp/picoclaw-agent-smoke.out
rm -f "$out"

rc=0
if command -v timeout >/dev/null 2>&1; then
    timeout 180 picoclaw --no-color agent -m "$PICOCLAW_TEST_PROMPT" > "$out" 2>&1 || rc=$?
else
    picoclaw --no-color agent -m "$PICOCLAW_TEST_PROMPT" > "$out" 2>&1 || rc=$?
fi

cat "$out"

if [ "$rc" -ne 0 ]; then
    echo "STARRY_PICOCLAW_AGENT_FAILED rc=$rc"
    exit 1
fi

if ! grep -qF "$PICOCLAW_TEST_TOKEN" "$out"; then
    echo "STARRY_PICOCLAW_AGENT_FAILED missing-mock-token"
    exit 1
fi

printf 'STARRY_%s\n' PICOCLAW_AGENT_PASSED
