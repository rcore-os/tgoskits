#!/bin/sh
set -eu

assets=${AXBUILD_HOST_ASSETS:?}
mkdir "$assets/cmake" "$assets/runner" "$assets/include"
cp cmake/starry_arch_filter.cmake "$assets/cmake/"
cp cmake/arch_skip.c "$assets/cmake/"
cp cmake/starry_system_test_runner.cmake "$assets/cmake/"
cp runner/starry_system_test_runner.c "$assets/runner/"
cp runner/starry_cgroup_fixture.c "$assets/runner/"
cp runner/starry_cgroup_fixture.h "$assets/runner/"
cp include/linux_tcp_info.h "$assets/include/"
cp include/test_framework.h "$assets/include/"
cp include/test_status.h "$assets/include/"
