cmake_minimum_required(VERSION 3.20)
project(proc-net-arp C)

set(CMAKE_C_STANDARD 11)
set(CMAKE_C_STANDARD_REQUIRED ON)
set(CMAKE_C_EXTENSIONS ON)

add_executable(proc-net-arp src/main.c)
target_compile_options(proc-net-arp PRIVATE -Wall -Wextra -Werror)

install(TARGETS proc-net-arp RUNTIME DESTINATION usr/bin/starry-test-suit)
