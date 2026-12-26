#!/usr/bin/env bash
set -euo pipefail
arch=$1
cd /opt/starry
# The catalog pins each release archive, while SHA256SUMS covers the raw disks.
python3 - "$arch" <<'PY'
import subprocess
import sys
import tomllib
from pathlib import Path

for image in tomllib.loads(Path("images.toml").read_text())["images"]:
    if image["arch"] != sys.argv[1]:
        raise ValueError(image["name"])
    archive = Path("/tmp") / (image["name"] + ".tar.xz")
    subprocess.run(["curl", "-fsSL", "--connect-timeout", "20", "--max-time", "600",
                    "--retry", "4", image["url"], "-o", archive], check=True)
    subprocess.run(["sha256sum", "-c", "-"], input=f"{image['sha256']}  {archive}\n", text=True, check=True)
    subprocess.run(["tar", "-xJSf", archive, "--no-same-owner"], check=True)
    archive.unlink()
    if not Path(image["name"]).is_file():
        raise ValueError(image["name"])
PY
sha256sum *.img > SHA256SUMS
disk=rootfs-$arch-alpine.img
test "$(debugfs -R 'cat /opt/ltp/Version' "$disk")" = 20260529
# Keep guest kernels and the large LTP executable tree exclusively on the disk.
mkdir -p sysroot/{dev,proc,sys,tmp,run,root}
for name in bin etc lib sbin usr var; do
    debugfs -R "rdump /$name $PWD/sysroot" "$disk"
    test -d "sysroot/$name"
done
test -f sysroot/usr/include/stdio.h
test -x sysroot/sbin/apk
bash /tmp/packages.sh "$arch"
if [[ $arch == loongarch64 || $arch == x86_64 ]]; then
    # ostool checks this marker in the platform temporary directory.
    release=edk2-stable202508-r1
    sha=e461e2f0a43092ef9d29996ba0f8c05de097223791c33f5ff61a7e1ea12e6dac
    curl -fsSL --connect-timeout 20 --max-time 180 --retry 4 "https://github.com/rust-osdev/ovmf-prebuilt/releases/download/$release/$release-bin.tar.xz" -o /tmp/ovmf.tar.xz
    echo "$sha  /tmp/ovmf.tar.xz" | sha256sum -c -
    mkdir -p /tmp/ostool/ovmf
    tar -xJf /tmp/ovmf.tar.xz --strip-components=1 -C /tmp/ostool/ovmf
    printf %s "$sha" > /tmp/ostool/ovmf/sha256
    rm /tmp/ovmf.tar.xz
fi
rm /tmp/{prepare,packages}.sh
