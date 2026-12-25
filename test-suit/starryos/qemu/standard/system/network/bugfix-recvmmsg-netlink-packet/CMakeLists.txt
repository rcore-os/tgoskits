cmake_minimum_required(VERSION 3.20)
project(bugfix-recvmmsg-netlink-packet C)

set(CMAKE_C_STANDARD 11)
set(CMAKE_C_STANDARD_REQUIRED ON)
set(CMAKE_C_EXTENSIONS OFF)

add_executable(bugfix-recvmmsg-netlink-packet src/main.c)
target_compile_options(bugfix-recvmmsg-netlink-packet PRIVATE -Wall -Wextra -Werror)
install(TARGETS bugfix-recvmmsg-netlink-packet RUNTIME DESTINATION usr/bin/starry-test-suit)
