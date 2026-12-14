#!/bin/sh
set -eu

assets=${AXBUILD_HOST_ASSETS:?}
mkdir "$assets/cmake" "$assets/runner"
cp cmake/starry_system_test_runner.cmake "$assets/cmake/"
cp runner/starry_system_test_runner.c "$assets/runner/"
