#!/usr/bin/env bash
# Verify the image-owned QEMU installation receipt and optional environment capabilities.
set -euo pipefail

# Reviewed QEMU combinations for warm-handoff capability checks.
# Format: <version> <hw/nvram/fw_cfg.c sha256> <opensbi-riscv64-generic-fw_dynamic.bin sha256>
# Adding or updating an entry requires re-auditing hw/nvram/fw_cfg.c synchronous
# DMA completion and verifying the paired upstream release OpenSBI firmware.
readonly -a WARM_HANDOFF_MATRIX=(
    "11.1.1 d22718b1c56d4697130febe5d39e0f8b5748e94e21f4126ab8e70f8274dbf720 894e2aef99590fc07ec6c60ab00282b8bc5d5d5bb2a1d0c6ada0c52df24274c0"
    "11.1.2 d22718b1c56d4697130febe5d39e0f8b5748e94e21f4126ab8e70f8274dbf720 894e2aef99590fc07ec6c60ab00282b8bc5d5d5bb2a1d0c6ada0c52df24274c0"
)

require_warm_handoff=0
case "$#" in
    0) ;;
    1)
        if [[ "$1" == "--require-warm-handoff" ]]; then
            require_warm_handoff=1
        else
            echo "usage: $0 [--require-warm-handoff]" >&2
            exit 2
        fi
        ;;
    *)
        echo "usage: $0 [--require-warm-handoff]" >&2
        exit 2
        ;;
esac

receipt="/usr/local/lib/tgoskits"
if [[ ! -d "$receipt" || -L "$receipt" ]]; then
    echo "missing or symlinked installation receipt directory: $receipt" >&2
    exit 1
fi
for file in qemu.version qemu.sha256 qemu.source.sha256; do
    if [[ ! -f "$receipt/$file" || -L "$receipt/$file" ]]; then
        echo "missing or symlinked installation receipt: $receipt/$file" >&2
        exit 1
    fi
done

mapfile -t version_lines < "$receipt/qemu.version"
version_pattern='^[0-9]+(\.[0-9]+)+([._-][0-9A-Za-z]+)*$'
if (( ${#version_lines[@]} != 1 )) || [[ ! "${version_lines[0]}" =~ $version_pattern ]]; then
    echo "invalid QEMU version receipt: $receipt/qemu.version" >&2
    exit 1
fi
version=${version_lines[0]}

mapfile -t source_lines < "$receipt/qemu.source.sha256"
source_pattern='^([0-9a-f]{64})  hw/nvram/fw_cfg\.c$'
if (( ${#source_lines[@]} != 1 )) || [[ ! "${source_lines[0]}" =~ $source_pattern ]]; then
    echo "invalid QEMU source receipt: $receipt/qemu.source.sha256" >&2
    exit 1
fi
recorded_fw_cfg_sha256=${BASH_REMATCH[1]}

prefix="/opt/qemu-$version"
for dir in "$prefix" "$prefix/bin" "$prefix/share" "$prefix/share/qemu"; do
    if [[ ! -d "$dir" || -L "$dir" ]]; then
        echo "missing or symlinked QEMU directory: $dir" >&2
        exit 1
    fi
done

arches=(x86_64 aarch64 riscv64 loongarch64)
for arch in "${arches[@]}"; do
    tool="qemu-system-$arch"
    selected=$(command -v "$tool" || true)
    if [[ "$selected" != "$prefix/bin/$tool" || ! -f "$selected" || -L "$selected" ]]; then
        echo "expected $prefix/bin/$tool, found ${selected:-nothing}" >&2
        exit 1
    fi
done

opensbi_rel="share/qemu/opensbi-riscv64-generic-fw_dynamic.bin"
if [[ ! -f "$prefix/$opensbi_rel" || -L "$prefix/$opensbi_rel" ]]; then
    echo "missing or symlinked OpenSBI firmware: $prefix/$opensbi_rel" >&2
    exit 1
fi

actual_hashes=$(
    cd "$prefix"
    sha256sum \
        bin/qemu-system-x86_64 \
        bin/qemu-system-aarch64 \
        bin/qemu-system-riscv64 \
        bin/qemu-system-loongarch64 \
        "$opensbi_rel"
)
# Compare exact lines: sha256sum -c alone accepts missing or extra records.
if ! printf '%s\n' "$actual_hashes" | cmp -s - "$receipt/qemu.sha256"; then
    echo 'installed QEMU executables or OpenSBI firmware do not match the installation receipt' >&2
    exit 1
fi

for arch in "${arches[@]}"; do
    banner=$("$prefix/bin/qemu-system-$arch" --version)
    first_line=${banner%%$'\n'*}
    if [[ "$first_line" != "QEMU emulator version $version" ]]; then
        echo "unexpected version banner for qemu-system-$arch: $first_line" >&2
        exit 1
    fi
done

if (( require_warm_handoff )); then
    expected_fw_cfg_sha256=""
    expected_opensbi_sha256=""
    for entry in "${WARM_HANDOFF_MATRIX[@]}"; do
        read -r entry_version entry_fw_cfg entry_opensbi <<< "$entry"
        if [[ "$entry_version" == "$version" ]]; then
            expected_fw_cfg_sha256="$entry_fw_cfg"
            expected_opensbi_sha256="$entry_opensbi"
            break
        fi
    done

    if [[ -z "$expected_fw_cfg_sha256" ]]; then
        echo "QEMU version $version is not reviewed for warm handoff" >&2
        exit 1
    fi

    if [[ "$recorded_fw_cfg_sha256" != "$expected_fw_cfg_sha256" ]]; then
        echo "recorded hw/nvram/fw_cfg.c digest ($recorded_fw_cfg_sha256) does not match reviewed warm-handoff digest ($expected_fw_cfg_sha256) for QEMU $version" >&2
        exit 1
    fi

    actual_opensbi_sha256=$(awk -v target="$opensbi_rel" '$2 == target { print $1 }' <<< "$actual_hashes")
    if [[ "$actual_opensbi_sha256" != "$expected_opensbi_sha256" ]]; then
        echo "OpenSBI firmware digest ($actual_opensbi_sha256) does not match reviewed warm-handoff digest ($expected_opensbi_sha256) for QEMU $version" >&2
        exit 1
    fi

    echo "QEMU $version warm-handoff capability verified"
else
    echo "QEMU $version installation receipt verified"
fi
