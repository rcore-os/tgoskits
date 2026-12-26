#!/usr/bin/env python3
"""Verify a StarryOS-to-StarryOS handoff within a single QEMU process."""

import argparse
import errno
from pathlib import Path
import secrets
import shlex
import shutil
import subprocess


def boot(image, initramfs, mode, token, log):
    opt_in = "starry.kexec=1 " if mode == "sender" else ""
    # QEMU virt exposes its PL011 through the FDT stdout-path only, so do not
    # override the console with a ttyAMA0 argument.
    command = [
        "qemu-system-aarch64", "-machine", "virt", "-cpu", "cortex-a72",
        "-m", "512M", "-smp", "1", "-display", "none", "-monitor", "none",
        "-serial", "stdio", "-nic", "none", "-no-reboot", "-kernel", str(image),
        "-initrd", str(initramfs), "-append",
        f"rdinit=/init {opt_in}-- {mode} {token}",
    ]
    print(shlex.join(command), flush=True)
    with log.open("wb") as output:
        subprocess.run(command, stdin=subprocess.DEVNULL, stdout=output,
                       stderr=subprocess.STDOUT, check=True, timeout=90)
    return log.read_text(errors="replace").splitlines()


def pack(root, archive):
    command = ["cargo", "xtask", "image", "pack-initramfs", str(root), str(archive)]
    print(shlex.join(command), flush=True)
    subprocess.run(command, check=True)


def check_serial(lines, expected):
    markers = [line for line in lines if line.startswith("STARRY_KEXEC_")]
    if markers != expected:
        raise SystemExit(f"unexpected serial markers: {markers!r}")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("sender_image", type=Path)
    parser.add_argument("receiver_image", type=Path)
    parser.add_argument("output", type=Path)
    parser.add_argument("--expect-unsupported", action="store_true",
                        help="verify the unmodified kernel baseline instead of a handoff")
    args = parser.parse_args()

    args.output.mkdir(parents=True, exist_ok=False)
    receiver_root = args.output / "receiver-root"
    sender_root = args.output / "sender-root"
    receiver_root.mkdir()
    sender_root.mkdir()
    token = secrets.token_hex(16)
    (receiver_root / "handoff-token").write_text(token, encoding="ascii")
    source = Path(__file__).with_suffix(".c")
    subprocess.run(["aarch64-linux-musl-gcc", "-static", "-O2", "-Wall", "-Wextra",
                    "-Werror", str(source), "-o", str(receiver_root / "init")], check=True)
    shutil.copy2(receiver_root / "init", sender_root / "init")
    shutil.copyfile(args.receiver_image, sender_root / "next.Image")
    receiver_archive = args.output / "receiver.cpio"
    sender_archive = args.output / "sender.cpio"
    pack(receiver_root, receiver_archive)
    shutil.copyfile(receiver_archive, sender_root / "next.cpio")
    pack(sender_root, sender_archive)

    receiver_marker = f"STARRY_KEXEC_RECEIVER_OK pid=1 token={token}"
    control = boot(args.receiver_image, receiver_archive, "receiver", token,
                   args.output / "receiver-control.log")
    check_serial(control, [receiver_marker])

    observed = boot(args.sender_image, sender_archive, "sender", token,
                    args.output / "handoff.log")
    sender_marker = f"STARRY_KEXEC_SENDER_READY pid=1 token={token}"
    if args.expect_unsupported:
        check_serial(observed, [sender_marker, f"STARRY_KEXEC_LOAD_FAILED errno={errno.ENOSYS}",
                                "STARRY_KEXEC_FIXTURE_FAILED"])
        print("STARRY_KEXEC_BASELINE_ENOSYS_CONFIRMED")
    else:
        check_serial(observed, [sender_marker, "STARRY_KEXEC_IMAGE_STATE_OK",
                                f"STARRY_KEXEC_EXECUTE token={token}", receiver_marker])
        disabled = boot(args.receiver_image, receiver_archive, "disabled", token,
                        args.output / "disabled-probe.log")
        check_serial(disabled, [f"STARRY_KEXEC_PROBE_DISABLED errno={errno.EOPNOTSUPP}"])
        print("STARRY_KEXEC_HANDOFF_PASSED")


if __name__ == "__main__":
    main()
