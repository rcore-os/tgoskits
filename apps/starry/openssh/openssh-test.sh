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
PORT=2222
FWD_LOCAL_PORT=12222
FWD_REMOTE_PORT=12223
TEST_USER="$(id -un)"
SSHD_PID=""
BG_PIDS=""
PASS=0
FAIL=0

cleanup() {
    for pid in $BG_PIDS $SSHD_PID; do
        [ -n "$pid" ] && kill "$pid" 2>/dev/null || true
    done
    rm -rf "$WORKDIR"
}
trap cleanup EXIT INT TERM

mkdir -p "$WORKDIR/ssh" "$WORKDIR/data" "$WORKDIR/remote"
chmod 700 "$WORKDIR" "$WORKDIR/ssh"

echo "=== OpenSSH version ==="
ssh -V 2>&1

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

# Wait until sshd accepts connections.
i=0
while [ "$i" -lt 20 ]; do
    if ssh -i "$WORKDIR/ssh/id_ed25519" -p "$PORT" \
        -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null \
        -o IdentitiesOnly=yes -o BatchMode=yes -o ConnectTimeout=2 \
        "${TEST_USER}@127.0.0.1" "true" >/dev/null 2>&1; then
        break
    fi
    sleep 1
    i=$((i + 1))
done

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

# Case 9: long-lived connection with keepalive (ServerAliveInterval)
case_long_connection() {
    out="$(run_ssh -o ServerAliveInterval=1 -o ServerAliveCountMax=3 \
        'for i in 1 2 3 4 5; do echo "TICK_$i"; sleep 1; done')" || return 1
    echo "$out" | grep -q "TICK_1" && echo "$out" | grep -q "TICK_5"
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
run_case "long_connection"      case_long_connection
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