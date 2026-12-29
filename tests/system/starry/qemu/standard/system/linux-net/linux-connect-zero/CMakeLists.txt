cmake_minimum_required(VERSION 3.20)
project(linux-connect-zero C)

# Linux v7.1 tools/testing/selftests/net/sk_connect_zero_addr.c (unmodified).
add_executable(linux-connect-zero src/sk_connect_zero_addr.c)
target_include_directories(linux-connect-zero PRIVATE "../include")
install(TARGETS linux-connect-zero RUNTIME DESTINATION usr/bin/starry-test-suit)
