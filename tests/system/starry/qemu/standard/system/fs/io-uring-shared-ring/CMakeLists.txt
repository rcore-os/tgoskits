cmake_minimum_required(VERSION 3.20)
project(io-uring-shared-ring C)

set(CMAKE_C_STANDARD 11)
set(CMAKE_C_STANDARD_REQUIRED ON)
set(CMAKE_C_EXTENSIONS ON)

add_executable(io-uring-shared-ring src/main.c)
target_include_directories(io-uring-shared-ring PRIVATE "${AXBUILD_HOST_ASSETS}/include")
target_compile_options(io-uring-shared-ring PRIVATE -Wall -Wextra -Werror)
install(TARGETS io-uring-shared-ring RUNTIME DESTINATION usr/bin/starry-test-suit)
