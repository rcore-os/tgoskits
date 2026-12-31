cmake_minimum_required(VERSION 3.20)
project(linux-bind-wildcard C)

# Unmodified Linux v7.4 tools/testing/selftests/net/bind_wildcard.c.
# Use the original harness and the target musl toolchain's Linux UAPI headers.
add_executable(linux-bind-wildcard src/bind_wildcard.c)
target_include_directories(linux-bind-wildcard PRIVATE "../include/linux-selftest")
install(TARGETS linux-bind-wildcard RUNTIME DESTINATION usr/bin/starry-test-suit)
