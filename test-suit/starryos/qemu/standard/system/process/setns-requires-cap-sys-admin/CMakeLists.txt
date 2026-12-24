cmake_minimum_required(VERSION 3.20)
project(setns-requires-cap-sys-admin C)

set(CMAKE_C_STANDARD 11)
set(CMAKE_C_STANDARD_REQUIRED ON)
set(CMAKE_C_EXTENSIONS OFF)

add_executable(setns-requires-cap-sys-admin src/main.c)
target_include_directories(setns-requires-cap-sys-admin PRIVATE "${AXBUILD_HOST_ASSETS}/include")
target_compile_options(setns-requires-cap-sys-admin PRIVATE -Wall -Wextra -Werror)

install(TARGETS setns-requires-cap-sys-admin RUNTIME DESTINATION usr/bin/starry-test-suit)
