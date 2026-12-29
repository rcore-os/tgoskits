cmake_minimum_required(VERSION 3.20)
project(linux-socket C)
# Linux v7.1 tools/testing/selftests/net/socket.c (unmodified).
add_executable(linux-socket src/socket.c)
target_include_directories(linux-socket PRIVATE "../include")
install(TARGETS linux-socket RUNTIME DESTINATION usr/bin/starry-test-suit)
