cmake_minimum_required(VERSION 3.20)
project(tun-tap-abi C)

set(CMAKE_C_STANDARD 11)
set(CMAKE_C_STANDARD_REQUIRED ON)
set(CMAKE_C_EXTENSIONS ON)

add_executable(tun-tap-abi src/main.c)
target_include_directories(tun-tap-abi PRIVATE "${AXBUILD_HOST_ASSETS}/include")
target_compile_options(tun-tap-abi PRIVATE -Wall -Wextra -Werror)
target_link_libraries(tun-tap-abi PRIVATE pthread)

install(TARGETS tun-tap-abi RUNTIME DESTINATION usr/bin/starry-test-suit)
