#!/usr/bin/env bash
# Cross-build only user-space Mesa. Use the SDK's libc, libdrm and GLVND runtime.
set -euo pipefail
if [[ $# -lt 3 || $# -gt 4 ]]; then
    echo "usage: $0 SDK_BINARY MESA_SOURCE NEW_OUTPUT [GLVND_DEV_PREFIX]" >&2
    exit 2
fi
sdk=$(realpath "$1")
mesa=$(realpath "$2")
out=$(realpath -m "$3")
glvnd=$(realpath "${4:-/usr}")
arch=aarch64-linux-gnu
lib=$sdk/usr/lib/$arch
jobs=${JOBS:-6}
[[ $(cat "$mesa/VERSION") == 25.2.7 ]] || { echo "expected Mesa 25.2.7" >&2; exit 1; }
[[ $jobs =~ ^[1-9][0-9]*$ ]] || { echo "invalid JOBS" >&2; exit 1; }
for input in "$lib/pkgconfig/libdrm.pc" "$sdk/lib/$arch/libz.so.1" \
    "$sdk/usr/include/c++/11/vector" "$glvnd/include/glvnd/libeglabi.h"; do
    test -f "$input" || { echo "missing $input" >&2; exit 1; }
done
pc=$(find "$glvnd/lib" -name libglvnd.pc -print -quit)
test -n "$pc" || { echo "missing libglvnd.pc" >&2; exit 1; }
# Paths below are literals in a Meson machine file.
for path in "$sdk" "$out" "$glvnd" "$pc"; do
    [[ $path != *"'"* && $path != *$'\n'* ]] || { echo "invalid cross-file path" >&2; exit 1; }
done

# A fresh output keeps native compilers, target objects and installation apart.
mkdir "$out"
cd "$out"
mkdir bin link include pkgconfig
# Only the vendor ABI is architecture independent. Never expose the build
# machine's other headers or .pc files to the cross compiler.
ln -s "$glvnd/include/glvnd" include/glvnd
ln -s "$pc" pkgconfig/libglvnd.pc
common=(--prefix=/usr --buildtype=release --wrap-mode=nofallback
    -Ddebug=false -Db_ndebug=true -Dgallium-drivers=panfrost
    -Dvulkan-drivers= -Dglx=disabled -Dplatforms= -Dgles1=disabled
    -Dvideo-codecs= -Dlibunwind=disabled -Dlmsensors=disabled
    -Dgallium-vdpau=disabled -Dgallium-va=disabled)
meson setup native "$mesa" "${common[@]}" -Doptimization=1 \
    -Degl=disabled -Dgbm=disabled -Dgles2=disabled -Dglvnd=disabled \
    -Dllvm=enabled -Dshared-llvm=enabled -Dinstall-mesa-clc=true \
    -Dinstall-precomp-compiler=true
ninja -C native -j "$jobs" src/compiler/clc/mesa_clc \
    src/compiler/spirv/vtn_bindgen2 src/panfrost/clc/panfrost_compile
for binary in native/src/compiler/{clc/mesa_clc,spirv/vtn_bindgen2} \
    native/src/panfrost/clc/panfrost_compile; do
    ln -s "$out/$binary" bin/
done
export PATH="$out/bin:$PATH"
unset LIBRARY_PATH PKG_CONFIG_PATH
ln -s "$sdk/lib/$arch/libz.so.1" link/libz.so

# GCC 13's builtin collides with a private name in the SDK's GCC 11 headers.
# Keep the alias local to cross-compiled C++ translation units.
cat >aarch64.ini <<EOF
[binaries]
c = '$arch-gcc'
cpp = '$arch-g++'
ar = '$arch-ar'
strip = '$arch-strip'
pkg-config = 'pkg-config'
[properties]
needs_exe_wrapper = true
sys_root = '$sdk'
pkg_config_libdir = ['$out/pkgconfig', '$lib/pkgconfig', '$sdk/usr/share/pkgconfig']
[host_machine]
system = 'linux'
cpu_family = 'aarch64'
cpu = 'cortex-a76'
endian = 'little'
[constants]
base = ['--sysroot=$sdk', '-isystem', '$out/include', '-isystem', '$sdk/usr/include/$arch', '-isystem', '$sdk/usr/include']
link = ['--sysroot=$sdk', '-L$out/link', '-L$sdk/usr/lib/gcc/$arch/11', '-L$lib', '-L$sdk/lib/$arch', '-Wl,-rpath-link,$lib:$sdk/lib/$arch']
[built-in options]
c_args = base
cpp_args = ['-D__remove_cv=__sdk11_remove_cv', '-nostdinc++', '-isystem', '$sdk/usr/include/c++/11', '-isystem', '$sdk/usr/include/$arch/c++/11', '-isystem', '$sdk/usr/include/c++/11/backward'] + base
c_link_args = link
cpp_link_args = link
pkg_config_path = []
EOF
meson setup arm64 "$mesa" "${common[@]}" --libdir="lib/$arch" \
    --cross-file=aarch64.ini -Doptimization=2 -Dstrip=true -Dzstd=disabled \
    -Degl=enabled -Dgbm=enabled -Dgles2=enabled -Dopengl=true -Dglvnd=enabled \
    -Dllvm=disabled -Dmesa-clc=system -Dprecomp-compiler=system -Dbuild-tests=false
ninja -C arm64 -j "$jobs"
DESTDIR="$out/prefix" meson install -C arm64 --no-rebuild
for binary in libgbm.so.1 gbm/dri_gbm.so libgallium-25.2.7.so libEGL_mesa.so.0; do
    LC_ALL=C readelf -h "$out/prefix/usr/lib/$arch/$binary" | grep -q 'Machine:.*AArch64'
done
printf 'SE3588_MESA_ROOT=%q\n' "$out/prefix"
