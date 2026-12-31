cmake_minimum_required(VERSION 3.20)
project(linux-udp-splice C)

# Linux v7.4 tools/testing/selftests/net/udp_splice_checksum.c (unmodified).
add_executable(linux-udp-splice src/udp_splice_checksum.c)
target_include_directories(linux-udp-splice PRIVATE "../include/linux-selftest")
install(TARGETS linux-udp-splice RUNTIME DESTINATION usr/bin/starry-test-suit)
