#!/bin/sh
set -eu

OK=0
CLEANUP_DONE=0
STAGE="init"
WORK=""
STATE_RUN_DIR=""
RUN_ID=""
SESSION=""
SRV_PID=""
REMOTE_CLI_PID=""
DROPBEAR_PID_FILE=""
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

pick_free_loopback_port() {
    start_port="$1"
    end_port="$2"
    p="$start_port"
    while [ "$p" -le "$end_port" ]; do
        hex_p="$(printf '%04X' "$p")"
        in_use=0
        for tcp_table in /proc/net/tcp /proc/net/tcp6; do
            if [ -r "$tcp_table" ] && awk -v hp=":$hex_p" 'NR > 1 && index($2, hp) > 0 { found = 1; exit 0 } END { exit(found ? 0 : 1) }' "$tcp_table"; then
                in_use=1
                break
            fi
        done
        if [ "$in_use" -eq 0 ]; then
            printf '%s\n' "$p"
            return 0
        fi
        p=$((p + 1))
    done
    printf '%s\n' "$start_port"
}

restore_authorized_keys() {
    if [ "$AUTH_KEYS_MODIFIED" -ne 1 ]; then
        return 0
    fi
    if [ "$ORIG_AUTH_KEYS_EXISTED" -eq 1 ]; then
        if [ -n "$WORK" ] && { [ -e "$WORK/orig_authorized_keys" ] || [ -L "$WORK/orig_authorized_keys" ]; }; then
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
    if [ -z "$STATE_RUN_DIR" ]; then
        STATE_RUN_DIR="$(mktemp -d /root/.local/state/cmux-smoke.XXXXXX)"
        chmod 0700 "$STATE_RUN_DIR"
    fi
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
        if [ -n "$WORK" ] && [ -f "$WORK/server.log" ]; then
            echo "--- server.log ---" >&2
            cat "$WORK/server.log" >&2 || true
        fi
        if [ -n "$WORK" ] && [ -f "$WORK/dropbear.log" ]; then
            echo "--- dropbear.log ---" >&2
            cat "$WORK/dropbear.log" >&2 || true
        fi
        if [ -n "$WORK" ] && [ -f "$WORK/remote-client.log" ]; then
            echo "--- remote-client.log ---" >&2
            cat "$WORK/remote-client.log" >&2 || true
        fi
        if [ -n "$SRV_PID" ] && [ -n "$SESSION" ]; then
            echo "--- agent list ---" >&2
            cmux-tui --session "$SESSION" --json agent list >&2 2>&1 || true
            if [ -n "$term_claude" ]; then
                echo "--- term_claude screen ---" >&2
                cmux-tui --session "$SESSION" --json terminal "$term_claude" screen read >&2 2>&1 || true
            fi
            if [ -n "$term_codex" ]; then
                echo "--- term_codex screen ---" >&2
                cmux-tui --session "$SESSION" --json terminal "$term_codex" screen read >&2 2>&1 || true
            fi
        fi
    fi
    if [ -n "$SRV_PID" ] && [ -n "$SESSION" ]; then
        cmux-tui --session "$SESSION" server stop >/dev/null 2>&1 || true
        kill "$SRV_PID" >/dev/null 2>&1 || true
        wait "$SRV_PID" >/dev/null 2>&1 || true
    fi
    if [ -n "$REMOTE_CLI_PID" ]; then
        kill "$REMOTE_CLI_PID" >/dev/null 2>&1 || true
        wait "$REMOTE_CLI_PID" >/dev/null 2>&1 || true
    fi
    if [ -n "$DROPBEAR_PID_FILE" ] && [ -f "$DROPBEAR_PID_FILE" ]; then
        kill "$(cat "$DROPBEAR_PID_FILE" 2>/dev/null)" >/dev/null 2>&1 || true
        rm -f "$DROPBEAR_PID_FILE"
    fi
    restore_authorized_keys
    if [ -n "$STATE_RUN_DIR" ] && [ -d "$STATE_RUN_DIR" ]; then
        rm -rf "$STATE_RUN_DIR"
    fi
    restore_state_dirs
    if [ -n "$WORK" ] && [ -d "$WORK" ]; then
        rm -rf "$WORK"
    fi
    if [ "$OK" -ne 1 ]; then
        echo "STARRY_CMUX_TUI_FAILED"
    fi
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

export PATH="${CMUX_SMOKE_PREPEND_PATH:+$CMUX_SMOKE_PREPEND_PATH:}/usr/local/bin:/usr/sbin:/usr/bin:/bin:/sbin"

WORK_BASE="${CMUX_SMOKE_WORK_BASE:-/tmp}"
mkdir -p "$WORK_BASE"
WORK="$(mktemp -d "$WORK_BASE/cmux-tui-smoke.XXXXXX")"
chmod 0700 "$WORK"
RUN_ID="${WORK##*.}"
SESSION="starry-cmux-${RUN_ID}"
COLLAB_REPO="$WORK/collab-repo"
DROPBEAR_PID_FILE="$WORK/dropbear.pid"

mkdir -p "$WORK/home/.claude" "$WORK/home/.codex" "$WORK/tmp" "$WORK/data" "$WORK/cfg" "$WORK/bin"

export HOME="$WORK/home"
export TMPDIR="$WORK/tmp"
export XDG_DATA_HOME="$WORK/data"
export XDG_CONFIG_HOME="$WORK/cfg"
export USER="root"
export SHELL="/bin/sh"
export TERM="xterm-256color"
export DISABLE_AUTOUPDATER=1
export CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC=1
export DISABLE_TELEMETRY=1
export DISABLE_ERROR_REPORTING=1
export CODEX_HOME="$HOME/.codex"

is_transient_rpc_err() {
    err_path="$1"
    grep -Eq 'Resource temporarily unavailable|\(os error 11\)|the external effect may have run before its outcome was recorded' "$err_path"
}

# Read-only query wrapper: structurally rejects non-query subcommands so
# transport-level EAGAIN retries can never blindly replay a mutation RPC.
QUERY_CMUX="$WORK/bin/query-cmux"
cat > "$QUERY_CMUX" <<'QUERY_CMUX_EOF'
#!/bin/sh
set -eu

is_allowed_query() {
    while [ "$#" -gt 0 ]; do
        case "$1" in
            --session|--socket|--machine)
                [ "$#" -ge 2 ] || return 1
                shift 2
                ;;
            --json|--jsonl|--quiet)
                shift
                ;;
            *)
                break
                ;;
        esac
    done
    [ "$#" -ge 2 ] || return 1
    scope="$1"
    action="$2"
    case "$scope:$action" in
        server:status|workspace:list|pane:list|terminal:list|agent:list|notification:list)
            return 0
            ;;
        terminal:*)
            [ "$#" -ge 4 ] || return 1
            if [ "$3" = "screen" ] && { [ "$4" = "read" ] || [ "$4" = "wait" ]; }; then
                return 0
            fi
            return 1
            ;;
        *)
            return 1
            ;;
    esac
}

if ! is_allowed_query "$@"; then
    echo "error: query-cmux only permits idempotent read-only queries; refusing: $*" >&2
    exit 64
fi

attempt=1
max_attempts=15
err_file="${TMPDIR:-/tmp}/cmux-query-err.$$"
while :; do
    rc=0
    cmux-tui "$@" 2>"$err_file" || rc=$?
    if [ "$rc" -eq 0 ]; then
        rm -f "$err_file"
        exit 0
    fi
    if [ "$attempt" -lt "$max_attempts" ] && grep -Eq 'Resource temporarily unavailable|\(os error 11\)' "$err_file"; then
        echo "WARN: transient cmux-tui EAGAIN on read-only query '$*' (attempt ${attempt}/${max_attempts}); retrying..." >&2
        rm -f "$err_file"
        attempt=$((attempt + 1))
        usleep 100000 2>/dev/null || sleep 1
        continue
    fi
    cat "$err_file" >&2 || true
    rm -f "$err_file"
    exit "$rc"
done
QUERY_CMUX_EOF
chmod 0755 "$QUERY_CMUX"

# Execute a topology mutation that carries an explicit upstream --correlation-key
# (server-deduplicated by cmux-tui across replays within the same generation).
run_correlated_mutation() {
    has_corr=0
    for arg in "$@"; do
        if [ "$arg" = "--correlation-key" ]; then
            has_corr=1
            break
        fi
    done
    if [ "$has_corr" -ne 1 ]; then
        echo "error: run_correlated_mutation requires --correlation-key: $*" >&2
        return 64
    fi
    m_attempt=1
    m_max=6
    m_err="${TMPDIR:-/tmp}/cmux-mut-err.$$"
    while :; do
        m_rc=0
        cmux-tui "$@" 2>"$m_err" || m_rc=$?
        if [ "$m_rc" -eq 0 ]; then
            rm -f "$m_err"
            return 0
        fi
        if [ "$m_attempt" -lt "$m_max" ] && is_transient_rpc_err "$m_err"; then
            echo "WARN: transient error on correlated mutation '$*' (attempt ${m_attempt}/${m_max}); re-querying with same correlation key..." >&2
            rm -f "$m_err"
            m_attempt=$((m_attempt + 1))
            usleep 100000 2>/dev/null || sleep 1
            continue
        fi
        cat "$m_err" >&2 || true
        rm -f "$m_err"
        return "$m_rc"
    done
}

# Stop the session server without blind replay: on transient EAGAIN/indeterminate
# outcome, inspect `server status` first to confirm whether the daemon already
# stopped before attempting another stop request.
stop_cmux_server() {
    s_attempt=1
    s_max=5
    s_err="${TMPDIR:-/tmp}/cmux-stop-err.$$"
    while :; do
        s_rc=0
        cmux-tui --session "$SESSION" server stop 2>"$s_err" || s_rc=$?
        if [ "$s_rc" -eq 0 ]; then
            rm -f "$s_err"
            return 0
        fi
        if is_transient_rpc_err "$s_err"; then
            rm -f "$s_err"
            usleep 100000 2>/dev/null || sleep 1
            st_rc=0
            st_out="$(cmux-tui --session "$SESSION" --json server status 2>&1)" || st_rc=$?
            if [ "$st_rc" -ne 0 ] && printf '%s\n' "$st_out" | grep -q '"code":"server.unavailable"'; then
                echo "WARN: server stop outcome confirmed stopped via server.unavailable" >&2
                return 0
            fi
            if printf '%s\n' "$st_out" | grep -Eq '"status":"(stopped|not_running)"'; then
                return 0
            fi
            if [ "$s_attempt" -lt "$s_max" ] && printf '%s\n' "$st_out" | grep -q '"status":"running"'; then
                echo "WARN: server confirmed still running after transient stop error; retrying (${s_attempt}/${s_max})..." >&2
                s_attempt=$((s_attempt + 1))
                continue
            fi
            echo "error: could not confirm server state after indeterminate server stop: $st_out" >&2
            return "$s_rc"
        fi
        cat "$s_err" >&2 || true
        rm -f "$s_err"
        return "$s_rc"
    done
}

# Single-RPC line submission (`write --bytes-base64` with trailing CR): invokes
# `cmux-tui` directly (never `query-cmux`) and on EAGAIN/indeterminate error
# confirms via `screen read` whether `probe_token` already echoed onto the PTY.
# If screen state cannot be read, it fails closed instead of replaying blindly.
SEND_TERM_LINE="$WORK/bin/send-term-line"
cat > "$SEND_TERM_LINE" <<'SEND_TERM_EOF'
#!/bin/sh
set -eu
SELF_DIR="$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd)"
QUERY_CMUX="$SELF_DIR/query-cmux"
target_term="$1"
probe_token="$2"
line_text="$3"
shift 3

if [ -z "$probe_token" ]; then
    echo "error: send-term-line requires a non-empty probe_token for state confirmation" >&2
    exit 64
fi

payload_b64="$(printf '%s\r' "$line_text" | base64 | tr -d '\n\r ')"
err_file="${TMPDIR:-/tmp}/cmux-send-err.$$"
w_attempt=1
w_max=4
while :; do
    rc=0
    cmux-tui --quiet "$@" terminal "$target_term" write --bytes-base64 "$payload_b64" 2>"$err_file" || rc=$?
    if [ "$rc" -eq 0 ]; then
        rm -f "$err_file"
        exit 0
    fi
    if grep -Eq 'Resource temporarily unavailable|\(os error 11\)|the external effect may have run before its outcome was recorded' "$err_file"; then
        rm -f "$err_file"
        usleep 150000 2>/dev/null || sleep 1
        q_rc=0
        scr="$("$QUERY_CMUX" "$@" --json terminal "$target_term" screen read)" || q_rc=$?
        if [ "$q_rc" -ne 0 ]; then
            echo "error: failed to read screen on $target_term after indeterminate write; refusing blind replay" >&2
            exit "$rc"
        fi
        if printf '%s\n' "$scr" | grep -Fq -- "$probe_token"; then
            echo "WARN: indeterminate write confirmed visible on $target_term; skipping replay" >&2
            exit 0
        fi
        if [ "$w_attempt" -lt "$w_max" ]; then
            echo "WARN: indeterminate write confirmed absent on $target_term; retrying ($w_attempt/$((w_max - 1)))..." >&2
            w_attempt=$((w_attempt + 1))
            continue
        fi
        echo "error: write to $target_term exhausted retries after state checks" >&2
        exit "$rc"
    fi
    cat "$err_file" >&2 || true
    rm -f "$err_file"
    exit "$rc"
done
SEND_TERM_EOF
chmod 0755 "$SEND_TERM_LINE"

# Notification creation helper: invokes `cmux-tui` directly and on transient
# EAGAIN/indeterminate error inspects `notification list` before deciding whether
# the notification already landed; fails closed if list inspection fails.
CREATE_NOTIF="$WORK/bin/create-notif"
cat > "$CREATE_NOTIF" <<'CREATE_NOTIF_EOF'
#!/bin/sh
set -eu
SELF_DIR="$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd)"
QUERY_CMUX="$SELF_DIR/query-cmux"
title="$1"
body="$2"
shift 2

err_file="${TMPDIR:-/tmp}/cmux-notif-err.$$"
n_attempt=1
n_max=4
while :; do
    rc=0
    cmux-tui --quiet "$@" notification create --title "$title" --body "$body" 2>"$err_file" || rc=$?
    if [ "$rc" -eq 0 ]; then
        rm -f "$err_file"
        exit 0
    fi
    if grep -Eq 'Resource temporarily unavailable|\(os error 11\)|the external effect may have run before its outcome was recorded' "$err_file"; then
        rm -f "$err_file"
        usleep 100000 2>/dev/null || sleep 1
        q_rc=0
        existing="$("$QUERY_CMUX" "$@" --json notification list)" || q_rc=$?
        if [ "$q_rc" -ne 0 ]; then
            echo "error: failed to list notifications after indeterminate create; refusing blind replay" >&2
            exit "$rc"
        fi
        if printf '%s\n' "$existing" | grep -Fq -- "\"title\":\"$title\"" && printf '%s\n' "$existing" | grep -Fq -- "$body"; then
            echo "WARN: indeterminate notification '$title' confirmed present; skipping replay" >&2
            exit 0
        fi
        if [ "$n_attempt" -lt "$n_max" ]; then
            echo "WARN: indeterminate notification '$title' confirmed absent; retrying ($n_attempt/$((n_max - 1)))..." >&2
            n_attempt=$((n_attempt + 1))
            continue
        fi
        echo "error: notification create '$title' exhausted retries after state checks" >&2
        exit "$rc"
    fi
    cat "$err_file" >&2 || true
    rm -f "$err_file"
    exit "$rc"
done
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

hook_install_json="$(cmux-tui --json agent hook install claude codex)"
echo "hook install: $hook_install_json"
test -s "$HOME/.claude/settings.json"
test -s "$HOME/.codex/hooks.json"
test -x "$XDG_DATA_HOME/cmux-tui/bin/cmux-tui-hook"
hook_status_json="$(cmux-tui --json agent hook status claude codex)"
printf '%s\n' "$hook_status_json" | grep -q '"provider":"claude","state":"installed"'
printf '%s\n' "$hook_status_json" | grep -q '"provider":"codex","state":"installed"'
echo "STAGE1_TOOLS_AND_HOOKS_OK"

STAGE="2/5-server-and-split"
echo "=== [2/5] Start durable cmux-tui server (with remote-ws) and split panes ==="
prepare_state_dirs
SSTATE_DIR="$STATE_RUN_DIR/sstate"
RSTATE_DIR="$STATE_RUN_DIR/rstate"
CSTATE_DIR="$STATE_RUN_DIR/cstate"
CLIENT_SOCK="$STATE_RUN_DIR/client.sock"
mkdir -p -m 0700 "$SSTATE_DIR" "$RSTATE_DIR"
WS_PORT="$(pick_free_loopback_port 7789 7819)"

cmux-tui server start --session "$SESSION" \
    --state "$SSTATE_DIR" \
    --remote \
    --remote-ws "127.0.0.1:${WS_PORT}" \
    --remote-ws-trusted-carrier \
    --remote-state-dir "$RSTATE_DIR" \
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

count_json_ids() {
    prefix="$1"
    payload="$2"
    printf '%s\n' "$payload" | { grep -o "\"id\":\"${prefix}_[0-9a-f]\\{32\\}\"" || true; } | wc -l | tr -d ' '
}

init_ws_count="$(count_json_ids ws "$("$QUERY_CMUX" --session "$SESSION" --json workspace list)")"
init_pane_count="$(count_json_ids pane "$("$QUERY_CMUX" --session "$SESSION" --json pane list)")"
init_term_count="$(count_json_ids term "$("$QUERY_CMUX" --session "$SESSION" --json terminal list)")"

ws_json="$(run_correlated_mutation --session "$SESSION" --json workspace create \
    --name agents --correlation-key "ws-agents-${RUN_ID}")"
pane_claude="$(printf '%s\n' "$ws_json" | grep -o 'pane_[0-9a-f]\{32\}' | head -n 1)"
term_claude="$(printf '%s\n' "$ws_json" | grep -o 'term_[0-9a-f]\{32\}' | head -n 1)"
test -n "$pane_claude"
test -n "$term_claude"
ws_list_after_create="$("$QUERY_CMUX" --session "$SESSION" --json workspace list)"
test "$(count_json_ids ws "$ws_list_after_create")" -eq $((init_ws_count + 1))
test "$(printf '%s\n' "$ws_list_after_create" | { grep -o '"name":"agents"' || true; } | wc -l | tr -d ' ')" -eq 1

split_json="$(run_correlated_mutation --session "$SESSION" --json pane "$pane_claude" split \
    --right --correlation-key "split-codex-${RUN_ID}")"
pane_codex="$(printf '%s\n' "$split_json" | grep -o 'pane_[0-9a-f]\{32\}' | head -n 1)"
term_codex="$(printf '%s\n' "$split_json" | grep -o 'term_[0-9a-f]\{32\}' | head -n 1)"
test -n "$pane_codex"
test -n "$term_codex"
test "$pane_claude" != "$pane_codex"
test "$term_claude" != "$term_codex"
panes_after_split="$("$QUERY_CMUX" --session "$SESSION" --json pane list)"
terms_after_split="$("$QUERY_CMUX" --session "$SESSION" --json terminal list)"
test "$(count_json_ids pane "$panes_after_split")" -eq $((init_pane_count + 2))
test "$(count_json_ids term "$terms_after_split")" -eq $((init_term_count + 2))

# Wait for both newly spawned terminal hosts and child shells to render their
# initial prompt before injecting commands in Stage 3.
p_left="$("$QUERY_CMUX" --session "$SESSION" --json terminal "$term_claude" screen wait --pattern '[#$]' --timeout-ms 30000)"
printf '%s\n' "$p_left" | grep -q '"matched"[[:space:]]*:[[:space:]]*true'
p_right="$("$QUERY_CMUX" --session "$SESSION" --json terminal "$term_codex" screen wait --pattern '[#$]' --timeout-ms 30000)"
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

w_claude="$("$QUERY_CMUX" --session "$SESSION" --json terminal "$term_claude" screen wait --pattern '(?m)^CLAUDE_PTY_READY$' --timeout-ms 45000)"
printf '%s\n' "$w_claude" | grep -q '"matched"[[:space:]]*:[[:space:]]*true'
scr_claude="$("$QUERY_CMUX" --session "$SESSION" --json terminal "$term_claude" screen read)"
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

w_codex="$("$QUERY_CMUX" --session "$SESSION" --json terminal "$term_codex" screen wait --pattern '(?m)^CODEX_PTY_READY$' --timeout-ms 45000)"
printf '%s\n' "$w_codex" | grep -q '"matched"[[:space:]]*:[[:space:]]*true'
scr_codex="$("$QUERY_CMUX" --session "$SESSION" --json terminal "$term_codex" screen read)"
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
mkdir -p "$COLLAB_REPO"
(
    cd "$COLLAB_REPO"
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
expected_sha="$(sha256sum "$COLLAB_REPO/net_port.rs" | awk '{print $1}')"
short_sha="$(printf '%.16s' "$expected_sha")"

cat > "$WORK/codex-peer.sh" <<'CODEX_PEER'
#!/bin/sh
set -eu
SELF_DIR="$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd)"
QUERY_CMUX="$SELF_DIR/bin/query-cmux"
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
    self_list="$("$QUERY_CMUX" --json agent list)"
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
QUERY_CMUX="$SELF_DIR/bin/query-cmux"
SEND_TERM_LINE="$SELF_DIR/bin/send-term-line"
expected_sha="$1"
collab_repo="$2"
printf '{"session_id":"starry-claude-01"}' | "$CMUX_TUI_HOOK" claude SessionStart >/dev/null

# Discover peer Codex terminal via shared cmux-tui agent registry.
peer_term=""
tries=0
while [ "$tries" -lt 150 ]; do
    agents_json="$("$QUERY_CMUX" --json agent list)"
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
    "TASK_SCAN $collab_repo STARRY_AGENT_COLLAB_TOKEN_77 $CMUX_TUI_TERMINAL_ID"

printf '{"session_id":"starry-claude-01"}' | "$CMUX_TUI_HOOK" claude Stop >/dev/null

IFS=' ' read -r reply_cmd reply_line reply_sha
test "$reply_cmd" = "REPLY_SCAN"
test "$reply_line" = "2"
test "$reply_sha" = "$expected_sha"

# Wait for Codex peer screen completion and cross-check notification ledger.
short_expected="$(printf '%.16s' "$expected_sha")"
w_peer="$("$QUERY_CMUX" --json terminal "$peer_term" screen wait --pattern "(?m)^CODEX_PEER_DONE:${short_expected}\$" --timeout-ms 30000)"
printf '%s\n' "$w_peer" | grep -q '"matched"[[:space:]]*:[[:space:]]*true'

notifs="$("$QUERY_CMUX" --json notification list)"
printf '%s\n' "$notifs" | grep -q '"title":"codex-scan-done"'
printf '%s\n' "$notifs" | grep -q "sha=${expected_sha}"

printf 'CLAUDE_CODEX_COLLAB_%s:%s\n' OK "$short_expected"
CLAUDE_PEER
chmod 0755 "$WORK/claude-peer.sh"

# Start Codex peer first and wait until it is listening on stdin, then start Claude peer.
"$SEND_TERM_LINE" "$term_codex" "codex-peer.sh" "$WORK/codex-peer.sh" --session "$SESSION"
w_listen="$("$QUERY_CMUX" --session "$SESSION" --json terminal "$term_codex" screen wait --pattern '(?m)^CODEX_AGENT_LISTENING$' --timeout-ms 30000)"
printf '%s\n' "$w_listen" | grep -q '"matched"[[:space:]]*:[[:space:]]*true'

"$SEND_TERM_LINE" "$term_claude" "claude-peer.sh" "$WORK/claude-peer.sh $expected_sha $COLLAB_REPO" --session "$SESSION"

w_collab="$("$QUERY_CMUX" --session "$SESSION" --json terminal "$term_claude" screen wait --pattern "(?m)^CLAUDE_CODEX_COLLAB_OK:${short_sha}\$" --timeout-ms 45000)"
printf '%s\n' "$w_collab" | grep -q '"matched"[[:space:]]*:[[:space:]]*true'

final_agents=""
idle_count=0
poll_idle=0
while [ "$poll_idle" -lt 150 ]; do
    final_agents="$("$QUERY_CMUX" --session "$SESSION" --json agent list)"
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
post_detach_status="$("$QUERY_CMUX" --session "$SESSION" --json server status)"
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
SSH_PORT="$(pick_free_loopback_port 2229 2259)"
dropbear -E -p "127.0.0.1:${SSH_PORT}" -r "$WORK/host_ed25519" -P "$DROPBEAR_PID_FILE" >"$WORK/dropbear.log" 2>&1

db_ready=0
db_i=0
ssh_terms=""
while [ "$db_i" -lt 50 ]; do
    if [ -s "$DROPBEAR_PID_FILE" ]; then
        if ssh_terms="$(HOME="$WORK/empty-ssh-home" dbclient -y -y -i "$WORK/client_ed25519" -p "$SSH_PORT" root@127.0.0.1 \
            "PATH='$PATH' TMPDIR='$TMPDIR' '$QUERY_CMUX' --session '$SESSION' --json terminal list" 2>/dev/null | tr -d '\r')" \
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
if [ -f "$DROPBEAR_PID_FILE" ]; then
    kill "$(cat "$DROPBEAR_PID_FILE")" 2>/dev/null || true
    rm -f "$DROPBEAR_PID_FILE"
fi

# Verify cmux-tui native remote-ws network bridge (Noise + WebSocket -> mapped local socket).
prepare_state_dirs
mkdir -p -m 0700 "$CSTATE_DIR"
cmux-tui remote connect "ws://127.0.0.1:${WS_PORT}/v1/link" \
    --carrier \
    --headless \
    --local-socket "$CLIENT_SOCK" \
    --state-dir "$CSTATE_DIR" \
    >"$WORK/remote-client.log" 2>&1 &
REMOTE_CLI_PID="$!"

remote_ready=0
ri=0
remote_terms=""
while [ "$ri" -lt 200 ]; do
    if [ -S "$CLIENT_SOCK" ]; then
        if remote_terms="$(cmux-tui --socket "$CLIENT_SOCK" --json terminal list 2>/dev/null)"; then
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
    --socket "$CLIENT_SOCK"
bridge_notifs="$("$QUERY_CMUX" --session "$SESSION" --json notification list)"
printf '%s\n' "$bridge_notifs" | grep -q '"title":"remote-ws-bridge"'
printf '%s\n' "$bridge_notifs" | grep -q 'verified-over-ws'

kill "$REMOTE_CLI_PID" 2>/dev/null || true
wait "$REMOTE_CLI_PID" 2>/dev/null || true
REMOTE_CLI_PID=""
rm -rf "$CSTATE_DIR" "$CLIENT_SOCK"

stop_cmux_server
wait "$SRV_PID" 2>/dev/null || true
SRV_PID=""

if cmux-tui --session "$SESSION" --json server status >/dev/null 2>&1; then
    echo "error: server still running after server stop" >&2
    exit 1
fi
echo "STAGE5_ATTACH_DETACH_AND_STOP_OK"

OK=1
echo "STARRY_CMUX_TUI_PASSED"
