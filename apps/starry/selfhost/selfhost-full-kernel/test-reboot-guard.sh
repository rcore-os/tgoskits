#!/bin/sh
# Verify the login-shell reboot guard only flags a running state written by a
# different boot, not a login shell spawned within the same boot.
set -eu

app_dir=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd)
guard="$app_dir/guest-selfbuild-reboot-guard.sh"
fixture=$(mktemp -d)
trap 'rm -rf "$fixture"' EXIT

printf 'boot-current\n' >"$fixture/current-boot"
printf 'boot-previous\n' >"$fixture/previous-boot"

run_guard() {
    name="$1"
    state_file="$2"
    boot_id_file="$3"
    output="$fixture/$name.output"
    status=0
    sh -c '
        poweroff() { echo "POWEROFF_CALLED $*"; }
        sync() { :; }
        SELFHOST_STATE_FILE="$1" SELFHOST_BOOT_ID_FILE="$2" . "$3"
    ' sh "$state_file" "$boot_id_file" "$guard" >"$output" 2>&1 || status=$?
    printf '%s %s\n' "$status" "$output"
}

expect_ok() {
    name="$1"
    state_file="$2"
    result="$(run_guard "$name" "$state_file" "$fixture/current-boot")"
    status="${result%% *}"
    output="${result#* }"
    printf '%s: exit=%s\n' "$name" "$status"
    test "$status" -eq 0
    ! grep -F "SELF_COMPILE_FAILED" "$output" >/dev/null
    ! grep -F "POWEROFF_CALLED" "$output" >/dev/null
}

expect_reboot() {
    name="$1"
    state_file="$2"
    result="$(run_guard "$name" "$state_file" "$fixture/current-boot")"
    status="${result%% *}"
    output="${result#* }"
    printf '%s: exit=%s\n' "$name" "$status"
    test "$status" -eq 1
    grep -F "SELF_COMPILE_FAILED: unexpected guest reboot during kernel" "$output" >/dev/null
    grep -F "POWEROFF_CALLED -f" "$output" >/dev/null
}

printf 'running run-1 kernel boot-current\n' >"$fixture/same-boot.state"
expect_ok same-boot "$fixture/same-boot.state"

printf 'ready run-1 prebuild\n' >"$fixture/ready.state"
expect_ok ready "$fixture/ready.state"

printf 'success run-1 publish boot-current\n' >"$fixture/success.state"
expect_ok success "$fixture/success.state"

printf 'running run-1 kernel boot-previous\n' >"$fixture/reboot.state"
expect_reboot reboot "$fixture/reboot.state"

printf 'running run-1 kernel\n' >"$fixture/legacy.state"
expect_reboot legacy "$fixture/legacy.state"

printf '%s\n' SELFHOST_REBOOT_GUARD_TEST_PASSED
