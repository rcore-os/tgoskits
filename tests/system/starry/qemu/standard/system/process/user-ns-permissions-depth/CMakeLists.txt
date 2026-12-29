cmake_minimum_required(VERSION 3.20)
project(user-ns-permissions-depth C)

set(CMAKE_C_STANDARD 11)
set(CMAKE_C_STANDARD_REQUIRED ON)
set(CMAKE_C_EXTENSIONS OFF)

add_executable(user-ns-permissions-depth src/main.c)
target_include_directories(user-ns-permissions-depth PRIVATE "${AXBUILD_HOST_ASSETS}/include")
target_compile_options(user-ns-permissions-depth PRIVATE -Wall -Wextra -Werror)

install(TARGETS user-ns-permissions-depth RUNTIME DESTINATION usr/bin/starry-test-suit)
