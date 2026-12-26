cmake_minimum_required(VERSION 3.20)
project(packet-arping C)

set(CMAKE_C_STANDARD 11)
set(CMAKE_C_STANDARD_REQUIRED ON)
set(CMAKE_C_EXTENSIONS OFF)

add_executable(packet-arping src/main.c)
target_compile_options(packet-arping PRIVATE -Wall -Wextra -Werror)

install(TARGETS packet-arping RUNTIME DESTINATION usr/bin/starry-test-suit)
