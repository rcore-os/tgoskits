cmake_minimum_required(VERSION 3.20)
project(linux-bind-timewait C)

# Unmodified Linux v7.4 tools/testing/selftests/net/bind_timewait.c.
# Use the original harness and the target musl toolchain's Linux UAPI headers.
add_executable(linux-bind-timewait src/bind_timewait.c)
target_include_directories(linux-bind-timewait PRIVATE "../include/linux-selftest")
install(TARGETS linux-bind-timewait RUNTIME DESTINATION usr/bin/starry-test-suit)
