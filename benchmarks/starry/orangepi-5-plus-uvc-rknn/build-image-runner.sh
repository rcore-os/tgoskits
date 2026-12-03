#!/usr/bin/env bash
set -euo pipefail

case_dir="$(cd "$(dirname "$0")" && pwd)"
src_dir="${case_dir}/rknn-yolov8-image"
build_dir="${src_dir}/build-rk3588-aarch64"
host_test_build_dir="${src_dir}/build-host-selftest"
install_dir="${src_dir}/install/rk3588_linux_aarch64/rknn_yolov8_image"
cross_prefix="${CROSS_COMPILE:-aarch64-linux-gnu-}"
cc="${CC:-${cross_prefix}gcc}"
cxx="${CXX:-${cross_prefix}g++}"
host_cc="${HOST_CC:-cc}"
host_cxx="${HOST_CXX:-c++}"
jobs="$(nproc)"

command -v "${cc}" >/dev/null
command -v "${cxx}" >/dev/null
command -v "${host_cc}" >/dev/null
command -v "${host_cxx}" >/dev/null
command -v ctest >/dev/null

cross_host="$("${cc}" -dumpmachine)"
case "${cross_host}" in
  aarch64*-linux-gnu) ;;
  *) printf 'expected an AArch64 GNU/Linux compiler, got %s\n' "${cross_host}" >&2; exit 1 ;;
esac

fetch_source() {
  local url="$1" archive="$2" checksum="$3"
  curl --fail --silent --show-error --location --retry 2 \
    --connect-timeout 10 --max-time 90 --output "${archive}" "${url}"
  printf '%s  %s\n' "${checksum}" "${archive}" | sha256sum -c -
}

build_camera_runtime() {
  local work="${build_dir}/camera-runtime"
  # Match the libuvc headers used by the AKA USB initialization test. The
  # libusb release archive includes configure and does not need autoreconf.
  local uvc_commit=68d07a00e11d1944e27b7295ee69673239c00b4b
  local usb_version=1.0.27
  local uvc_archive="${work}/libuvc-${uvc_commit}.tar.gz"
  local usb_archive="${work}/libusb-${usb_version}.tar.bz2"
  local usb_prefix="${work}/libusb-install"
  mkdir -p "${work}/libusb-build"
  fetch_source "https://codeload.github.com/libuvc/libuvc/tar.gz/${uvc_commit}" \
    "${uvc_archive}" eaf476a5e928a638be7f0a732934d8b0719934912518a9cc078cce66fc4af80f
  fetch_source "https://github.com/libusb/libusb/releases/download/v${usb_version}/libusb-${usb_version}.tar.bz2" \
    "${usb_archive}" ffaa41d741a8a3bee244ac8e54a72ea05bf2879663c098c82fc5757853441575
  tar -xzf "${uvc_archive}" -C "${work}"
  tar -xjf "${usb_archive}" -C "${work}"
  (
    cd "${work}/libusb-build"
    CC="${cc}" "${work}/libusb-${usb_version}/configure" \
      --host="${cross_host}" --prefix="${usb_prefix}" --libdir="${usb_prefix}/lib" \
      --enable-shared --disable-static --disable-udev
    make -j"${jobs}"
    make install
  )

  # Resolve only the libusb we just cross-compiled. The runners decode MJPEG
  # with their existing TurboJPEG path, so libuvc needs no libjpeg dependency.
  PKG_CONFIG_PATH= PKG_CONFIG_SYSROOT_DIR= PKG_CONFIG_LIBDIR="${usb_prefix}/lib/pkgconfig" \
    cmake -S "${work}/libuvc-${uvc_commit}" -B "${work}/libuvc-build" \
    -DCMAKE_POLICY_VERSION_MINIMUM=3.5 \
    -DCMAKE_C_COMPILER="${cc}" -DCMAKE_SYSTEM_NAME=Linux -DCMAKE_SYSTEM_PROCESSOR=aarch64 \
    -DCMAKE_BUILD_TYPE=Release -DCMAKE_BUILD_TARGET=Shared -DCMAKE_SKIP_RPATH=ON \
    -DCMAKE_DISABLE_FIND_PACKAGE_JpegPkg=TRUE -DBUILD_EXAMPLE=OFF -DBUILD_TEST=OFF \
    -DPKG_CONFIG_USE_CMAKE_PREFIX_PATH=FALSE -DLibUSB_LIBRARY="${usb_prefix}/lib/libusb-1.0.so"
  cmake --build "${work}/libuvc-build" -j"${jobs}"

  # install copies the file behind each build symlink under the name used
  # by dlopen or DT_NEEDED in the deployed tree.
  install -m 0644 "${work}/libuvc-build/libuvc.so" "${install_dir}/lib/libuvc.so"
  install -m 0644 "${usb_prefix}/lib/libusb-1.0.so.0" "${install_dir}/lib/libusb-1.0.so.0"
  install -Dm 0644 "${work}/libuvc-${uvc_commit}/LICENSE.txt" "${install_dir}/licenses/libuvc.txt"
  install -Dm 0644 "${work}/libusb-${usb_version}/COPYING" "${install_dir}/licenses/libusb.txt"
}

rm -rf "${build_dir}" "${host_test_build_dir}" "${install_dir}"
mkdir -p "${build_dir}" "${host_test_build_dir}" "${install_dir}"

# The deployed runner is cross-compiled for aarch64 and cannot be executed on
# the build host. Run all mock-backed host CTests so both frame-decoding and
# JPEG-loader error-path regressions block this deployment entry point.
cmake -S "${src_dir}" -B "${host_test_build_dir}" \
  -DCMAKE_C_COMPILER="${host_cc}" \
  -DCMAKE_CXX_COMPILER="${host_cxx}" \
  -DCMAKE_BUILD_TYPE=Release \
  -DTARGET_SOC=rk3588
cmake --build "${host_test_build_dir}" \
  --target image_utils_jpeg_selftest uvc_capture_layout_selftest uvc_capture_mjpeg_selftest image_runner_verdict_selftest \
  -j"${jobs}"
ctest --test-dir "${host_test_build_dir}" --output-on-failure

cmake -S "${src_dir}" -B "${build_dir}" \
  -DCMAKE_C_COMPILER="${cc}" \
  -DCMAKE_CXX_COMPILER="${cxx}" \
  -DCMAKE_SYSTEM_NAME=Linux \
  -DCMAKE_SYSTEM_PROCESSOR=aarch64 \
  -DCMAKE_BUILD_TYPE=Release \
  -DCMAKE_INSTALL_PREFIX="${install_dir}" \
  -DTARGET_SOC=rk3588

cmake --build "${build_dir}" -j"${jobs}"
cmake --install "${build_dir}"
build_camera_runtime

echo "installed: ${install_dir}"
