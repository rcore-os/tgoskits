#!/bin/sh
# Guest-side interactive TUI scenario. The C PTY driver asserts the two-turn
# history, clean exit, terminal restoration and child reaping.
set -eu

: "${CODEBUDDY_TEST_API_BASE:?CODEBUDDY_TEST_API_BASE is required}"

export HOME=/root
export USER=root
export SHELL=/bin/sh
export TERM=xterm-256color
export LANG=C
export LC_ALL=C
export CODEBUDDY_TUI_LANGUAGE=en
export PATH=/usr/bin:/bin:/sbin:/usr/sbin:/usr/local/bin
export CODEBUDDY_CONFIG_DIR=/root/.codebuddy
export CODEBUDDY_CODE_ENABLE_TELEMETRY=0
export CODEBUDDY_DISABLE_TRACE_COLLECTOR=1
export CODEBUDDY_REMOTE_CONFIG_DISABLED=1
export CODEBUDDY_DISABLE_AUTO_MEMORY=1
export CODEBUDDY_MODEL=mock
export CODEBUDDY_API_KEY=test-key
export CODEBUDDY_PROMPT_SUGGESTION_DISABLED=1
export NO_PROXY=10.0.2.2,127.0.0.1,localhost
export no_proxy=10.0.2.2,127.0.0.1,localhost
export HTTP_PROXY=http://127.0.0.1:9
export HTTPS_PROXY=http://127.0.0.1:9
export ALL_PROXY=http://127.0.0.1:9
export http_proxy=http://127.0.0.1:9
export https_proxy=http://127.0.0.1:9
export all_proxy=http://127.0.0.1:9

work=/tmp/codebuddy-tui
rm -rf "$work"
mkdir -p "$work/workspace" "$CODEBUDDY_CONFIG_DIR"
cat > "$CODEBUDDY_CONFIG_DIR/models.json" <<EOF
{
  "models": [
    {
      "id": "mock",
      "name": "Mock Model",
      "vendor": "local",
      "url": "$CODEBUDDY_TEST_API_BASE",
      "apiKey": "test-key",
      "supportsToolCall": true,
      "maxInputTokens": 32000,
      "maxOutputTokens": 4096
    }
  ],
  "availableModels": ["mock"]
}
EOF

cd "$work/workspace"
export CODEBUDDY_TUI_LOG="$work/raw.log"
set +e
/usr/libexec/codebuddy-code/tui-drive /usr/bin/codebuddy
rc=$?
set -e
echo "CODEBUDDY_TUI_RC=$rc"
if [ "$rc" -ne 0 ]; then
    echo "CODEBUDDY_TUI_FAILED"
    if [ -f "$work/raw.log" ]; then
        echo "=== raw transcript tail ==="
        tail -c 4000 "$work/raw.log" | tr -d '\000'
        echo
        echo "=== end raw transcript tail ==="
    fi
    exit "$rc"
fi
grep -q 'MOCK_TUI_REPLY_ONE' "$work/raw.log"
grep -q 'MOCK_TUI_REPLY_TWO_HISTORY_OK' "$work/raw.log"
echo "CODEBUDDY_TUI_MARKERS_OK"
echo "CODEBUDDY_TUI_PASSED"
