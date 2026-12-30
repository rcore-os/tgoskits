#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/../../../../../.."
skip() {
    printf 'KVM_VMX_SKIPPED: %s\n' "$1" >&2
    exit 77
}
[[ $(uname -m) == x86_64 ]] || skip "x86_64 host required"
[[ -c /dev/kvm ]] || skip "/dev/kvm unavailable"
if [[ ! -r /dev/kvm || ! -w /dev/kvm ]]; then
    echo "No read/write access to /dev/kvm" >&2
    exit 1
fi
grep -qw vmx /proc/cpuinfo || skip "host VMX unavailable"
nested=/sys/module/kvm_intel/parameters/nested
if [[ -r $nested ]] && grep -Eq '^(N|0)$' "$nested"; then
    skip "nested VMX disabled"
fi
exec cargo xtask starry test qemu --arch x86_64 -c qemu/x86_64/kvm-vmx
