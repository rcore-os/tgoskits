#!/usr/bin/env bash
set -euo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../../../.." && pwd)"
cli="${CODEBUDDY_CLI:-$repo_root/target/codebuddy/install/node_modules/@tencent-ai/codebuddy-code/bin/codebuddy}"
if [[ ! -x "$cli" ]]; then
    echo "error: CodeBuddy CLI not found at $cli" >&2
    exit 1
fi
port="${CODEBUDDY_TEST_PORT:-18080}"

work="$(mktemp -d "${TMPDIR:-/tmp}/codebuddy-linux-tui.XXXXXX")"
server_pid=
cleanup() {
    if [[ -n "$server_pid" ]]; then kill "$server_pid" 2>/dev/null || true; fi
    rm -rf "$work"
}
trap cleanup EXIT
export HOME="$work/home"
export CODEBUDDY_CONFIG_DIR="$work/home/.codebuddy"
export XDG_CONFIG_HOME="$work/xdg-config"
export XDG_CACHE_HOME="$work/xdg-cache"
export XDG_DATA_HOME="$work/xdg-data"
export LANG=C LC_ALL=C
export CODEBUDDY_TUI_LANGUAGE=en
export CODEBUDDY_CODE_ENABLE_TELEMETRY=0
export CODEBUDDY_DISABLE_TRACE_COLLECTOR=1
export CODEBUDDY_REMOTE_CONFIG_DISABLED=1
export CODEBUDDY_DISABLE_AUTO_MEMORY=1
export CODEBUDDY_MODEL=mock
export CODEBUDDY_API_KEY=test-key
export CODEBUDDY_PROMPT_SUGGESTION_DISABLED=1
export NO_PROXY=127.0.0.1,localhost
export no_proxy=127.0.0.1,localhost
export HTTP_PROXY=http://127.0.0.1:9 HTTPS_PROXY=http://127.0.0.1:9 ALL_PROXY=http://127.0.0.1:9
export http_proxy=http://127.0.0.1:9 https_proxy=http://127.0.0.1:9 all_proxy=http://127.0.0.1:9
mkdir -p "$HOME/.codebuddy" "$XDG_CONFIG_HOME" "$XDG_CACHE_HOME" "$XDG_DATA_HOME" "$work/workspace"

CODEBUDDY_MOCK_PORT="$port" CODEBUDDY_MOCK_MODE=tui \
  CODEBUDDY_MOCK_LOG="$work/requests.jsonl" \
  python3 "$repo_root/apps/starry/codebuddy-code/tests/mock_api.py" \
  > "$work/mock.out" 2> "$work/mock.err" &
server_pid=$!
for _ in $(seq 1 50); do
    if grep -q 'listening' "$work/mock.out" 2>/dev/null; then break; fi
    sleep 0.1
done

cat > "$HOME/.codebuddy/models.json" <<EOF
{
  "models": [
    {
      "id": "mock",
      "name": "Mock Model",
      "vendor": "local",
      "url": "http://127.0.0.1:$port/v1/chat/completions",
      "apiKey": "test-key",
      "supportsToolCall": true,
      "maxInputTokens": 32000,
      "maxOutputTokens": 4096
    }
  ],
  "availableModels": ["mock"]
}
EOF

gcc -O2 -Wall -Wextra -Werror \
  "$repo_root/apps/starry/codebuddy-code/tests/tui.c" \
  -o "$work/tui-drive" -lutil

cd "$work/workspace"
export CODEBUDDY_TUI_LOG="$work/raw.log"
"$work/tui-drive" "$cli" 2> "$work/driver.err"
grep -q 'MOCK_TUI_REPLY_ONE' "$work/raw.log"
grep -q 'MOCK_TUI_REPLY_TWO_HISTORY_OK' "$work/raw.log"
python3 - "$work/requests.jsonl" <<'PY'
import json
import sys

found_history = False
for line in open(sys.argv[1], encoding="utf-8"):
    body = json.loads(line).get("body") or {}
    messages = json.dumps(body.get("messages") or [], ensure_ascii=False)
    if ("TUI_FIRST_PROMPT" in messages and
            "MOCK_TUI_REPLY_ONE" in messages and
            "TUI_SECOND_PROMPT" in messages):
        found_history = True
        break
assert found_history
print("LINUX_CODEBUDDY_TUI_HISTORY_OK")
PY
echo "LINUX_CODEBUDDY_TUI_PASSED"
