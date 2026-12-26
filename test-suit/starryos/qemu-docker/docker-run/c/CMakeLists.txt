cmake_minimum_required(VERSION 3.20)
project(docker-run NONE)

# Phase 4 of the StarryOS docker bring-up plan (docs/design/docker-startup.md):
# start dockerd, load an image with `docker load` and run a container through
# `docker run`.
#
# This case compiles nothing: every guest artifact is a release binary fetched
# by prebuild.sh or a committed case asset, installed here into the overlay.

if(NOT DEFINED STARRY_STAGING_ROOT)
    message(FATAL_ERROR "STARRY_STAGING_ROOT must be provided by axbuild")
endif()

set(DOCKER_BIN_DIR "${STARRY_STAGING_ROOT}/opt/docker")
set(IMAGE_TAR "${CMAKE_CURRENT_SOURCE_DIR}/assets/hello-world-load.tar")

# dockerd and the docker CLI need its whole engine: containerd, the shim, runc
# and the proxy and init helpers.
foreach(tool IN ITEMS dockerd docker containerd containerd-shim-runc-v2 runc
        docker-proxy docker-init)
    if(NOT EXISTS "${DOCKER_BIN_DIR}/${tool}")
        message(FATAL_ERROR "prebuild artifact missing: ${DOCKER_BIN_DIR}/${tool}")
    endif()
endforeach()
if(NOT EXISTS "${IMAGE_TAR}")
    message(FATAL_ERROR "case asset missing: ${IMAGE_TAR}")
endif()

# The engine lives in one directory: dockerd locates containerd and the shim
# next to itself, and the runc wrapper addresses runc by that path.
install(PROGRAMS
    "${DOCKER_BIN_DIR}/dockerd"
    "${DOCKER_BIN_DIR}/docker"
    "${DOCKER_BIN_DIR}/containerd"
    "${DOCKER_BIN_DIR}/containerd-shim-runc-v2"
    "${DOCKER_BIN_DIR}/runc"
    "${DOCKER_BIN_DIR}/docker-proxy"
    "${DOCKER_BIN_DIR}/docker-init"
    DESTINATION opt/docker)
install(PROGRAMS runc-rootless DESTINATION opt/docker)
install(FILES "${IMAGE_TAR}" DESTINATION opt/docker RENAME hello-world-load.tar)

install(PROGRAMS docker-run-smoke.sh DESTINATION usr/bin)
install(FILES starry-prompt.sh DESTINATION etc/profile.d)
install(PROGRAMS rcS DESTINATION etc/init.d)
