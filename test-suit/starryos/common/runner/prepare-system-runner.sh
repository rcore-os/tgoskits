#!/bin/sh
set -eu

assets=${AXBUILD_HOST_ASSETS:?}
# File modes participate in the cache key; do not inherit the caller's umask.
mkdir -m 0755 "$assets/cmake" "$assets/runner" "$assets/include"
install -m 0644 cmake/starry_arch_filter.cmake cmake/arch_skip.c \
    cmake/starry_system_test_runner.cmake "$assets/cmake/"
install -m 0644 runner/starry_system_test_runner.c runner/starry_cgroup_fixture.c \
    runner/starry_cgroup_fixture.h "$assets/runner/"
install -m 0644 include/linux_tcp_info.h include/test_control.h include/test_framework.h include/test_status.h include/starry_test_rounds.h \
    "$assets/include/"
