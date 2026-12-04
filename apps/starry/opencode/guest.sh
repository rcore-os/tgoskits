#!/bin/sh
set -eu
export TERM=xterm-256color SHELL=/bin/sh
export PATH="/opt/opencode:/usr/local/bin:$PATH"
export LD_LIBRARY_PATH=/opt/opencode/lib TERMINFO=/opt/opencode/terminfo
export OPENCODE_DISABLE_AUTOUPDATE=1 OPENCODE_DISABLE_MODELS_FETCH=1
export OPENCODE_DISABLE_DEFAULT_PLUGINS=1 OPENCODE_DISABLE_LSP_DOWNLOAD=1
case_name=${1:-$(cat /etc/opencode-case)}
dir=$(mktemp -d /tmp/opencode-check.XXXXXX)
export HOME="$dir/home"
mkdir -p "$HOME" "$dir/project"
cd "$dir/project"
echo "CASE=$case_name"
binary=$(command -v opencode)
digest=062ec6f3c045d34cb906e114d431b068042702609078ce3de10fc2cb4dfcb12c
echo "$digest  $binary" | sha256sum -c -
echo "opencode_sha256=$digest"
new_token() { od -An -N16 -tx1 /dev/urandom | tr -d ' \n'; }
if [ "$case_name" = offline ]; then
    opencode --version >"$dir/version"
    cat "$dir/version"
    [ "$(cat "$dir/version")" = 1.19.6 ]
    opencode --help >"$dir/help" 2>&1
    grep 'opencode run' "$dir/help"
    echo 'offline version_rc=0 help_rc=0'
else
    base=${OPENCODE_TEST_URL:-http://10.0.2.2:18096/v1}
    export OPENCODE_CONFIG_CONTENT="$(printf '{"model":"test/qwen-plus","small_model":"test/qwen-plus","enabled_providers":["test"],"provider":{"test":{"npm":"@ai-sdk/openai-compatible","name":"Test endpoint","options":{"baseURL":"%s","apiKey":"local-placeholder"},"models":{"qwen-plus":{"name":"qwen-plus","tool_call":true}}}},"permission":{"read":"allow","bash":"deny"},"share":"disabled","autoupdate":false}' "$base")"
    token=$(new_token)
    [ "${#token}" -eq 32 ]
    if [ "$case_name" = tui ]; then
        token="${token%????}-$(printf %s "$token" | tail -c 4)"
    fi
    printf '%s\n' "$token" >challenge.txt
    prompt='Read challenge.txt using the read tool. Reply with only its content.'
    case "$case_name" in
        run)
            echo 'When the user sends a filename, use the read tool and reply with only the file content.' > AGENTS.md
            echo 'prompt=challenge.txt'
            opencode run --format json challenge.txt >"$dir/events" || { cat "$dir/events"; exit 1; }
            jq -ces --arg token "$token" '
                any(.[]; .type=="tool_use" and .part.tool=="read" and .part.state.status=="completed" and (.part.state.output|contains($token))) and
                ([.[] | select(.type=="text") | .part.text] | last | [scan("\\b[0-9a-f]{32}\\b")]) == [$token] and
                all(.[]; .type!="error")' "$dir/events" || { cat "$dir/events"; exit 1; }
            jq -rs '[.[] | select(.type=="text") | .part.text] | last' "$dir/events"
            echo "read tool completed; matched=$token; run_rc=0"
            ;;
        tui)
            socket="$dir/tmux.sock"
            pane() { tmux -S "$socket" "$@"; }
            trap 'pane kill-server >/dev/null 2>&1 || true' EXIT
            pane new-session -d -x 90 -y 28 -s test '/bin/sh -i'
            input() { pane send-keys -l "$1"; pane send-keys Enter; }
            capture() { pane capture-pane -p -t test; }
            wait_for() {
                for i in $(seq 1 180); do
                    capture | grep -Fq "$1" && return 0
                    if [ "$i" = 60 ]; then capture; fi
                    sleep 1
                done
                capture
                echo "terminal timeout waiting for $1" >&2
                return 1
            }
            submit() {
                pane send-keys -l "$1"
                wait_for "$2"
                # Submit with an explicit Enter event after the TUI renders the text.
                pane send-keys -l "$(printf '\033[13u')"
            }
            input 'opencode; printf "TUI_EXIT=%s\n" "$?"'
            wait_for 'tab'
            echo 'TUI ready; entering first task'
            submit "$prompt" 'Read challenge.txt'
            wait_for "$token"
            capture
            follow='What are the last four characters of the previous answer, after the hyphen? Reply with only that group.'
            submit "$follow" 'last four characters'
            suffix=$(printf %s "$token" | tail -c 4)
            for i in $(seq 1 180); do
                capture | grep -Eq "^[[:space:]│┃]*$suffix[[:space:]│┃]*$" && break
                sleep 1
            done
            capture
            capture | grep -Eq "^[[:space:]│┃]*$suffix[[:space:]│┃]*$"
            submit '/exit' '/exit'
            wait_for 'TUI_EXIT=0'
            input 'printf "SHELL_RESULT=%s\n" "$((6*7))"'
            wait_for 'SHELL_RESULT=42'
            capture
            echo 'tui turns=2 shell_result=42'
            ;;
        *) echo "unknown scenario: $case_name" >&2; exit 2 ;;
    esac
fi
printf 'OPENCODE_%s_PASS\n' "$case_name"
