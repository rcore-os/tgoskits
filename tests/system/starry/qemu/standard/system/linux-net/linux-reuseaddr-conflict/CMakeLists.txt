cmake_minimum_required(VERSION 3.20)
project(linux-reuseaddr-conflict C)

# Linux v7.4 tools/testing/selftests/net/reuseaddr_conflict.c (unmodified).
add_executable(linux-reuseaddr-conflict src/reuseaddr_conflict.c)
target_include_directories(linux-reuseaddr-conflict PRIVATE "../include")
install(TARGETS linux-reuseaddr-conflict RUNTIME DESTINATION usr/bin/starry-test-suit)
