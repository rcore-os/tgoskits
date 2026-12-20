#!/bin/sh
set -u

# Install openssh only inside StarryOS (Alpine) when sshd is absent;
# host Linux runs reuse the system openssh binaries.
if ! command -v sshd >/dev/null 2>&1; then
    if command -v apk >/dev/null 2>&1; then
        apk add --no-cache openssh
    else
        echo "ERROR: sshd not found (on Ubuntu run: sudo apt-get install -y openssh-client openssh-server)"
        echo "OPENSSH_TEST_FAILED"
        exit 1
    fi
fi

WORKDIR="/tmp/openssh-test-$$"
TEST_USER="$(id -un)"
SSHD_PID=""
BG_PIDS=""
PASS=0
FAIL=0

cleanup() {
    for pid in $BG_PIDS $SSHD_PID; do
        [ -n "$pid" ] && kill -CONT "$pid" 2>/dev/null || true
        [ -n "$pid" ] && kill "$pid" 2>/dev/null || true
    done
    rm -rf "$WORKDIR"
}
trap cleanup EXIT INT TERM

mkdir -p "$WORKDIR/ssh" "$WORKDIR/data" "$WORKDIR/remote"
chmod 700 "$WORKDIR" "$WORKDIR/ssh"

# Dynamically allocate 3 distinct free local TCP ports so concurrent host runs
# or pre-existing local listeners do not collide.
is_port_in_use() {
    hex_port="$(printf '%04X' "$1")"
    for tbl in /proc/net/tcp /proc/net/tcp6; do
        [ -r "$tbl" ] || continue
        if awk -v hp=":$hex_port" 'NR > 1 && $2 ~ (hp "$") { found = 1; exit 0 } END { exit !found }' "$tbl"; then
            return 0
        fi
    done
    return 1
}

allocate_ports() {
    if command -v python3 >/dev/null 2>&1; then
        ports="$(python3 -c '
import socket
socks = []
ports = []
for _ in range(3):
    s = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    s.bind(("127.0.0.1", 0))
    ports.append(str(s.getsockname()[1]))
    socks.append(s)
for s in socks:
    s.close()
print(" ".join(ports))
' 2>/dev/null)" || ports=""
        if [ -n "$ports" ]; then
            set -- $ports
            if [ $# -eq 3 ]; then
                PORT="$1"
                FWD_LOCAL_PORT="$2"
                FWD_REMOTE_PORT="$3"
                return 0
            fi
        fi
    fi

    # Fallback without python3 (e.g., StarryOS Alpine guest): probe /proc/net/tcp
    # starting from a PID-derived offset.
    cand=$((20000 + (($$ * 13) % 30000)))
    picked=""
    count=0
    tries=0
    while [ "$count" -lt 3 ] && [ "$tries" -lt 500 ]; do
        if ! is_port_in_use "$cand"; then
            picked="$picked $cand"
            count=$((count + 1))
        fi
        cand=$((cand + 1))
        [ "$cand" -gt 60000 ] && cand=20000
        tries=$((tries + 1))
    done
    [ "$count" -eq 3 ] || return 1
    set -- $picked
    PORT="$1"
    FWD_LOCAL_PORT="$2"
    FWD_REMOTE_PORT="$3"
    return 0
}

if ! allocate_ports; then
    echo "ERROR: failed to allocate free local TCP ports"
    echo "OPENSSH_TEST_FAILED"
    exit 1
fi

echo "=== OpenSSH version ==="
ssh -V 2>&1
echo "=== Allocated ports: sshd=$PORT local_fwd=$FWD_LOCAL_PORT remote_fwd=$FWD_REMOTE_PORT ==="

# Generate isolated host key, client keys, and sshd_config.
ssh-keygen -q -t ed25519 -f "$WORKDIR/ssh_host_ed25519_key" -N ""
ssh-keygen -q -t ed25519 -f "$WORKDIR/ssh/id_ed25519" -N ""
ssh-keygen -q -t rsa -b 2048 -f "$WORKDIR/ssh/id_rsa" -N ""
ssh-keygen -q -t ed25519 -f "$WORKDIR/ssh/id_unauth" -N ""
cat "$WORKDIR/ssh/id_ed25519.pub" "$WORKDIR/ssh/id_rsa.pub" > "$WORKDIR/ssh/authorized_keys"
chmod 600 "$WORKDIR/ssh/id_ed25519" "$WORKDIR/ssh/id_rsa" "$WORKDIR/ssh/id_unauth" "$WORKDIR/ssh/authorized_keys"

cat > "$WORKDIR/sshd_config" <<EOF
Port $PORT
ListenAddress 127.0.0.1
HostKey $WORKDIR/ssh_host_ed25519_key
PidFile $WORKDIR/sshd.pid
AuthorizedKeysFile $WORKDIR/ssh/authorized_keys
PermitRootLogin yes
PubkeyAuthentication yes
PasswordAuthentication no
KbdInteractiveAuthentication no
UsePAM no
StrictModes no
AllowTcpForwarding yes
AllowAgentForwarding yes
Subsystem sftp internal-sftp
EOF

cat > "$WORKDIR/ssh_client_config" <<EOF
Host starry-jump starry-target
    HostName 127.0.0.1
    Port $PORT
    User $TEST_USER
    IdentityFile $WORKDIR/ssh/id_ed25519
    IdentitiesOnly yes
    StrictHostKeyChecking no
    UserKnownHostsFile /dev/null
    BatchMode yes
    LogLevel ERROR
EOF

SSHD_BIN="$(command -v sshd)"
"$SSHD_BIN" -f "$WORKDIR/sshd_config" -D -e >"$WORKDIR/sshd.log" 2>&1 &
SSHD_PID=$!

# Wait until sshd accepts connections (fail fast if sshd exited).
ready=0
i=0
while [ "$i" -lt 20 ]; do
    if ! kill -0 "$SSHD_PID" 2>/dev/null; then
        echo "ERROR: sshd exited prematurely"
        cat "$WORKDIR/sshd.log"
        echo "OPENSSH_TEST_FAILED"
        exit 1
    fi
    if ssh -i "$WORKDIR/ssh/id_ed25519" -p "$PORT" \
        -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null \
        -o IdentitiesOnly=yes -o BatchMode=yes -o ConnectTimeout=2 \
        "${TEST_USER}@127.0.0.1" "true" >/dev/null 2>&1; then
        ready=1
        break
    fi
    sleep 1
    i=$((i + 1))
done
if [ "$ready" -ne 1 ]; then
    echo "ERROR: sshd did not become ready on port $PORT"
    cat "$WORKDIR/sshd.log"
    echo "OPENSSH_TEST_FAILED"
    exit 1
fi

run_ssh() {
    ssh -i "$WORKDIR/ssh/id_ed25519" -p "$PORT" \
        -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null \
        -o IdentitiesOnly=yes -o BatchMode=yes -o LogLevel=ERROR \
        "${TEST_USER}@127.0.0.1" "$@"
}

run_case() {
    name="$1"
    fn="$2"
    echo "--- CASE: $name ---"
    if "$fn"; then
        echo "  PASS: $name"
        PASS=$((PASS + 1))
    else
        echo "  FAIL: $name"
        FAIL=$((FAIL + 1))
    fi
}

# Case 1: basic command execution, exit status propagation, stdin/stdout pipe
case_basic_and_pipes() {
    out="$(run_ssh 'echo SSH_CONNECTED')" || return 1
    [ "$out" = "SSH_CONNECTED" ] || return 1

    run_ssh 'exit 42'
    [ "$?" -eq 42 ] || return 1

    piped="$(printf 'hello-pipe' | run_ssh 'cat')" || return 1
    [ "$piped" = "hello-pipe" ] || return 1
}

# Case 2: 1MB binary stream round-trip sha256 verification
case_large_stream() {
    dd if=/dev/urandom of="$WORKDIR/data/blob.bin" bs=65536 count=16 2>/dev/null || return 1
    src_hash="$(sha256sum "$WORKDIR/data/blob.bin" | awk '{print $1}')"
    run_ssh 'cat' < "$WORKDIR/data/blob.bin" > "$WORKDIR/data/blob_out.bin" || return 1
    dst_hash="$(sha256sum "$WORKDIR/data/blob_out.bin" | awk '{print $1}')"
    [ "$src_hash" = "$dst_hash" ]
}

# Case 3: scp recursive directory upload and download
case_scp() {
    mkdir -p "$WORKDIR/data/dir1/sub"
    echo "scp-content-1" > "$WORKDIR/data/dir1/a.txt"
    echo "scp-content-2" > "$WORKDIR/data/dir1/sub/b.txt"

    scp -i "$WORKDIR/ssh/id_ed25519" -P "$PORT" \
        -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null \
        -o IdentitiesOnly=yes -o BatchMode=yes -o LogLevel=ERROR \
        -r "$WORKDIR/data/dir1" "${TEST_USER}@127.0.0.1:$WORKDIR/remote/" || return 1

    scp -i "$WORKDIR/ssh/id_ed25519" -P "$PORT" \
        -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null \
        -o IdentitiesOnly=yes -o BatchMode=yes -o LogLevel=ERROR \
        -r "${TEST_USER}@127.0.0.1:$WORKDIR/remote/dir1" "$WORKDIR/data/dir1_back" || return 1

    diff -r "$WORKDIR/data/dir1" "$WORKDIR/data/dir1_back"
}

# Case 4: sftp batch operations (mkdir/put/ls/rename/get/rm/rmdir)
case_sftp() {
    echo "sftp-payload" > "$WORKDIR/data/sftp_src.txt"
    cat > "$WORKDIR/sftp.batch" <<EOF
mkdir $WORKDIR/remote/sftp_dir
put $WORKDIR/data/sftp_src.txt $WORKDIR/remote/sftp_dir/f1.txt
ls $WORKDIR/remote/sftp_dir
rename $WORKDIR/remote/sftp_dir/f1.txt $WORKDIR/remote/sftp_dir/f2.txt
get $WORKDIR/remote/sftp_dir/f2.txt $WORKDIR/data/sftp_dst.txt
rm $WORKDIR/remote/sftp_dir/f2.txt
rmdir $WORKDIR/remote/sftp_dir
EOF
    sftp -i "$WORKDIR/ssh/id_ed25519" -P "$PORT" \
        -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null \
        -o IdentitiesOnly=yes -o BatchMode=yes -o LogLevel=ERROR \
        -b "$WORKDIR/sftp.batch" "${TEST_USER}@127.0.0.1" >/dev/null || return 1

    cmp -s "$WORKDIR/data/sftp_src.txt" "$WORKDIR/data/sftp_dst.txt"
}

# Case 5: local TCP port forwarding (-L)
case_local_forward() {
    ssh -i "$WORKDIR/ssh/id_ed25519" -p "$PORT" \
        -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null \
        -o IdentitiesOnly=yes -o BatchMode=yes -o ExitOnForwardFailure=yes -o LogLevel=ERROR \
        -N -L "127.0.0.1:${FWD_LOCAL_PORT}:127.0.0.1:${PORT}" \
        "${TEST_USER}@127.0.0.1" &
    fwd_pid=$!
    BG_PIDS="$BG_PIDS $fwd_pid"
    sleep 1

    out="$(ssh -i "$WORKDIR/ssh/id_ed25519" -p "$FWD_LOCAL_PORT" \
        -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null \
        -o IdentitiesOnly=yes -o BatchMode=yes -o ConnectTimeout=5 -o LogLevel=ERROR \
        "${TEST_USER}@127.0.0.1" 'echo LOCAL_FWD_OK')"
    rc=$?
    kill "$fwd_pid" 2>/dev/null || true
    wait "$fwd_pid" 2>/dev/null || true
    [ "$rc" -eq 0 ] && [ "$out" = "LOCAL_FWD_OK" ]
}

# Case 6: remote TCP port forwarding (-R)
case_remote_forward() {
    ssh -i "$WORKDIR/ssh/id_ed25519" -p "$PORT" \
        -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null \
        -o IdentitiesOnly=yes -o BatchMode=yes -o ExitOnForwardFailure=yes -o LogLevel=ERROR \
        -N -R "127.0.0.1:${FWD_REMOTE_PORT}:127.0.0.1:${PORT}" \
        "${TEST_USER}@127.0.0.1" &
    fwd_pid=$!
    BG_PIDS="$BG_PIDS $fwd_pid"
    sleep 1

    out="$(ssh -i "$WORKDIR/ssh/id_ed25519" -p "$FWD_REMOTE_PORT" \
        -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null \
        -o IdentitiesOnly=yes -o BatchMode=yes -o ConnectTimeout=5 -o LogLevel=ERROR \
        "${TEST_USER}@127.0.0.1" 'echo REMOTE_FWD_OK')"
    rc=$?
    kill "$fwd_pid" 2>/dev/null || true
    wait "$fwd_pid" 2>/dev/null || true
    [ "$rc" -eq 0 ] && [ "$out" = "REMOTE_FWD_OK" ]
}

# Case 7: concurrent multi-session execution (8 parallel ssh clients)
case_concurrent_sessions() {
    pids=""
    for n in 1 2 3 4 5 6 7 8; do
        (
            res="$(run_ssh "echo SESSION_$n")" || exit 1
            [ "$res" = "SESSION_$n" ] || exit 1
        ) &
        pids="$pids $!"
    done
    ok=0
    for p in $pids; do
        wait "$p" || ok=1
    done
    [ "$ok" -eq 0 ]
}

# Case 8: ControlMaster multiplexing (Unix domain socket + SCM_RIGHTS)
case_control_master() {
    ctl="$WORKDIR/ctl.sock"
    ssh -i "$WORKDIR/ssh/id_ed25519" -p "$PORT" \
        -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null \
        -o IdentitiesOnly=yes -o BatchMode=yes -o LogLevel=ERROR \
        -M -S "$ctl" -f -N "${TEST_USER}@127.0.0.1" || return 1

    ssh -S "$ctl" -O check "${TEST_USER}@127.0.0.1" >/dev/null 2>&1 || {
        ssh -S "$ctl" -O exit "${TEST_USER}@127.0.0.1" >/dev/null 2>&1 || true
        return 1
    }
    out2="$(ssh -S "$ctl" -o BatchMode=yes "${TEST_USER}@127.0.0.1" 'echo MUX_OK')" || {
        ssh -S "$ctl" -O exit "${TEST_USER}@127.0.0.1" >/dev/null 2>&1 || true
        return 1
    }
    ssh -S "$ctl" -O exit "${TEST_USER}@127.0.0.1" >/dev/null 2>&1 || true
    [ "$out2" = "MUX_OK" ]
}

# Case 9: true keepalive verification:
#   (a) idle session actively exchanges keepalive@openssh.com probes and completes;
#   (b) freezing the server session handler with SIGSTOP makes the client exhaust
#       ServerAliveCountMax and disconnect with exit code 255 ("not responding").
case_keepalive() {
    # (a) Positive: silent idle period must actually trigger keepalive probes.
    idle_log="$WORKDIR/keepalive_idle.log"
    out="$(ssh -i "$WORKDIR/ssh/id_ed25519" -p "$PORT" \
        -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null \
        -o IdentitiesOnly=yes -o BatchMode=yes -o LogLevel=DEBUG3 \
        -o ServerAliveInterval=1 -o ServerAliveCountMax=3 \
        "${TEST_USER}@127.0.0.1" 'sleep 3 && echo KEEPALIVE_IDLE_OK' 2>"$idle_log")" || return 1
    [ "$out" = "KEEPALIVE_IDLE_OK" ] || return 1
    if ! grep -q 'send packet: type 80' "$idle_log" || ! grep -q 'receive packet: type 82' "$idle_log"; then
        echo "  detail: expected SSH2_MSG_GLOBAL_REQUEST (type 80) + reply (type 82) in client debug log"
        return 1
    fi

    # (b) Negative: freeze the per-connection sshd session process so probes time out.
    pidfile="$WORKDIR/ka_remote.pid"
    fail_log="$WORKDIR/keepalive_timeout.log"
    rm -f "$pidfile" "$fail_log"
    ssh -i "$WORKDIR/ssh/id_ed25519" -p "$PORT" \
        -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null \
        -o IdentitiesOnly=yes -o BatchMode=yes -o LogLevel=INFO \
        -o ServerAliveInterval=1 -o ServerAliveCountMax=2 \
        "${TEST_USER}@127.0.0.1" \
        "printf '%s %s\n' \"\$PPID\" \"\$\$\" > '$pidfile'; sleep 30" \
        >/dev/null 2>"$fail_log" &
    ka_client=$!
    BG_PIDS="$BG_PIDS $ka_client"

    # Wait for remote session to publish its sshd handler PID.
    w=0
    while [ "$w" -lt 10 ] && [ ! -s "$pidfile" ]; do
        sleep 1
        w=$((w + 1))
    done
    if [ ! -s "$pidfile" ]; then
        kill "$ka_client" 2>/dev/null || true
        wait "$ka_client" 2>/dev/null || true
        return 1
    fi

    read -r srv_session_pid remote_sh_pid < "$pidfile"
    # Freeze the per-session sshd process (never the master listener SSHD_PID).
    if [ -z "$srv_session_pid" ] || [ "$srv_session_pid" = "$SSHD_PID" ]; then
        kill "$ka_client" 2>/dev/null || true
        wait "$ka_client" 2>/dev/null || true
        return 1
    fi
    BG_PIDS="$BG_PIDS $srv_session_pid $remote_sh_pid"
    kill -STOP "$srv_session_pid" 2>/dev/null || {
        kill "$ka_client" 2>/dev/null || true
        wait "$ka_client" 2>/dev/null || true
        return 1
    }

    # Wait up to 12 seconds for the client to time out via ServerAlive.
    waited=0
    while kill -0 "$ka_client" 2>/dev/null && [ "$waited" -lt 12 ]; do
        sleep 1
        waited=$((waited + 1))
    done

    timed_out_by_watchdog=0
    if kill -0 "$ka_client" 2>/dev/null; then
        timed_out_by_watchdog=1
        kill "$ka_client" 2>/dev/null || true
    fi
    wait "$ka_client"
    ka_rc=$?

    # Resume and clean up the frozen remote session processes.
    kill -CONT "$srv_session_pid" 2>/dev/null || true
    kill "$remote_sh_pid" "$srv_session_pid" 2>/dev/null || true

    if [ "$timed_out_by_watchdog" -ne 0 ]; then
        echo "  detail: client did not disconnect after freezing sshd session ($srv_session_pid)"
        return 1
    fi
    if [ "$ka_rc" -ne 255 ] || ! grep -qi 'not responding' "$fail_log"; then
        echo "  detail: expected exit 255 + 'not responding', got rc=$ka_rc log=$(cat "$fail_log")"
        return 1
    fi
    return 0
}

# Case 10: multiple key algorithms (RSA) and unauthorized key rejection
case_auth_and_keytypes() {
    out="$(ssh -i "$WORKDIR/ssh/id_rsa" -p "$PORT" \
        -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null \
        -o IdentitiesOnly=yes -o BatchMode=yes -o LogLevel=ERROR \
        "${TEST_USER}@127.0.0.1" 'echo RSA_AUTH_OK')" || return 1
    [ "$out" = "RSA_AUTH_OK" ] || return 1

    if ssh -i "$WORKDIR/ssh/id_unauth" -p "$PORT" \
        -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null \
        -o IdentitiesOnly=yes -o BatchMode=yes -o LogLevel=ERROR \
        "${TEST_USER}@127.0.0.1" 'echo SHOULD_NOT_PASS' >/dev/null 2>&1; then
        return 1
    fi
    return 0
}

# Case 11: PTY allocation (-tt), /dev/pts/* verification, and termios query
case_pty_session() {
    out="$(run_ssh -tt 'tty && stty -a >/dev/null && echo PTY_OK' </dev/null 2>/dev/null | tr -d '\r')" || return 1
    echo "$out" | grep -q '/dev/pts/' && echo "$out" | grep -q 'PTY_OK'
}

# Case 12: ProxyJump (-J) nested stdio forwarding
case_proxy_jump() {
    out="$(ssh -F "$WORKDIR/ssh_client_config" -J starry-jump starry-target 'echo PROXY_JUMP_OK')" || return 1
    [ "$out" = "PROXY_JUMP_OK" ]
}

# Case 13: ssh-agent + agent forwarding (-A) + second hop using forwarded agent
case_ssh_agent_forward() {
    agent_sock="$WORKDIR/agent.sock"
    agent_pid="$(ssh-agent -a "$agent_sock" -s | sed -n 's/^SSH_AGENT_PID=\([0-9]*\);.*/\1/p')"
    [ -n "$agent_pid" ] || return 1
    BG_PIDS="$BG_PIDS $agent_pid"

    SSH_AUTH_SOCK="$agent_sock" ssh-add "$WORKDIR/ssh/id_ed25519" >/dev/null 2>&1 || {
        kill "$agent_pid" 2>/dev/null || true
        return 1
    }

    # Connect using only the agent (no -i), forward agent (-A), verify ssh-add -l and second hop.
    out="$(SSH_AUTH_SOCK="$agent_sock" ssh -p "$PORT" -A \
        -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null \
        -o BatchMode=yes -o LogLevel=ERROR \
        "${TEST_USER}@127.0.0.1" \
        "ssh-add -l >/dev/null && ssh -p $PORT -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o BatchMode=yes -o LogLevel=ERROR ${TEST_USER}@127.0.0.1 'echo AGENT_FWD_HOP_OK'")"
    rc=$?
    kill "$agent_pid" 2>/dev/null || true
    wait "$agent_pid" 2>/dev/null || true
    [ "$rc" -eq 0 ] && [ "$out" = "AGENT_FWD_HOP_OK" ]
}

# Case 14: large file (4MB) scp integrity + legacy scp (-O) when supported
case_scp_large_and_legacy() {
    dd if=/dev/urandom of="$WORKDIR/data/large4m.bin" bs=65536 count=64 2>/dev/null || return 1
    src_hash="$(sha256sum "$WORKDIR/data/large4m.bin" | awk '{print $1}')"

    scp -i "$WORKDIR/ssh/id_ed25519" -P "$PORT" \
        -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null \
        -o IdentitiesOnly=yes -o BatchMode=yes -o LogLevel=ERROR \
        "$WORKDIR/data/large4m.bin" "${TEST_USER}@127.0.0.1:$WORKDIR/remote/large4m.bin" || return 1

    scp -i "$WORKDIR/ssh/id_ed25519" -P "$PORT" \
        -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null \
        -o IdentitiesOnly=yes -o BatchMode=yes -o LogLevel=ERROR \
        "${TEST_USER}@127.0.0.1:$WORKDIR/remote/large4m.bin" "$WORKDIR/data/large4m_back.bin" || return 1

    dst_hash="$(sha256sum "$WORKDIR/data/large4m_back.bin" | awk '{print $1}')"
    [ "$src_hash" = "$dst_hash" ] || return 1

    # OpenSSH >= 9.0 supports -O (legacy RCP protocol); test it when available.
    if ! scp -O 2>&1 | grep -qE 'unknown option|illegal option|invalid option'; then
        echo "legacy-scp-payload" > "$WORKDIR/data/legacy.txt"
        scp -O -i "$WORKDIR/ssh/id_ed25519" -P "$PORT" \
            -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null \
            -o IdentitiesOnly=yes -o BatchMode=yes -o LogLevel=ERROR \
            "$WORKDIR/data/legacy.txt" "${TEST_USER}@127.0.0.1:$WORKDIR/remote/legacy.txt" || return 1
        scp -O -i "$WORKDIR/ssh/id_ed25519" -P "$PORT" \
            -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null \
            -o IdentitiesOnly=yes -o BatchMode=yes -o LogLevel=ERROR \
            "${TEST_USER}@127.0.0.1:$WORKDIR/remote/legacy.txt" "$WORKDIR/data/legacy_back.txt" || return 1
        cmp -s "$WORKDIR/data/legacy.txt" "$WORKDIR/data/legacy_back.txt" || return 1
    fi
    return 0
}

# ================= Run all scenarios =================
run_case "basic_and_pipes"      case_basic_and_pipes
run_case "large_stream"         case_large_stream
run_case "scp"                  case_scp
run_case "sftp"                 case_sftp
run_case "local_forward"        case_local_forward
run_case "remote_forward"       case_remote_forward
run_case "concurrent_sessions"  case_concurrent_sessions
run_case "control_master"       case_control_master
run_case "keepalive"            case_keepalive
run_case "auth_and_keytypes"    case_auth_and_keytypes
run_case "pty_session"          case_pty_session
run_case "proxy_jump"           case_proxy_jump
run_case "ssh_agent_forward"    case_ssh_agent_forward
run_case "scp_large_and_legacy" case_scp_large_and_legacy

echo "=== SUMMARY: PASS=$PASS FAIL=$FAIL ==="
if [ "$FAIL" -ne 0 ]; then
    echo "=== sshd.log ==="
    cat "$WORKDIR/sshd.log"
    echo "OPENSSH_TEST_FAILED"
    exit 1
fi
echo "OPENSSH_TEST_PASSED"