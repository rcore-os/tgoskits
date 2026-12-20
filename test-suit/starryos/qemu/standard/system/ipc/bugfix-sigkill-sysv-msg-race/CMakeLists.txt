cmake_minimum_required(VERSION 3.20)
project(bugfix-sigkill-sysv-msg-race C)

set(CMAKE_C_STANDARD 11)
set(CMAKE_C_STANDARD_REQUIRED ON)
set(CMAKE_C_EXTENSIONS OFF)

add_executable(bugfix-sigkill-sysv-msg-race src/main.c)
target_include_directories(
    bugfix-sigkill-sysv-msg-race
    PRIVATE
    src
    ${AXBUILD_HOST_ASSETS}/include
)
target_compile_options(bugfix-sigkill-sysv-msg-race PRIVATE -Wall -Wextra -Werror)

install(TARGETS bugfix-sigkill-sysv-msg-race RUNTIME DESTINATION usr/bin/starry-test-suit)
