cmake_minimum_required(VERSION 3.20)
project(renameat2-noreplace-flags C)

set(CMAKE_C_STANDARD 11)
set(CMAKE_C_STANDARD_REQUIRED ON)
set(CMAKE_C_EXTENSIONS ON)

add_executable(renameat2-noreplace-flags src/main.c)
target_compile_options(renameat2-noreplace-flags PRIVATE -Wall -Wextra -Werror)

install(TARGETS renameat2-noreplace-flags RUNTIME DESTINATION usr/bin/starry-test-suit)
