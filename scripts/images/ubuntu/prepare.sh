#!/usr/bin/env bash
set -euo pipefail
umask 077

here=$(realpath "$(dirname "$0")")
dir=${UBUNTU_DESKTOP_DIR:-"${XDG_CACHE_HOME:-$HOME/.cache}/tgoskits/ubuntu-desktop"}
ovmf=${OVMF_DIR:-/usr/share/OVMF}

main() {
    export -n UBUNTU_DESKTOP_PASSWORD
    local -a selection=()
    if [[ ${1:-} == live || ${1:-} == iso ]]; then
        [[ -z ${2:-} ]] || selection+=("$2")
    fi
    local metadata
    metadata=$(python3 -B "$here/recipe.py" "${selection[@]}")
    url=${metadata%%$'\n'*}
    digest=${metadata#*$'\n'}
    release=${url##*/}
    ovmf=$(realpath -m "$ovmf")
    mkdir -p "$dir"
    dir=$(realpath "$dir")
    iso=$(realpath -m "${UBUNTU_DESKTOP_ISO:-$dir/$release}")
    case ${1:-install} in
        iso) prepare_iso ;;
        live)
            require_tools python3 openssl 7z sqfs2tar zstd
            prepare_iso
            UBUNTU_DESKTOP_PASSWORD="${UBUNTU_DESKTOP_PASSWORD:-123456}" \
                python3 -B "$here/export_live.py" "$2" "$3" --iso "$iso"
            ;;
        install|ensure)
            if [[ ${1:-install} == ensure ]]; then
                require_tools python3 guestfish zstd
                if [[ -f "$dir/vm/rootfs.raw" ]]; then
                    echo "Reusing Ubuntu disk: $dir/vm/rootfs.raw"
                    return
                fi
            fi
            [[ ! -e "$dir/vm" && ! -L "$dir/vm" ]] || fail "Already exists: $dir/vm"
            require_tools 7z openssl qemu-img qemu-system-x86_64 sha256sum
            command -v genisoimage >/dev/null || require_tools xorriso
            [[ -f "$iso" ]] || require_tools curl
            [[ -r /dev/kvm && -w /dev/kvm ]] || fail "Ubuntu installation requires access to /dev/kvm"
            [[ -r "$ovmf/OVMF_CODE_4M.fd" && -r "$ovmf/OVMF_VARS_4M.fd" ]] ||
                fail "Missing OVMF 4M firmware in $ovmf (set OVMF_DIR)"
            prepare_iso
            echo "Installing $release in an isolated KVM guest"
            install_desktop
            echo "Ubuntu disk: $dir/vm/rootfs.raw"
            ;;
        linux)
            cd "$dir/vm"
            boot -device virtio-vga -vga none -device virtio-tablet-pci \
                -nic user,model=virtio-net-pci -display gtk
            ;;
        *) fail "Usage: $0 [iso [ARCH]|live ARCH OUTPUT|install|ensure|linux]" ;;
    esac
}

require_tools() {
    local tool
    for tool in "$@"; do
        command -v "$tool" >/dev/null || fail "Missing required program: $tool"
    done
}

prepare_iso() {
    if [[ -f "$iso" ]]; then
        verify_iso "$iso"
        return
    fi
    mkdir -p "$(dirname "$iso")"
    download=$(mktemp "$iso.part.XXXXXX")
    trap 'rm -f "$download"' EXIT
    curl --fail --location --proto '=https' --retry 3 \
        "$url" -o "$download"
    verify_iso "$download"
    ln -T "$download" "$iso"
    rm "$download"
    trap - EXIT
}

verify_iso() {
    echo "Checking $1"
    sha256sum --check --status <<<"$digest  $1" || fail "SHA256 mismatch: $1"
}

install_desktop() {
    work=$(mktemp -d "$dir/.install.XXXXXX")
    trap 'rm -rf "$work"' EXIT
    cd "$work"
    7z x "$iso" casper/vmlinuz casper/initrd
    create_seed
    mkdir vm
    cp "$ovmf/OVMF_VARS_4M.fd" vm/vars.fd
    qemu-img create -f raw vm/rootfs.raw 40G
    cd vm
    boot -drive "media=cdrom,readonly=on,format=raw,file=${iso//,/,,}" \
        -drive media=cdrom,readonly=on,format=raw,file=../seed.iso \
        -kernel ../casper/vmlinuz -initrd ../casper/initrd \
        -append 'boot=casper layerfs-path=minimal.standard.live.squashfs autoinstall console=tty0 console=ttyS0,115200 ---' \
        -nic none -display none -serial stdio | tee ../install.log
    grep -Fq 'TGOS_INSTALL_DONE' ../install.log || fail "Ubuntu installation incomplete"
    cd ..
    mv -Tn vm "$dir/vm"
    [[ ! -d vm ]] || fail "Already exists: $dir/vm"
}

create_seed() {
    local hash
    hash=$(printf '%s\n' "${UBUNTU_DESKTOP_PASSWORD:-123456}" | openssl passwd -6 -stdin)
    unset UBUNTU_DESKTOP_PASSWORD
    echo 'instance-id: ubuntu-desktop' >meta-data
    cat >user-data <<SEED
#cloud-config
autoinstall:
  version: 1
  source:
    id: ubuntu-desktop-minimal
  identity:
    realname: Desktop Test
    hostname: ubuntu-desktop
    username: desktop
    password: '$hash'
  refresh-installer:
    update: false
  storage:
    layout:
      name: direct
  late-commands:
    - echo TGOS_INSTALL_DONE > /dev/ttyS0
  shutdown: poweroff
SEED
    local -a mkiso=(genisoimage)
    command -v genisoimage >/dev/null || mkiso=(xorriso -as mkisofs)
    "${mkiso[@]}" -quiet -V cidata -r -J -o seed.iso user-data meta-data
}

boot() {
    qemu-system-x86_64 -machine q35,accel=kvm -cpu host -smp 4 -m 8G -no-reboot \
        -drive "if=pflash,format=raw,readonly=on,file=${ovmf//,/,,}/OVMF_CODE_4M.fd" \
        -drive if=pflash,format=raw,file=vars.fd \
        -drive if=none,id=desktop,format=raw,file=rootfs.raw \
        -device nvme,serial=tgoskits,drive=desktop -monitor none "$@"
}

fail() {
    echo "$*" >&2
    exit 1
}

main "$@"
