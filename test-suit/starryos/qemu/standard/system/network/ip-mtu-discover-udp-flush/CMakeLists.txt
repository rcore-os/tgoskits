cmake_minimum_required(VERSION 3.20)
project(ip-mtu-discover-udp-flush C)

set(CMAKE_C_STANDARD 11)
set(CMAKE_C_STANDARD_REQUIRED ON)
set(CMAKE_C_EXTENSIONS ON)

add_executable(ip-mtu-discover-udp-flush src/main.c)
target_include_directories(ip-mtu-discover-udp-flush PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../../../../../common/include)
target_compile_options(ip-mtu-discover-udp-flush PRIVATE -Wall -Wextra -Werror)
target_link_options(ip-mtu-discover-udp-flush PRIVATE -static)

install(TARGETS ip-mtu-discover-udp-flush RUNTIME DESTINATION usr/bin/starry-test-suit)
