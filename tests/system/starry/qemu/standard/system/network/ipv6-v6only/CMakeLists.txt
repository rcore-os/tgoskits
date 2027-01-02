cmake_minimum_required(VERSION 3.20)
project(ipv6-v6only C)

set(CMAKE_C_STANDARD 11)
set(CMAKE_C_STANDARD_REQUIRED ON)
set(CMAKE_C_EXTENSIONS ON)

add_executable(ipv6-v6only src/main.c)
target_include_directories(ipv6-v6only PRIVATE "${AXBUILD_HOST_ASSETS}/include")
target_compile_options(ipv6-v6only PRIVATE -Wall -Wextra -Werror)
target_link_options(ipv6-v6only PRIVATE -static)
target_link_libraries(ipv6-v6only PRIVATE pthread)

install(TARGETS ipv6-v6only RUNTIME DESTINATION usr/bin/starry-test-suit)
