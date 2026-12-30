cmake_minimum_required(VERSION 3.20)

project(wext-station C)

set(CMAKE_C_STANDARD 11)
set(CMAKE_C_STANDARD_REQUIRED ON)
set(CMAKE_C_EXTENSIONS OFF)

add_executable(wext-station src/main.c)
target_compile_options(wext-station PRIVATE -Wall -Wextra -Werror)

install(TARGETS wext-station RUNTIME DESTINATION usr/bin/starry-test-suit)
