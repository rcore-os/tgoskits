#!/usr/bin/env python3
"""Boot the RK3588 LMBench baseline and hand the serial console to the user."""

import argparse
import shutil
import sys

import pexpect


BOOT_COMMANDS = (
    "part uuid mmc 0:2 root_uuid",
    "setenv bootargs root=PARTUUID=${root_uuid} ro rootwait rootfstype=ext4 "
    "fsck.mode=skip earlycon=uart8250,mmio32,0xfeb50000 console=ttyS2,1500000 "
    "loglevel=1 cpuidle.off=1 clk_ignore_unused rodata=off init=/bin/sh devtmpfs.mount=1 "
    "cma=128M mem=2G",
    "load mmc 0:2 ${ramdisk_addr_r} /componentized-kernel/guest/uInitrd",
    "load mmc 0:2 ${kernel_addr_r} /componentized-kernel/guest/linux/6.1.99-rockchip-rk3588",
    "load mmc 0:2 ${fdt_addr_r} /componentized-kernel/guest/dtb/rk3588-orangepi-5-plus.dtb",
    "fdt addr ${fdt_addr_r}",
    "fdt resize 65536",
)


def boot(board):
    board.expect_exact(b"Hit any key to stop autoboot:", timeout=120)
    board.send(b"\r")
    board.expect_exact(b"=> ")
    for command in BOOT_COMMANDS:
        # A prompt alone does not distinguish a failed load from a successful one.
        board.sendline(command.encode() + b" && echo STEP_OK")
        board.expect_exact(b"=> ")
        if b"STEP_OK" not in board.before.splitlines():
            raise RuntimeError(f"U-Boot command failed: {command}")

    board.sendline(b"booti ${kernel_addr_r} ${ramdisk_addr_r} ${fdt_addr_r}")
    if board.expect([rb"[\r\n]# ", rb"=> ", b"Kernel panic"], timeout=120):
        raise RuntimeError("Linux failed to start")


def setup_console(board):
    # Use the open console inherited from init. Its UART may not have a /dev node.
    columns, rows = shutil.get_terminal_size()
    # Split the prompt and ready marker so serial echo cannot satisfy either wait.
    shell = (
        # Bash reads the kernel hostname at startup.
        'read -r host </etc/hostname; hostname "${host:-ubuntu}" && '
        f"stty rows {rows} cols {columns} && "
        "TERM=xterm PS1='SETUP''# ' HISTFILE=/dev/null "
        "/usr/bin/setsid --fork --wait --ctty /usr/bin/env --default-signal=INT "
        "/bin/bash --noprofile --norc -o emacs -i"
    )
    board.sendline(shell.encode())
    prompt = b"SETUP# "
    if board.expect_exact([prompt, b"\n# ", b"no job control in this shell"]):
        return False
    board.sendline(
        rb"[[ -o monitor ]] && stty isig intr '^C' && "
        rb"PS1='\u@\H:\w\$ ' && echo TTY_''READY"
    )
    # Leave the first user prompt in the buffer for interact().
    return board.expect([rb"TTY_READY\r*\n", prompt, b"\n# "]) == 0


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--board-type", required=True)
    parser.add_argument("--server", help="Override the configured board server")
    parser.add_argument("--port", help="Override the configured board server port")
    args = parser.parse_args()
    if not sys.stdin.isatty():
        parser.error("Run this command from an interactive terminal")

    command = ["board", "connect", "--board-type", args.board_type]
    if args.server is not None:
        command.extend(["--server", args.server])
    if args.port is not None:
        command.extend(["--port", args.port])
    board = pexpect.spawn("cargo", command)
    try:
        board.logfile_read = sys.stdout.buffer
        boot(board)
        board.logfile_read = None
        try:
            ready = setup_console(board)
        except pexpect.TIMEOUT:
            ready = False
        if ready:
            print("\nLinux shell ready.")
        else:
            sys.stdout.buffer.write(board.before)
            print("\nConsole setup failed. Keeping the connection open for diagnostics.")
            board.sendline()
        print("Press Ctrl+A then x to release the board.", flush=True)
        board.interact(escape_character=None)
    except (pexpect.TIMEOUT, pexpect.EOF, RuntimeError) as error:
        raise SystemExit(f"Board startup failed: {error}") from None
    finally:
        try:
            if board.isalive():
                board.sendcontrol("a")
                board.send(b"x")
                board.expect(pexpect.EOF, timeout=45)
        finally:
            board.close()
    return board.exitstatus if board.exitstatus is not None else 1


if __name__ == "__main__":
    sys.exit(main())
