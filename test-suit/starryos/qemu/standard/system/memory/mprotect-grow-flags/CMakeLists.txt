cmake_minimum_required(VERSION 3.20)
project(mprotect-grow-flags C)

set(CMAKE_C_STANDARD 11)
set(CMAKE_C_STANDARD_REQUIRED ON)
set(CMAKE_C_EXTENSIONS ON)

add_executable(mprotect-grow-flags src/main.c)
target_include_directories(mprotect-grow-flags PRIVATE "${AXBUILD_HOST_ASSETS}/include")
target_compile_options(mprotect-grow-flags PRIVATE -Wall -Wextra -Werror)
install(TARGETS mprotect-grow-flags RUNTIME DESTINATION usr/bin/starry-test-suit)
