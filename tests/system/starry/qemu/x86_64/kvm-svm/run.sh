#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/../../../../../.."
skip() {
    printf 'KVM_SVM_SKIPPED: %s\n' "$1" >&2
    exit 77
}
[[ $(uname -m) == x86_64 ]] || skip "x86_64 host required"
[[ -c /dev/kvm ]] || skip "/dev/kvm unavailable"
if [[ ! -r /dev/kvm || ! -w /dev/kvm ]]; then
    echo "No read/write access to /dev/kvm" >&2
    exit 1
fi
grep -qw svm /proc/cpuinfo || skip "host SVM unavailable"
grep -qw npt /proc/cpuinfo || skip "host SVM NPT unavailable"
grep -qw nrip_save /proc/cpuinfo || skip "host SVM NRIPS unavailable"
nested=/sys/module/kvm_amd/parameters/nested
if [[ -r $nested ]] && grep -Eq '^(N|0)$' "$nested"; then
    skip "nested SVM disabled"
fi
exec cargo xtask starry test qemu --arch x86_64 -c qemu/x86_64/kvm-svm
