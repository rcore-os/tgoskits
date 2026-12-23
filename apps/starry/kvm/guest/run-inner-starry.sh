#!/bin/sh
set -eu

export PATH="/usr/local/bin:/opt/rust-toolchain/bin:/usr/sbin:/usr/bin:/bin:/sbin"
if [ -f /etc/profile.d/starry-kvm-sdk.sh ]; then
    . /etc/profile.d/starry-kvm-sdk.sh
fi

ACCEL_MODE="auto"
INNER_SMP=1
INNER_MEM="512M"
TIMEOUT_SEC=240
SMP_SET=0
MEM_SET=0
TIMEOUT_SET=0
CUSTOM_INIT_C=""
CUSTOM_INITRD=""
WITH_AGENTS=0
SMOKE_AGENTS=0
AGENT_CMD=""
PERSIST_INNER=0
INNER_SSH_PORT=2223
KERNEL_INPUT=""

while [ $# -gt 0 ]; do
    case "$1" in
        --accel)
            ACCEL_MODE="$2"
            shift 2
            ;;
        --tcg)
            ACCEL_MODE="tcg"
            shift
            ;;
        --kvm)
            ACCEL_MODE="kvm"
            shift
            ;;
        --smp)
            INNER_SMP="$2"
            SMP_SET=1
            shift 2
            ;;
        --mem)
            INNER_MEM="$2"
            MEM_SET=1
            shift 2
            ;;
        --timeout)
            TIMEOUT_SEC="$2"
            TIMEOUT_SET=1
            shift 2
            ;;
        --init-c)
            CUSTOM_INIT_C="$2"
            shift 2
            ;;
        --initrd)
            CUSTOM_INITRD="$2"
            shift 2
            ;;
        --with-agents|--full-rootfs)
            WITH_AGENTS=1
            shift
            ;;
        --smoke-agents)
            WITH_AGENTS=1
            SMOKE_AGENTS=1
            shift
            ;;
        --agent-cmd)
            WITH_AGENTS=1
            AGENT_CMD="$2"
            shift 2
            ;;
        --persist-inner)
            WITH_AGENTS=1
            PERSIST_INNER=1
            shift
            ;;
        --inner-ssh-port)
            INNER_SSH_PORT="$2"
            shift 2
            ;;
        -h|--help)
            cat <<EOF
Usage: run-inner-starry [OPTIONS] [KERNEL_ELF_OR_BIN]

Boots a compiled x86_64 StarryOS kernel inside nested qemu-system-x86_64 via OVMF UEFI.
Defaults to /opt/starry-selfbuilt/starryos.bin.

Modes:
  (default)             Fast ~4.5s PID 1 initramfs boot verification (-smp 1 -m 512M -nic none).
  --with-agents         Boot full L2 StarryOS rootfs with OpenRC, Node.js v24, Claude Code,
                        Codex CLI, cmux-tui, VirtIO networking, and L1->L2 credential sync
                        (defaults to -smp 2 -m 4G, snapshot=on).
  --smoke-agents        Non-interactively verify node, claude, codex, git, and 5-stage
                        cmux-tui dual-agent orchestration inside L2 StarryOS, then power off.
  --agent-cmd <CMD>     Boot full L2 StarryOS, run <CMD> inside L2 shell, and power off.

Options:
  --accel auto|tcg|kvm  Select /dev/kvm when available or force TCG/KVM (default: auto).
  --tcg                 Shortcut for --accel tcg.
  --kvm                 Shortcut for --accel kvm (requires guest /dev/kvm).
  --persist-inner       Persist L2 disk writes into /opt/nested-kvm/inner-agents-rootfs.img.
  --inner-ssh-port <P>  Forward L1 127.0.0.1:<P> to L2 SSH port 22 (default: 2223).
  --init-c <file.c>     Compile a custom C test as PID 1 /init (fast initramfs mode).
  --initrd <file.cpio>  Use a custom uncompressed newc initramfs.cpio (fast initramfs mode).
  --smp <N>             Inner VM vCPU count (default: 1 fast, 2 --with-agents).
  --mem <SIZE>          Inner VM memory (default: 512M fast, 4G --with-agents).
  --timeout <SEC>       Inner VM timeout in seconds (default: 240 fast, 600 --smoke-agents/--agent-cmd).
EOF
            exit 0
            ;;
        *)
            if [ -z "$KERNEL_INPUT" ]; then
                KERNEL_INPUT="$1"
                shift
            else
                echo "error: unexpected argument: $1" >&2
                exit 1
            fi
            ;;
    esac
done

if [ "$WITH_AGENTS" -eq 1 ]; then
    if [ -n "$CUSTOM_INIT_C" ] || [ -n "$CUSTOM_INITRD" ]; then
        echo "error: --with-agents cannot be combined with --init-c or --initrd" >&2
        exit 1
    fi
    if [ "$SMP_SET" -eq 0 ]; then
        INNER_SMP=2
    fi
    if [ "$MEM_SET" -eq 0 ]; then
        INNER_MEM="4G"
    fi
    if [ "$TIMEOUT_SET" -eq 0 ]; then
        if [ "$SMOKE_AGENTS" -eq 1 ] || [ -n "$AGENT_CMD" ]; then
            TIMEOUT_SEC=600
        else
            TIMEOUT_SEC=0
        fi
    fi
fi

if [ -z "$KERNEL_INPUT" ]; then
    for cand in \
        /opt/starry-selfbuilt/starryos.bin \
        /opt/starry-selfbuilt/starryos \
        /opt/starry-target/x86_64-unknown-none/release/starryos.bin \
        /opt/starry-target/x86_64-unknown-none/release/starryos \
        /tmp/starry-target/x86_64-unknown-none/release/starryos.bin \
        /tmp/starry-target/x86_64-unknown-none/release/starryos \
        /root/workspace/target/x86_64-unknown-none/release/starryos.bin \
        /root/workspace/target/x86_64-unknown-none/release/starryos; do
        if [ -s "$cand" ]; then
            KERNEL_INPUT="$cand"
            break
        fi
    done
fi

[ -n "$KERNEL_INPUT" ] && [ -s "$KERNEL_INPUT" ] || {
    echo "error: kernel image not found; run 'build-inner-starry' first or pass path explicitly" >&2
    exit 1
}

OVMF_CODE="/opt/nested-kvm/ovmf/code.fd"
OVMF_VARS_TPL="/opt/nested-kvm/ovmf/vars.fd"
DEFAULT_INITRD="/opt/nested-kvm/init.cpio"
INNER_AGENTS_ROOTFS="/opt/nested-kvm/inner-agents-rootfs.img"
[ -f "$OVMF_CODE" ] && [ -f "$OVMF_VARS_TPL" ] || {
    echo "error: missing OVMF firmware under /opt/nested-kvm/ovmf/" >&2
    exit 1
}

SELECTED_ACCEL=""
if [ "$ACCEL_MODE" = "auto" ]; then
    if [ -e /dev/kvm ] && [ -r /dev/kvm ] && [ -w /dev/kvm ]; then
        SELECTED_ACCEL="kvm"
    else
        SELECTED_ACCEL="tcg"
    fi
elif [ "$ACCEL_MODE" = "kvm" ]; then
    if [ ! -e /dev/kvm ]; then
        echo "error: --kvm requested, but /dev/kvm does not exist inside this StarryOS kernel yet" >&2
        exit 1
    fi
    SELECTED_ACCEL="kvm"
elif [ "$ACCEL_MODE" = "tcg" ]; then
    SELECTED_ACCEL="tcg"
else
    echo "error: invalid --accel '$ACCEL_MODE' (expected auto, tcg, or kvm)" >&2
    exit 1
fi

WORK="$(mktemp -d /tmp/inner-starry.XXXXXX)"
cleanup() {
    rm -rf "$WORK"
}
trap cleanup EXIT INT TERM

mkdir -p "$WORK/esp/EFI/BOOT"
magic="$(dd if="$KERNEL_INPUT" bs=1 count=4 2>/dev/null | od -An -tx1 | tr -d ' \n')"
if [ "$magic" = "7f454c46" ]; then
    llvm-objcopy --strip-all -O binary "$KERNEL_INPUT" "$WORK/esp/EFI/BOOT/BOOTX64.EFI"
else
    cp "$KERNEL_INPUT" "$WORK/esp/EFI/BOOT/BOOTX64.EFI"
fi
cp "$OVMF_VARS_TPL" "$WORK/vars.fd"
TOKEN="starry-$(date +%s)-$$"

if [ "$WITH_AGENTS" -eq 1 ]; then
    [ -s "$INNER_AGENTS_ROOTFS" ] || {
        echo "error: missing inner L2 agent rootfs at $INNER_AGENTS_ROOTFS" >&2
        exit 1
    }

    # Package L1 agent credentials/settings (excluding bulky session caches) if present.
    HAS_CREDS=0
    set --
    for item in \
        .claude.json \
        .claude/.credentials.json \
        .claude/settings.json \
        .claude/settings.local.json \
        .codex/auth.json \
        .codex/config.toml; do
        if [ -e "/root/$item" ]; then
            set -- "$@" "$item"
        fi
    done
    if [ $# -gt 0 ]; then
        tar -C /root -cf "$WORK/creds.tar" "$@"
        HAS_CREDS=1
    fi

    if [ "$SMOKE_AGENTS" -eq 1 ]; then
        cat > "$WORK/job.sh" <<'EOF'
set -eu
export PATH="/usr/local/bin:/usr/sbin:/usr/bin:/bin:/sbin"
if [ -f /etc/profile.d/cmux-node.sh ]; then
    . /etc/profile.d/cmux-node.sh
fi
echo "=== [L2 1/4] Nested StarryOS kernel & rootfs ==="
uname -a
df -m /
if [ -f /root/.claude/settings.local.json ] || [ -f /root/.claude.json ] || [ -f /root/.codex/config.toml ] || [ -f /root/.codex/auth.json ]; then
    echo "L2_CRED_SYNC_OK"
fi
echo "=== [L2 2/4] Node.js v24 execution inside nested StarryOS ==="
node -v
node --jitless --single-threaded -e '
  const crypto = require("crypto");
  const digest = crypto.createHash("sha256").update("starry-l2-nested").digest("hex");
  if (!digest || digest.length !== 64) process.exit(1);
  console.log("L2_NODE_SHA256=" + digest.slice(0, 16));
  console.log("L2_NODE_JS_OK");
'
echo "=== [L2 3/4] Claude Code, Codex CLI, cmux-tui & Git inside nested StarryOS ==="
claude --version
codex --version
cmux --version
rm -rf /tmp/l2-git-probe
mkdir -p /tmp/l2-git-probe
cd /tmp/l2-git-probe
git config --global core.fsync none
git config --global user.name NestedStarryAgent
git config --global user.email l2-agent@starry.local
git init -q
printf 'nested-l2-ok\n' > README.md
git add README.md
git commit -q -m "verify git inside L2 nested StarryOS"
git log -n 1 --oneline
cd /root
rm -rf /tmp/l2-git-probe
echo "L2_AGENTS_CLI_OK"
echo "=== [L2 4/4] cmux-tui 5-stage dual-agent orchestration smoke ==="
/usr/bin/cmux-tui-smoke.sh
echo "L2_ALL_CHECKS_OK"
EOF
    elif [ -n "$AGENT_CMD" ]; then
        cat > "$WORK/job.sh" <<EOF
set -eu
export PATH="/usr/local/bin:/usr/sbin:/usr/bin:/bin:/sbin"
if [ -f /etc/profile.d/cmux-node.sh ]; then
    . /etc/profile.d/cmux-node.sh
fi
$AGENT_CMD
EOF
    fi

    echo "[run-inner-starry] Launching L2 StarryOS with Node.js + Claude + Codex + cmux-tui (accel=$SELECTED_ACCEL, smp=$INNER_SMP, mem=$INNER_MEM, persist=$PERSIST_INNER, ssh=127.0.0.1:$INNER_SSH_PORT)..."

    python3 - \
        "$WORK" \
        "$SELECTED_ACCEL" \
        "$INNER_SMP" \
        "$INNER_MEM" \
        "$TIMEOUT_SEC" \
        "$PERSIST_INNER" \
        "$INNER_SSH_PORT" \
        "$OVMF_CODE" \
        "$INNER_AGENTS_ROOTFS" \
        "$TOKEN" \
        "$HAS_CREDS" \
        "$SMOKE_AGENTS" \
        "$AGENT_CMD" <<'PYEOF'
import errno
import fcntl
import http.server
import os
import pty
import select
import signal
import subprocess
import sys
import termios
import threading
import time
import tty
from pathlib import Path

(
    work_str,
    accel,
    smp,
    mem,
    timeout_str,
    persist_str,
    ssh_port,
    ovmf_code,
    rootfs_img,
    token,
    has_creds_str,
    smoke_str,
    agent_cmd,
) = sys.argv[1:14]

work = Path(work_str)
timeout_sec = int(timeout_str)
persist_inner = persist_str == "1"
has_creds = has_creds_str == "1"
smoke_agents = smoke_str == "1"
automated = smoke_agents or bool(agent_cmd)
log_path = work / "serial.log"

# Ephemeral HTTP server on L1 (reachable from L2 via http://10.0.2.2:<port>/<token>/...)
class L1AssetHandler(http.server.BaseHTTPRequestHandler):
    def log_message(self, fmt, *args):
        pass

    def do_GET(self):
        prefix = f"/{token}/"
        if not self.path.startswith(prefix):
            self.send_error(404)
            return
        name = self.path[len(prefix):]
        target = work / name
        if name not in ("creds.tar", "job.sh") or not target.is_file():
            self.send_error(404)
            return
        data = target.read_bytes()
        self.send_response(200)
        self.send_header("Content-Type", "application/octet-stream")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

httpd = http.server.ThreadingHTTPServer(("0.0.0.0", 0), L1AssetHandler)
http_port = httpd.server_address[1]
threading.Thread(target=httpd.serve_forever, daemon=True).start()

drive_opts = f"id=disk0,if=none,format=raw,file={rootfs_img},file.locking=off"
if not persist_inner:
    drive_opts += ",snapshot=on"

cmd = ["qemu-system-x86_64", "-machine", "q35"]
if accel == "kvm":
    cmd += ["-enable-kvm", "-cpu", "host"]
else:
    cmd += ["-accel", "tcg,thread=single,tb-size=128", "-cpu", "Haswell"]

cmd += [
    "-smp",
    smp,
    "-m",
    mem,
    "-nographic",
    "-no-reboot",
    "-device",
    "nvme,drive=disk0,serial=innerstarry,max_ioqpairs=16,msix_qsize=17",
    "-drive",
    drive_opts,
    "-device",
    "virtio-net-pci,netdev=net0",
    "-netdev",
    f"user,id=net0,hostfwd=tcp:127.0.0.1:{ssh_port}-:22",
    "-drive",
    f"if=pflash,format=raw,unit=0,readonly=on,file={ovmf_code}",
    "-drive",
    f"if=pflash,format=raw,unit=1,file={work / 'vars.fd'}",
    "-drive",
    f"format=raw,file=fat:rw:{work / 'esp'}",
]

master_fd, slave_fd = pty.openpty()
stdin_fd = sys.stdin.fileno()
stdout_fd = sys.stdout.fileno()
is_tty = (not automated) and os.isatty(stdin_fd)

def copy_winsize(src, dst):
    try:
        packed = fcntl.ioctl(src, termios.TIOCGWINSZ, b"\x00" * 8)
        fcntl.ioctl(dst, termios.TIOCSWINSZ, packed)
    except OSError:
        pass

if is_tty:
    copy_winsize(stdin_fd, master_fd)
    signal.signal(signal.SIGWINCH, lambda *_: copy_winsize(stdin_fd, master_fd))

t0 = time.monotonic()
proc = subprocess.Popen(cmd, stdin=slave_fd, stdout=slave_fd, stderr=slave_fd, close_fds=True)
os.close(slave_fd)

old_tcattr = None
if is_tty:
    old_tcattr = termios.tcgetattr(stdin_fd)
    tty.setraw(stdin_fd)

boot_buf = b""
dispatched = False
timed_out = False

try:
    with log_path.open("wb") as logf:
        while True:
            if timeout_sec > 0 and (time.monotonic() - t0) > timeout_sec:
                timed_out = True
                proc.kill()
                break
            if proc.poll() is not None:
                while True:
                    r_rem, _, _ = select.select([master_fd], [], [], 0.05)
                    if not r_rem:
                        break
                    try:
                        rem = os.read(master_fd, 16384)
                    except OSError:
                        break
                    if not rem:
                        break
                    os.write(stdout_fd, rem)
                    logf.write(rem)
                    logf.flush()
                break
            watch = [master_fd]
            if is_tty and dispatched:
                watch.append(stdin_fd)
            try:
                rlist, _, _ = select.select(watch, [], [], 0.2)
            except InterruptedError:
                continue

            if master_fd in rlist:
                try:
                    chunk = os.read(master_fd, 16384)
                except OSError as exc:
                    if exc.errno == errno.EIO:
                        break
                    raise
                if not chunk:
                    break
                os.write(stdout_fd, chunk)
                logf.write(chunk)
                logf.flush()

                if not dispatched:
                    boot_buf = (boot_buf + chunk)[-8192:]
                    if b"root@starry:" in boot_buf:
                        dispatched = True
                        cred_snippet = ""
                        if has_creds:
                            cred_snippet = (
                                f"curl -fsSL --retry 5 --retry-delay 1 --retry-connrefused "
                                f"http://10.0.2.2:{http_port}/{token}/creds.tar | tar -C /root -oxf - && "
                            )
                        if automated:
                            cmdline = (
                                f"{cred_snippet}"
                                f"curl -fsSL --retry 5 --retry-delay 1 --retry-connrefused "
                                f"http://10.0.2.2:{http_port}/{token}/job.sh -o /tmp/l2-job.sh && "
                                f"(sh /tmp/l2-job.sh; rc=$?; printf '\\n__L2_JOB_RC__=%s\\n' \"$rc\"; sync; sleep 0.2; poweroff)\r"
                            )
                            os.write(master_fd, cmdline.encode("utf-8"))
                        else:
                            init_line = (
                                f"export PATH=/usr/local/bin:$PATH; "
                                f"[ -f /etc/profile.d/cmux-node.sh ] && . /etc/profile.d/cmux-node.sh; "
                                f"{cred_snippet}"
                                f"mkdir -p /etc/dropbear && (pkill dropbear 2>/dev/null || true) && "
                                f"passwd -d root >/dev/null 2>&1 && dropbear -R -B -p 22 && "
                                f"echo '[L2 StarryOS] node / claude / codex / cmux-tui ready (poweroff to return to L1)'\r"
                            )
                            os.write(master_fd, init_line.encode("utf-8"))

            if is_tty and dispatched and stdin_fd in rlist:
                user_bytes = os.read(stdin_fd, 4096)
                if not user_bytes:
                    break
                os.write(master_fd, user_bytes)
finally:
    if old_tcattr is not None:
        termios.tcsetattr(stdin_fd, termios.TCSADRAIN, old_tcattr)
    os.close(master_fd)
    httpd.shutdown()
    if proc.poll() is None:
        proc.terminate()
        try:
            proc.wait(timeout=5)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait()

elapsed_ms = int((time.monotonic() - t0) * 1000)
log_text = log_path.read_text(encoding="utf-8", errors="replace").replace("\r", "")

if timed_out:
    print(f"\nerror: inner L2 StarryOS timed out after {timeout_sec}s", file=sys.stderr)
    sys.exit(124)

if proc.returncode not in (0, None):
    print(f"\nerror: inner qemu-system-x86_64 exited with status {proc.returncode}", file=sys.stderr)
    sys.exit(proc.returncode or 1)

if "panicked at" in log_text.lower():
    print("\nerror: inner L2 kernel panicked", file=sys.stderr)
    sys.exit(1)

if automated:
    if "__L2_JOB_RC__=0" not in log_text:
        print("\nerror: L2 command did not complete with __L2_JOB_RC__=0", file=sys.stderr)
        sys.exit(1)
    if smoke_agents and ("STARRY_CMUX_TUI_PASSED" not in log_text or "L2_ALL_CHECKS_OK" not in log_text):
        print("\nerror: L2 agent smoke checks missing expected pass markers", file=sys.stderr)
        sys.exit(1)
    print(f"\nINNER_STARRY_AGENTS_PASSED accel={accel} elapsed_ms={elapsed_ms} token={token}")
PYEOF
    exit 0
fi

USE_DEFAULT_CHECK=1
if [ -n "$CUSTOM_INIT_C" ]; then
    USE_DEFAULT_CHECK=0
    mkdir -p "$WORK/initrd/tmp"
    x86_64-linux-musl-gcc -static -O2 "$CUSTOM_INIT_C" -o "$WORK/initrd/init"
    chmod 0755 "$WORK/initrd/init"
    (cd "$WORK/initrd" && find . | cpio -o -H newc --quiet > "$WORK/esp/EFI/BOOT/initramfs.cpio")
elif [ -n "$CUSTOM_INITRD" ]; then
    USE_DEFAULT_CHECK=0
    cp "$CUSTOM_INITRD" "$WORK/esp/EFI/BOOT/initramfs.cpio"
else
    cp "$DEFAULT_INITRD" "$WORK/esp/EFI/BOOT/initramfs.cpio"
fi

# Do not pass console=ttyS0 on QEMU q35 without an ACPI SPCR table: somehal
# treats an unmatched console=ttyS0 as DeviceNotFound, whereas omitting
# console= falls back cleanly to runtime console ttyS0 (COM1 0x3f8).
printf 'rdinit=/init -- %s\n' "$TOKEN" > "$WORK/esp/EFI/BOOT/cmdline.txt"

echo "[run-inner-starry] Launching inner x86_64 StarryOS (accel=$SELECTED_ACCEL, smp=$INNER_SMP, mem=$INNER_MEM, token=$TOKEN)..."
t0_ms="$(node --jitless --single-threaded -e 'process.stdout.write(String(Date.now()))' 2>/dev/null || echo 0)"

LOG_FILE="$WORK/serial.log"
QEMU_RC=0
if [ "$SELECTED_ACCEL" = "kvm" ]; then
    timeout "$TIMEOUT_SEC" qemu-system-x86_64 \
        -machine q35 \
        -enable-kvm \
        -cpu host \
        -smp "$INNER_SMP" \
        -m "$INNER_MEM" \
        -nographic \
        -no-reboot \
        -nic none \
        -drive "if=pflash,format=raw,unit=0,readonly=on,file=$OVMF_CODE" \
        -drive "if=pflash,format=raw,unit=1,file=$WORK/vars.fd" \
        -drive "format=raw,file=fat:rw:$WORK/esp" \
        2>&1 | tee "$LOG_FILE" || QEMU_RC=$?
else
    timeout "$TIMEOUT_SEC" qemu-system-x86_64 \
        -machine q35 \
        -accel tcg,thread=single,tb-size=64 \
        -cpu Haswell \
        -smp "$INNER_SMP" \
        -m "$INNER_MEM" \
        -nographic \
        -no-reboot \
        -nic none \
        -drive "if=pflash,format=raw,unit=0,readonly=on,file=$OVMF_CODE" \
        -drive "if=pflash,format=raw,unit=1,file=$WORK/vars.fd" \
        -drive "format=raw,file=fat:rw:$WORK/esp" \
        2>&1 | tee "$LOG_FILE" || QEMU_RC=$?
fi

t1_ms="$(node --jitless --single-threaded -e 'process.stdout.write(String(Date.now()))' 2>/dev/null || echo 0)"
elapsed_ms=0
if [ "$t0_ms" != "0" ] && [ "$t1_ms" != "0" ]; then
    elapsed_ms=$((t1_ms - t0_ms))
fi

if [ "$QEMU_RC" -ne 0 ]; then
    echo "error: inner qemu-system-x86_64 exited with non-zero status $QEMU_RC" >&2
    exit "$QEMU_RC"
fi

if grep -q "INNER_STARRY_INIT_FAILED" "$LOG_FILE" || grep -qi "panicked at" "$LOG_FILE"; then
    echo "error: inner kernel reported failure or panic" >&2
    exit 1
fi

if [ "$USE_DEFAULT_CHECK" -eq 1 ]; then
    if ! tr -d '\r' < "$LOG_FILE" | grep -q "INNER_STARRY_INIT_OK arch=x86_64 .* token=${TOKEN}"; then
        echo "error: missing expected inner PID 1 token confirmation for ${TOKEN}" >&2
        exit 1
    fi
fi

echo "INNER_STARRY_BOOT_PASSED accel=${SELECTED_ACCEL} elapsed_ms=${elapsed_ms} token=${TOKEN}"
