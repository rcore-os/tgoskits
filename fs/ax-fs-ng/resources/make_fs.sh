#!/bin/bash

CUR_DIR=$(dirname "$0")

write_fs() {
    for i in $(seq 1 1000); do
        echo "Rust is cool!" >>long.txt
    done
    echo "Rust is cool!" >short.txt
    mkdir -p a/long/path
    echo "Rust is cool!" >a/long/path/test.txt
    mkdir -p very-long-dir-name
    echo "Rust is cool!" >>very-long-dir-name/very-long-file-name.txt
}
init_fs() {
    local name=$1
    local options=$2
    mkdir -p mnt
    sudo mount -o loop "$name" mnt -o "$options"

    sudo chmod 777 mnt

    cd mnt
    write_fs
    cd ..

    sudo umount mnt
    rm -r mnt
}

# Build the FAT fixtures without a loop device or elevated privileges.
create_fat_img() (
    set -eu
    local name=$1 bits=$2 kb
    case "$bits" in
        16) kb=2500 ;;
        32) kb=34000 ;;
        *) echo "Expected FAT width 16 or 32" >&2; exit 2 ;;
    esac

    local files
    files=$(mktemp -d)
    trap 'rm -rf -- "$files"' EXIT
    (cd "$files" && write_fs)
    # Keep the sector count independent of inferred track geometry.
    mkfs.vfat -C -g 1/1 -s 1 -F "$bits" -i 12345678 -n TEST "$files/disk.img" "$kb"
    mcopy -s -i "$files/disk.img" "$files"/{long.txt,short.txt,a,very-long-dir-name} ::/
    mv -- "$files/disk.img" "$name"
)

create_ext4_img() {
    local name=$1
    local kb=$2
    dd if=/dev/zero of="$name" bs=1K count=$kb
    mkfs.ext4 -O ^metadata_csum "$name"

    init_fs "$name" rw
}

if (( $# )); then
    if [[ $# != 3 || $1 != --fat ]]; then
        echo "Usage: $0 [--fat 16|32 OUTPUT]" >&2
        exit 2
    fi
    create_fat_img "$3" "$2"
    exit $?
fi

set -e
create_fat_img "$CUR_DIR/fat16.img" 16
create_fat_img "$CUR_DIR/fat32.img" 32
set +e
create_ext4_img "$CUR_DIR/ext4.img" 30000
