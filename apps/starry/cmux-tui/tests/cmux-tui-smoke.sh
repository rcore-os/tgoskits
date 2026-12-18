#!/bin/sh
set -eu

OK=0
CLEANUP_DONE=0
STAGE="init"
SESSION="starry-cmux"
WORK="${CMUX_SMOKE_WORK:-/tmp/cmux-tui-smoke}"
SRV_PID=""
REMOTE_CLI_PID=""
term_claude=""
term_codex=""
AUTH_KEYS_MODIFIED=0
ORIG_SSH_DIR_EXISTED=0
ORIG_SSH_DIR_MODE=""
ORIG_AUTH_KEYS_EXISTED=0
ORIG_AUTH_KEYS_MODE=""
STATE_DIRS_MODIFIED=0
ORIG_SLASH_MODE=""
ORIG_ROOT_MODE=""
ORIG_LOCAL_EXISTED=0
ORIG_LOCAL_MODE=""
ORIG_STATE_EXISTED=0
ORIG_STATE_MODE=""
GUEST_ARCH="$(uname -m)"
HAS_HARNESSES=0
if [ "$GUEST_ARCH" = "x86_64" ]; then
    HAS_HARNESSES=1
fi

normalize_octal_mode() {
    m="$1"
    if [ "${#m}" -eq 3 ]; then
        printf '0%s\n' "$m"
    else
        printf '%s\n' "$m"
    fi
}

restore_authorized_keys() {
    if [ "$AUTH_KEYS_MODIFIED" -ne 1 ]; then
        return 0
    fi
    if [ "$ORIG_AUTH_KEYS_EXISTED" -eq 1 ]; then
        if [ -e "$WORK/orig_authorized_keys" ] || [ -L "$WORK/orig_authorized_keys" ]; then
            rm -f /root/.ssh/authorized_keys
            cp -af "$WORK/orig_authorized_keys" /root/.ssh/authorized_keys
            if [ ! -L /root/.ssh/authorized_keys ] && [ -n "$ORIG_AUTH_KEYS_MODE" ]; then
                chmod "$ORIG_AUTH_KEYS_MODE" /root/.ssh/authorized_keys
            fi
            rm -f "$WORK/orig_authorized_keys"
        fi
    else
        rm -f /root/.ssh/authorized_keys
    fi
    if [ "$ORIG_SSH_DIR_EXISTED" -eq 1 ]; then
        if [ -n "$ORIG_SSH_DIR_MODE" ] && [ -d /root/.ssh ]; then
            chmod "$ORIG_SSH_DIR_MODE" /root/.ssh 2>/dev/null || true
        fi
    else
        rmdir /root/.ssh 2>/dev/null || true
    fi
    AUTH_KEYS_MODIFIED=0
}

prepare_state_dirs() {
    if [ "$STATE_DIRS_MODIFIED" -eq 0 ]; then
        ORIG_SLASH_MODE="$(normalize_octal_mode "$(stat -c '%a' / 2>/dev/null || true)")"
        ORIG_ROOT_MODE="$(normalize_octal_mode "$(stat -c '%a' /root 2>/dev/null || true)")"
        if [ -d /root/.local ]; then
            ORIG_LOCAL_EXISTED=1
            ORIG_LOCAL_MODE="$(normalize_octal_mode "$(stat -c '%a' /root/.local 2>/dev/null || true)")"
        fi
        if [ -d /root/.local/state ]; then
            ORIG_STATE_EXISTED=1
            ORIG_STATE_MODE="$(normalize_octal_mode "$(stat -c '%a' /root/.local/state 2>/dev/null || true)")"
        fi
        STATE_DIRS_MODIFIED=1
    fi
    chmod og-w / 2>/dev/null || true
    mkdir -p /root/.local/state
    chmod 0700 /root /root/.local /root/.local/state
}

restore_state_dirs() {
    if [ "$STATE_DIRS_MODIFIED" -ne 1 ]; then
        return 0
    fi
    if [ "$ORIG_STATE_EXISTED" -eq 1 ]; then
        [ -n "$ORIG_STATE_MODE" ] && [ -d /root/.local/state ] && chmod "$ORIG_STATE_MODE" /root/.local/state 2>/dev/null || true
    else
        rmdir /root/.local/state 2>/dev/null || true
    fi
    if [ "$ORIG_LOCAL_EXISTED" -eq 1 ]; then
        [ -n "$ORIG_LOCAL_MODE" ] && [ -d /root/.local ] && chmod "$ORIG_LOCAL_MODE" /root/.local 2>/dev/null || true
    else
        rmdir /root/.local 2>/dev/null || true
    fi
    [ -n "$ORIG_ROOT_MODE" ] && [ -d /root ] && chmod "$ORIG_ROOT_MODE" /root 2>/dev/null || true
    [ -n "$ORIG_SLASH_MODE" ] && chmod "$ORIG_SLASH_MODE" / 2>/dev/null || true
    STATE_DIRS_MODIFIED=0
}

cleanup() {
    rc=$?
    if [ "$CLEANUP_DONE" -ne 0 ]; then
        return 0
    fi
    CLEANUP_DONE=1
    if [ "$OK" -ne 1 ]; then
        echo "ERROR: cmux-tui-smoke failed during stage=${STAGE} (rc=${rc})" >&2
        if [ -f "$WORK/server.log" ]; then
            echo "--- server.log ---" >&2
            cat "$WORK/server.log" >&2 || true
        fi
        if [ -f "$WORK/dropbear.log" ]; then
            echo "--- dropbear.log ---" >&2
            cat "$WORK/dropbear.log" >&2 || true
        fi
        if [ -f "$WORK/remote-client.log" ]; then
            echo "--- remote-client.log ---" >&2
            cat "$WORK/remote-client.log" >&2 || true
        fi
        if [ -n "$SRV_PID" ]; then
            echo "--- agent list ---" >&2
            /usr/local/bin/cmux-tui --session "$SESSION" --json agent list >&2 2>&1 || true
            if [ -n "$term_claude" ]; then
                echo "--- term_claude screen ---" >&2
                /usr/local/bin/cmux-tui --session "$SESSION" --json terminal "$term_claude" screen read >&2 2>&1 || true
            fi
            if [ -n "$term_codex" ]; then
                echo "--- term_codex screen ---" >&2
                /usr/local/bin/cmux-tui --session "$SESSION" --json terminal "$term_codex" screen read >&2 2>&1 || true
            fi
        fi
    fi
    if [ -n "$SRV_PID" ]; then
        /usr/local/bin/cmux-tui --session "$SESSION" server stop >/dev/null 2>&1 || true
        kill "$SRV_PID" >/dev/null 2>&1 || true
        wait "$SRV_PID" >/dev/null 2>&1 || true
    fi
    if [ -n "$REMOTE_CLI_PID" ]; then
        kill "$REMOTE_CLI_PID" >/dev/null 2>&1 || true
        wait "$REMOTE_CLI_PID" >/dev/null 2>&1 || true
    fi
    if [ -f /run/cmux-dropbear-2229.pid ]; then
        kill "$(cat /run/cmux-dropbear-2229.pid 2>/dev/null)" >/dev/null 2>&1 || true
        rm -f /run/cmux-dropbear-2229.pid
    fi
    restore_authorized_keys
    rm -rf "$WORK" /tmp/cmux-collab-repo \
        /root/.local/state/cmux-smoke-rstate /root/.local/state/cmux-smoke-cstate \
        /root/.local/state/cmux-smoke-client.sock
    restore_state_dirs
    if [ "$OK" -ne 1 ]; then
        echo "STARRY_CMUX_TUI_FAILED"
    fi
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

rm -rf "$WORK" /tmp/cmux-collab-repo
mkdir -p "$WORK/home/.claude" "$WORK/home/.codex" "$WORK/tmp" "$WORK/data" "$WORK/cfg" "$WORK/bin"
chmod 0700 "$WORK"

export HOME="$WORK/home"
export TMPDIR="$WORK/tmp"
export XDG_DATA_HOME="$WORK/data"
export XDG_CONFIG_HOME="$WORK/cfg"
export USER="root"
export SHELL="/bin/sh"
export TERM="xterm-256color"
export PATH="${CMUX_SMOKE_PREPEND_PATH:+$CMUX_SMOKE_PREPEND_PATH:}/usr/local/bin:/usr/sbin:/usr/bin:/bin:/sbin"
export DISABLE_AUTOUPDATER=1
export CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC=1
export DISABLE_TELEMETRY=1
export DISABLE_ERROR_REPORTING=1
export CODEX_HOME="$HOME/.codex"

RUN_CMUX="$WORK/bin/run-cmux"
cat > "$RUN_CMUX" <<'RUN_CMUX_EOF'
#!/bin/sh
set -eu
export PATH="/usr/local/bin:/usr/sbin:/usr/bin:/bin:/sbin"
attempt=1
max_attempts=15
err_file="${TMPDIR:-/tmp}/cmux-rpc-err.$$"
while :; do
    rc=0
    /usr/local/bin/cmux-tui "$@" 2>"$err_file" || rc=$?
    if [ "$rc" -eq 0 ]; then
        rm -f "$err_file"
        exit 0
    fi
    if [ "$attempt" -lt "$max_attempts" ] && grep -Eq 'Resource temporarily unavailable|\(os error 11\)' "$err_file"; then
        echo "WARN: transient cmux-tui EAGAIN on '$*' (attempt ${attempt}/${max_attempts}); retrying..." >&2
        rm -f "$err_file"
        attempt=$((attempt + 1))
        usleep 100000 2>/dev/null || sleep 1
        continue
    fi
    cat "$err_file" >&2 || true
    rm -f "$err_file"
    exit "$rc"
done
RUN_CMUX_EOF
chmod 0755 "$RUN_CMUX"

# Implements cmux-tui's `inspect_state_then_retry_with_new_key` contract when a
# terminal write/keys RPC under slow TCG emulation reports `mutation.indeterminate`.
SEND_TERM_LINE="$WORK/bin/send-term-line"
cat > "$SEND_TERM_LINE" <<'SEND_TERM_EOF'
#!/bin/sh
set -eu
SELF_DIR="$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd)"
RUN_CMUX="$SELF_DIR/run-cmux"
target_term="$1"
probe_token="$2"
line_text="$3"
shift 3
# Optional routing flags (e.g. --session starry-cmux) remain in "$@".

err_file="${TMPDIR:-/tmp}/cmux-send-err.$$"
w_attempt=1
while :; do
    rc=0
    "$RUN_CMUX" --quiet "$@" terminal "$target_term" write --text "$line_text" 2>"$err_file" || rc=$?
    if [ "$rc" -eq 0 ]; then
        rm -f "$err_file"
        break
    fi
    if [ "$w_attempt" -lt 4 ] && grep -q 'the external effect may have run before its outcome was recorded' "$err_file"; then
        scr="$("$RUN_CMUX" "$@" --json terminal "$target_term" screen read 2>/dev/null || true)"
        if [ -n "$probe_token" ] && printf '%s\n' "$scr" | grep -Fq -- "$probe_token"; then
            echo "WARN: indeterminate write already visible on $target_term; proceeding to keys enter" >&2
            rm -f "$err_file"
            break
        fi
        echo "WARN: indeterminate write not yet visible on $target_term; retrying ($w_attempt/3)..." >&2
        rm -f "$err_file"
        w_attempt=$((w_attempt + 1))
        usleep 100000 2>/dev/null || sleep 1
        continue
    fi
    cat "$err_file" >&2 || true
    rm -f "$err_file"
    exit "$rc"
done

k_attempt=1
while :; do
    rc=0
    "$RUN_CMUX" --quiet "$@" terminal "$target_term" keys enter 2>"$err_file" || rc=$?
    if [ "$rc" -eq 0 ]; then
        rm -f "$err_file"
        exit 0
    fi
    if [ "$k_attempt" -lt 4 ] && grep -q 'the external effect may have run before its outcome was recorded' "$err_file"; then
        echo "WARN: indeterminate keys enter on $target_term; retrying ($k_attempt/3)..." >&2
        rm -f "$err_file"
        k_attempt=$((k_attempt + 1))
        usleep 100000 2>/dev/null || sleep 1
        continue
    fi
    cat "$err_file" >&2 || true
    rm -f "$err_file"
    exit "$rc"
done
SEND_TERM_EOF
chmod 0755 "$SEND_TERM_LINE"

CREATE_NOTIF="$WORK/bin/create-notif"
cat > "$CREATE_NOTIF" <<'CREATE_NOTIF_EOF'
#!/bin/sh
set -eu
SELF_DIR="$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd)"
RUN_CMUX="$SELF_DIR/run-cmux"
title="$1"
body="$2"
shift 2
err_file="${TMPDIR:-/tmp}/cmux-notif-err.$$"
rc=0
"$RUN_CMUX" --quiet "$@" notification create --title "$title" --body "$body" 2>"$err_file" || rc=$?
if [ "$rc" -eq 0 ]; then
    rm -f "$err_file"
    exit 0
fi
if grep -q 'the external effect may have run before its outcome was recorded' "$err_file"; then
    rm -f "$err_file"
    existing="$("$RUN_CMUX" "$@" --json notification list 2>/dev/null || true)"
    if printf '%s\n' "$existing" | grep -Fq -- "\"title\":\"$title\"" && printf '%s\n' "$existing" | grep -Fq -- "$body"; then
        exit 0
    fi
    exec "$RUN_CMUX" --quiet "$@" notification create --title "$title" --body "$body"
fi
cat "$err_file" >&2 || true
rm -f "$err_file"
exit "$rc"
CREATE_NOTIF_EOF
chmod 0755 "$CREATE_NOTIF"

STAGE="1/5-tools-and-hooks"
echo "=== [1/5] Verify cmux-tui and guest runtime tools (arch=${GUEST_ARCH}) ==="
cmux_ver="$(cmux-tui --version)"
echo "cmux-tui --version: $cmux_ver"
printf '%s\n' "$cmux_ver" | grep -q '^cmux 0\.1\.0 '
test "$(cmux --version)" = "$cmux_ver"

if [ "$HAS_HARNESSES" -eq 1 ]; then
    claude_ver="$(claude --version)"
    echo "claude --version: $claude_ver"
    printf '%s\n' "$claude_ver" | grep -q '^2\.1\.331 (Claude Code)$'

    codex_ver="$(codex --version)"
    echo "codex --version: $codex_ver"
    printf '%s\n' "$codex_ver" | grep -q '^codex-cli 0\.115\.0$'

    rg_ver="$(rg --version | head -n 1)"
    echo "rg --version: $rg_ver"
    printf '%s\n' "$rg_ver" | grep -q '^ripgrep 15\.1\.0'
else
    echo "arch=${GUEST_ARCH}: StarryOS claude-code and codex-cli binaries are x86_64-only; verifying Alpine ripgrep"
    rg_ver="$(rg --version | head -n 1)"
    echo "rg --version: $rg_ver"
    printf '%s\n' "$rg_ver" | grep -Eq '^ripgrep [0-9]+\.'
fi

git_ver="$(git --version)"
echo "git --version: $git_ver"
printf '%s\n' "$git_ver" | grep -q 'git version'

bash_ver="$(bash --version | head -n 1)"
echo "bash --version: $bash_ver"
printf '%s\n' "$bash_ver" | grep -q 'GNU bash'
test "$(bash -lc 'echo bash_ok')" = "bash_ok"

curl_ver="$(curl --version | head -n 1)"
echo "curl --version: $curl_ver"
printf '%s\n' "$curl_ver" | grep -q '^curl '

if [ -f /etc/profile.d/cmux-node.sh ]; then
    # shellcheck disable=SC1091
    . /etc/profile.d/cmux-node.sh
fi
# Run Node.js probes with --jitless --single-threaded inside 1-vCPU TCG smoke
# runs (matching node-lang's cross-arch probe policy) so V8 neither allocates
# JIT/Wasm PROT_NONE code-cage guard pages nor spawns background compile/GC
# threads that race on read-only zero-page COW faults; verify Node 24 LTS, ICU
# Intl data, and staged npm/npx bundle integrity without booting full npm/npx
# CLI trees (tracked separately from node-lang).
node_probe="$(node --jitless --single-threaded -e 'process.title = "cmux-node-test"; console.log(process.version + " " + new Intl.NumberFormat("en-US").format(12345))')"
node_ver="${node_probe%% *}"
node_intl="${node_probe#* }"
echo "node --version: $node_ver (Intl=$node_intl)"
printf '%s\n' "$node_ver" | grep -q '^v24\.'
test "$node_intl" = "12,345"
test "$(nodejs --jitless --single-threaded --version)" = "$node_ver"

test -x /usr/local/bin/npm
test -x /usr/local/bin/npx
test -s /usr/share/cmux-tui/npm.tar.gz
npm_ver="$(tar -xzf /usr/share/cmux-tui/npm.tar.gz -O npm/package.json | sed -n 's/.*"version"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' | head -n 1)"
echo "staged npm bundle version: $npm_ver"
printf '%s\n' "$npm_ver" | grep -Eq '^[0-9]+\.[0-9]+\.'

hook_install_json="$("$RUN_CMUX" --json agent hook install claude codex)"
echo "hook install: $hook_install_json"
test -s "$HOME/.claude/settings.json"
test -s "$HOME/.codex/hooks.json"
test -x "$XDG_DATA_HOME/cmux-tui/bin/cmux-tui-hook"
hook_status_json="$("$RUN_CMUX" --json agent hook status claude codex)"
printf '%s\n' "$hook_status_json" | grep -q '"provider":"claude","state":"installed"'
printf '%s\n' "$hook_status_json" | grep -q '"provider":"codex","state":"installed"'
echo "STAGE1_TOOLS_AND_HOOKS_OK"

STAGE="2/5-server-and-split"
echo "=== [2/5] Start durable cmux-tui server (with remote-ws) and split panes ==="
prepare_state_dirs
rm -rf /root/.local/state/cmux-smoke-rstate
mkdir -p -m 0700 /root/.local/state/cmux-smoke-rstate
cmux-tui server start --session "$SESSION" \
    --remote \
    --remote-ws "127.0.0.1:7789" \
    --remote-ws-trusted-carrier \
    --remote-state-dir /root/.local/state/cmux-smoke-rstate \
    >"$WORK/server.log" 2>&1 &
SRV_PID="$!"

ready=0
i=0
while [ "$i" -lt 200 ]; do
    if status_json="$(cmux-tui --session "$SESSION" --json server status 2>/dev/null)"; then
        if printf '%s\n' "$status_json" | grep -q '"status":"running"'; then
            # Perform an explicit control-plane RPC query after status=running
            # so workspace operations do not race server listener readiness.
            if cmux-tui --session "$SESSION" --json workspace list >/dev/null 2>&1; then
                ready=1
                echo "server status: $status_json"
                break
            fi
        fi
    fi
    if ! kill -0 "$SRV_PID" 2>/dev/null; then
        echo "server exited prematurely before control plane became ready; log:" >&2
        cat "$WORK/server.log" >&2 || true
        exit 1
    fi
    i=$((i + 1))
    usleep 100000 2>/dev/null || sleep 1
done
if [ "$ready" -ne 1 ]; then
    echo "server failed to reach RPC-ready state; log:" >&2
    cat "$WORK/server.log" >&2 || true
    exit 1
fi

ws_json="$("$RUN_CMUX" --session "$SESSION" --json workspace create --name agents)"
pane_claude="$(printf '%s\n' "$ws_json" | grep -o 'pane_[0-9a-f]\{32\}' | head -n 1)"
term_claude="$(printf '%s\n' "$ws_json" | grep -o 'term_[0-9a-f]\{32\}' | head -n 1)"
test -n "$pane_claude"
test -n "$term_claude"

split_json="$("$RUN_CMUX" --session "$SESSION" --json pane "$pane_claude" split --right)"
pane_codex="$(printf '%s\n' "$split_json" | grep -o 'pane_[0-9a-f]\{32\}' | head -n 1)"
term_codex="$(printf '%s\n' "$split_json" | grep -o 'term_[0-9a-f]\{32\}' | head -n 1)"
test -n "$pane_codex"
test -n "$term_codex"
test "$pane_claude" != "$pane_codex"
test "$term_claude" != "$term_codex"

# Wait for both newly spawned terminal hosts and child shells to render their
# initial prompt before injecting keystrokes in Stage 3.
p_left="$("$RUN_CMUX" --session "$SESSION" --json terminal "$term_claude" screen wait --pattern '[#$]' --timeout-ms 30000)"
printf '%s\n' "$p_left" | grep -q '"matched"[[:space:]]*:[[:space:]]*true'
p_right="$("$RUN_CMUX" --session "$SESSION" --json terminal "$term_codex" screen wait --pattern '[#$]' --timeout-ms 30000)"
printf '%s\n' "$p_right" | grep -q '"matched"[[:space:]]*:[[:space:]]*true'
echo "split topology: claude=($pane_claude,$term_claude) codex=($pane_codex,$term_codex)"

STAGE="3/5-claude-and-codex-in-ptys"
echo "=== [3/5] Execute workloads inside split cmux-tui PTYs (Ghostty VT) ==="
if [ "$HAS_HARNESSES" -eq 1 ]; then
    "$SEND_TERM_LINE" "$term_claude" "CLAUDE_PTY_" \
        "claude --version && claude --help | grep -q -- '--print' && test -S \"\$CMUX_TUI_SOCKET\" && printf '\\033[32mCLAUDE_PTY_%s\\033[0m\\n' READY" \
        --session "$SESSION"

    "$SEND_TERM_LINE" "$term_codex" "CODEX_PTY_" \
        "codex --version && codex exec --help | grep -q 'Usage:' && test -S \"\$CMUX_TUI_SOCKET\" && printf '\\033[36mCODEX_PTY_%s\\033[0m\\n' READY" \
        --session "$SESSION"
else
    "$SEND_TERM_LINE" "$term_claude" "CLAUDE_PTY_" \
        "node --jitless --single-threaded -e 'console.log(\"NODE_LEFT_\" + process.arch)' && test -S \"\$CMUX_TUI_SOCKET\" && printf '\\033[32mCLAUDE_PTY_%s\\033[0m\\n' READY" \
        --session "$SESSION"

    "$SEND_TERM_LINE" "$term_codex" "CODEX_PTY_" \
        "rg --version | head -n 1 && git --version >/dev/null && test -S \"\$CMUX_TUI_SOCKET\" && printf '\\033[36mCODEX_PTY_%s\\033[0m\\n' READY" \
        --session "$SESSION"
fi

w_claude="$("$RUN_CMUX" --session "$SESSION" --json terminal "$term_claude" screen wait --pattern '(?m)^CLAUDE_PTY_READY$' --timeout-ms 45000)"
printf '%s\n' "$w_claude" | grep -q '"matched"[[:space:]]*:[[:space:]]*true'
scr_claude="$("$RUN_CMUX" --session "$SESSION" --json terminal "$term_claude" screen read)"
if [ "$HAS_HARNESSES" -eq 1 ]; then
    printf '%s\n' "$scr_claude" | grep -Eq '(\\n|"text":")2\.1\.331 \(Claude Code\)(\\n|")'
else
    printf '%s\n' "$scr_claude" | grep -Eq '(\\n|"text":")NODE_LEFT_arm64(\\n|")'
fi
printf '%s\n' "$scr_claude" | grep -Eq '(\\n|"text":")CLAUDE_PTY_READY(\\n|")'
if printf '%s\n' "$scr_claude" | grep -q '\\u001b\[32m'; then
    echo "error: raw ANSI SGR leaked into Ghostty VT screen text" >&2
    exit 1
fi

w_codex="$("$RUN_CMUX" --session "$SESSION" --json terminal "$term_codex" screen wait --pattern '(?m)^CODEX_PTY_READY$' --timeout-ms 45000)"
printf '%s\n' "$w_codex" | grep -q '"matched"[[:space:]]*:[[:space:]]*true'
scr_codex="$("$RUN_CMUX" --session "$SESSION" --json terminal "$term_codex" screen read)"
if [ "$HAS_HARNESSES" -eq 1 ]; then
    printf '%s\n' "$scr_codex" | grep -Eq '(\\n|"text":")codex-cli 0\.115\.0(\\n|")'
else
    printf '%s\n' "$scr_codex" | grep -Eq '(\\n|"text":")ripgrep [0-9]+\.'
fi
printf '%s\n' "$scr_codex" | grep -Eq '(\\n|"text":")CODEX_PTY_READY(\\n|")'
if printf '%s\n' "$scr_codex" | grep -q '\\u001b\[36m'; then
    echo "error: raw ANSI SGR leaked into Ghostty VT screen text" >&2
    exit 1
fi
echo "STAGE3_REAL_CLAUDE_AND_CODEX_IN_PTYS_OK"

STAGE="4/5-bidirectional-collab"
echo "=== [4/5] Bidirectional multi-terminal communication loop ==="
mkdir -p /tmp/cmux-collab-repo
(
    cd /tmp/cmux-collab-repo
    git init -q
    git config user.name "StarryOS cmux"
    git config user.email "cmux@starry.local"
    cat > net_port.rs <<'RS'
pub fn port_check() -> bool {
    let marker = "STARRY_AGENT_COLLAB_TOKEN_77";
    !marker.is_empty()
}
RS
    git add net_port.rs
    git commit -q -m "seed collab workspace"
)
expected_sha="$(sha256sum /tmp/cmux-collab-repo/net_port.rs | awk '{print $1}')"
short_sha="$(printf '%.16s' "$expected_sha")"

cat > "$WORK/codex-peer.sh" <<'CODEX_PEER'
#!/bin/sh
set -eu
SELF_DIR="$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd)"
RUN_CMUX="$SELF_DIR/bin/run-cmux"
SEND_TERM_LINE="$SELF_DIR/bin/send-term-line"
CREATE_NOTIF="$SELF_DIR/bin/create-notif"
printf '{"session_id":"starry-codex-01"}' | "$CMUX_TUI_HOOK" codex SessionStart >/dev/null
printf 'CODEX_AGENT_%s\n' LISTENING

IFS=' ' read -r cmd repo token reply_term
test "$cmd" = "TASK_SCAN"

printf '{"session_id":"starry-codex-01","prompt":"scan repo"}' | "$CMUX_TUI_HOOK" codex UserPromptSubmit >/dev/null

# Wait until the server ingests the asynchronous hook frame and marks us working.
seen_working=0
poll_i=0
while [ "$poll_i" -lt 150 ]; do
    self_list="$("$RUN_CMUX" --json agent list)"
    if printf '%s\n' "$self_list" | grep -q "\"state\":\"working\",\"terminal_id\":\"$CMUX_TUI_TERMINAL_ID\""; then
        seen_working=1
        break
    fi
    poll_i=$((poll_i + 1))
    usleep 50000 2>/dev/null || sleep 1
done
test "$seen_working" -eq 1

if [ "$(uname -m)" = "x86_64" ]; then
    codex --version >/dev/null
fi
hit="$(rg -n --no-heading "$token" "$repo/net_port.rs" | cut -d: -f1)"
digest="$(sha256sum "$repo/net_port.rs" | awk '{print $1}')"

"$CREATE_NOTIF" "codex-scan-done" "line=${hit};sha=${digest}"

"$SEND_TERM_LINE" "$reply_term" "REPLY_SCAN" "REPLY_SCAN ${hit} ${digest}"

printf '{"session_id":"starry-codex-01"}' | "$CMUX_TUI_HOOK" codex Stop >/dev/null
short_digest="$(printf '%.16s' "$digest")"
printf 'CODEX_PEER_%s:%s\n' DONE "$short_digest"
CODEX_PEER
chmod 0755 "$WORK/codex-peer.sh"

cat > "$WORK/claude-peer.sh" <<'CLAUDE_PEER'
#!/bin/sh
set -eu
SELF_DIR="$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd)"
RUN_CMUX="$SELF_DIR/bin/run-cmux"
SEND_TERM_LINE="$SELF_DIR/bin/send-term-line"
CREATE_NOTIF="$SELF_DIR/bin/create-notif"
expected_sha="$1"
printf '{"session_id":"starry-claude-01"}' | "$CMUX_TUI_HOOK" claude SessionStart >/dev/null

# Discover peer Codex terminal via shared cmux-tui agent registry.
peer_term=""
tries=0
while [ "$tries" -lt 150 ]; do
    agents_json="$("$RUN_CMUX" --json agent list)"
    for t in $(printf '%s\n' "$agents_json" | grep -o 'term_[0-9a-f]\{32\}'); do
        if [ "$t" != "$CMUX_TUI_TERMINAL_ID" ]; then
            peer_term="$t"
            break
        fi
    done
    if [ -n "$peer_term" ]; then
        break
    fi
    tries=$((tries + 1))
    usleep 100000 2>/dev/null || sleep 1
done
test -n "$peer_term"

if [ "$(uname -m)" = "x86_64" ]; then
    claude --version >/dev/null
fi
printf '{"session_id":"starry-claude-01","prompt":"coordinate scan"}' | "$CMUX_TUI_HOOK" claude UserPromptSubmit >/dev/null

"$SEND_TERM_LINE" "$peer_term" "TASK_SCAN" \
    "TASK_SCAN /tmp/cmux-collab-repo STARRY_AGENT_COLLAB_TOKEN_77 $CMUX_TUI_TERMINAL_ID"

printf '{"session_id":"starry-claude-01"}' | "$CMUX_TUI_HOOK" claude Stop >/dev/null

IFS=' ' read -r reply_cmd reply_line reply_sha
test "$reply_cmd" = "REPLY_SCAN"
test "$reply_line" = "2"
test "$reply_sha" = "$expected_sha"

# Wait for Codex peer screen completion and cross-check notification ledger.
short_expected="$(printf '%.16s' "$expected_sha")"
w_peer="$("$RUN_CMUX" --json terminal "$peer_term" screen wait --pattern "(?m)^CODEX_PEER_DONE:${short_expected}\$" --timeout-ms 30000)"
printf '%s\n' "$w_peer" | grep -q '"matched"[[:space:]]*:[[:space:]]*true'

notifs="$("$RUN_CMUX" --json notification list)"
printf '%s\n' "$notifs" | grep -q '"title":"codex-scan-done"'
printf '%s\n' "$notifs" | grep -q "sha=${expected_sha}"

printf 'CLAUDE_CODEX_COLLAB_%s:%s\n' OK "$short_expected"
CLAUDE_PEER
chmod 0755 "$WORK/claude-peer.sh"

# Start Codex peer first and wait until it is listening on stdin, then start Claude peer.
"$SEND_TERM_LINE" "$term_codex" "codex-peer.sh" "$WORK/codex-peer.sh" --session "$SESSION"
w_listen="$("$RUN_CMUX" --session "$SESSION" --json terminal "$term_codex" screen wait --pattern '(?m)^CODEX_AGENT_LISTENING$' --timeout-ms 30000)"
printf '%s\n' "$w_listen" | grep -q '"matched"[[:space:]]*:[[:space:]]*true'

"$SEND_TERM_LINE" "$term_claude" "claude-peer.sh" "$WORK/claude-peer.sh $expected_sha" --session "$SESSION"

w_collab="$("$RUN_CMUX" --session "$SESSION" --json terminal "$term_claude" screen wait --pattern "(?m)^CLAUDE_CODEX_COLLAB_OK:${short_sha}\$" --timeout-ms 45000)"
printf '%s\n' "$w_collab" | grep -q '"matched"[[:space:]]*:[[:space:]]*true'

final_agents=""
idle_count=0
poll_idle=0
while [ "$poll_idle" -lt 150 ]; do
    final_agents="$("$RUN_CMUX" --session "$SESSION" --json agent list)"
    idle_count="$(printf '%s\n' "$final_agents" | grep -o '"state":"idle"' | wc -l | tr -d ' ')"
    if [ "$idle_count" -eq 2 ]; then
        break
    fi
    poll_idle=$((poll_idle + 1))
    usleep 50000 2>/dev/null || sleep 1
done
echo "final agents: $final_agents"
test "$idle_count" -eq 2
echo "STAGE4_BIDIRECTIONAL_COLLAB_OK"

STAGE="5/5-pty-attach-detach-and-remote"
echo "=== [5/5] Live TUI PTY attach/detach, SSH remote access, remote-ws bridge, and server stop ==="
/usr/libexec/cmux-tui/pty-attach-probe "$(command -v cmux-tui)" "$SESSION" "CLAUDE_CODEX_COLLAB_OK"
/usr/libexec/cmux-tui/pty-attach-probe "$(command -v cmux-tui)" "$SESSION" "CODEX_PEER_DONE" "$term_codex"

# Server must survive both full-session and single-terminal client detaches.
post_detach_status="$("$RUN_CMUX" --session "$SESSION" --json server status)"
printf '%s\n' "$post_detach_status" | grep -q '"status":"running"'

# Verify native SSH session inspection over dropbear + dbclient.
# Back up any pre-existing /root/.ssh and authorized_keys state before mutating
# it so restore_authorized_keys() restores exact content and modes on any exit.
if [ -d /root/.ssh ]; then
    ORIG_SSH_DIR_EXISTED=1
    ORIG_SSH_DIR_MODE="$(normalize_octal_mode "$(stat -c '%a' /root/.ssh 2>/dev/null || printf '0700')")"
else
    ORIG_SSH_DIR_EXISTED=0
    ORIG_SSH_DIR_MODE=""
fi
if [ -e /root/.ssh/authorized_keys ] || [ -L /root/.ssh/authorized_keys ]; then
    ORIG_AUTH_KEYS_EXISTED=1
    if [ -L /root/.ssh/authorized_keys ]; then
        ORIG_AUTH_KEYS_MODE=""
    else
        ORIG_AUTH_KEYS_MODE="$(normalize_octal_mode "$(stat -c '%a' /root/.ssh/authorized_keys 2>/dev/null || printf '0600')")"
    fi
    cp -af /root/.ssh/authorized_keys "$WORK/orig_authorized_keys"
else
    ORIG_AUTH_KEYS_EXISTED=0
    ORIG_AUTH_KEYS_MODE=""
fi
AUTH_KEYS_MODIFIED=1
mkdir -p /root/.ssh "$WORK/empty-ssh-home"
chmod 0700 /root/.ssh "$WORK/empty-ssh-home"
if [ -L /root/.ssh/authorized_keys ]; then
    # Detach any symlink before appending so the symlink target is never mutated.
    rm -f /root/.ssh/authorized_keys
    if [ -f "$WORK/orig_authorized_keys" ]; then
        (umask 077 && cat "$WORK/orig_authorized_keys" > /root/.ssh/authorized_keys)
    fi
fi
dropbearkey -t ed25519 -f "$WORK/host_ed25519" >/dev/null 2>&1
dropbearkey -t ed25519 -f "$WORK/client_ed25519" >/dev/null 2>&1
(
    umask 077
    dropbearkey -y -f "$WORK/client_ed25519" 2>/dev/null | grep '^ssh-ed25519 ' >> /root/.ssh/authorized_keys
)
chmod 0600 /root/.ssh/authorized_keys
rm -f /run/cmux-dropbear-2229.pid
dropbear -E -p 127.0.0.1:2229 -r "$WORK/host_ed25519" -P /run/cmux-dropbear-2229.pid >"$WORK/dropbear.log" 2>&1

db_ready=0
db_i=0
ssh_terms=""
while [ "$db_i" -lt 50 ]; do
    if [ -s /run/cmux-dropbear-2229.pid ]; then
        if ssh_terms="$(HOME="$WORK/empty-ssh-home" dbclient -y -y -i "$WORK/client_ed25519" -p 2229 root@127.0.0.1 \
            "TMPDIR='$TMPDIR' '$RUN_CMUX' --session '$SESSION' --json terminal list" 2>/dev/null | tr -d '\r')" \
            && [ -n "$ssh_terms" ]; then
            db_ready=1
            break
        fi
    fi
    db_i=$((db_i + 1))
    usleep 100000 2>/dev/null || sleep 1
done
test "$db_ready" -eq 1
printf '%s\n' "$ssh_terms" | grep -q "$term_claude"
printf '%s\n' "$ssh_terms" | grep -q "$term_codex"

restore_authorized_keys
if [ -f /run/cmux-dropbear-2229.pid ]; then
    kill "$(cat /run/cmux-dropbear-2229.pid)" 2>/dev/null || true
    rm -f /run/cmux-dropbear-2229.pid
fi

# Verify cmux-tui native remote-ws network bridge (Noise + WebSocket -> mapped local socket).
prepare_state_dirs
rm -rf /root/.local/state/cmux-smoke-cstate /root/.local/state/cmux-smoke-client.sock
mkdir -p -m 0700 /root/.local/state/cmux-smoke-cstate
cmux-tui remote connect "ws://127.0.0.1:7789/v1/link" \
    --carrier \
    --headless \
    --local-socket /root/.local/state/cmux-smoke-client.sock \
    --state-dir /root/.local/state/cmux-smoke-cstate \
    >"$WORK/remote-client.log" 2>&1 &
REMOTE_CLI_PID="$!"

remote_ready=0
ri=0
remote_terms=""
while [ "$ri" -lt 200 ]; do
    if [ -S /root/.local/state/cmux-smoke-client.sock ]; then
        if remote_terms="$(cmux-tui --socket /root/.local/state/cmux-smoke-client.sock --json terminal list 2>/dev/null)"; then
            remote_ready=1
            break
        fi
    fi
    if ! kill -0 "$REMOTE_CLI_PID" 2>/dev/null; then
        echo "error: remote connect exited early; log:" >&2
        cat "$WORK/remote-client.log" >&2 || true
        exit 1
    fi
    ri=$((ri + 1))
    usleep 100000 2>/dev/null || sleep 1
done
if [ "$remote_ready" -ne 1 ]; then
    echo "error: timed out waiting for remote-ws mapped socket; log:" >&2
    cat "$WORK/remote-client.log" >&2 || true
    exit 1
fi
printf '%s\n' "$remote_terms" | grep -q "$term_claude"
printf '%s\n' "$remote_terms" | grep -q "$term_codex"

"$CREATE_NOTIF" "remote-ws-bridge" "verified-over-ws" \
    --socket /root/.local/state/cmux-smoke-client.sock
bridge_notifs="$("$RUN_CMUX" --session "$SESSION" --json notification list)"
printf '%s\n' "$bridge_notifs" | grep -q '"title":"remote-ws-bridge"'
printf '%s\n' "$bridge_notifs" | grep -q 'verified-over-ws'

kill "$REMOTE_CLI_PID" 2>/dev/null || true
wait "$REMOTE_CLI_PID" 2>/dev/null || true
REMOTE_CLI_PID=""
rm -rf /root/.local/state/cmux-smoke-cstate /root/.local/state/cmux-smoke-client.sock

"$RUN_CMUX" --session "$SESSION" server stop
wait "$SRV_PID" 2>/dev/null || true
SRV_PID=""

if cmux-tui --session "$SESSION" --json server status >/dev/null 2>&1; then
    echo "error: server still running after server stop" >&2
    exit 1
fi
echo "STAGE5_ATTACH_DETACH_AND_STOP_OK"

OK=1
echo "STARRY_CMUX_TUI_PASSED"
