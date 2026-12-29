#!/usr/bin/env bash
# Run in the asset directory. Use the guest's keys and solver against the signed index.
set -euo pipefail
arch=$1
root=$PWD/sysroot
apk_arch=$(cat "$root/etc/apk/arch")
repo=$PWD/apk/$apk_arch
mirror=https://dl-cdn.alpinelinux.org/alpine/v3.23/main/$apk_arch
mkdir -p "$repo"
echo "$PWD/apk" > repositories
curl -fsSL --connect-timeout 12 --max-time 240 --retry 4 "$mirror/APKINDEX.tar.gz" -o "$repo/APKINDEX.tar.gz"
# The Linux networking selftests use UAPI headers on every guest architecture.
packages=(curl e2fsprogs linux-headers)
apk=("qemu-$arch" -L "$root" "$root/sbin/apk" --root "$root"
    --repositories-file "$PWD/repositories" --keys-dir "$root/etc/apk/keys" --no-network)
"${apk[@]}" fetch --recursive --url --simulate "${packages[@]}" > packages.txt
test -s packages.txt
while read -r path; do
    [[ $path == "$repo/"*.apk && $path != *..* ]]
    echo "${path##*/}"
done < packages.txt | xargs -r -P 4 -n 1 sh -ec 'curl -fsSL --connect-timeout 12 --max-time 240 --retry 4 "$1/$3" -o "$2/$3"' _ "$mirror" "$repo"
"${apk[@]}" verify "$repo"/*.apk
rm -f packages.txt repositories
