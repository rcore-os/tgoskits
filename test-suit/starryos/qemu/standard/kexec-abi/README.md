# kexec ABI QEMU case

This case boots the standard StarryOS kernel with exactly one vCPU and an NVMe
root, and with no PCIe endpoint other than the root disk. The boot command line
contains `kexec`, which is the host admission token checked by the guest gate.

`c/tools/make_target.py` builds a minimal loadable StarryOS hot-entry ELF at
configure time. The guest test installs that ELF as `/usr/share/kexec/target.elf`
and exercises the `kexec_file_load` permission, flag, file-order, image-slot and
PID-namespace-owner behavior. It does not execute the target; the real two-hop
switch evidence remains in the manual harness.
