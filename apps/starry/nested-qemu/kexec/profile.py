"""Verify the inner emulator and firmware with the matching kexec host checks."""

import json
from pathlib import Path
import re
import shlex
import subprocess
import sys
import tomllib

suite = Path(sys.argv[1])
out = Path(sys.argv[2])
profile = suite / "standard/kexec-two-hop/qemu-riscv64.toml"
boot = tomllib.loads(profile.read_text())
args = boot["args"]
disk = "/usr/libexec/nested-qemu/guest.img"
args[args.index("-drive") + 1] = f"id=nvm,if=none,format=raw,snapshot=on,file={disk}"
boot_id = (out / "boot-id").read_text()
if not re.fullmatch(r"[0-9a-f]{32}", boot_id):
    sys.exit("Invalid nested boot identifier")
boot["cmdline"] = f"root=/dev/nvme0n1 rw kexec console=ttyS0 init=/switch -- {boot_id}"

# Run the host checks before replacing the firmware placeholder with its guest path.
tools = json.loads(subprocess.check_output([
    "python3", "-I", str(suite / "verify_host.py"), "riscv64", json.dumps(boot)
]))
for source, name in [("executable", "qemu-system-riscv64"), ("firmware", "opensbi.bin")]:
    subprocess.run(["cmp", tools[source], out / name], check=True)
args[args.index("@firmware@")] = "./opensbi.bin"
args.extend(["-kernel", "./inner.bin", "-append", boot["cmdline"]])
(out / "args.sh").write_text("set -- " + shlex.join(args) + "\n")
print("Verified inner QEMU and firmware against the referenced RISC-V boot profile.", flush=True)
