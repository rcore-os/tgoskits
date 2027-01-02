#!/bin/sh
# Runs only inside the disposable Starry guest.
set -eu
umask 077
lib=/usr/libexec/claude-code
. "$lib/session"
rm "$lib/session"
export PATH=/usr/local/bin:/usr/bin:/bin TERM=xterm-256color SHELL=/bin/bash
root=$(mktemp -d /root/claude-online.XXXXXX)
trap 'rm -rf "$root"' EXIT
export HOME="$root/home"
mkdir "$HOME" "$root/work"
cd "$root/work"
git -c init.defaultBranch=main init -q

# The host relay owns the real credential; the guest only holds a placeholder.
export ANTHROPIC_BASE_URL="$base" ANTHROPIC_API_KEY=sk-ant-relay-dummy
export ANTHROPIC_MODEL="$model" ANTHROPIC_SMALL_FAST_MODEL="$model"
export ANTHROPIC_DEFAULT_SONNET_MODEL="$model" ANTHROPIC_DEFAULT_OPUS_MODEL="$model"
export ANTHROPIC_DEFAULT_HAIKU_MODEL="$model"
export NO_PROXY=10.0.2.2,127.0.0.1,localhost no_proxy=10.0.2.2,127.0.0.1,localhost
export DISABLE_AUTOUPDATER=1 CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC=1
export DISABLE_TELEMETRY=1 DISABLE_ERROR_REPORTING=1 IS_SANDBOX=1

curl -fsS --max-time 30 "$base/prompt" -o "$root/prompt"
timeout -k 5 900 claude -p --permission-mode bypassPermissions \
    --tools Bash,Read,Edit,Write,Glob,Grep < "$root/prompt" \
    > "$root/answer" 2> "$root/session.log" || {
    status=$?
    echo "claude exited with status $status" >&2
    tail -n 20 "$root/session.log" >&2
    exit "$status"
}
test -s "$root/answer"
curl -fsS --max-time 30 --data-binary @"$root/answer" "$base/answer" > /dev/null
