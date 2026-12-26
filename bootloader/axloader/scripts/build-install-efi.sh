#!/usr/bin/env bash
#
# Install or migrate a native UEFI ESP to the A/B axloader layout.
#
# Default target:
#   package: axloader
#   target:  x86_64-unknown-uefi
#   output:  BOOTX64.EFI, BOOTLOONGARCH64.EFI, or BOOTRISCV64.EFI
#   USB fs label: OSTOOLBOOT
#
# Examples:
#   ./bootloader/axloader/scripts/build-install-efi.sh
#   ./bootloader/axloader/scripts/build-install-efi.sh --device /dev/sdb1
#   ./bootloader/axloader/scripts/build-install-efi.sh --fresh --device /dev/sdb1
#   ./bootloader/axloader/scripts/build-install-efi.sh --no-clean --keep-mounted

set -euo pipefail

SCRIPT_NAME="$(basename "$0")"
SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/../../.." && pwd)"

PACKAGE="axloader"
TARGET="x86_64-unknown-uefi"
BIN="axloader"
EFI_OUTPUT=""
EFI_OUTPUT_SET=0
USB_LABEL="OSTOOLBOOT"
DEVICE=""
MOUNT_POINT="/tmp/ostool-efi"
CLEAN=1
KEEP_MOUNTED=0
FRESH=0
CARGO_BIN="${CARGO:-}"
MOUNTED_BY_SCRIPT=0
STAGING=""

info() { printf "[%s] %s\n" "$SCRIPT_NAME" "$*"; }
die() { printf "[%s] ERROR: %s\n" "$SCRIPT_NAME" "$*" >&2; exit 1; }

usage() {
    cat <<EOF
Usage: $SCRIPT_NAME [OPTIONS]

Options:
  --fresh             Install a new A/B layout without an existing boot launcher.
  --device PATH       EFI partition to mount, for example /dev/sdb1.
  --label LABEL       Find EFI partition by filesystem label. Default: $USB_LABEL.
  --mount-point DIR   Temporary mount point. Default: $MOUNT_POINT.
  --target TARGET     Rust target. Default: $TARGET.
  --output FILE       EFI output filename under EFI/BOOT. Default follows --target.
  --cargo PATH        Cargo executable. Default: \$CARGO, cargo, or /root/.cargo/bin/cargo.
  --no-clean          Skip cargo clean before building.
  --keep-mounted      Do not unmount after writing.
  -h, --help          Show this help.
EOF
}

while [[ $# -gt 0 ]]; do
    case "$1" in
        --fresh)
            FRESH=1
            shift
            ;;
        --device)
            DEVICE="${2:-}"
            [[ -n "$DEVICE" ]] || die "--device requires a path"
            shift 2
            ;;
        --label)
            USB_LABEL="${2:-}"
            [[ -n "$USB_LABEL" ]] || die "--label requires a value"
            shift 2
            ;;
        --mount-point)
            MOUNT_POINT="${2:-}"
            [[ -n "$MOUNT_POINT" ]] || die "--mount-point requires a directory"
            shift 2
            ;;
        --target)
            TARGET="${2:-}"
            [[ -n "$TARGET" ]] || die "--target requires a value"
            shift 2
            ;;
        --output)
            EFI_OUTPUT="${2:-}"
            [[ -n "$EFI_OUTPUT" ]] || die "--output requires a filename"
            EFI_OUTPUT_SET=1
            shift 2
            ;;
        --cargo)
            CARGO_BIN="${2:-}"
            [[ -n "$CARGO_BIN" ]] || die "--cargo requires a path"
            shift 2
            ;;
        --no-clean)
            CLEAN=0
            shift
            ;;
        --keep-mounted)
            KEEP_MOUNTED=1
            shift
            ;;
        -h|--help)
            usage
            exit 0
            ;;
        *)
            die "unknown option: $1"
            ;;
    esac
done

if [[ -z "$CARGO_BIN" ]]; then
    if command -v cargo >/dev/null 2>&1; then
        CARGO_BIN="cargo"
    elif [[ -x /root/.cargo/bin/cargo ]]; then
        CARGO_BIN="/root/.cargo/bin/cargo"
    else
        die "cargo not found; pass --cargo PATH"
    fi
fi

if [[ -z "$DEVICE" ]]; then
    mapfile -t matches < <(blkid -L "$USB_LABEL" 2>/dev/null || true)
    if [[ "${#matches[@]}" -eq 0 ]]; then
        die "no partition found with label '$USB_LABEL'; pass --device /dev/..."
    fi
    if [[ "${#matches[@]}" -gt 1 ]]; then
        printf "%s\n" "${matches[@]}" >&2
        die "multiple partitions found with label '$USB_LABEL'; pass --device explicitly"
    fi
    DEVICE="${matches[0]}"
fi

[[ -b "$DEVICE" ]] || die "device is not a block device: $DEVICE"

if [[ "$(id -u)" -eq 0 ]]; then
    SUDO=()
else
    command -v sudo >/dev/null 2>&1 || die "sudo is required to mount and write $DEVICE"
    SUDO=(sudo)
fi

cleanup() {
    if [[ -n "$STAGING" ]]; then rm -rf -- "$STAGING"; fi
    if [[ "$MOUNTED_BY_SCRIPT" -eq 1 && "$KEEP_MOUNTED" -eq 0 ]]; then
        info "Unmounting $MOUNT_POINT"
        "${SUDO[@]}" umount "$MOUNT_POINT"
    fi
}
trap cleanup EXIT

cd "$REPO_ROOT"
case "$TARGET" in
    x86_64-unknown-uefi)
        DEFAULT_EFI_OUTPUT="BOOTX64.EFI"
        EXPECTED_MACHINE_HEX="6486"
        ;;
    loongarch64-unknown-uefi)
        DEFAULT_EFI_OUTPUT="BOOTLOONGARCH64.EFI"
        EXPECTED_MACHINE_HEX="6462"
        ;;
    riscv64-unknown-uefi)
        DEFAULT_EFI_OUTPUT="BOOTRISCV64.EFI"
        EXPECTED_MACHINE_HEX="6450"
        ;;
    *)
        die "A/B installation supports x86_64-unknown-uefi, loongarch64-unknown-uefi, and riscv64-unknown-uefi"
        ;;
esac
if [[ "$EFI_OUTPUT_SET" -eq 0 ]]; then
    EFI_OUTPUT="$DEFAULT_EFI_OUTPUT"
fi
[[ "$EFI_OUTPUT" == "$DEFAULT_EFI_OUTPUT" ]] || die "$TARGET requires $DEFAULT_EFI_OUTPUT"
if [[ "$TARGET" != "x86_64-unknown-uefi" && "$FRESH" -eq 0 ]]; then
    die "native $TARGET installation requires --fresh so both A/B slots are native; the old launcher is backed up only"
fi
BOOT_STEM="${EFI_OUTPUT%.EFI}"
PREVIOUS_BOOT="$BOOT_STEM.PREVIOUS.EFI"
ORIGINAL_BOOT="$BOOT_STEM.ORIGINAL.EFI"
NEW_BOOT="$BOOT_STEM.NEW.EFI"

if [[ "$CLEAN" -eq 1 ]]; then
    info "Cleaning $PACKAGE for $TARGET"
    clean_target=(--target "$TARGET")
    if [[ "$TARGET" != "x86_64-unknown-uefi" ]]; then
        clean_target=(--target "scripts/targets/uefi/$TARGET.json" -Z json-target-spec)
    fi
    "$CARGO_BIN" clean -p "$PACKAGE" --release "${clean_target[@]}"
fi

info "Building the loader and immutable launcher for $TARGET"
"$CARGO_BIN" xtask axloader build --target "$TARGET"

# Match axbuild's workspace metadata, including Cargo config and CARGO_TARGET_DIR.
TARGET_DIR="$("$CARGO_BIN" metadata --format-version 1 --no-deps |
    python3 -c 'import json, sys; print(json.load(sys.stdin)["target_directory"])')"
LOADER="$TARGET_DIR/$TARGET/release/$BIN.efi"
[[ -f "$LOADER" ]] || die "built loader not found: $LOADER"
LAUNCHER="$TARGET_DIR/$TARGET/release/axloader-launcher.efi"
[[ -f "$LAUNCHER" ]] || die "built launcher not found: $LAUNCHER"

info "Mounting $DEVICE at $MOUNT_POINT"
"${SUDO[@]}" mkdir -p "$MOUNT_POINT"
if findmnt "$MOUNT_POINT" >/dev/null 2>&1; then
    mounted_source="$(findmnt -n -o SOURCE "$MOUNT_POINT")"
    [[ "$mounted_source" == "$DEVICE" ]] || die "$MOUNT_POINT is already mounted from $mounted_source"
else
    "${SUDO[@]}" mount "$DEVICE" "$MOUNT_POINT"
    MOUNTED_BY_SCRIPT=1
fi

EFI_DIR="$MOUNT_POINT/EFI/BOOT"
TARGET_LOADER="$EFI_DIR/$EFI_OUTPUT"
SLOTS="$MOUNT_POINT/EFI/AXLOADER"
[[ "$(findmnt -n -o FSTYPE "$MOUNT_POINT")" == "vfat" ]] || die "EFI partition must be a writable FAT filesystem"
[[ -w "$MOUNT_POINT" ]] || [[ "${#SUDO[@]}" -gt 0 ]] || die "ESP is not writable"
"${SUDO[@]}" mkdir -p "$EFI_DIR"
if [[ -d "$SLOTS" ]] && [[ -n "$(find "$SLOTS" -mindepth 1 -maxdepth 1 -print -quit 2>/dev/null)" ]]; then
    die "ESP already contains files under EFI/AXLOADER; recover it offline before reinstalling"
fi
if [[ "$FRESH" -eq 0 ]]; then
    [[ -f "$TARGET_LOADER" ]] || die "existing $EFI_OUTPUT required for migration; use --fresh for a new ESP"
fi

STAGING="$(mktemp -d)"
if [[ "$FRESH" -eq 1 ]]; then
    cp -- "$LOADER" "$STAGING/A.EFI"
    cp -- "$LOADER" "$STAGING/B.EFI"
    python3 "$SCRIPT_DIR/init-ota-state.py" \
        --fresh-image "$STAGING/A.EFI" \
        --output "$STAGING"
    if [[ -f "$TARGET_LOADER" ]]; then
        cp -- "$TARGET_LOADER" "$STAGING/$PREVIOUS_BOOT"
    fi
else
    cp -- "$TARGET_LOADER" "$STAGING/A.EFI"
    cp -- "$LOADER" "$STAGING/B.EFI"
    python3 "$SCRIPT_DIR/init-ota-state.py" \
        --stable "$STAGING/A.EFI" \
        --trial "$STAGING/B.EFI" \
        --output "$STAGING"
fi
cp -- "$LAUNCHER" "$STAGING/$EFI_OUTPUT"
for image in "$STAGING/A.EFI" "$STAGING/B.EFI" "$STAGING/$EFI_OUTPUT"; do
    python3 - "$image" "$EXPECTED_MACHINE_HEX" <<'PY'
import pathlib, sys
b = pathlib.Path(sys.argv[1]).read_bytes()
expected_machine = bytes.fromhex(sys.argv[2])
assert b[:2] == b'MZ' and len(b) >= 128, 'missing DOS header'
p = int.from_bytes(b[0x3c:0x40], 'little')
assert p + 94 <= len(b) and b[p:p+4] == b'PE\0\0', 'missing PE signature'
assert b[p+4:p+6] == expected_machine, 'EFI machine does not match --target'
assert b[p+24:p+26] == b'\x0b\x02' and b[p+92:p+94] == b'\x0a\x00', 'not an EFI application'
PY
done
required="$((
    $(stat -c %s "$STAGING/A.EFI")
    + $(stat -c %s "$STAGING/B.EFI")
    + $(stat -c %s "$STAGING/$EFI_OUTPUT")
    + $(stat -c %s "$STAGING/STATE0.BIN")
    + $(stat -c %s "$STAGING/STATE1.BIN")
    + 4194304
))"
if [[ "$FRESH" -eq 0 ]]; then
    required="$((required + $(stat -c %s "$STAGING/A.EFI")))"
elif [[ -f "$STAGING/$PREVIOUS_BOOT" ]]; then
    required="$((required + $(stat -c %s "$STAGING/$PREVIOUS_BOOT")))"
fi
available="$(df -B1 --output=avail "$MOUNT_POINT" | tail -1 | tr -d ' ')"
(( available > required )) || die "insufficient ESP space: need at least $required bytes available"

if [[ "$FRESH" -eq 1 ]]; then
    info "Preparing a fresh A/B layout"
else
    info "Preserving the old $EFI_OUTPUT and preparing both slots"
fi
"${SUDO[@]}" mkdir -p "$SLOTS"
if [[ "$FRESH" -eq 1 ]]; then
    if [[ -f "$STAGING/$PREVIOUS_BOOT" ]]; then
        "${SUDO[@]}" cp -- "$STAGING/$PREVIOUS_BOOT" "$SLOTS/$PREVIOUS_BOOT"
    fi
else
    "${SUDO[@]}" cp -- "$STAGING/A.EFI" "$SLOTS/$ORIGINAL_BOOT"
fi
"${SUDO[@]}" cp -- "$STAGING/A.EFI" "$SLOTS/A.EFI"
"${SUDO[@]}" cp -- "$STAGING/B.EFI" "$SLOTS/B.EFI"
"${SUDO[@]}" cp -- "$STAGING/STATE0.BIN" "$SLOTS/STATE0.BIN"
"${SUDO[@]}" cp -- "$STAGING/STATE1.BIN" "$SLOTS/STATE1.BIN"
"${SUDO[@]}" cp -- "$STAGING/$EFI_OUTPUT" "$EFI_DIR/$NEW_BOOT"
"${SUDO[@]}" sync
for name in A.EFI B.EFI STATE0.BIN STATE1.BIN; do
    [[ "$(sha256sum "$STAGING/$name" | awk '{print $1}')" == "$(sha256sum "$SLOTS/$name" | awk '{print $1}')" ]] || die "staged $name verification failed"
done
if [[ "$FRESH" -eq 0 ]]; then
    [[ "$(sha256sum "$STAGING/A.EFI" | awk '{print $1}')" == "$(sha256sum "$SLOTS/$ORIGINAL_BOOT" | awk '{print $1}')" ]] || die "legacy loader backup verification failed"
fi
if [[ "$FRESH" -eq 1 && -f "$STAGING/$PREVIOUS_BOOT" ]]; then
    [[ "$(sha256sum "$STAGING/$PREVIOUS_BOOT" | awk '{print $1}')" == "$(sha256sum "$SLOTS/$PREVIOUS_BOOT" | awk '{print $1}')" ]] || die "previous loader backup verification failed"
fi
[[ "$(sha256sum "$STAGING/$EFI_OUTPUT" | awk '{print $1}')" == "$(sha256sum "$EFI_DIR/$NEW_BOOT" | awk '{print $1}')" ]] || die "launcher staging verification failed"

info "Replacing $EFI_OUTPUT (power loss here requires recovery media)"
"${SUDO[@]}" cp -- "$EFI_DIR/$NEW_BOOT" "$TARGET_LOADER"

info "Syncing USB writes"
"${SUDO[@]}" sync

info "Verifying SHA-256"
source_hash="$(sha256sum "$STAGING/$EFI_OUTPUT" | awk '{print $1}')"
target_hash="$(sha256sum "$TARGET_LOADER" | awk '{print $1}')"
printf "source: %s  %s\n" "$source_hash" "$LAUNCHER"
printf "target: %s  %s\n" "$target_hash" "$TARGET_LOADER"
[[ "$source_hash" == "$target_hash" ]] || die "hash mismatch after copy"

if [[ "$FRESH" -eq 1 ]]; then
    info "Installed a fresh stable A/B layout; no first trial confirmation is required"
else
    info "Installed launcher with B as a direct-confirmation trial; first update ID printed above"
fi
