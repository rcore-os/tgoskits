#!/bin/sh
# SPDX-License-Identifier: Apache-2.0
set -eu
umask 022

fail() {
  printf 'industrial-tiered runtime build: %s\n' "$1" >&2
  exit 1
}

require_command() {
  command -v "$1" >/dev/null 2>&1 || fail "required command not found: $1"
}

require_file() {
  [ -f "$2" ] || fail "$1 is not a file: $2"
}

require_dir() {
  [ -d "$2" ] || fail "$1 is not a directory: $2"
}

resolve_compiler_file() {
  _compiler=$1
  _filename=$2
  _path=$("$_compiler" -print-file-name="$_filename") ||
    fail "cannot query $_filename from $_compiler"
  case "$_path" in
    /*) ;;
    *) fail "cannot locate $_filename with $_compiler" ;;
  esac
  [ -f "$_path" ] || fail "$_filename is not a file: $_path"
  printf '%s\n' "$_path"
}

install_runtime_file() {
  _install_mode=$1
  _install_source=$2
  _install_target=$3
  [ -f "$_install_source" ] ||
    fail "required runtime file not found: $_install_source"
  cp -L -- "$_install_source" "$_install_target" ||
    fail "cannot copy $_install_source to $_install_target"
  chmod "$_install_mode" -- "$_install_target" ||
    fail "cannot chmod $_install_target"
}

if [ "$#" -ne 1 ] || [ -z "$1" ]; then
  printf 'Usage: %s OUTPUT_DIRECTORY\n' "$0" >&2
  exit 2
fi

: "${OPENPLC_SRC:?OPENPLC_SRC must point to the OpenPLC Runtime v4 source tree}"
: "${ARM64_DEPS:?ARM64_DEPS must point to unpacked arm64 runtime dependencies}"

require_dir OPENPLC_SRC "$OPENPLC_SRC"
require_dir ARM64_DEPS "$ARM64_DEPS"
openplc_src=$(CDPATH= cd -- "$OPENPLC_SRC" && pwd)
arm64_deps=$(CDPATH= cd -- "$ARM64_DEPS" && pwd)

require_file "OpenPLC top-level CMakeLists.txt" "$openplc_src/CMakeLists.txt"
require_file "OpenPLC core CMakeLists.txt" "$openplc_src/core/src/CMakeLists.txt"
require_file "OpenPLC plc_main source" \
  "$openplc_src/core/src/plc_app/plc_main.c"
require_file "OpenPLC STruC++ runtime shim" \
  "$openplc_src/core/strucpp_runtime/runtime_v4_entry.cpp"

python_lib_dir=$arm64_deps/usr/lib/aarch64-linux-gnu
extra_lib_dir=$arm64_deps/lib/aarch64-linux-gnu
python_include_root=$arm64_deps/usr/include
python_include_dir=$python_include_root/python3.11
python_pc=$python_lib_dir/pkgconfig/python-3.11-embed.pc

require_dir "ARM64 Python library directory" "$python_lib_dir"
require_dir "ARM64 dependency library directory" "$extra_lib_dir"
require_dir "ARM64 Python include directory" "$python_include_dir"
require_file "ARM64 Python.h" "$python_include_dir/Python.h"
require_file "ARM64 Python pkg-config file" "$python_pc"
require_file "ARM64 Python shared library" "$python_lib_dir/libpython3.11.so"
require_file "ARM64 zlib shared library" "$extra_lib_dir/libz.so.1"
require_file "ARM64 expat shared library" "$extra_lib_dir/libexpat.so.1"

require_command cmake
require_command git
require_command pkg-config
require_command cp
require_command chmod
require_command dirname
require_command install
require_command mktemp

openplc_expected_version=v4.4.1
openplc_expected_commit=fe0ccceb95406c3ad35ad9aa6490966b8cd09be7

require_file "OpenPLC VERSION" "$openplc_src/VERSION"
openplc_version=$(tr -d '[:space:]' < "$openplc_src/VERSION") ||
  fail "cannot read OpenPLC VERSION"
[ "$openplc_version" = "$openplc_expected_version" ] ||
  fail "OPENPLC_SRC VERSION mismatch: actual=$openplc_version expected=$openplc_expected_version"

openplc_commit=$(git -C "$openplc_src" rev-parse HEAD 2>/dev/null) ||
  fail "cannot read OPENPLC_SRC HEAD: $openplc_src"
[ "$openplc_commit" = "$openplc_expected_commit" ] ||
  fail "OPENPLC_SRC HEAD mismatch: actual=$openplc_commit expected=$openplc_expected_commit"

openplc_core_status=$(git -C "$openplc_src" status --porcelain \
  --untracked-files=all -- core 2>/dev/null) ||
  fail "cannot inspect OPENPLC_SRC/core: $openplc_src/core"
[ -z "$openplc_core_status" ] ||
  fail "OPENPLC_SRC/core has local changes"

linux_cc=${LINUX_CC:-aarch64-linux-gnu-gcc}
linux_cxx=${LINUX_CXX:-}
if [ -z "$linux_cxx" ]; then
  case "$linux_cc" in
    *-gcc) linux_cxx="${linux_cc%gcc}g++" ;;
    *-gcc-*)
      linux_cc_prefix=${linux_cc%-gcc-*}
      linux_cc_suffix=${linux_cc##*-gcc-}
      linux_cxx="${linux_cc_prefix}-g++-${linux_cc_suffix}"
      ;;
    *)
      linux_cxx=aarch64-linux-gnu-g++
      ;;
  esac
fi
require_command "$linux_cc"
require_command "$linux_cxx"

case "$1" in
  /) fail "invalid output directory: $1" ;;
esac
mkdir -p "$1" || fail "cannot create output directory: $1"
output=$(CDPATH= cd -- "$1" && pwd) ||
  fail "cannot resolve output directory: $1"

work=$(mktemp -d "${TMPDIR:-/tmp}/industrial-tiered-runtime.XXXXXX") ||
  fail "cannot create build directory"
work=$(CDPATH= cd -- "$work" && pwd) ||
  fail "cannot resolve build directory"

cleanup() {
  if [ -n "${work:-}" ] && [ -d "$work" ]; then
    rm -rf -- "$work"
  fi
}

trap cleanup 0
trap 'exit 130' 2
trap 'exit 129' 1
trap 'exit 143' 15

pc_dir=$work/pkgconfig
mkdir -p "$pc_dir"
cp -- "$python_pc" "$pc_dir/python3-embed.pc" ||
  fail "cannot stage python3-embed.pc"

libc_path=$(resolve_compiler_file "$linux_cc" libc.so.6)
toolchain_lib_dir=$(CDPATH= cd -- "$(dirname -- "$libc_path")" && pwd) ||
  fail "cannot resolve toolchain library directory"
libgcc_s_path=$(resolve_compiler_file "$linux_cc" libgcc_s.so.1)
libstdcxx_path=$(resolve_compiler_file "$linux_cxx" libstdc++.so.6)

python_extra_includes="-I$python_include_dir -I$python_include_root"
python_link_flags="-L$python_lib_dir -L$extra_lib_dir -Wl,-rpath-link,$python_lib_dir -Wl,-rpath-link,$extra_lib_dir"
cmake_c_flags=$python_extra_includes
cmake_cxx_flags=$python_extra_includes
cmake_ldflags=$python_link_flags

cmake_build=$work/cmake
(
  export PKG_CONFIG_SYSROOT_DIR="$arm64_deps"
  export PKG_CONFIG_LIBDIR="$pc_dir"
  export PKG_CONFIG_PATH="$pc_dir"
  export PKG_CONFIG_ALLOW_SYSTEM_CFLAGS=1
  export PKG_CONFIG_ALLOW_SYSTEM_LIBS=1
  cmake -S "$openplc_src" -B "$cmake_build" \
    -DCMAKE_SYSTEM_NAME=Linux \
    -DCMAKE_SYSTEM_PROCESSOR=aarch64 \
    -DCMAKE_C_COMPILER="$linux_cc" \
    -DCMAKE_CXX_COMPILER="$linux_cxx" \
    -DCMAKE_SKIP_RPATH=ON \
    "-DCMAKE_C_FLAGS=$cmake_c_flags" \
    "-DCMAKE_CXX_FLAGS=$cmake_cxx_flags" \
    "-DCMAKE_EXE_LINKER_FLAGS=$cmake_ldflags"
) || fail "CMake configure failed for OpenPLC Runtime v4"

cmake --build "$cmake_build" --target plc_main ||
  fail "CMake build failed for plc_main"

plc_main=$cmake_build/plc_main
require_file "built plc_main" "$plc_main"

runtime_build_dir=$output/build
runtime_lib_dir=$output/lib/aarch64-linux-gnu
runtime_run_dir=$output/run/runtime
mkdir -p "$output/dev" "$output/lib" "$runtime_lib_dir" "$output/proc" \
  "$output/run" "$runtime_run_dir" "$runtime_build_dir" "$output/sys"
install -m 0755 "$plc_main" "$runtime_build_dir/plc_main" ||
  fail "cannot install plc_main"

# plugins.conf is deliberately empty: the benchmark runs natively without a
# Python plugin, so libpython is never initialized and no stdlib is bundled.
: > "$output/plugins.conf"
: > "$output/plugins_default.conf"
: > "$output/vpp_plugins.conf"

install_runtime_file 0755 "$toolchain_lib_dir/ld-linux-aarch64.so.1" \
  "$output/lib/ld-linux-aarch64.so.1"
for library in libc.so.6 libm.so.6 libpthread.so.0 libdl.so.2 librt.so.1; do
  install_runtime_file 0644 "$toolchain_lib_dir/$library" \
    "$runtime_lib_dir/$library"
done

libgcc_s_path=$(resolve_compiler_file "$linux_cc" libgcc_s.so.1)
install_runtime_file 0644 "$libgcc_s_path" "$runtime_lib_dir/libgcc_s.so.1"
install_runtime_file 0644 "$libstdcxx_path" "$runtime_lib_dir/libstdc++.so.6"

install_runtime_file 0644 "$python_lib_dir/libpython3.11.so" \
  "$runtime_lib_dir/libpython3.11.so.1.0"
ln -sf libpython3.11.so.1.0 "$runtime_lib_dir/libpython3.11.so.1"
ln -sf libpython3.11.so.1.0 "$runtime_lib_dir/libpython3.11.so"

install_runtime_file 0644 "$extra_lib_dir/libexpat.so.1" \
  "$runtime_lib_dir/libexpat.so.1"
install_runtime_file 0644 "$extra_lib_dir/libz.so.1" \
  "$runtime_lib_dir/libz.so.1"

printf 'INDUSTRIAL_TIERED_RUNTIME_BUILD_OK path=%s\n' "$output"
