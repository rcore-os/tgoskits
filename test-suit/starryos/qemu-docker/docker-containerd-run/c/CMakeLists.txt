cmake_minimum_required(VERSION 3.20)
project(docker-containerd-run NONE)

# Phase 3 of the StarryOS docker bring-up plan (docs/design/docker-startup.md):
# start containerd, import a busybox OCI image and run a container through the
# containerd shim (ttrpc over AF_UNIX) and runc.
#
# This case compiles nothing: every guest artifact is a release binary fetched
# by prebuild.sh or a committed case asset, installed here into the overlay.

if(NOT DEFINED STARRY_STAGING_ROOT)
    message(FATAL_ERROR "STARRY_STAGING_ROOT must be provided by axbuild")
endif()

set(CONTAINERD_BIN_DIR "${STARRY_STAGING_ROOT}/opt/containerd/bin")
set(CONTAINERD "${CONTAINERD_BIN_DIR}/containerd")
set(CTR "${CONTAINERD_BIN_DIR}/ctr")
set(SHIM "${CONTAINERD_BIN_DIR}/containerd-shim-runc-v2")
set(RUNC "${CONTAINERD_BIN_DIR}/runc")
set(IMAGE_TAR "${CMAKE_CURRENT_SOURCE_DIR}/assets/busybox-1.36.1-oci.tar")

foreach(artifact IN ITEMS "${CONTAINERD}" "${CTR}" "${SHIM}" "${RUNC}" "${IMAGE_TAR}")
    if(NOT EXISTS "${artifact}")
        message(FATAL_ERROR "case artifact missing: ${artifact}")
    endif()
endforeach()

# runc lives on the default PATH so the shim finds it by name.
install(PROGRAMS "${RUNC}" DESTINATION usr/sbin RENAME runc)
# containerd and ctr are administrative tools, not guest login tools.
install(PROGRAMS "${CONTAINERD}" "${CTR}" "${SHIM}" DESTINATION opt/containerd)
install(PROGRAMS runc-rootless DESTINATION opt/containerd)
install(FILES "${IMAGE_TAR}" DESTINATION opt/containerd RENAME busybox-oci.tar)

install(PROGRAMS containerd-run-smoke.sh DESTINATION usr/bin)
install(FILES starry-prompt.sh DESTINATION etc/profile.d)
install(PROGRAMS rcS DESTINATION etc/init.d)
