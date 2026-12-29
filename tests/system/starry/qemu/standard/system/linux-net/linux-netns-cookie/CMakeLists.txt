cmake_minimum_required(VERSION 3.20)
project(linux-netns-cookie C)

# Linux v7.4 tools/testing/selftests/net/so_netns_cookie.c (unmodified).
add_executable(linux-netns-cookie src/so_netns_cookie.c)
install(TARGETS linux-netns-cookie RUNTIME DESTINATION usr/bin/starry-test-suit)
