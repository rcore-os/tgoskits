#!/bin/sh
set -eu
. /etc/codex-test-env
work=$(mktemp -d /root/nested-codex.XXXXXX)
cd "$work"
export HOME="$work/home" CODEX_HOME="$work/codex" PATH="/usr/local/bin:/usr/bin:/bin"
mkdir "$HOME" "$CODEX_HOME"
cat >"$CODEX_HOME/config.toml" <<EOF
model = "gpt-5.4"
model_provider = "local_boot"
check_for_update_on_startup = false
web_search = "disabled"
[features]
unified_exec = true
[model_providers.local_boot]
name = "Nested boot test"
base_url = "$CODEX_TEST_API_BASE/boot/v1"
wire_api = "responses"
requires_openai_auth = false
supports_websockets = false
request_max_retries = 0
stream_max_retries = 0
EOF
codex --version
status=0
timeout -k 5 380 codex exec --skip-git-repo-check --dangerously-bypass-approvals-and-sandbox \
    --color never --json --output-last-message reply.txt -C "$work" \
    'Boot the nested StarryOS guest and verify the result.' || status=$?
if test -f boot.log; then cat boot.log; fi
test "$status" = 0
id=$(cat /usr/libexec/nested-qemu/boot-id)
grep -Fxq "NESTED_RETURNED boot=$id" boot.log
test "$(cat reply.txt)" = "BootVerified-$id"
echo NESTED_CODEX_VERIFIED
