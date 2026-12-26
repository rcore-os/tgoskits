cmake_minimum_required(VERSION 3.20)
project(shutdown-unconnected C)

set(CMAKE_C_STANDARD 11)
set(CMAKE_C_STANDARD_REQUIRED ON)
set(CMAKE_C_EXTENSIONS OFF)

add_executable(shutdown-unconnected src/main.c)
target_include_directories(
    shutdown-unconnected
    PRIVATE
    src
    "${AXBUILD_HOST_ASSETS}/include"
)
target_compile_options(shutdown-unconnected PRIVATE -Wall -Wextra -Werror)
install(TARGETS shutdown-unconnected RUNTIME DESTINATION usr/bin/starry-test-suit)
