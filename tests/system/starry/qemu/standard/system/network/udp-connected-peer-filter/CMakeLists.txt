cmake_minimum_required(VERSION 3.20)
project(udp-connected-peer-filter C)

set(CMAKE_C_STANDARD 11)
set(CMAKE_C_STANDARD_REQUIRED ON)
set(CMAKE_C_EXTENSIONS OFF)

add_executable(udp-connected-peer-filter src/main.c)
target_include_directories(udp-connected-peer-filter PRIVATE "${AXBUILD_HOST_ASSETS}/include")
target_compile_options(udp-connected-peer-filter PRIVATE -Wall -Wextra -Werror)
install(TARGETS udp-connected-peer-filter RUNTIME DESTINATION usr/bin/starry-test-suit)
