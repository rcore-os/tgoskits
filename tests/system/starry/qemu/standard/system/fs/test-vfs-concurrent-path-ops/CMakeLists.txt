cmake_minimum_required(VERSION 3.20)
project(test-vfs-concurrent-path-ops C)

set(CMAKE_C_STANDARD 11)
set(CMAKE_C_STANDARD_REQUIRED ON)
set(CMAKE_C_EXTENSIONS OFF)

add_executable(test-vfs-concurrent-path-ops src/main.c)
target_include_directories(test-vfs-concurrent-path-ops PRIVATE "${AXBUILD_HOST_ASSETS}/include")
target_compile_options(test-vfs-concurrent-path-ops PRIVATE -Wall -Wextra -Werror)
target_link_libraries(test-vfs-concurrent-path-ops PRIVATE pthread)

install(TARGETS test-vfs-concurrent-path-ops RUNTIME DESTINATION usr/bin/starry-test-suit)
